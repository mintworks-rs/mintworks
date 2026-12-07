// SPDX-License-Identifier: MPL-2.0
//! `CoreStore` over SQLite — settings, secrets, audit, jobs, the schema-version probe and
//! the three lookups the auth middleware makes on every request.
//!
//! Every statement here moved verbatim out of `mintworks-core`; the parsing, caching, encryption
//! and authorization decisions stayed behind. Reads run on `reader()`, writes on `conn()`.

use async_trait::async_trait;
use mintworks_core::ids::BlobId;
use mintworks_core::job::{Job, JobOrigin};
use mintworks_core::prelude::*;
use mintworks_core::store::{
	ApiKey, AuditEntry, Blob, CacheEntry, CoreStore, JobCount, Role, SettingChainRow, TokenAccount,
};
use sqlx::{Row, sqlite::SqliteRow};

use crate::{
	SqliteStore,
	tx::insert_audit,
	util::{DbExt, RowExt},
};

/// How long a detached row waits for the writer connection once `try_acquire` has missed it.
/// Bounded rather than `ACQUIRE_TIMEOUT`: the wait must not become the caller's error.
const DETACHED_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Every `jobs` insert: `job_enqueue` and the in-transaction enqueues (`resolve_and_enqueue`
/// and its siblings), which bind no origin.
pub(crate) const JOB_INSERT: &str = "INSERT INTO jobs (kind, payload, dedup_key, run_at, created_at, \
	 confined_org_id, on_behalf_of, via_key_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
	 ON CONFLICT (dedup_key) DO NOTHING RETURNING id";

/// `job_claim`'s row: `(id, kind, payload, attempts, confined_org_id, on_behalf_of, via_key_id)`.
type JobRow = (i64, String, String, i64, Option<i64>, Option<i64>, Option<i64>);

#[async_trait]
impl CoreStore for SqliteStore {
	// ---- settings ------------------------------------------------------------------

	async fn setting_get(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
	) -> ClResult<Option<String>> {
		let row: Option<(String,)> = sqlx::query_as(
			"SELECT value FROM settings WHERE org_id = ? AND account_id = ? AND key = ?",
		)
		.bind(org_id)
		.bind(account_id)
		.bind(key)
		.fetch_optional(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(row.map(|(v,)| v))
	}

	async fn setting_set(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
		raw: &str,
		updated_by: Option<i64>,
	) -> ClResult<()> {
		sqlx::query(
			"INSERT INTO settings (org_id, account_id, key, value, updated_at, updated_by)
			VALUES (?, ?, ?, ?, ?, ?)
			ON CONFLICT (org_id, account_id, key) DO UPDATE SET value = excluded.value,
				updated_at = excluded.updated_at, updated_by = excluded.updated_by",
		)
		.bind(org_id)
		.bind(account_id)
		.bind(key)
		.bind(raw)
		.bind(Timestamp::now().0)
		.bind(updated_by)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn setting_delete(&self, org_id: i64, account_id: i64, key: &str) -> ClResult<()> {
		sqlx::query("DELETE FROM settings WHERE org_id = ? AND account_id = ? AND key = ?")
			.bind(org_id)
			.bind(account_id)
			.bind(key)
			.execute(&mut *self.conn().await?)
			.await
			.db()?;
		Ok(())
	}

	async fn setting_rows_chain(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
	) -> ClResult<Vec<SettingChainRow>> {
		let rows: Vec<(i64, i64, Option<i64>, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
				"{}
				 SELECT s.org_id, s.account_id, anc.depth, s.value FROM settings s
				   JOIN anc ON s.org_id = anc.id
				  WHERE s.key = ? AND s.account_id IN (0, ?)
				 UNION ALL
				 SELECT org_id, account_id, NULL, value FROM settings
				  WHERE org_id = 0 AND key = ? AND account_id IN (0, ?)",
				ancestors("id = ?", false, false)
			)))
			// Bind order follows the placeholders: the CTE's, then each branch's.
			.bind(org_id)
			.bind(key)
			.bind(account_id)
			.bind(key)
			.bind(account_id)
			.fetch_all(&mut *self.reader().await?)
			.await
			.db()?;
		Ok(rows
			.into_iter()
			.map(|(org_id, account_id, depth, value)| SettingChainRow {
				org_id,
				account_id,
				depth,
				value,
			})
			.collect())
	}

	// ---- secrets -------------------------------------------------------------------

	async fn secret_get(&self, org_id: i64, key: &str) -> ClResult<Option<(Vec<u8>, Vec<u8>)>> {
		let row: Option<(Vec<u8>, Vec<u8>)> =
			sqlx::query_as("SELECT nonce, ciphertext FROM secrets WHERE org_id = ? AND key = ?")
				.bind(org_id)
				.bind(key)
				.fetch_optional(&mut *self.reader().await?)
				.await
				.db()?;
		Ok(row)
	}

	async fn secret_set(
		&self,
		org_id: i64,
		key: &str,
		nonce: &[u8],
		ciphertext: &[u8],
		updated_by: Option<i64>,
	) -> ClResult<()> {
		sqlx::query(
			"INSERT INTO secrets (org_id, key, nonce, ciphertext, updated_at, updated_by)
			VALUES (?, ?, ?, ?, ?, ?)
			ON CONFLICT(org_id, key) DO UPDATE SET nonce = excluded.nonce,
				ciphertext = excluded.ciphertext, updated_at = excluded.updated_at,
				updated_by = excluded.updated_by",
		)
		.bind(org_id)
		.bind(key)
		.bind(nonce)
		.bind(ciphertext)
		.bind(Timestamp::now().0)
		.bind(updated_by)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn secret_put_if_absent(
		&self,
		key: &str,
		nonce: &[u8],
		ciphertext: &[u8],
	) -> ClResult<()> {
		// `DO NOTHING`, not an upsert: the loser of a race must leave the winner's key in
		// place. `updated_by` is NULL — nobody set this, it was minted.
		sqlx::query(
			"INSERT INTO secrets (org_id, key, nonce, ciphertext, updated_at, updated_by)
			VALUES (0, ?, ?, ?, ?, NULL) ON CONFLICT(org_id, key) DO NOTHING",
		)
		.bind(key)
		.bind(nonce)
		.bind(ciphertext)
		.bind(Timestamp::now().0)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn secret_updated_at(&self, org_id: i64, key: &str) -> ClResult<Option<Timestamp>> {
		let row: Option<(i64,)> =
			sqlx::query_as("SELECT updated_at FROM secrets WHERE org_id = ? AND key = ?")
				.bind(org_id)
				.bind(key)
				.fetch_optional(&mut *self.reader().await?)
				.await
				.db()?;
		Ok(row.map(|(at,)| Timestamp(at)))
	}

	// ---- audit ---------------------------------------------------------------------

	async fn audit_log(&self, entry: &AuditEntry) -> ClResult<()> {
		insert_audit(&mut *self.conn().await?, entry).await
	}

	async fn audit_detached(&self, entry: &AuditEntry) -> ClResult<()> {
		// One writer connection, so a row that must outlive the caller's transaction is buffered on
		// the bound handle and flushed after it ends, on rollback as well as commit.
		let Some(held) = self.conn.scope()? else {
			// `try_acquire` first, then a short bound: a detached row is evidence written off an
			// already-failing path, so waiting out `ACQUIRE_TIMEOUT` would make the evidence the
			// caller's error. Losing the row degrades to the `error!` line.
			if let Some(mut conn) = self.writer.try_acquire() {
				return insert_audit(&mut conn, entry).await;
			}
			let mut conn = tokio::time::timeout(DETACHED_WAIT, self.conn())
				.await
				.map_err(|_| Error::Unavailable("the writer connection is busy".to_owned()))??;
			return insert_audit(&mut conn, entry).await;
		};
		held.buffer_audit(entry.clone());
		Ok(())
	}

	// ---- jobs ----------------------------------------------------------------------

	async fn job_enqueue(
		&self,
		kind: &str,
		payload: &str,
		dedup_key: Option<&str>,
		run_at: Timestamp,
		origin: Option<&JobOrigin>,
	) -> ClResult<Option<i64>> {
		let id = sqlx::query_scalar(JOB_INSERT)
			.bind(kind)
			.bind(payload)
			.bind(dedup_key)
			.bind(run_at.0)
			.bind(Timestamp::now().0)
			.bind(origin.map(|o| o.org_id))
			.bind(origin.and_then(|o| o.on_behalf_of))
			.bind(origin.and_then(|o| o.key_id))
			.fetch_optional(&mut *self.conn().await?)
			.await
			.db()?;
		Ok(id)
	}

	async fn job_has_live(&self, kind: &str, besides: Option<i64>) -> ClResult<bool> {
		// On `reader()`: under WAL the claim that marked the row `RUNNING` has committed
		// before this runs, so the reader's snapshot already carries it.
		let found: Option<i64> = sqlx::query_scalar(
			"SELECT 1 FROM jobs WHERE kind = ? AND status IN ('PENDING','RUNNING') AND id <> ? \
			 AND confined_org_id IS NULL LIMIT 1",
		)
		.bind(kind)
		// Ids are a positive `INTEGER PRIMARY KEY`, so -1 excludes nothing.
		.bind(besides.unwrap_or(-1))
		.fetch_optional(&mut *self.reader().await?)
		.await.db()?;
		Ok(found.is_some())
	}

	async fn job_seed_periodic(&self, kind: &str, run_at: Timestamp) -> ClResult<Option<i64>> {
		// The `NOT EXISTS` runs inside this statement's own transaction on `writer()`, and
		// SQLite serialises writers — which `job_has_live` on `reader()` plus a separate
		// insert did not, so two processes booting a rolling deploy both seeded the chain.
		let id = sqlx::query_scalar(
			"INSERT INTO jobs (kind, payload, dedup_key, run_at, created_at) \
			 SELECT ?, '{}', NULL, ?, ? \
			 WHERE NOT EXISTS ( \
			     SELECT 1 FROM jobs WHERE kind = ? AND status IN ('PENDING','RUNNING') \
			     AND confined_org_id IS NULL \
			 ) RETURNING id",
		)
		.bind(kind)
		.bind(run_at.0)
		.bind(Timestamp::now().0)
		.bind(kind)
		.fetch_optional(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(id)
	}

	async fn job_statuses_by_keys(&self, keys: &[String]) -> ClResult<Vec<(String, String)>> {
		let mut out = Vec::with_capacity(keys.len());
		for chunk in keys.chunks(crate::invoice::MAX_IN_LIST) {
			let sql = format!(
				"SELECT dedup_key, status FROM jobs WHERE dedup_key IN ({})",
				"?,".repeat(chunk.len() - 1) + "?"
			);
			let mut q = sqlx::query_as(sqlx::AssertSqlSafe(sql));
			for key in chunk {
				q = q.bind(key);
			}
			out.extend(q.fetch_all(&mut *self.reader().await?).await.db()?);
		}
		Ok(out)
	}

	async fn job_status(&self, id: i64) -> ClResult<Option<String>> {
		// On `reader()`: every caller has just written through the writer, so under WAL that
		// write has committed and the reader's snapshot carries it.
		sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
			.bind(id)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn job_set_result(&self, id: i64, result: &str) -> ClResult<()> {
		sqlx::query("UPDATE jobs SET result = ? WHERE id = ?")
			.bind(result)
			.bind(id)
			.execute(&mut *self.conn().await?)
			.await
			.db()?;
		Ok(())
	}

	async fn job_result_by_key(
		&self,
		dedup_key: &str,
	) -> ClResult<Option<(String, Option<String>)>> {
		sqlx::query_as("SELECT status, result FROM jobs WHERE dedup_key = ?")
			.bind(dedup_key)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()
	}

	/// `ORDER BY run_at, id`: without the tiebreaker two jobs enqueued in the same second
	/// claimed in whatever order the index scan produced, and an invoice and its storno are
	/// exactly that pair. Deterministic FIFO is not sufficient on its own — two workers still
	/// claim concurrently — so `mintworks_nav::job::report` also checks the original's submission.
	///
	/// `INDEXED BY` is a hard constraint on purpose: the planner preferred the equality on
	/// `idx_job_status` and sorted the whole PENDING backlog per claim, on the writer
	/// connection every other write queues behind. This query must never degrade to a sort.
	async fn job_claim(&self, now: Timestamp) -> ClResult<Option<Job>> {
		let row: Option<JobRow> = sqlx::query_as(
			"UPDATE jobs SET status = 'RUNNING', attempts = attempts + 1, claimed_at = ? \
			 WHERE id = (SELECT id FROM jobs INDEXED BY idx_job_claim \
			 WHERE status = 'PENDING' AND run_at <= ? \
			 ORDER BY run_at, id LIMIT 1) \
			 RETURNING id, kind, payload, attempts, confined_org_id, on_behalf_of, via_key_id",
		)
		.bind(now.0)
		.bind(now.0)
		.fetch_optional(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(row.map(|(id, kind, payload, attempts, org, on_behalf_of, key_id)| Job {
			id,
			kind,
			payload,
			attempts,
			origin: org.map(|org_id| JobOrigin { org_id, on_behalf_of, key_id }),
		}))
	}

	async fn job_complete(&self, id: i64, now: Timestamp) -> ClResult<u64> {
		let done = sqlx::query(
			"UPDATE jobs SET status = 'DONE', payload = '', done_at = ?, last_error = NULL \
			 WHERE id = ? AND status = 'RUNNING'",
		)
		.bind(now.0)
		.bind(id)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	async fn job_defer(&self, id: i64, run_at: Timestamp) -> ClResult<u64> {
		let done = sqlx::query(
			"UPDATE jobs SET status = 'PENDING', run_at = ?, last_error = NULL, err_code = NULL \
			 WHERE id = ? AND status = 'RUNNING'",
		)
		.bind(run_at.0)
		.bind(id)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	async fn job_wake(&self, dedup_keys: &[String], now: Timestamp) -> ClResult<u64> {
		if dedup_keys.is_empty() {
			return Ok(0);
		}
		let keys = serde_json::to_string(dedup_keys)
			.map_err(|e| Error::internal(format!("job_wake keys: {e}")))?;
		let done = sqlx::query(
			"UPDATE jobs SET run_at = ?1 WHERE status = 'PENDING' AND run_at > ?1 \
			 AND dedup_key IN (SELECT value FROM json_each(?2))",
		)
		.bind(now.0)
		.bind(keys)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	async fn job_fail(
		&self,
		id: i64,
		run_at: Timestamp,
		err: &str,
		err_code: Option<&str>,
	) -> ClResult<u64> {
		let done = sqlx::query(
			"UPDATE jobs SET status = 'PENDING', run_at = ?, last_error = ?, err_code = ? \
			 WHERE id = ? AND status = 'RUNNING'",
		)
		.bind(run_at.0)
		.bind(err)
		.bind(err_code)
		.bind(id)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	/// `dedup_key` is deliberately **not** cleared: it is a permanent idempotency record, and
	/// releasing it here let a replayed enqueue file the same invoice a second time.
	///
	/// `AND status = 'RUNNING'`, like `job_complete` and `job_fail`: the row can leave `RUNNING`
	/// while the handler is still in flight, and a bare `WHERE id = ?` overwrote the reason
	/// already on it with the handler's own.
	async fn job_terminate(
		&self,
		id: i64,
		now: Timestamp,
		err: &str,
		err_code: Option<&str>,
	) -> ClResult<u64> {
		let done = sqlx::query(
			"UPDATE jobs SET status = 'FAILED', done_at = ?, last_error = ?, err_code = ? \
			 WHERE id = ? AND status = 'RUNNING'",
		)
		.bind(now.0)
		.bind(err)
		.bind(err_code)
		.bind(id)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	/// `attempts = 0` because a revive starts over: with `jobs.max_attempts.<KIND>` set, leaving the
	/// count would re-terminate on the first failure. `payload = ?` because `job_complete` blanked it.
	/// `confined_org_id IS NULL`: the reviver (`job::ensure`) is framework code, so it never
	/// takes over a confined row a request chose the key of.
	async fn job_revive(
		&self,
		dedup_key: &str,
		kind: &str,
		payload: &str,
		run_at: Timestamp,
	) -> ClResult<u64> {
		let done = sqlx::query(
			"UPDATE jobs SET status = 'PENDING', attempts = 0, payload = ?, run_at = ?, \
			 done_at = NULL, last_error = NULL, err_code = NULL \
			 WHERE dedup_key = ? AND kind = ? AND confined_org_id IS NULL \
			 AND status IN ('FAILED', 'DONE')",
		)
		.bind(payload)
		.bind(run_at.0)
		.bind(dedup_key)
		.bind(kind)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	async fn job_key_live(&self, dedup_key: &str, kind: &str) -> ClResult<bool> {
		sqlx::query_scalar(
			"SELECT EXISTS (SELECT 1 FROM jobs WHERE dedup_key = ? AND kind = ? \
			 AND confined_org_id IS NULL AND status IN ('PENDING','RUNNING'))",
		)
		.bind(dedup_key)
		.bind(kind)
		.fetch_one(&mut *self.reader().await?)
		.await
		.db()
	}

	/// `claimed_at IS NULL` catches rows claimed before this column existed, once.
	async fn job_reclaim(&self, before: Timestamp, skip_kinds: &[String]) -> ClResult<u64> {
		let skip = serde_json::to_string(skip_kinds)
			.map_err(|e| Error::internal(format!("job_reclaim kinds: {e}")))?;
		let done = sqlx::query(
			"UPDATE jobs SET status = 'PENDING' WHERE status = 'RUNNING' \
			 AND (claimed_at IS NULL OR claimed_at < ?) \
			 AND kind NOT IN (SELECT value FROM json_each(?))",
		)
		.bind(before.0)
		.bind(skip)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(done.rows_affected())
	}

	async fn job_sweep(&self, cutoff: Timestamp) -> ClResult<u64> {
		// A handler-supplied `dedup_key` is retained forever — it is the idempotency record
		// `NAV_REPORT`'s "never file twice" rests on — while a `periodic:` one lasts one period,
		// bounded below `jobs.retention_days` so reclaiming it cannot hit a live successor.
		// `GLOB`, not `LIKE`: `LIKE` folds ASCII case, so the sweep reclaimed a caller's
		// `PERIODIC:…` permanent record and a replayed enqueue filed the invoice twice.
		let gone = sqlx::query(
			"DELETE FROM jobs WHERE status IN ('DONE', 'FAILED') AND done_at < ? \
			 AND (dedup_key IS NULL OR dedup_key GLOB ?)",
		)
		.bind(cutoff.0)
		.bind(format!("{}*", mintworks_core::job::PERIODIC_KEY_PREFIX))
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(gone.rows_affected())
	}

	async fn job_status_counts(&self) -> ClResult<Vec<(String, i64, Timestamp, Timestamp)>> {
		// The newest figure is the newest *transition*, not the newest enqueue: it age-bounds
		// `A-JOB-FAILED`, and `MAX(created_at)` hid a filing cancelled today on a job enqueued
		// three days ago. `COALESCE` because `done_at` is NULL for `PENDING`/`RUNNING`.
		let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
			"SELECT status, COUNT(*), MIN(created_at), MAX(COALESCE(done_at, created_at)) \
			 FROM jobs GROUP BY status",
		)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(rows
			.into_iter()
			.map(|(status, count, oldest, newest)| {
				(status, count, Timestamp(oldest), Timestamp(newest))
			})
			.collect())
	}

	async fn job_counts(&self) -> ClResult<Vec<JobCount>> {
		let rows: Vec<(String, String, i64, Option<i64>)> = sqlx::query_as(
			"SELECT kind, status, COUNT(*), MIN(CASE WHEN status = 'PENDING' THEN run_at END) \
			 FROM jobs GROUP BY kind, status",
		)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(rows
			.into_iter()
			.map(|(kind, status, n, oldest)| JobCount {
				kind,
				status,
				n,
				oldest_pending_at: oldest.map(Timestamp),
			})
			.collect())
	}

	async fn job_retrying_kinds(&self) -> ClResult<Vec<String>> {
		// `last_error IS NOT NULL`, not `attempts > 0`: `job_claim` increments before the handler
		// runs, so a restart made a job that never failed raise `A-JOB-STALE`. Resetting
		// `attempts` on reclaim would also un-bound a job whose handler kills the process.
		sqlx::query_scalar(
			"SELECT DISTINCT kind FROM jobs WHERE status = 'PENDING' AND last_error IS NOT NULL",
		)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()
	}

	async fn job_stale(&self, kind: &str, before: Timestamp) -> ClResult<Option<(i64, Timestamp)>> {
		// An aggregate with no GROUP BY always yields one row; `MIN` is NULL when it matched
		// nothing, which is what distinguishes "no stale jobs" from a count of zero.
		let (count, oldest): (i64, Option<i64>) = sqlx::query_as(
			// `last_error IS NOT NULL` for the same reason as `job_retrying_kinds`, which this
			// has to agree with or a crash-reclaimed job still gets counted.
			"SELECT COUNT(*), MIN(created_at) FROM jobs \
			 WHERE kind = ? AND status = 'PENDING' AND last_error IS NOT NULL AND created_at < ?",
		)
		.bind(kind)
		.bind(before.0)
		.fetch_one(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(oldest.map(|oldest| (count, Timestamp(oldest))))
	}

	// ---- vars ----------------------------------------------------------------------

	async fn var_get(&self, name: &str) -> ClResult<Option<String>> {
		sqlx::query_scalar::<_, String>("SELECT value FROM vars WHERE name = ?")
			.bind(name)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn var_set(&self, name: &str, value: &str) -> ClResult<()> {
		sqlx::query(
			"INSERT INTO vars (name, value) VALUES (?, ?) \
			 ON CONFLICT(name) DO UPDATE SET value = excluded.value",
		)
		.bind(name)
		.bind(value)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	// ---- health --------------------------------------------------------------------

	async fn db_version(&self) -> ClResult<i64> {
		// The framework module's row only — a consumer's own module has its own version and no
		// place in `/readyz`'s `dbVersion`. No row means unmigrated, which is version 0; a read
		// error stays an `Err` so `/readyz` can report `db: "fail"` instead of swallowing it.
		Ok(sqlx::query_scalar("SELECT version FROM schema_version WHERE module = ?")
			.bind(crate::schema::MODULE_NAME)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()?
			.unwrap_or(0))
	}

	// ---- auth middleware -----------------------------------------------------------

	async fn account_for_token(&self, uid: &str) -> ClResult<Option<TokenAccount>> {
		let row: Option<(i64, i64, i64, String)> = sqlx::query_as(
			"SELECT a.id, a.token_epoch,
			        EXISTS (SELECT 1 FROM memberships m
			                 WHERE m.account_id = a.id
			                   AND m.org_id = (SELECT id FROM orgs WHERE kind = 'ROOT')
			                   AND m.role IN ('ADMIN', 'OWNER')
			                   AND m.accepted_at IS NOT NULL),
			        a.status
			   FROM accounts a WHERE a.uid = ?",
		)
		.bind(uid)
		.fetch_optional(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(row.map(|(id, token_epoch, is_root_admin, status)| TokenAccount {
			id,
			token_epoch,
			is_root_admin: is_root_admin != 0,
			status,
		}))
	}

	async fn api_key_by_prefix(&self, prefix: &str) -> ClResult<Option<ApiKey>> {
		sqlx::query(sqlx::AssertSqlSafe(format!("{} WHERE k.prefix = ?", api_key_select())))
			.bind(prefix)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.one(api_key_row)
	}

	async fn api_key_by_id(&self, id: i64) -> ClResult<Option<ApiKey>> {
		sqlx::query(sqlx::AssertSqlSafe(format!("{} WHERE k.id = ?", api_key_select())))
			.bind(id)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.one(api_key_row)
	}

	async fn touch_api_key(&self, id: i64, at: Timestamp) -> ClResult<()> {
		sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ?")
			.bind(at.0)
			.bind(id)
			.execute(&mut *self.conn().await?)
			.await
			.db()?;
		Ok(())
	}

	async fn org_membership_role(
		&self,
		account_id: i64,
		org_uid: &str,
	) -> ClResult<Option<(i64, Role)>> {
		let row: Option<(i64, Option<i64>)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
			"{}
			 SELECT o.id, ({}) FROM orgs o WHERE o.uid = ? AND o.status = 'ACTIVE'",
			ancestors("uid = ?", true, true),
			best(false)
		)))
		// Bind order is load-bearing: the CTE's `?`, then `best`'s, then the outer one.
		.bind(org_uid)
		.bind(account_id)
		.bind(org_uid)
		.fetch_optional(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(row.and_then(|(id, rank)| rank.map(|r| (id, role_of(r)))))
	}

	async fn org_role(&self, account_id: i64, org_id: i64) -> ClResult<Option<Role>> {
		role_on(self, account_id, org_id, false).await
	}

	async fn org_reach_role(&self, account_id: i64, org_id: i64) -> ClResult<Option<Role>> {
		role_on(self, account_id, org_id, true).await
	}

	async fn root_org_id(&self) -> ClResult<i64> {
		if let Some(id) = self.root_org.get() {
			return Ok(*id);
		}
		let id = sqlx::query_scalar::<_, i64>("SELECT id FROM orgs WHERE kind = 'ROOT'")
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()?
			.ok_or_else(|| Error::internal("no root org"))?;
		// `set` losing a race is fine: both racers read the same row.
		let _ = self.root_org.set(id);
		Ok(id)
	}

	// ---- blobs ---------------------------------------------------------------------

	async fn blob_insert(&self, b: &Blob, max_org_bytes: i64) -> ClResult<Option<i64>> {
		sqlx::query_scalar(
			"INSERT INTO blobs (uid, org_id, sha256, mime, size, name, created_by, created_at, \
			 unref_at) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9 \
			 WHERE (SELECT COALESCE(SUM(size), 0) FROM blobs WHERE org_id = ?2) + ?5 <= ?10 \
			 RETURNING id",
		)
		.bind(b.uid.as_str())
		.bind(b.org_id)
		.bind(&b.sha256)
		.bind(&b.mime)
		.bind(b.size)
		.bind(b.name.as_deref())
		.bind(b.created_by)
		.bind(b.created_at.0)
		.bind(b.unref_at.map(|t| t.0))
		.bind(max_org_bytes)
		.fetch_optional(&mut *self.conn().await?)
		.await
		.db()
	}

	async fn blob_get(&self, uid: &BlobId) -> ClResult<Option<Blob>> {
		sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {BLOB_COLS} FROM blobs WHERE uid = ?1")))
			.bind(uid.as_str())
			.fetch_optional(&mut *self.reader().await?)
			.await
			.one(blob_row)
	}

	async fn blob_claim(
		&self,
		blob_id: i64,
		holder: &str,
		claimed_by: Option<i64>,
		at: Timestamp,
	) -> ClResult<Option<i64>> {
		// The row update first: it locks the blob, so a concurrent `blob_sweep` either deleted it
		// already (no row, `NotFound`) or re-checks `unref_at` and skips it.
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		let hit: Option<i64> = sqlx::query_scalar(
			"UPDATE blobs SET unref_at = NULL WHERE id = ?1 AND owner_ref IS NULL RETURNING id",
		)
		.bind(blob_id)
		.fetch_optional(&mut *conn)
		.await
		.db()?;
		if hit.is_none() {
			return Err(Error::NotFound);
		}
		sqlx::query(
			"INSERT INTO blob_refs (blob_id, ref, claimed_by, created_at) \
			 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (blob_id, ref) DO NOTHING",
		)
		.bind(blob_id)
		.bind(holder)
		.bind(claimed_by)
		.bind(at.0)
		.execute(&mut *conn)
		.await
		.db()?;
		let holder_by: Option<i64> =
			sqlx::query_scalar("SELECT claimed_by FROM blob_refs WHERE blob_id = ?1 AND ref = ?2")
				.bind(blob_id)
				.bind(holder)
				.fetch_one(&mut *conn)
				.await
				.db()?;
		drop(conn);
		tx.commit().await?;
		Ok(holder_by)
	}

	async fn blob_adopt(
		&self,
		uid: &BlobId,
		owner_ref: &str,
		pins: &[&str],
		at: Timestamp,
	) -> ClResult<bool> {
		// Row update first, as in `blob_claim`: the lock that orders a pin's claim against us.
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		let adopted: Option<i64> = sqlx::query_scalar(
			"UPDATE blobs SET org_id = NULL, owner_ref = ?2, unref_at = NULL \
			 WHERE uid = ?1 AND (org_id IS NOT NULL OR owner_ref = ?2) RETURNING id",
		)
		.bind(uid.as_str())
		.bind(owner_ref)
		.fetch_optional(&mut *conn)
		.await
		.db()?;
		let Some(blob_id) = adopted else {
			let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM blobs WHERE uid = ?1")
				.bind(uid.as_str())
				.fetch_optional(&mut *conn)
				.await
				.db()?;
			return if exists.is_none() { Err(Error::NotFound) } else { Ok(false) };
		};
		let refs: Vec<String> = sqlx::query_scalar("SELECT ref FROM blob_refs WHERE blob_id = ?1")
			.bind(blob_id)
			.fetch_all(&mut *conn)
			.await
			.db()?;
		if refs.iter().any(|r| r != owner_ref && pins.iter().any(|p| r.starts_with(p))) {
			// Dropped uncommitted: the row update rolls back.
			return Ok(false);
		}
		sqlx::query("DELETE FROM blob_refs WHERE blob_id = ?1 AND ref <> ?2")
			.bind(blob_id)
			.bind(owner_ref)
			.execute(&mut *conn)
			.await
			.db()?;
		sqlx::query(
			"INSERT INTO blob_refs (blob_id, ref, created_at, claimed_by) \
			 VALUES (?1, ?2, ?3, NULL) ON CONFLICT (blob_id, ref) DO UPDATE SET claimed_by = NULL",
		)
		.bind(blob_id)
		.bind(owner_ref)
		.bind(at.0)
		.execute(&mut *conn)
		.await
		.db()?;
		drop(conn);
		tx.commit().await?;
		Ok(true)
	}

	async fn blob_release(
		&self,
		blob_id: i64,
		holder: &str,
		by: Option<i64>,
		at: Timestamp,
	) -> ClResult<bool> {
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		let gone = sqlx::query(
			"DELETE FROM blob_refs WHERE blob_id = ?1 AND ref = ?2 \
			 AND (?3 IS NULL OR claimed_by = ?3)",
		)
		.bind(blob_id)
		.bind(holder)
		.bind(by)
		.execute(&mut *conn)
		.await
		.db()?
		.rows_affected()
			> 0;
		// `unref_at IS NULL`: a retried release must not restart the grace period.
		sqlx::query(
			"UPDATE blobs SET unref_at = ?1 WHERE id = ?2 AND unref_at IS NULL \
			 AND NOT EXISTS (SELECT 1 FROM blob_refs WHERE blob_id = ?2)",
		)
		.bind(at.0)
		.bind(blob_id)
		.execute(&mut *conn)
		.await
		.db()?;
		drop(conn);
		tx.commit().await?;
		Ok(gone)
	}

	async fn blob_release_holder_except(
		&self,
		holder: &str,
		keep_blob_id: i64,
		at: Timestamp,
	) -> ClResult<()> {
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		let ids: Vec<i64> = sqlx::query_scalar(
			"DELETE FROM blob_refs WHERE ref = ?1 AND blob_id <> ?2 \
			 AND blob_id NOT IN (SELECT id FROM blobs WHERE owner_ref = ?1) RETURNING blob_id",
		)
		.bind(holder)
		.bind(keep_blob_id)
		.fetch_all(&mut *conn)
		.await
		.db()?;
		for id in ids {
			sqlx::query(
				"UPDATE blobs SET unref_at = ?1 WHERE id = ?2 AND unref_at IS NULL \
				 AND NOT EXISTS (SELECT 1 FROM blob_refs WHERE blob_id = ?2)",
			)
			.bind(at.0)
			.bind(id)
			.execute(&mut *conn)
			.await
			.db()?;
		}
		drop(conn);
		tx.commit().await?;
		Ok(())
	}

	async fn blob_refs(&self, blob_id: i64) -> ClResult<Vec<String>> {
		sqlx::query_scalar("SELECT ref FROM blob_refs WHERE blob_id = ?1 ORDER BY ref")
			.bind(blob_id)
			.fetch_all(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn blob_sweep(&self, older_than: Timestamp, limit: i64) -> ClResult<Vec<String>> {
		// `invoice_documents`: a statutory backstop, not a pin list; pins are holds (`blob_pin`).
		sqlx::query_scalar(
			"DELETE FROM blobs WHERE unref_at IS NOT NULL AND unref_at < ?1 AND id IN (
				SELECT b.id FROM blobs b
				 WHERE b.unref_at IS NOT NULL AND b.unref_at < ?1
				   AND NOT EXISTS (SELECT 1 FROM blob_refs r WHERE r.blob_id = b.id)
				   AND NOT EXISTS (SELECT 1 FROM invoice_documents d WHERE d.blob_id = b.id)
				 ORDER BY b.unref_at LIMIT ?2)
			 RETURNING sha256",
		)
		.bind(older_than.0)
		.bind(limit)
		.fetch_all(&mut *self.conn().await?)
		.await
		.db()
	}

	async fn blob_sha_in_use(&self, sha256: &str) -> ClResult<bool> {
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM blobs WHERE sha256 = ?1)")
			.bind(sha256)
			.fetch_one(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn blob_sha_in_org(&self, sha256: &str, org_id: i64) -> ClResult<bool> {
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM blobs WHERE sha256 = ?1 AND org_id = ?2)")
			.bind(sha256)
			.bind(org_id)
			.fetch_one(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn blobs_by_creator(&self, account: &AccountId) -> ClResult<Vec<Blob>> {
		let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
			"SELECT {BLOB_COLS} FROM blobs
			  WHERE created_by = (SELECT id FROM accounts WHERE uid = ?1) ORDER BY id"
		)))
		.bind(account.as_str())
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()?;
		rows.iter().map(blob_row).collect()
	}

	async fn blob_org_bytes(&self, org_id: i64) -> ClResult<i64> {
		sqlx::query_scalar("SELECT COALESCE(SUM(size), 0) FROM blobs WHERE org_id = ?1")
			.bind(org_id)
			.fetch_one(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn blobs_erase(&self, account: &AccountId) -> ClResult<()> {
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		sqlx::query(
			"UPDATE blobs SET name = NULL \
			 WHERE created_by = (SELECT id FROM accounts WHERE uid = ?1)",
		)
		.bind(account.as_str())
		.execute(&mut *conn)
		.await
		.db()?;
		sqlx::query(
			"DELETE FROM blobs WHERE org_id IN (SELECT id FROM orgs WHERE kind = 'PERSONAL' \
			 AND owner_account_id = (SELECT id FROM accounts WHERE uid = ?1))",
		)
		.bind(account.as_str())
		.execute(&mut *conn)
		.await
		.db()?;
		drop(conn);
		tx.commit().await
	}

	async fn blob_delete(&self, blob_id: i64) -> ClResult<()> {
		sqlx::query("DELETE FROM blobs WHERE id = ?1")
			.bind(blob_id)
			.execute(&mut *self.conn().await?)
			.await
			.db()?;
		Ok(())
	}

	// ---- cache ---------------------------------------------------------------------

	async fn cache_put(&self, e: &CacheEntry) -> ClResult<(CacheEntry, Option<String>)> {
		let tx = self.write_tx().await?;
		let mut conn = tx.lock().await?;
		// An expired entry is a miss, so a put replaces it rather than losing to it.
		let freed: Option<String> = sqlx::query_scalar(
			"DELETE FROM cache_entries WHERE COALESCE(org_id, 0) = COALESCE(?1, 0) AND key = ?2 \
			 AND expires_at IS NOT NULL AND expires_at <= ?3 RETURNING sha256",
		)
		.bind(e.org_id)
		.bind(&e.key)
		.bind(e.created_at.0)
		.fetch_optional(&mut *conn)
		.await
		.db()?;
		sqlx::query(
			"INSERT INTO cache_entries (org_id, key, sha256, mime, size, created_at, last_used_at, \
			 expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO NOTHING",
		)
		.bind(e.org_id)
		.bind(&e.key)
		.bind(&e.sha256)
		.bind(&e.mime)
		.bind(e.size)
		.bind(e.created_at.0)
		.bind(e.last_used_at.0)
		.bind(e.expires_at.map(|t| t.0))
		.execute(&mut *conn)
		.await
		.db()?;
		let row = sqlx::query(sqlx::AssertSqlSafe(format!(
			"SELECT {CACHE_COLS} FROM cache_entries \
			 WHERE COALESCE(org_id, 0) = COALESCE(?1, 0) AND key = ?2"
		)))
		.bind(e.org_id)
		.bind(&e.key)
		.fetch_one(&mut *conn)
		.await
		.db()?;
		let stored = cache_row(&row)?;
		drop(conn);
		tx.commit().await?;
		Ok((stored, freed))
	}

	async fn cache_get(
		&self,
		org_id: Option<i64>,
		key: &str,
		now: Timestamp,
	) -> ClResult<Option<CacheEntry>> {
		sqlx::query(sqlx::AssertSqlSafe(format!(
			"SELECT {CACHE_COLS} FROM cache_entries \
			 WHERE COALESCE(org_id, 0) = COALESCE(?1, 0) AND key = ?2 \
			 AND (expires_at IS NULL OR expires_at > ?3)"
		)))
		.bind(org_id)
		.bind(key)
		.bind(now.0)
		.fetch_optional(&mut *self.reader().await?)
		.await
		.one(cache_row)
	}

	async fn cache_touch(&self, id: i64, at: Timestamp, older_than: Timestamp) -> ClResult<()> {
		sqlx::query(
			"UPDATE cache_entries SET last_used_at = ?1 WHERE id = ?2 AND last_used_at < ?3",
		)
		.bind(at.0)
		.bind(id)
		.bind(older_than.0)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn cache_sweep_expired(&self, now: Timestamp, limit: i64) -> ClResult<Vec<String>> {
		sqlx::query_scalar(
			"DELETE FROM cache_entries WHERE id IN (
				SELECT id FROM cache_entries
				 WHERE expires_at IS NOT NULL AND expires_at <= ?1
				 ORDER BY expires_at LIMIT ?2)
			 RETURNING sha256",
		)
		.bind(now.0)
		.bind(limit)
		.fetch_all(&mut *self.conn().await?)
		.await
		.db()
	}

	async fn cache_evict(
		&self,
		org_id: Option<i64>,
		max_bytes: i64,
		now: Timestamp,
	) -> ClResult<Vec<String>> {
		self.cache_evict_in(true, org_id, max_bytes, now).await
	}

	async fn cache_evict_total(&self, max_bytes: i64, now: Timestamp) -> ClResult<Vec<String>> {
		self.cache_evict_in(false, None, max_bytes, now).await
	}

	async fn cache_drop(&self, id: i64) -> ClResult<Option<String>> {
		sqlx::query_scalar("DELETE FROM cache_entries WHERE id = ?1 RETURNING sha256")
			.bind(id)
			.fetch_optional(&mut *self.conn().await?)
			.await
			.db()
	}

	async fn cache_sha_in_use(&self, sha256: &str) -> ClResult<bool> {
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM cache_entries WHERE sha256 = ?1)")
			.bind(sha256)
			.fetch_one(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn cache_bytes(&self, org_id: Option<i64>) -> ClResult<i64> {
		sqlx::query_scalar(
			"SELECT COALESCE(SUM(size), 0) FROM cache_entries \
			 WHERE COALESCE(org_id, 0) = COALESCE(?1, 0)",
		)
		.bind(org_id)
		.fetch_one(&mut *self.reader().await?)
		.await
		.db()
	}

	async fn cache_orgs_over(&self, max_org_bytes: i64) -> ClResult<Vec<i64>> {
		sqlx::query_scalar(
			"SELECT org_id FROM cache_entries WHERE org_id IS NOT NULL \
			 GROUP BY org_id HAVING SUM(size) > ?1 ORDER BY org_id",
		)
		.bind(max_org_bytes)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()
	}
}

impl SqliteStore {
	/// Keeps the most recently used live prefix that fits `max_bytes`; expired entries sort
	/// last, so they go first. Unscoped is every entry, else `org_id`'s budget.
	async fn cache_evict_in(
		&self,
		scoped: bool,
		org_id: Option<i64>,
		max_bytes: i64,
		now: Timestamp,
	) -> ClResult<Vec<String>> {
		let filter = if scoped { "WHERE COALESCE(org_id, 0) = COALESCE(?3, 0)" } else { "" };
		let sql = format!(
			"DELETE FROM cache_entries WHERE id IN (
				SELECT id FROM (
					SELECT id, SUM(size) OVER (ORDER BY CASE WHEN expires_at IS NOT NULL \
					 AND expires_at <= ?2 THEN 1 ELSE 0 END, last_used_at DESC, id DESC) AS run
					  FROM cache_entries {filter}) ranked
				 WHERE run > ?1)
			 RETURNING sha256"
		);
		let mut q = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(max_bytes).bind(now.0);
		if scoped {
			q = q.bind(org_id);
		}
		q.fetch_all(&mut *self.conn().await?).await.db()
	}
}

pub(crate) use mintworks_auth::store::MAX_ORG_DEPTH;

/// Which `m` (joined on `anc`) counts: accepted, `inherits` above the anchor (at every depth
/// for `reach_only`), on a walk reaching `ROOT`. The anchored spelling, for
/// `org_role` and an API key's `member`; [`live_orgs`] is the multi-start one, and the
/// `my_orgs_agrees_with_org_role` conformance test keeps the two in agreement. `kind = 'ROOT'`,
/// not `parent_id IS NULL`: a parentless non-root org is legal and reaches nothing.
fn reach(reach_only: bool) -> String {
	format!(
		"m.accepted_at IS NOT NULL AND {} AND EXISTS (SELECT 1 FROM anc ra JOIN orgs ro ON ro.id = \
		 ra.id WHERE ro.kind = 'ROOT')",
		if reach_only { "m.inherits" } else { "(anc.depth = 0 OR m.inherits)" }
	)
}

/// `WITH RECURSIVE … live(id)`: each org `start` (a crate-literal `SELECT id …` that may bind
/// `?1`) yields whose ancestor walk reaches `ROOT` through `ACTIVE` orgs, itself included.
pub(crate) fn live_orgs(start: &str) -> String {
	format!(
		"WITH RECURSIVE up(start, id, parent_id, depth) AS (
		         SELECT o.id, o.id, o.parent_id, 0 FROM orgs o
		          WHERE o.id IN ({start}) AND o.status = 'ACTIVE'
		   UNION ALL
		         SELECT up.start, p.id, p.parent_id, up.depth + 1 FROM up JOIN orgs p ON p.id = up.parent_id
		          WHERE p.status = 'ACTIVE' AND up.depth < {}
		 ),
		 live(id) AS (SELECT up.start FROM up JOIN orgs r ON r.id = up.id WHERE r.kind = 'ROOT')",
		MAX_ORG_DEPTH - 1
	)
}

/// The one `api_keys` read: the key row plus the account, org and membership columns every
/// caller needs. `a.status`/`o.status` are aliased because a named mapper cannot tell two
/// `status` columns apart, and `o.status` is selected rather than filtered on so a suspended
/// org answers `E-AUTH-KEY-REVOKED` and never "unknown key".
///
/// `member` is the same ancestor walk [`ancestors`] gives `org_role`, so a key minted on an org
/// its holder reaches only through an ancestor is accepted rather than dead on the next request.
/// The **anchor** ignores `ACTIVE` so a suspended org answers through its own `org_status`; the
/// **step** requires it so a suspended ancestor stops carrying a membership, as `org_role` does.
/// The membership filter is [`reach`], shared with [`best`].
pub(crate) fn api_key_select() -> String {
	format!(
		"SELECT k.id, k.uid, k.org_id, k.account_id, k.name, \
		 k.prefix, k.key_hash, k.scopes, k.created_at, k.last_used_at, k.expires_at, \
		 k.revoked_at, a.status AS account_status, o.status AS org_status, \
		 EXISTS ({} SELECT 1 FROM anc JOIN memberships m ON m.org_id = anc.id \
		          WHERE m.account_id = k.account_id AND {reach}) AS member \
		 FROM api_keys k \
		 JOIN accounts a ON a.id = k.account_id \
		 JOIN orgs o ON o.id = k.org_id",
		ancestors("id = k.org_id", false, true),
		reach = reach(false)
	)
}

/// Maps [`api_key_select`]'s row.
pub(crate) fn api_key_row(row: &SqliteRow) -> ClResult<ApiKey> {
	Ok(ApiKey {
		id: row.try_get("id").db()?,
		uid: ApiKeyId::from_trusted(row.try_get::<String, _>("uid").db()?),
		org_id: row.try_get("org_id").db()?,
		account_id: row.try_get("account_id").db()?,
		name: row.try_get("name").db()?,
		prefix: row.try_get("prefix").db()?,
		key_hash: row.try_get("key_hash").db()?,
		scopes: row.try_get("scopes").db()?,
		created_at: Timestamp(row.try_get("created_at").db()?),
		last_used_at: row.try_get::<Option<i64>, _>("last_used_at").db()?.map(Timestamp),
		expires_at: row.try_get::<Option<i64>, _>("expires_at").db()?.map(Timestamp),
		revoked_at: row.try_get::<Option<i64>, _>("revoked_at").db()?.map(Timestamp),
		account_status: row.try_get("account_status").db()?,
		org_status: row.try_get("org_status").db()?,
		member: row.try_get::<i64, _>("member").db()? != 0,
	})
}

/// The org `anchor` selects and every ancestor of it, as `anc(id, parent_id, depth)`.
/// `anchor` is a literal from this crate, never caller input. `anchor_active` and `step_active`
/// add `status = 'ACTIVE'` to the anchor and to the recursive step independently, because
/// [`api_key_select`] passes `false` for the anchor alone: a key on a suspended org must answer
/// through its `org_status` column, not read as unknown, while the step still has to filter.
pub(crate) fn ancestors(anchor: &str, anchor_active: bool, step_active: bool) -> String {
	let (anchor_active, outer_active) = (
		if anchor_active { " AND status = 'ACTIVE'" } else { "" },
		if step_active { "WHERE o.status = 'ACTIVE'" } else { "" },
	);
	format!(
		"WITH RECURSIVE anc(id, parent_id, depth) AS (
		         SELECT id, parent_id, 0 FROM orgs WHERE {anchor}{anchor_active}
		   UNION ALL
		         SELECT o.id, o.parent_id, anc.depth + 1 FROM orgs o JOIN anc ON o.id = anc.parent_id
		          {outer_active}
		   LIMIT {MAX_ORG_DEPTH}
		 )"
	)
}

/// The highest role `?` holds anywhere on `anc`, as a rank, or `NULL` for none. `memberships`
/// stores the role as text with no ordering, so the rank is built here; [`role_of`] maps it back.
/// Which rows count is [`reach`].
fn best(reach_only: bool) -> String {
	format!(
		"SELECT MAX(CASE m.role WHEN 'OWNER' THEN 3 WHEN 'ADMIN' THEN 2 ELSE 1 END) FROM \
		 memberships m JOIN anc ON m.org_id = anc.id WHERE m.account_id = ? AND {}",
		reach(reach_only)
	)
}

/// `org_role`, or with `reach_only` `org_reach_role`: see [`best`].
async fn role_on(
	store: &SqliteStore,
	account_id: i64,
	org_id: i64,
	reach_only: bool,
) -> ClResult<Option<Role>> {
	let rank: Option<i64> = sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(format!(
		"{}
		 SELECT ({})",
		ancestors("id = ?", true, true),
		best(reach_only)
	)))
	.bind(org_id)
	.bind(account_id)
	.fetch_optional(&mut *store.reader().await?)
	.await
	.db()?
	.flatten();
	Ok(rank.map(role_of))
}

fn role_of(rank: i64) -> Role {
	match rank {
		3 => Role::Owner,
		2 => Role::Admin,
		_ => Role::Member,
	}
}

const BLOB_COLS: &str =
	"id, uid, org_id, owner_ref, sha256, mime, size, name, created_by, created_at, unref_at";

fn blob_row(row: &SqliteRow) -> ClResult<Blob> {
	Ok(Blob {
		id: row.try_get("id").db()?,
		uid: BlobId::from_trusted(row.try_get::<String, _>("uid").db()?),
		org_id: row.try_get("org_id").db()?,
		owner_ref: row.try_get("owner_ref").db()?,
		sha256: row.try_get("sha256").db()?,
		mime: row.try_get("mime").db()?,
		size: row.try_get("size").db()?,
		name: row.try_get("name").db()?,
		created_by: row.try_get("created_by").db()?,
		created_at: Timestamp(row.try_get("created_at").db()?),
		unref_at: row.try_get::<Option<i64>, _>("unref_at").db()?.map(Timestamp),
	})
}

const CACHE_COLS: &str =
	"id, org_id, key, sha256, mime, size, created_at, last_used_at, expires_at";

fn cache_row(row: &SqliteRow) -> ClResult<CacheEntry> {
	Ok(CacheEntry {
		id: row.try_get("id").db()?,
		org_id: row.try_get("org_id").db()?,
		key: row.try_get("key").db()?,
		sha256: row.try_get("sha256").db()?,
		mime: row.try_get("mime").db()?,
		size: row.try_get("size").db()?,
		created_at: Timestamp(row.try_get("created_at").db()?),
		last_used_at: Timestamp(row.try_get("last_used_at").db()?),
		expires_at: row.try_get::<Option<i64>, _>("expires_at").db()?.map(Timestamp),
	})
}

// vim: ts=4
