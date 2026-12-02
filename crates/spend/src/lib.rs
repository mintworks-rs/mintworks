// SPDX-License-Identifier: MPL-2.0
//! The operator's outgoing-spend ledger: the record, the pre-call cap check, per-subject budgets
//! and rolling windows, the daily ceiling and its alerts. Not behind `ai`: any paid call books here.

#![forbid(unsafe_code)]

mod store;

use std::sync::Arc;

use mintworks_core::{
	App, ClResult, Error,
	alert::{Alert, Severity},
	error::StatusCode,
	prelude::Timestamp,
	settings::SettingDef,
};

pub use store::{SpendStore, UsageDim, UsageGroup, UsageQuery, UsageRow};

/// The subject's lifetime spend reached its `set_budget` value, or one of its rolling windows
/// reached its cap.
pub const E_BUDGET: &str = "E-SPEND-BUDGET";
/// Today's deployment-wide spend reached `spend.daily_ceiling_micro_eur`.
pub const E_CEILING: &str = "E-SPEND-CEILING";
/// No `Arc<dyn SpendStore>` was registered on the app.
pub const E_CONFIG: &str = "E-SPEND-CONFIG";

/// Registers [`SETTINGS`] and the alert source. The `Arc<dyn SpendStore>` extension stays the
/// application's.
pub fn install(builder: mintworks_core::AppBuilder, _cfg: ()) -> mintworks_core::AppBuilder {
	builder.settings(SETTINGS).alerts(alerts)
}

pub static SETTINGS: &[SettingDef] = &[
	SettingDef::int(
		"spend.daily_ceiling_micro_eur",
		"5000000",
		"Deployment-wide spend per UTC day in micro-EUR; 0 disables.",
	)
	.range(0, i64::MAX),
	SettingDef::int(
		"spend.alert_loaded_cost_micro_eur",
		"800000",
		"Daily spend in micro-EUR above which A-SPEND-LOADED-COST is raised.",
	)
	.range(0, i64::MAX),
];

/// The ledger `ctx` may read, grouped per `q`: an `Operator` or unescalated `System` ctx the deployment-wide
/// one (or `q.org_id` as given), anyone else only `ctx.org_id`'s and only as its Admin or Owner.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` below Admin or for a non-member; `E-SPEND-CONFIG` with no store.
pub async fn usage_for(
	app: &App,
	ctx: &mintworks_core::Ctx,
	mut q: UsageQuery,
) -> ClResult<Vec<UsageGroup>> {
	if ctx.is_escalated()
		|| !matches!(
			ctx.actor,
			mintworks_core::Actor::Operator { .. } | mintworks_core::Actor::System { .. }
		) {
		let org = ctx.org()?;
		mintworks_core::auth_mw::require_role_on(app, ctx, org, mintworks_core::store::Role::Admin)
			.await?;
		q.org_id = Some(org);
	}
	store(app)?.usage_grouped(&q).await
}

/// The registered `Arc<dyn SpendStore>`; without one no paid call may run, since it could not be
/// recorded.
///
/// # Errors
/// `E-SPEND-CONFIG` when no store was registered.
pub fn store(app: &App) -> ClResult<Arc<dyn SpendStore>> {
	app.extensions.get::<Arc<dyn SpendStore>>().cloned().ok_or_else(|| {
		Error::coded(
			StatusCode::SERVICE_UNAVAILABLE,
			E_CONFIG,
			"mintworks-spend: no SpendStore was registered on the app",
		)
	})
}

/// `units` at `micro_eur_per_mtok` per 1M, rounded up like [`round_up_mtok`].
pub fn per_mtok(units: u64, micro_eur_per_mtok: i64) -> i64 {
	round_up_mtok(i128::from(units) * i128::from(micro_eur_per_mtok))
}

/// A micro-EUR-per-1M product to integer micro-EUR, rounded up: a call is never recorded as
/// cheaper than it was.
pub fn round_up_mtok(total: i128) -> i64 {
	i64::try_from((total + 999_999) / 1_000_000).unwrap_or(i64::MAX)
}

/// Append one ledger row.
///
/// # Errors
/// `E-CORE-VALIDATION` for an empty `kind`, `E-SPEND-CONFIG` without a store, or the store's error.
pub async fn record(app: &App, row: &UsageRow) -> ClResult<()> {
	if row.kind.is_empty() {
		return Err(Error::validation("a spend record needs a kind"));
	}
	store(app)?.usage_insert(row).await
}

/// Refuse the next call when the global daily ceiling, `subject`'s budget or a window is spent.
/// Run before every paid call, so an in-flight call may overshoot by its own cost.
///
/// # Errors
/// `E-SPEND-CEILING`, `E-SPEND-BUDGET`, or a store/settings failure.
pub async fn check(app: &App, subject: Option<&str>) -> ClResult<()> {
	let store = store(app)?;
	let ceiling = app.settings.int("spend.daily_ceiling_micro_eur").await?;
	if ceiling > 0 && store.usage_cost_since(day_start()).await? >= ceiling {
		return Err(Error::coded(
			StatusCode::SERVICE_UNAVAILABLE,
			E_CEILING,
			"the daily spending ceiling is reached",
		));
	}
	if let Some(subject) = subject
		&& let Some(budget) = store.budget_get(subject).await?
		&& store.usage_cost_for_subject(subject).await? >= budget
	{
		return Err(Error::coded(
			StatusCode::PAYMENT_REQUIRED,
			E_BUDGET,
			format!("the budget of {subject} is spent"),
		));
	}
	if let Some(subject) = subject
		&& let Some(w) = windows(app, subject).await?.into_iter().find(|w| w.spent >= w.cap)
	{
		return Err(Error::coded(
			StatusCode::PAYMENT_REQUIRED,
			E_BUDGET,
			format!("the {} s budget window of {subject} is spent", w.window_secs),
		));
	}
	Ok(())
}

/// One rolling window of a subject's budget, with what it has spent inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetWindow {
	pub window_secs: i64,
	pub cap: i64,
	pub spent: i64,
	/// `at` of the oldest usage row inside the window; the window reopens at `oldest + window_secs`.
	pub oldest: Option<Timestamp>,
}

/// Replace `subject`'s rolling windows, `(window_secs, cap_micro_eur)` each. An empty slice
/// removes them; to refuse every call, set a window with cap 0.
///
/// # Errors
/// `E-CORE-VALIDATION` for a non-positive window, a negative cap or a repeated window, or the
/// store's error.
pub async fn set_budgets(app: &App, subject: &str, windows: &[(i64, i64)]) -> ClResult<()> {
	let mut seen = std::collections::HashSet::new();
	for &(window_secs, cap) in windows {
		if window_secs <= 0 {
			return Err(Error::validation("a budget window must be positive"));
		}
		if cap < 0 {
			return Err(Error::validation("a budget cap cannot be negative"));
		}
		if !seen.insert(window_secs) {
			return Err(Error::validation("a budget window is given twice"));
		}
	}
	store(app)?.budget_windows_set(subject, windows).await
}

/// Forgets `subject` (GDPR erase): drops its budget and windows and unlinks its usage rows,
/// keeping their spend in the global totals.
///
/// # Errors
/// A store failure.
pub async fn forget_subject(app: &App, subject: &str) -> ClResult<()> {
	store(app)?.subject_forget(subject).await
}

/// `subject`'s rolling windows with their current spend, ordered by `window_secs`.
///
/// # Errors
/// A store failure.
pub async fn windows(app: &App, subject: &str) -> ClResult<Vec<BudgetWindow>> {
	let rows = store(app)?.budget_windows(subject, Timestamp::now()).await?;
	Ok(rows
		.into_iter()
		.map(|(window_secs, cap, spent, oldest)| BudgetWindow { window_secs, cap, spent, oldest })
		.collect())
}

/// Set `subject`'s lifetime budget in micro-EUR.
///
/// # Errors
/// `E-CORE-VALIDATION` for a negative budget, or the store's error.
pub async fn set_budget(app: &App, subject: &str, micro_eur: i64) -> ClResult<()> {
	if micro_eur < 0 {
		return Err(Error::validation("a budget cannot be negative"));
	}
	store(app)?.budget_set(subject, micro_eur).await
}

/// `subject`'s lifetime spend and its budget (`None` when uncapped), both in micro-EUR.
///
/// # Errors
/// A store failure.
pub async fn usage(app: &App, subject: &str) -> ClResult<(i64, Option<i64>)> {
	let store = store(app)?;
	Ok((store.usage_cost_for_subject(subject).await?, store.budget_get(subject).await?))
}

/// `A-SPEND-CEILING` and `A-SPEND-LOADED-COST`, from today's ledger total. Register with
/// `AppBuilder::alerts(mintworks_spend::alerts)`.
///
/// # Errors
/// A store or settings failure.
pub async fn alerts(app: App) -> ClResult<Vec<Alert>> {
	let spent = store(&app)?.usage_cost_since(day_start()).await?;
	let ceiling = app.settings.int("spend.daily_ceiling_micro_eur").await?;
	let loaded = app.settings.int("spend.alert_loaded_cost_micro_eur").await?;
	let mut out = Vec::new();
	if ceiling > 0 && spent >= ceiling {
		out.push(alert(
			"A-SPEND-CEILING",
			Severity::Error,
			spent,
			ceiling,
			"ceiling reached; calls are refused",
		));
	}
	if loaded > 0 && spent >= loaded {
		out.push(alert(
			"A-SPEND-LOADED-COST",
			Severity::Warn,
			spent,
			loaded,
			"alert threshold passed",
		));
	}
	Ok(out)
}

fn alert(code: &'static str, severity: Severity, spent: i64, limit: i64, what: &str) -> Alert {
	Alert {
		code,
		severity,
		count: spent,
		message: format!("Spend today is {spent} micro-EUR, limit {limit}: {what}"),
		since: Some(day_start()),
		link: None,
	}
}

/// 00:00 UTC today — the "day" of the ceiling and the alerts.
fn day_start() -> Timestamp {
	let now = Timestamp::now().0;
	Timestamp(now - now.rem_euclid(86_400))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn per_mtok_rounds_up() {
		assert_eq!(per_mtok(20_000, 44_034), 881);
		assert_eq!(per_mtok(0, 44_034), 0);
		assert_eq!(per_mtok(1, 1), 1);
	}
}

// vim: ts=4
