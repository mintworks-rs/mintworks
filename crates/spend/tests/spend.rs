// SPDX-License-Identifier: MPL-2.0
//! The ledger over the real store: `record` validation, `set_budgets` validation, `windows`
//! reporting and `check` refusing once a rolling or calendar window's cap is spent.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use mintworks_core::Ctx;
use mintworks_core::error::Error;
use mintworks_core::prelude::Timestamp;
use mintworks_spend::{self as spend, BudgetWindow, CalendarUnit, E_BUDGET, UsageRow, Window};

const DAY: Window = Window::Calendar(CalendarUnit::Day);

struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir =
			std::env::temp_dir().join(format!("mintworks-spend-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		Self(dir)
	}
}

impl Drop for TmpDb {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

async fn app(db: &TmpDb) -> mintworks_core::App {
	let config = mintworks_core::config::Config {
		master_key: [0; 32],
		db_path: db.0.join("test.db").to_string_lossy().into_owned(),
		data_dir: db.0.to_string_lossy().into_owned(),
		listen: String::new(),
		base_url: String::new(),
		jobs_workers: None,
	};
	let store = mintworks_store_sqlite::SqliteStore::open(&config).await.unwrap();
	store.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let ledger: std::sync::Arc<dyn mintworks_spend::SpendStore> =
		std::sync::Arc::new(store.clone());
	mintworks_core::AppBuilder::new()
		.config(config)
		.store(std::sync::Arc::new(store) as std::sync::Arc<dyn mintworks_core::store::CoreStore>)
		.settings(mintworks_spend::SETTINGS)
		.extension(ledger)
		.build()
		.await
		.unwrap()
}

fn row(at: i64, cost: i64) -> UsageRow {
	UsageRow {
		at: Timestamp(at),
		ref_uid: None,
		account_id: None,
		org_id: None,
		subject: Some("s".into()),
		step: "draft".into(),
		kind: "llm".into(),
		provider: "p".into(),
		model: Some("m".into()),
		units_in: 1,
		units_out: 1,
		cost_micro_eur: cost,
		retry: false,
	}
}

fn code(err: Error) -> &'static str {
	match err {
		Error::Coded { code, .. } => code,
		other => panic!("not a coded error: {other:?}"),
	}
}

#[tokio::test]
async fn record_rejects_an_empty_kind() {
	let db = TmpDb::new("kind");
	let app = app(&db).await;
	let err = spend::record(&app, &UsageRow { kind: String::new(), ..row(1, 1) })
		.await
		.unwrap_err();
	assert!(matches!(err, Error::Validation(_)), "{err:?}");
	assert_eq!(spend::usage(&app, "s").await.unwrap(), (0, None));
}

fn sys() -> Ctx {
	Ctx::system("test")
}

/// Budgets are the framework's or an operator's: a public or plain user ctx is refused, an
/// escalated one passes.
#[tokio::test]
async fn budget_mutations_need_system_or_operator() {
	let db = TmpDb::new("gate");
	let app = app(&db).await;
	let root = app.store.root_org_id().await.unwrap();
	let user = Ctx::system("t").as_user(1);
	for ctx in [Ctx::public("t"), user.clone()] {
		let err = spend::set_budget(&app, &ctx, "s", 1).await.unwrap_err();
		assert!(matches!(err, Error::Coded { code: "E-AUTH-FORBIDDEN", .. }), "{err:?}");
		assert!(spend::set_budgets(&app, &ctx, "s", &[]).await.is_err());
		assert!(spend::forget_subject(&app, &ctx, "s").await.is_err());
	}
	let mut esc = user;
	esc.org_id = Some(root);
	spend::set_budget(&app, &esc.as_system("t"), "s", 1).await.unwrap();
	assert_eq!(spend::usage(&app, "s").await.unwrap(), (0, Some(1)));
}

#[tokio::test]
async fn set_budgets_rejects_bad_windows() {
	let db = TmpDb::new("validate");
	let app = app(&db).await;
	let secs = Window::Secs;
	for bad in [
		&[(secs(0), 1)][..],
		&[(secs(i64::MAX), 1)],
		&[(secs(60), -1)],
		&[(secs(60), 1), (secs(60), 2)],
		&[(DAY, 1), (DAY, 2)],
		&[(DAY, -1)],
	] {
		let err = spend::set_budgets(&app, &sys(), "s", bad).await.unwrap_err();
		assert!(matches!(err, Error::Validation(_)), "{bad:?}: {err:?}");
	}
	assert!(spend::windows(&app, "s").await.unwrap().is_empty());
}

#[tokio::test]
async fn check_refuses_once_a_window_is_spent() {
	let db = TmpDb::new("check");
	let app = app(&db).await;
	let now = Timestamp::now().0;
	spend::set_budgets(&app, &sys(), "s", &[(Window::Secs(3_600), 10), (Window::Secs(60), 100)])
		.await
		.unwrap();
	spend::record(&app, &row(now - 7_200, 50)).await.unwrap();
	spend::record(&app, &row(now - 30, 4)).await.unwrap();
	spend::check(&app, Some("s")).await.unwrap();

	spend::record(&app, &row(now - 10, 6)).await.unwrap();
	assert_eq!(code(spend::check(&app, Some("s")).await.unwrap_err()), E_BUDGET);
	spend::check(&app, Some("other")).await.unwrap();
	assert_eq!(
		spend::windows(&app, "s").await.unwrap(),
		[
			BudgetWindow {
				window: Window::Secs(60),
				cap: 100,
				spent: 10,
				oldest: Some(Timestamp(now - 30)),
				resets_at: Some(Timestamp(now + 31)),
				reopen_at: None,
			},
			BudgetWindow {
				window: Window::Secs(3_600),
				cap: 10,
				spent: 10,
				oldest: Some(Timestamp(now - 30)),
				resets_at: Some(Timestamp(now + 3_571)),
				reopen_at: Some(Timestamp(now + 3_571)),
			},
		]
	);
}

/// `ensure_budgets` rewrites only a differing set: equal (in any order) passes even for a ctx
/// that may not set budgets; a changed cap needs a manager and is stored.
#[tokio::test]
async fn ensure_budgets_rewrites_only_when_the_set_differs() {
	let db = TmpDb::new("ensure");
	let app = app(&db).await;
	let user = Ctx::system("t").as_user(1);
	let want = [(DAY, 10), (Window::Secs(60), 5)];
	assert!(spend::ensure_budgets(&app, &user, "s", &want).await.is_err(), "a first write");
	let rows = spend::ensure_budgets(&app, &sys(), "s", &want).await.unwrap();
	assert_eq!(rows.len(), 2);
	let swapped = [(Window::Secs(60), 5), (DAY, 10)];
	let same = spend::ensure_budgets(&app, &user, "s", &swapped).await.unwrap();
	assert_eq!(same, rows, "no rewrite: the user ctx is not refused");
	let more = [(DAY, 20), (Window::Secs(60), 5)];
	assert!(spend::ensure_budgets(&app, &user, "s", &more).await.is_err(), "a changed cap");
	let rows = spend::ensure_budgets(&app, &sys(), "s", &more).await.unwrap();
	assert!(rows.iter().any(|w| w.window == DAY && w.cap == 20), "{rows:?}");
	let fewer = [(DAY, 20)];
	assert_eq!(spend::ensure_budgets(&app, &sys(), "s", &fewer).await.unwrap().len(), 1);
	let twice = spend::ensure_budgets(&app, &user, "s", &[(DAY, 10), (DAY, 10)]).await;
	assert_eq!(twice.unwrap_err().parts().1, "E-CORE-VALIDATION", "validated before the gate");
}

/// The day window's period start and end, for a zone without DST that day.
async fn day_period(app: &mintworks_core::App) -> (i64, i64) {
	let ws = spend::windows(app, "s").await.unwrap();
	let w = ws.iter().find(|w| w.window == DAY).unwrap();
	let end = w.resets_at.unwrap().0;
	(end - 86_400, end)
}

#[tokio::test]
async fn a_calendar_window_counts_from_its_period_start_and_refuses_once_spent() {
	let db = TmpDb::new("calendar");
	let app = app(&db).await;
	let month = Window::Calendar(CalendarUnit::Month);
	spend::set_budgets(&app, &sys(), "s", &[(DAY, 10), (month, 1_000)])
		.await
		.unwrap();
	let (start, end) = day_period(&app).await;
	assert_eq!(end % 86_400, 0, "a UTC day ends at midnight");
	assert!(start <= Timestamp::now().0 && Timestamp::now().0 < end);

	spend::record(&app, &row(start - 1, 50)).await.unwrap();
	spend::record(&app, &row(start, 4)).await.unwrap();
	spend::check(&app, Some("s")).await.unwrap();
	let ws = spend::windows(&app, "s").await.unwrap();
	assert_eq!(ws[0].window, DAY, "day before month");
	assert_eq!(ws[0].spent, 4, "the period start counts, the second before it does not");
	assert_eq!(ws[0].oldest, Some(Timestamp(start)));
	assert!(ws[1].spent >= 4 && ws[1].resets_at.unwrap().0 >= end);

	spend::record(&app, &row(start + 1, 6)).await.unwrap();
	assert_eq!(code(spend::check(&app, Some("s")).await.unwrap_err()), E_BUDGET);
}

#[tokio::test]
async fn calendar_windows_follow_spend_calendar_tz() {
	let db = TmpDb::new("calendar-tz");
	let app = app(&db).await;
	spend::set_budgets(&app, &sys(), "s", &[(DAY, 10)]).await.unwrap();
	assert!(app.settings.set("spend.calendar_tz", "Mars/Olympus", None).await.is_err());

	// Asia/Kolkata is UTC+05:30 all year: its midnight is 18:30 UTC.
	app.settings.set("spend.calendar_tz", "Asia/Kolkata", None).await.unwrap();
	let (start, end) = day_period(&app).await;
	assert_eq!((end + 19_800) % 86_400, 0, "{end}");
	spend::record(&app, &row(start - 1, 50)).await.unwrap();
	spend::check(&app, Some("s")).await.unwrap();
	assert_eq!(spend::windows(&app, "s").await.unwrap()[0].spent, 0);
}

#[tokio::test]
async fn an_escalated_ctx_reads_only_its_own_orgs_ledger() {
	let db = TmpDb::new("escalated");
	let app = app(&db).await;
	let root = app.store.root_org_id().await.unwrap();
	spend::record(&app, &UsageRow { org_id: Some(root), ..row(1, 5) })
		.await
		.unwrap();
	spend::record(&app, &UsageRow { org_id: Some(root + 99), ..row(1, 7) })
		.await
		.unwrap();
	let q = spend::UsageQuery {
		since: Timestamp(0),
		until: None,
		by: Vec::new(),
		org_id: None,
		subject: None,
		kind: None,
		account_id: None,
	};

	let ctx = mintworks_core::Ctx::public("x").with_org(root).as_system("s");
	let groups = spend::usage_for(&app, &ctx, q.clone()).await.unwrap();
	assert_eq!(groups.iter().map(|g| g.micro_eur).sum::<i64>(), 5);
	let all = spend::usage_for(&app, &mintworks_core::Ctx::system("job"), q).await.unwrap();
	assert_eq!(all.iter().map(|g| g.micro_eur).sum::<i64>(), 12);
}

// vim: ts=4
