// SPDX-License-Identifier: MPL-2.0
//! `SpendStore`: the `spend_ledger` and the per-subject budgets, in the core DB.

use async_trait::async_trait;
use mintworks_core::{ClResult, prelude::Timestamp};

/// One paid call. `account_id`/`org_id` carry no FK: the ledger outlives the account, and an
/// erased account's row is anonymised in place, so the ids are pseudonymous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageRow {
	pub at: Timestamp,
	/// An opaque reference the caller files the row under (an agent run uid today).
	pub ref_uid: Option<String>,
	pub account_id: Option<i64>,
	pub org_id: Option<i64>,
	pub subject: Option<String>,
	pub step: String,
	/// The caller's tag (`llm`, `search`, `fetch`, `api`, …); never empty.
	pub kind: String,
	pub provider: String,
	pub model: Option<String>,
	pub units_in: i64,
	pub units_out: i64,
	pub cost_micro_eur: i64,
	/// Not the call's first attempt: a fallback entry or a structured-output retry.
	pub retry: bool,
}

/// A `usage_grouped` grouping column. Each maps to a fixed SQL expression in the adapter, never
/// to interpolated text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsageDim {
	Provider,
	Model,
	Step,
	/// The UTC date of `at`, `YYYY-MM-DD`.
	Day,
	Subject,
	Account,
}

/// Rows with `since <= at < until`, grouped by `by` (order and duplicates do not matter; empty =
/// one total row, or none when nothing matches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageQuery {
	pub since: Timestamp,
	pub until: Option<Timestamp>,
	pub by: Vec<UsageDim>,
	/// Only this org's rows; `None` is the deployment-wide ledger, rows without an org included.
	pub org_id: Option<i64>,
	/// Only this payer's rows (`acc_…`, `platform`, …); `None` = every row.
	pub subject: Option<String>,
	pub kind: Option<String>,
	pub account_id: Option<i64>,
}

/// One group; a dimension not in `by` is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsageGroup {
	pub provider: Option<String>,
	pub model: Option<String>,
	pub step: Option<String>,
	pub day: Option<String>,
	pub subject: Option<String>,
	pub account_id: Option<i64>,
	pub calls: i64,
	pub input: i64,
	pub output: i64,
	pub micro_eur: i64,
}

#[async_trait]
pub trait SpendStore: Send + Sync + 'static {
	/// Append one row; the ledger is never deleted from, and only `subject_forget` updates it.
	async fn usage_insert(&self, row: &UsageRow) -> ClResult<()>;
	/// Lifetime `cost_micro_eur` of `subject`, 0 when it has no rows.
	async fn usage_cost_for_subject(&self, subject: &str) -> ClResult<i64>;
	/// `cost_micro_eur` of every row with `at >= since`, 0 when there are none.
	async fn usage_cost_since(&self, since: Timestamp) -> ClResult<i64>;
	/// Every row kind summed per group, ordered by the grouping columns.
	async fn usage_grouped(&self, q: &UsageQuery) -> ClResult<Vec<UsageGroup>>;
	/// `None` when the subject has no budget: it is uncapped.
	async fn budget_get(&self, subject: &str) -> ClResult<Option<i64>>;
	/// Insert or replace the subject's budget.
	async fn budget_set(&self, subject: &str, micro_eur: i64) -> ClResult<()>;
	/// Replace the subject's whole window set in one transaction; an empty slice removes it.
	async fn budget_windows_set(&self, subject: &str, windows: &[(i64, i64)]) -> ClResult<()>;
	/// GDPR erase, in one transaction: deletes the subject's `spend_budgets`/`spend_budget_windows`
	/// rows and sets `spend_ledger.subject = NULL` on its rows, keeping the spend.
	async fn subject_forget(&self, subject: &str) -> ClResult<()>;
	/// The subject's rolling windows as `(window_secs, cap_micro_eur, spent, oldest)`, ordered by
	/// `window_secs`: `spent` sums `cost_micro_eur` over its rows with `at >= now - window_secs`,
	/// `oldest` is the least such `at`. Empty when it has no window.
	async fn budget_windows(
		&self,
		subject: &str,
		now: Timestamp,
	) -> ClResult<Vec<(i64, i64, i64, Option<Timestamp>)>>;
}

// vim: ts=4
