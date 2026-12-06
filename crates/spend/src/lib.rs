// SPDX-License-Identifier: MPL-2.0
//! The operator's outgoing-spend ledger: the record, the pre-call cap check, per-subject budgets
//! and their rolling or calendar windows, the daily ceiling and its alerts. Not behind `ai`: any
//! paid call books here.

#![forbid(unsafe_code)]

mod store;

use std::sync::Arc;

use jiff::{Span, civil::Date, tz::TimeZone};
use mintworks_core::{
	Actor, App, ClResult, Ctx, Error,
	alert::{Alert, Severity},
	error::StatusCode,
	prelude::Timestamp,
	settings::SettingDef,
};

pub use store::{
	CalendarStarts, CalendarUnit, SpendStore, UsageDim, UsageGroup, UsageQuery, UsageRow, Window,
};

/// The subject's lifetime spend reached its `set_budget` value, or one of its windows reached
/// its cap.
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
	SettingDef::text(
		"spend.calendar_tz",
		"UTC",
		"IANA time zone the day, week (from Monday) and month budget windows start in. The \
		 daily ceiling still counts UTC days.",
	)
	.check(check_tz),
];

fn check_tz(name: &str) -> ClResult<()> {
	TimeZone::get(name).map(|_| ()).map_err(bad)
}

fn bad(e: impl std::fmt::Display) -> Error {
	Error::validation(e.to_string())
}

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
		&& let Some(w) = base_windows(app, &*store, subject, Timestamp::now())
			.await?
			.into_iter()
			.find(|w| w.spent >= w.cap)
	{
		return Err(Error::coded(
			StatusCode::PAYMENT_REQUIRED,
			E_BUDGET,
			format!("the {} budget window of {subject} is spent", w.window),
		));
	}
	Ok(())
}

/// One window of a subject's budget, with what it has spent inside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetWindow {
	pub window: Window,
	pub cap: i64,
	pub spent: i64,
	/// `at` of the oldest usage row inside the window.
	pub oldest: Option<Timestamp>,
	/// When the window's spend next drops: `oldest + secs + 1` for a rolling window (`None` while
	/// nothing is spent), the end of the current period for a calendar one.
	pub resets_at: Option<Timestamp>,
	/// When spend falls back below the cap; `Some` only while `spent >= cap > 0`. A rolling
	/// window may need more than its oldest row to age out, so this can be after `resets_at`.
	pub reopen_at: Option<Timestamp>,
}

/// Budgets are deployment policy: the framework (a job, a hook, an escalated script) or an
/// operator sets them. Reads and `record` stay open by design. Subjects are deployment-global,
/// not org-scoped, so a `System` ctx — an escalated script included — may set, replace or
/// forget any subject's budgets: the app's own privilege, since scripts are the operator's code.
async fn require_manager(app: &App, ctx: &Ctx) -> ClResult<()> {
	if matches!(ctx.actor, Actor::System { .. }) {
		return Ok(());
	}
	mintworks_core::auth_mw::require_operator(app, ctx).await
}

/// Ten years: a longer rolling window overflows `at + secs`.
const MAX_WINDOW_SECS: i64 = 10 * 366 * 86_400;

/// Replace `subject`'s windows, `(window, cap_micro_eur)` each. An empty slice removes them; to
/// refuse every call, set a window with cap 0.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` unless [`require_manager`] passes; `E-CORE-VALIDATION` for a rolling
/// window outside 1 second to 10 years, a negative cap or a repeated window; the store's error.
pub async fn set_budgets(
	app: &App,
	ctx: &Ctx,
	subject: &str,
	windows: &[(Window, i64)],
) -> ClResult<()> {
	require_manager(app, ctx).await?;
	validate_windows(windows)?;
	store(app)?.budget_windows_set(subject, windows).await
}

fn validate_windows(windows: &[(Window, i64)]) -> ClResult<()> {
	let mut seen = std::collections::HashSet::new();
	for &(window, cap) in windows {
		if matches!(window, Window::Secs(s) if s <= 0 || s > MAX_WINDOW_SECS) {
			return Err(Error::validation("a budget window must be 1 second to 10 years"));
		}
		if cap < 0 {
			return Err(Error::validation("a budget cap cannot be negative"));
		}
		if !seen.insert(window) {
			return Err(Error::validation("a budget window is given twice"));
		}
	}
	Ok(())
}

/// Forgets `subject` (GDPR erase): drops its budget and windows and unlinks its usage rows,
/// keeping their spend in the global totals.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` unless [`require_manager`] passes, or a store failure.
pub async fn forget_subject(app: &App, ctx: &Ctx, subject: &str) -> ClResult<()> {
	require_manager(app, ctx).await?;
	store(app)?.subject_forget(subject).await
}

/// `subject`'s windows with their current spend: rolling ones first by length, then day, week,
/// month. Calendar periods are those of now in `spend.calendar_tz`.
///
/// # Errors
/// A store or settings failure.
pub async fn windows(app: &App, subject: &str) -> ClResult<Vec<BudgetWindow>> {
	let now = Timestamp::now();
	let store = store(app)?;
	let mut ws = base_windows(app, &*store, subject, now).await?;
	fill_reopen(&*store, subject, now, &mut ws).await?;
	Ok(ws)
}

/// [`windows`] without the rolling `reopen_at`, which needs a ledger scan per spent window.
async fn base_windows(
	app: &App,
	store: &dyn SpendStore,
	subject: &str,
	now: Timestamp,
) -> ClResult<Vec<BudgetWindow>> {
	let tz = TimeZone::get(&app.settings.text("spend.calendar_tz").await?).map_err(bad)?;
	let day = period(CalendarUnit::Day, now, &tz)?;
	let week = period(CalendarUnit::Week, now, &tz)?;
	let month = period(CalendarUnit::Month, now, &tz)?;
	let starts = CalendarStarts { day: day.0, week: week.0, month: month.0 };
	let rows = store.budget_windows(subject, now, &starts).await?;
	let mut out = Vec::with_capacity(rows.len());
	for (window, cap, spent, oldest) in rows {
		// A row counts while `at >= now - secs`, so it leaves the window one second after that.
		let resets_at = match window {
			Window::Secs(s) => oldest.map(|o| Timestamp(o.0.saturating_add(s).saturating_add(1))),
			Window::Calendar(CalendarUnit::Day) => Some(day.1),
			Window::Calendar(CalendarUnit::Week) => Some(week.1),
			Window::Calendar(CalendarUnit::Month) => Some(month.1),
		};
		let reopen_at = match window {
			Window::Calendar(_) if spent >= cap && cap > 0 => resets_at,
			_ => None,
		};
		out.push(BudgetWindow { window, cap, spent, oldest, resets_at, reopen_at });
	}
	Ok(out)
}

/// Sets `reopen_at` on each spent rolling window of `ws`.
async fn fill_reopen(
	store: &dyn SpendStore,
	subject: &str,
	now: Timestamp,
	ws: &mut [BudgetWindow],
) -> ClResult<()> {
	for w in ws {
		if let Window::Secs(s) = w.window
			&& w.spent >= w.cap
			&& w.cap > 0
		{
			let usage = store.usage_since(subject, Timestamp(now.0 - s)).await?;
			w.reopen_at = Some(rolling_reopen(&usage, w.spent, w.cap, s, now));
		}
	}
	Ok(())
}

/// When a spent rolling window of `secs` falls below `cap`: the `at + secs + 1` of the row whose
/// ageing out brings `spent` under it. `rows` are the window's `(at, cost)`, oldest first.
fn rolling_reopen(
	rows: &[(Timestamp, i64)],
	spent: i64,
	cap: i64,
	secs: i64,
	now: Timestamp,
) -> Timestamp {
	let mut left = spent;
	let reopen = rows.iter().find(|(_, cost)| {
		left -= cost;
		left < cap
	});
	// Rows unlinked or backdated between the two reads leave `left >= cap`: the last row bounds it.
	match reopen.or(rows.last()) {
		Some((at, _)) => Timestamp(at.0.saturating_add(secs).saturating_add(1)),
		None => now,
	}
}

/// `subject`'s windows (as [`windows`]) after making them exactly `want`, `(window, cap)` each in
/// any order: [`set_budgets`] runs only when the stored set differs, so a caller that is not a
/// manager passes while nothing changes (a lazy sync of plan-derived caps).
///
/// # Errors
/// [`set_budgets`]'s when a rewrite is needed, or a store or settings failure.
pub async fn ensure_budgets(
	app: &App,
	ctx: &Ctx,
	subject: &str,
	want: &[(Window, i64)],
) -> ClResult<Vec<BudgetWindow>> {
	validate_windows(want)?;
	let store = store(app)?;
	let now = Timestamp::now();
	let mut rows = base_windows(app, &*store, subject, now).await?;
	let have: std::collections::HashSet<_> = rows.iter().map(|w| (w.window, w.cap)).collect();
	let wanted: std::collections::HashSet<_> = want.iter().copied().collect();
	if rows.len() == want.len() && have == wanted {
		fill_reopen(&*store, subject, now, &mut rows).await?;
		return Ok(rows);
	}
	set_budgets(app, ctx, subject, want).await?;
	windows(app, subject).await
}

/// One window as its user may see it: no money, only how full it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowShare {
	pub window: Window,
	/// `min(100, spent * 100 / cap)`, floored; 100 for a cap of 0.
	pub percent: i64,
	pub resets_at: Option<Timestamp>,
}

/// [`summarize`]'s answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
	pub list: Vec<WindowShare>,
	/// Some window's spend reached its cap.
	pub paused: bool,
	/// When every spent window is below its cap again: the latest of their `reopen_at`. `None`
	/// when not paused, or never (a spent window with cap 0 or no `reopen_at`).
	pub reopen_at: Option<Timestamp>,
}

/// What `rows` (as [`windows`] returns them) tell their subject: each window's share and whether
/// calls are paused, until when.
#[must_use]
pub fn summarize(rows: &[BudgetWindow]) -> Summary {
	let (mut paused, mut never, mut reopen) = (false, false, i64::MIN);
	let mut list = Vec::with_capacity(rows.len());
	for w in rows {
		let percent = if w.cap > 0 { (w.spent.saturating_mul(100) / w.cap).min(100) } else { 100 };
		if w.spent >= w.cap {
			paused = true;
			match w.reopen_at {
				Some(r) if w.cap > 0 => reopen = reopen.max(r.0),
				_ => never = true,
			}
		}
		list.push(WindowShare { window: w.window, percent, resets_at: w.resets_at });
	}
	let reopen_at = (paused && !never).then_some(Timestamp(reopen));
	Summary { list, paused, reopen_at }
}

/// The `[start, end)` of the `unit` period holding `now` in `tz`, each at local midnight (a
/// midnight skipped by a DST gap resolves forward).
fn period(unit: CalendarUnit, now: Timestamp, tz: &TimeZone) -> ClResult<(Timestamp, Timestamp)> {
	let today = jiff::Timestamp::from_second(now.0)
		.map_err(bad)?
		.to_zoned_datetime(tz.clone())
		.date();
	let (start, len) = match unit {
		CalendarUnit::Day => (today, Span::new().days(1)),
		CalendarUnit::Week => (
			today
				.checked_sub(Span::new().days(today.weekday().to_monday_zero_offset()))
				.map_err(bad)?,
			Span::new().weeks(1),
		),
		CalendarUnit::Month => (today.first_of_month(), Span::new().months(1)),
	};
	let end = start.checked_add(len).map_err(bad)?;
	Ok((midnight(start, tz)?, midnight(end, tz)?))
}

fn midnight(date: Date, tz: &TimeZone) -> ClResult<Timestamp> {
	Ok(Timestamp(date.to_zoned_datetime(tz.clone()).map_err(bad)?.timestamp().as_second()))
}

/// Set `subject`'s lifetime budget in micro-EUR.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` unless [`require_manager`] passes; `E-CORE-VALIDATION` for a negative
/// budget; the store's error.
pub async fn set_budget(app: &App, ctx: &Ctx, subject: &str, micro_eur: i64) -> ClResult<()> {
	require_manager(app, ctx).await?;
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

	/// `resets_at` doubles as `reopen_at` where the window is spent, as for a calendar window.
	fn bw(window: Window, cap: i64, spent: i64, resets_at: Option<i64>) -> BudgetWindow {
		let resets_at = resets_at.map(Timestamp);
		let reopen_at = resets_at.filter(|_| spent >= cap && cap > 0);
		BudgetWindow { window, cap, spent, oldest: None, resets_at, reopen_at }
	}

	#[test]
	fn a_rolling_window_reopens_when_enough_rows_age_out() {
		let rows = [(Timestamp(100), 5), (Timestamp(200), 7), (Timestamp(300), 11)];
		// 23 spent, cap 10: dropping the 5 leaves 18, the 7 leaves 11, the 11 leaves 0.
		let now = Timestamp(400);
		assert_eq!(rolling_reopen(&rows, 23, 10, 60, now), Timestamp(361));
		assert_eq!(rolling_reopen(&rows, 23, 20, 60, now), Timestamp(161));
		assert_eq!(rolling_reopen(&rows, 30, 1, 60, now), Timestamp(361), "a raced row");
		assert_eq!(rolling_reopen(&[], 5, 1, 60, now), now, "rows unlinked meanwhile");
	}

	#[test]
	fn summarize_shares_and_pauses() {
		let month = Window::Calendar(CalendarUnit::Month);
		let s = summarize(&[bw(Window::Secs(60), 200, 50, Some(9)), bw(month, 100, 250, Some(7))]);
		let pct: Vec<_> = s.list.iter().map(|w| w.percent).collect();
		assert_eq!(pct, [25, 100]);
		assert_eq!(s.list[0].resets_at, Some(Timestamp(9)));
		assert!(s.paused);
		assert_eq!(s.reopen_at, Some(Timestamp(7)), "the spent window's reset only");

		let s = summarize(&[bw(Window::Secs(60), 10, 10, Some(5)), bw(month, 10, 12, Some(8))]);
		assert_eq!(s.reopen_at, Some(Timestamp(8)), "the latest spent reset");

		let s = summarize(&[bw(Window::Secs(60), 200, 199, None)]);
		assert_eq!((s.list[0].percent, s.paused, s.reopen_at), (99, false, None));

		// A cap of 0 is 100 % and never reopens; so does a spent window with no reset.
		let s = summarize(&[bw(month, 0, 0, Some(5))]);
		assert_eq!((s.list[0].percent, s.paused, s.reopen_at), (100, true, None));
		let s = summarize(&[bw(Window::Secs(60), 10, 10, None), bw(month, 10, 10, Some(5))]);
		assert_eq!((s.paused, s.reopen_at), (true, None));
		assert_eq!(summarize(&[]), Summary { list: vec![], paused: false, reopen_at: None });

		// The oldest row ages out at 9, but the window stays spent until 40.
		let w = BudgetWindow {
			reopen_at: Some(Timestamp(40)),
			..bw(Window::Secs(60), 10, 23, Some(9))
		};
		let s = summarize(&[w]);
		assert_eq!((s.list[0].resets_at, s.reopen_at), (Some(Timestamp(9)), Some(Timestamp(40))));
	}

	fn at(local: &str, tz: &str) -> Timestamp {
		let dt: jiff::civil::DateTime = local.parse().unwrap();
		let zoned = dt.to_zoned_datetime(TimeZone::get(tz).unwrap()).unwrap();
		Timestamp(zoned.timestamp().as_second())
	}

	#[test]
	fn calendar_periods_start_at_local_midnight_monday_and_the_first() {
		let bud = TimeZone::get("Europe/Budapest").unwrap();
		let local = |s: &str| at(s, "Europe/Budapest");
		// Thursday 00:30 in Budapest is still Wednesday in UTC: the zone decides the day.
		let now = local("2026-03-26T00:30:00");
		let p = |u| period(u, now, &bud).unwrap();
		assert_eq!(
			p(CalendarUnit::Day),
			(local("2026-03-26T00:00:00"), local("2026-03-27T00:00:00"))
		);
		let week = p(CalendarUnit::Week);
		assert_eq!(week, (local("2026-03-23T00:00:00"), local("2026-03-30T00:00:00")));
		assert_eq!(week.1.0 - week.0.0, 167 * 3_600, "the DST switch on Sunday 29 March");
		assert_eq!(
			p(CalendarUnit::Month),
			(local("2026-03-01T00:00:00"), local("2026-04-01T00:00:00"))
		);
		let utc = TimeZone::get("UTC").unwrap();
		let utc_day = period(CalendarUnit::Day, now, &utc).unwrap();
		assert_eq!(utc_day.0, at("2026-03-25T00:00:00", "UTC"));
		let sunday = at("2026-03-29T12:00:00", "UTC");
		let utc_week = period(CalendarUnit::Week, sunday, &utc).unwrap();
		assert_eq!(utc_week.0, at("2026-03-23T00:00:00", "UTC"));
	}

	#[test]
	fn the_calendar_tz_setting_refuses_an_unknown_zone() {
		assert!(check_tz("Europe/Budapest").is_ok());
		assert!(check_tz("Mars/Olympus").is_err());
	}

	#[test]
	fn per_mtok_rounds_up() {
		assert_eq!(per_mtok(20_000, 44_034), 881);
		assert_eq!(per_mtok(0, 44_034), 0);
		assert_eq!(per_mtok(1, 1), 1);
	}
}

// vim: ts=4
