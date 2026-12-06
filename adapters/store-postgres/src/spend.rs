// SPDX-License-Identifier: MPL-2.0
//! `SpendStore` over PostgreSQL: the `spend_ledger` (insert-only), `spend_budgets` and
//! `spend_budget_windows`.

use async_trait::async_trait;
use mintworks_core::prelude::*;
use mintworks_spend::{
	CalendarStarts, SpendStore, UsageDim, UsageGroup, UsageQuery, UsageRow, Window,
};

use crate::PgStore;
use crate::util::DbExt;

#[async_trait]
impl SpendStore for PgStore {
	async fn usage_insert(&self, row: &UsageRow) -> ClResult<()> {
		sqlx::query(
			"INSERT INTO spend_ledger (at, ref_uid, account_id, org_id, subject, step, kind, provider,
				model, units_in, units_out, cost_micro_eur, retry)
			 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
		)
		.bind(row.at.0)
		.bind(&row.ref_uid)
		.bind(row.account_id)
		.bind(row.org_id)
		.bind(&row.subject)
		.bind(&row.step)
		.bind(&row.kind)
		.bind(&row.provider)
		.bind(&row.model)
		.bind(row.units_in)
		.bind(row.units_out)
		.bind(row.cost_micro_eur)
		.bind(row.retry)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn usage_cost_for_subject(&self, subject: &str) -> ClResult<i64> {
		sqlx::query_scalar(
			"SELECT COALESCE(SUM(cost_micro_eur), 0)::BIGINT FROM spend_ledger WHERE subject = $1",
		)
		.bind(subject)
		.fetch_one(&mut *self.reader().await?)
		.await
		.db()
	}

	async fn usage_cost_since(&self, since: Timestamp) -> ClResult<i64> {
		sqlx::query_scalar(
			"SELECT COALESCE(SUM(cost_micro_eur), 0)::BIGINT FROM spend_ledger WHERE at >= $1",
		)
		.bind(since.0)
		.fetch_one(&mut *self.reader().await?)
		.await
		.db()
	}

	async fn usage_grouped(&self, q: &UsageQuery) -> ClResult<Vec<UsageGroup>> {
		let dims = [
			(UsageDim::Provider, "provider"),
			(UsageDim::Model, "model"),
			(UsageDim::Step, "step"),
			(UsageDim::Day, "to_char(to_timestamp(at) AT TIME ZONE 'UTC', 'YYYY-MM-DD')"),
			(UsageDim::Subject, "subject"),
			(UsageDim::Account, "account_id"),
		];
		let cols: Vec<&str> = dims
			.iter()
			.map(|(d, e)| match (q.by.contains(d), d) {
				(true, _) => *e,
				(false, UsageDim::Account) => "NULL::BIGINT",
				(false, _) => "NULL::TEXT",
			})
			.collect();
		let group: Vec<&str> =
			dims.iter().filter(|(d, _)| q.by.contains(d)).map(|(_, e)| *e).collect();
		let tail = if group.is_empty() {
			"HAVING COUNT(*) > 0".to_owned()
		} else {
			// NULLS FIRST spelled out: SQLite sorts NULL first, PostgreSQL last.
			let order: Vec<String> = group.iter().map(|g| format!("{g} NULLS FIRST")).collect();
			format!("GROUP BY {} ORDER BY {}", group.join(", "), order.join(", "))
		};
		// Only the fixed fragments above reach the SQL text; the bounds are bound.
		let sql = format!(
			"SELECT {}, COUNT(*)::BIGINT, COALESCE(SUM(units_in), 0)::BIGINT,
				COALESCE(SUM(units_out), 0)::BIGINT, COALESCE(SUM(cost_micro_eur), 0)::BIGINT
			 FROM spend_ledger WHERE at >= $1 AND at < $2 AND ($3::BIGINT IS NULL OR org_id = $3)
				AND ($4::TEXT IS NULL OR subject = $4) AND ($5::TEXT IS NULL OR kind = $5)
				AND ($6::BIGINT IS NULL OR account_id = $6)
			 {tail}",
			cols.join(", ")
		);
		let rows: Vec<(
			Option<String>,
			Option<String>,
			Option<String>,
			Option<String>,
			Option<String>,
			Option<i64>,
			i64,
			i64,
			i64,
			i64,
		)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
			.bind(q.since.0)
			.bind(q.until.map_or(i64::MAX, |t| t.0))
			.bind(q.org_id)
			.bind(&q.subject)
			.bind(&q.kind)
			.bind(q.account_id)
			.fetch_all(&mut *self.reader().await?)
			.await
			.db()?;
		Ok(rows
			.into_iter()
			.map(
				|(
					provider,
					model,
					step,
					day,
					subject,
					account_id,
					calls,
					input,
					output,
					micro_eur,
				)| {
					UsageGroup {
						provider,
						model,
						step,
						day,
						subject,
						account_id,
						calls,
						input,
						output,
						micro_eur,
					}
				},
			)
			.collect())
	}

	async fn budget_get(&self, subject: &str) -> ClResult<Option<i64>> {
		sqlx::query_scalar("SELECT budget_micro_eur FROM spend_budgets WHERE subject = $1")
			.bind(subject)
			.fetch_optional(&mut *self.reader().await?)
			.await
			.db()
	}

	async fn budget_set(&self, subject: &str, micro_eur: i64) -> ClResult<()> {
		sqlx::query(
			"INSERT INTO spend_budgets (subject, budget_micro_eur, updated_at) VALUES ($1, $2, $3)
			 ON CONFLICT (subject) DO UPDATE
			 SET budget_micro_eur = excluded.budget_micro_eur, updated_at = excluded.updated_at",
		)
		.bind(subject)
		.bind(micro_eur)
		.bind(Timestamp::now().0)
		.execute(&mut *self.conn().await?)
		.await
		.db()?;
		Ok(())
	}

	async fn budget_windows_set(&self, subject: &str, windows: &[(Window, i64)]) -> ClResult<()> {
		let now = Timestamp::now().0;
		let tx = self.write_tx().await?;
		sqlx::query("DELETE FROM spend_budget_windows WHERE subject = $1")
			.bind(subject)
			.execute(&mut *tx.lock().await?)
			.await
			.db()?;
		for &(window, cap) in windows {
			let (window_secs, calendar) = window.columns();
			sqlx::query(
				"INSERT INTO spend_budget_windows
					(subject, window_secs, calendar, cap_micro_eur, updated_at)
				 VALUES ($1, $2, $3, $4, $5)",
			)
			.bind(subject)
			.bind(window_secs)
			.bind(calendar)
			.bind(cap)
			.bind(now)
			.execute(&mut *tx.lock().await?)
			.await
			.db()?;
		}
		tx.commit().await?;
		Ok(())
	}

	async fn subject_forget(&self, subject: &str) -> ClResult<()> {
		let tx = self.write_tx().await?;
		for sql in [
			"DELETE FROM spend_budgets WHERE subject = $1",
			"DELETE FROM spend_budget_windows WHERE subject = $1",
			"UPDATE spend_ledger SET subject = NULL WHERE subject = $1",
		] {
			sqlx::query(sql).bind(subject).execute(&mut *tx.lock().await?).await.db()?;
		}
		tx.commit().await?;
		Ok(())
	}

	async fn budget_windows(
		&self,
		subject: &str,
		now: Timestamp,
		starts: &CalendarStarts,
	) -> ClResult<Vec<(Window, i64, i64, Option<Timestamp>)>> {
		let rows: Vec<(Option<i64>, Option<String>, i64, i64, Option<i64>)> = sqlx::query_as(
			"SELECT w.window_secs, w.calendar, w.cap_micro_eur,
				COALESCE(SUM(u.cost_micro_eur), 0)::BIGINT, MIN(u.at)
			   FROM spend_budget_windows w
			   LEFT JOIN spend_ledger u ON u.subject = w.subject AND u.at >= CASE w.calendar
					WHEN 'day' THEN $1 WHEN 'week' THEN $2 WHEN 'month' THEN $3
					ELSE $4 - w.window_secs END
			  WHERE w.subject = $5
			  GROUP BY w.window_secs, w.calendar, w.cap_micro_eur
			  ORDER BY w.calendar IS NOT NULL, w.window_secs,
				CASE w.calendar WHEN 'day' THEN 1 WHEN 'week' THEN 2 ELSE 3 END",
		)
		.bind(starts.day.0)
		.bind(starts.week.0)
		.bind(starts.month.0)
		.bind(now.0)
		.bind(subject)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()?;
		rows.into_iter()
			.map(|(secs, calendar, cap, spent, oldest)| {
				let window = Window::from_columns(secs, calendar.as_deref())?;
				Ok((window, cap, spent, oldest.map(Timestamp)))
			})
			.collect()
	}

	async fn usage_since(
		&self,
		subject: &str,
		since: Timestamp,
	) -> ClResult<Vec<(Timestamp, i64)>> {
		let rows: Vec<(i64, i64)> = sqlx::query_as(
			"SELECT at, cost_micro_eur FROM spend_ledger WHERE subject = $1 AND at >= $2
			  ORDER BY at, id",
		)
		.bind(subject)
		.bind(since.0)
		.fetch_all(&mut *self.reader().await?)
		.await
		.db()?;
		Ok(rows.into_iter().map(|(at, cost)| (Timestamp(at), cost)).collect())
	}
}

// vim: ts=4
