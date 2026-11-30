// SPDX-License-Identifier: MPL-2.0
//! `mintworks-agent`'s thread store: the app-DB module `agent` and `impl ThreadStore for
//! SqliteAppDb`.

use async_trait::async_trait;
use mintworks_agent::ids::ThreadId;
use mintworks_agent::store::{Message, NewMessage, Thread, ThreadStore};
use mintworks_core::{ClResult, prelude::Timestamp};
use sqlx::{Connection, SqliteConnection};

use crate::{Conn, Fut, Module, SqliteAppDb, util::DbExt};

/// The `agent` app-DB module. Three-edit rule: change `SCHEMA`, add an `if from < N` step to
/// `apply`, bump `VERSION`.
pub const AGENT: Module = Module { name: "agent", version: VERSION, apply };

const VERSION: i64 = 2;

const SCHEMA: &[&str] = &[
	"CREATE TABLE agent_threads (
		id				INTEGER PRIMARY KEY,
		uid				TEXT NOT NULL UNIQUE,
		org				TEXT NOT NULL,
		subject			TEXT,
		title			TEXT,
		summary			TEXT,
		token_estimate	INTEGER NOT NULL DEFAULT 0,
		last_model		TEXT,
		created_at		INTEGER NOT NULL,
		updated_at		INTEGER NOT NULL
	)",
	"CREATE INDEX idx_agent_threads_org ON agent_threads (org)",
	"CREATE TABLE agent_messages (
		id				INTEGER PRIMARY KEY,
		thread_id		INTEGER NOT NULL REFERENCES agent_threads(id),
		role			TEXT NOT NULL,
		content			TEXT NOT NULL,
		tool_calls		TEXT,
		tool_call_id	TEXT,
		compacted		INTEGER NOT NULL DEFAULT 0 CHECK (compacted IN (0,1)),
		created_at		INTEGER NOT NULL
	)",
	"CREATE INDEX idx_agent_messages_thread ON agent_messages (thread_id, id)",
];

fn apply(conn: &mut SqliteConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		if from == 0 {
			for &sql in SCHEMA {
				sqlx::query(sql).execute(&mut *conn).await.db()?;
			}
			return Ok(());
		}
		if from < 2 {
			sqlx::query("ALTER TABLE agent_threads ADD COLUMN title TEXT")
				.execute(&mut *conn)
				.await
				.db()?;
		}
		Ok(())
	})
}

const THREAD_COLS: &str =
	"id, uid, org, subject, title, summary, token_estimate, last_model, created_at, updated_at";

type ThreadRow = (
	i64,
	String,
	String,
	Option<String>,
	Option<String>,
	Option<String>,
	i64,
	Option<String>,
	i64,
	i64,
);

fn thread(r: ThreadRow) -> Thread {
	Thread {
		id: r.0,
		uid: ThreadId::from_trusted(r.1),
		org: r.2,
		subject: r.3,
		title: r.4,
		summary: r.5,
		token_estimate: r.6,
		last_model: r.7,
		created_at: Timestamp(r.8),
		updated_at: Timestamp(r.9),
	}
}

const MESSAGE_COLS: &str =
	"id, thread_id, role, content, tool_calls, tool_call_id, compacted, created_at";

type MessageRow = (i64, i64, String, String, Option<String>, Option<String>, bool, i64);

fn message(r: MessageRow) -> Message {
	Message {
		id: r.0,
		thread_id: r.1,
		role: r.2,
		content: r.3,
		tool_calls: r.4,
		tool_call_id: r.5,
		compacted: r.6,
		created_at: Timestamp(r.7),
	}
}

/// `memory.rs`'s `write_tx!` with its own savepoint name: a transaction of its own, or a savepoint
/// of the open `db::tx` block, which holds the only writer.
macro_rules! write_tx {
	($db:expr, |$c:ident| $body:expr) => {{
		let mut conn = $db.conn(true).await?;
		if matches!(conn, Conn::Held(_)) {
			let $c = conn.get();
			sqlx::query("SAVEPOINT agent").execute(&mut *$c).await.db()?;
			let out = $body;
			if out.is_err() {
				sqlx::query("ROLLBACK TO agent").execute(&mut *$c).await.db()?;
			}
			sqlx::query("RELEASE agent").execute(&mut *$c).await.db()?;
			out
		} else {
			let mut tx = conn.get().begin_with("BEGIN IMMEDIATE").await.db()?;
			let $c: &mut SqliteConnection = &mut tx;
			let out = $body;
			if out.is_ok() {
				tx.commit().await.db()?;
			}
			out
		}
	}};
}

async fn append(
	c: &mut SqliteConnection,
	thread_id: i64,
	msgs: &[NewMessage<'_>],
	last_model: Option<&str>,
	token_estimate: i64,
) -> ClResult<()> {
	let now = Timestamp::now().0;
	for m in msgs {
		sqlx::query(
			"INSERT INTO agent_messages (thread_id, role, content, tool_calls, tool_call_id, \
			 created_at) VALUES (?, ?, ?, ?, ?, ?)",
		)
		.bind(thread_id)
		.bind(m.role)
		.bind(m.content)
		.bind(m.tool_calls)
		.bind(m.tool_call_id)
		.bind(now)
		.execute(&mut *c)
		.await
		.db()?;
	}
	sqlx::query(
		"UPDATE agent_threads SET token_estimate = ?, last_model = COALESCE(?, last_model), \
		 updated_at = ? WHERE id = ?",
	)
	.bind(token_estimate)
	.bind(last_model)
	.bind(now)
	.bind(thread_id)
	.execute(&mut *c)
	.await
	.db()?;
	Ok(())
}

async fn compact(
	c: &mut SqliteConnection,
	thread_id: i64,
	summary: &str,
	through_id: i64,
	token_estimate: i64,
) -> ClResult<()> {
	sqlx::query("UPDATE agent_messages SET compacted = 1 WHERE thread_id = ? AND id <= ?")
		.bind(thread_id)
		.bind(through_id)
		.execute(&mut *c)
		.await
		.db()?;
	sqlx::query(
		"UPDATE agent_threads SET summary = ?, token_estimate = ?, updated_at = ? WHERE id = ?",
	)
	.bind(summary)
	.bind(token_estimate)
	.bind(Timestamp::now().0)
	.bind(thread_id)
	.execute(&mut *c)
	.await
	.db()?;
	Ok(())
}

async fn erase_org(c: &mut SqliteConnection, org: &str) -> ClResult<u64> {
	sqlx::query(
		"DELETE FROM agent_messages WHERE thread_id IN (SELECT id FROM agent_threads WHERE org = ?)",
	)
	.bind(org)
	.execute(&mut *c)
	.await
	.db()?;
	let done = sqlx::query("DELETE FROM agent_threads WHERE org = ?")
		.bind(org)
		.execute(&mut *c)
		.await
		.db()?;
	Ok(done.rows_affected())
}

#[async_trait]
impl ThreadStore for SqliteAppDb {
	async fn thread_create(
		&self,
		org: &str,
		subject: Option<&str>,
		title: Option<&str>,
	) -> ClResult<Thread> {
		let now = Timestamp::now().0;
		let mut conn = self.conn(true).await?;
		let sql = format!(
			"INSERT INTO agent_threads (uid, org, subject, title, created_at, updated_at) \
			 VALUES (?, ?, ?, ?, ?, ?) RETURNING {THREAD_COLS}"
		);
		let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(ThreadId::generate().as_str())
			.bind(org)
			.bind(subject)
			.bind(title)
			.bind(now)
			.bind(now)
			.fetch_one(conn.get())
			.await
			.db()?;
		Ok(thread(row))
	}

	async fn thread_get(&self, uid: &ThreadId) -> ClResult<Option<Thread>> {
		let mut conn = self.conn(false).await?;
		let sql = format!("SELECT {THREAD_COLS} FROM agent_threads WHERE uid = ?");
		let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(uid.as_str())
			.fetch_optional(conn.get())
			.await
			.db()?;
		Ok(row.map(thread))
	}

	async fn threads_list(&self, org: &str) -> ClResult<Vec<Thread>> {
		let mut conn = self.conn(false).await?;
		let sql = format!("SELECT {THREAD_COLS} FROM agent_threads WHERE org = ? ORDER BY id");
		let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(org)
			.fetch_all(conn.get())
			.await
			.db()?;
		Ok(rows.into_iter().map(thread).collect())
	}

	async fn messages_append(
		&self,
		thread_id: i64,
		msgs: &[NewMessage<'_>],
		last_model: Option<&str>,
		token_estimate: i64,
	) -> ClResult<()> {
		write_tx!(self, |c| append(c, thread_id, msgs, last_model, token_estimate).await)
	}

	async fn messages_live(&self, thread_id: i64) -> ClResult<Vec<Message>> {
		let mut conn = self.conn(false).await?;
		let sql = format!(
			"SELECT {MESSAGE_COLS} FROM agent_messages WHERE thread_id = ? AND compacted = 0 \
			 ORDER BY id"
		);
		let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(thread_id)
			.fetch_all(conn.get())
			.await
			.db()?;
		Ok(rows.into_iter().map(message).collect())
	}

	async fn messages_all(&self, thread_id: i64) -> ClResult<Vec<Message>> {
		let mut conn = self.conn(false).await?;
		let sql =
			format!("SELECT {MESSAGE_COLS} FROM agent_messages WHERE thread_id = ? ORDER BY id");
		let rows = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(thread_id)
			.fetch_all(conn.get())
			.await
			.db()?;
		Ok(rows.into_iter().map(message).collect())
	}

	async fn compact(
		&self,
		thread_id: i64,
		summary: &str,
		through_id: i64,
		token_estimate: i64,
	) -> ClResult<()> {
		write_tx!(self, |c| compact(c, thread_id, summary, through_id, token_estimate).await)
	}

	async fn org_erase(&self, org: &str) -> ClResult<u64> {
		write_tx!(self, |c| erase_org(c, org).await)
	}
}

// vim: ts=4
