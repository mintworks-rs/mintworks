// SPDX-License-Identifier: MPL-2.0
//! The ledger over the real store: `record` validation, `set_budgets` validation, `windows`
//! reporting and `check` refusing once a window's cap is spent.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use mintworks_core::error::Error;
use mintworks_core::prelude::Timestamp;
use mintworks_spend::{self as spend, BudgetWindow, E_BUDGET, UsageRow};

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

#[tokio::test]
async fn set_budgets_rejects_bad_windows() {
	let db = TmpDb::new("validate");
	let app = app(&db).await;
	for bad in [&[(0, 1)][..], &[(60, -1)], &[(60, 1), (60, 2)]] {
		let err = spend::set_budgets(&app, "s", bad).await.unwrap_err();
		assert!(matches!(err, Error::Validation(_)), "{bad:?}: {err:?}");
	}
	assert!(spend::windows(&app, "s").await.unwrap().is_empty());
}

#[tokio::test]
async fn check_refuses_once_a_window_is_spent() {
	let db = TmpDb::new("check");
	let app = app(&db).await;
	let now = Timestamp::now().0;
	spend::set_budgets(&app, "s", &[(3_600, 10), (60, 100)]).await.unwrap();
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
				window_secs: 60,
				cap: 100,
				spent: 10,
				oldest: Some(Timestamp(now - 30))
			},
			BudgetWindow {
				window_secs: 3_600,
				cap: 10,
				spent: 10,
				oldest: Some(Timestamp(now - 30))
			},
		]
	);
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
