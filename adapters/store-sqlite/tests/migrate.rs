// SPDX-License-Identifier: MPL-2.0
//! The migration runner itself, and the one invariant `schema.rs` and `migrations.rs` are
//! required to keep between them: a database upgraded from the oldest version this build still
//! upgrades from — the one `tests/fixtures/schema_v12.sql` records — reaches the same shape a
//! fresh install creates.
//!
//! The engine tests below drive synthetic [`Module`]s, never the framework's DDL, so a new
//! schema version needs nothing here beyond moving that fixture forward with the floor.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicI64, Ordering};

use mintworks_core::config::Config;
use mintworks_core::store::CoreStore;
use mintworks_store_sqlite::{FRAMEWORK, Fut, Module, SqliteStore, schema};

/// A temp directory that takes the database with it. `sqlite::memory:` gives each
/// *connection* its own database, so the store needs a file.
struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir = std::env::temp_dir()
			.join(format!("mintworks-migrate-test-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		Self(dir)
	}

	fn config(&self) -> Config {
		Config {
			master_key: [7; 32],
			db_path: self.0.join("test.db").to_string_lossy().into_owned(),
			data_dir: self.0.to_string_lossy().into_owned(),
			listen: String::new(),
			base_url: String::new(),
			jobs_workers: None,
		}
	}
}

impl Drop for TmpDb {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

async fn open(db: &TmpDb) -> SqliteStore {
	SqliteStore::open(&db.config()).await.unwrap()
}

// ---------------------------------------------------------------------------------------------
// Fresh install vs. upgrade
// ---------------------------------------------------------------------------------------------

/// Every column and index of every table, read out of SQLite's pragmas rather than diffed as
/// DDL text: `sqlite_master.sql` is stored as written, and `ALTER TABLE ADD COLUMN` appends in
/// a spelling `create` never produces, so a text comparison always false-positives.
///
/// CHECK constraints are not compared: no pragma exposes them, and a `sqlite_master.sql` text
/// diff would false-positive on spelling. Every database at or above the floor carries them, so
/// this test would not catch a dropped one.
type Shape = std::collections::BTreeMap<String, (Vec<String>, Vec<String>)>;

async fn shape(pool: &sqlx::SqlitePool) -> Shape {
	use sqlx::Row;

	let tables: Vec<String> = sqlx::query_scalar(
		"SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
		 ORDER BY name",
	)
	.fetch_all(pool)
	.await
	.unwrap();

	let mut out = Shape::new();
	for table in tables {
		// Sorted, not in declaration order: `ALTER TABLE ADD COLUMN` can only append, so an
		// upgraded table holds the same columns in a different order and always will.
		let mut columns: Vec<String> =
			sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA table_info({table})")))
				.fetch_all(pool)
				.await
				.unwrap()
				.iter()
				.map(|r| {
					format!(
						"{} {} notnull={} default={:?} pk={}",
						r.get::<String, _>("name"),
						r.get::<String, _>("type"),
						r.get::<i64, _>("notnull"),
						r.get::<Option<String>, _>("dflt_value"),
						r.get::<i64, _>("pk"),
					)
				})
				.collect();
		columns.sort();

		let mut indexes = Vec::new();
		for row in sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA index_list({table})")))
			.fetch_all(pool)
			.await
			.unwrap()
		{
			let name: String = row.get("name");
			let cols: Vec<String> =
				sqlx::query(sqlx::AssertSqlSafe(format!("PRAGMA index_info({name})")))
					.fetch_all(pool)
					.await
					.unwrap()
					.iter()
					.map(|r| r.get::<Option<String>, _>("name").unwrap_or_default())
					.collect();
			indexes.push(format!(
				"{name} unique={} partial={} ({})",
				row.get::<i64, _>("unique"),
				row.get::<i64, _>("partial"),
				cols.join(", "),
			));
		}
		indexes.sort();
		out.insert(table, (columns, indexes));
	}
	out
}

/// A store on the version-12 fixture, stamped as v12 by the fixture itself.
async fn open_v12(db: &TmpDb) -> SqliteStore {
	let store = open(db).await;
	sqlx::raw_sql(include_str!("fixtures/schema_v12.sql"))
		.execute(store.write_pool())
		.await
		.unwrap();
	store
}

#[tokio::test]
async fn an_upgraded_database_reaches_the_same_shape_as_a_fresh_install() {
	let upgraded_db = TmpDb::new("upgraded");
	let upgraded = open_v12(&upgraded_db).await;
	upgraded.migrate(&[FRAMEWORK]).await.unwrap();

	let fresh_db = TmpDb::new("fresh");
	let fresh = open(&fresh_db).await;
	fresh.migrate(&[FRAMEWORK]).await.unwrap();

	// Every difference at once, not just the first: one missing `if from < N` block usually
	// leaves several tables behind, and the point of the message is to name all of them.
	let (a, b) = (shape(upgraded.read_pool()).await, shape(fresh.read_pool()).await);
	let mut diffs = Vec::new();
	for (table, fresh_shape) in &b {
		match a.get(table) {
			None => diffs.push(format!("table '{table}' is missing from the upgraded database")),
			Some(up) => {
				for (what, up, fresh) in
					[("columns", &up.0, &fresh_shape.0), ("indexes", &up.1, &fresh_shape.1)]
				{
					if up != fresh {
						let missing: Vec<_> = fresh.iter().filter(|c| !up.contains(c)).collect();
						let extra: Vec<_> = up.iter().filter(|c| !fresh.contains(c)).collect();
						diffs.push(format!(
							"{what} of '{table}' differ: missing {missing:?}, unexpected {extra:?}"
						));
					}
				}
			}
		}
	}
	for table in a.keys().filter(|t| !b.contains_key(*t)) {
		diffs.push(format!("table '{table}' exists only in the upgraded database"));
	}
	assert!(diffs.is_empty(), "upgraded != fresh install:\n  {}", diffs.join("\n  "));

	let version: i64 =
		sqlx::query_scalar("SELECT version FROM schema_version WHERE module = 'mintworks'")
			.fetch_one(upgraded.read_pool())
			.await
			.unwrap();
	assert_eq!(version, schema::VERSION);
}

/// Rewinds block 64: `blobs` back to its v63 shape. Run before any older rewind.
const UNDO_V64: &str = "CREATE TABLE blobs_v63 (
		id INTEGER NOT NULL PRIMARY KEY, uid TEXT NOT NULL UNIQUE,
		org_id INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
		sha256 TEXT NOT NULL, mime TEXT NOT NULL, size INTEGER NOT NULL, name TEXT,
		created_by INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
		created_at INTEGER NOT NULL, unref_at INTEGER);
	 DROP TABLE blobs;
	 ALTER TABLE blobs_v63 RENAME TO blobs;
	 CREATE INDEX idx_blobs_sha ON blobs(sha256);
	 CREATE INDEX idx_blobs_unref ON blobs(unref_at) WHERE unref_at IS NOT NULL;";

/// Rewinds blocks 63 and 62: drops the cache and gives `spend_budget_windows` its v61 shape,
/// keeping its rolling rows. Run before any older rewind.
const UNDO_V63_V62: &str = "DROP TABLE cache_entries;
	DROP INDEX idx_spend_budget_windows_window;
	ALTER TABLE spend_budget_windows RENAME TO spend_budget_windows_old;
	CREATE TABLE spend_budget_windows (
		subject TEXT NOT NULL,
		window_secs INTEGER NOT NULL CHECK (window_secs > 0),
		cap_micro_eur INTEGER NOT NULL CHECK (cap_micro_eur >= 0),
		updated_at INTEGER NOT NULL,
		PRIMARY KEY (subject, window_secs)) WITHOUT ROWID;
	INSERT INTO spend_budget_windows
		SELECT subject, window_secs, cap_micro_eur, updated_at FROM spend_budget_windows_old
		 WHERE window_secs IS NOT NULL;
	DROP TABLE spend_budget_windows_old;";

/// Block 49 runs only from v48: older databases get the columns from block 48's `schema::NAV`.
#[tokio::test]
async fn a_v48_database_gains_the_comparison_columns() {
	let db = TmpDb::new("v49-adopt");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	let before = shape(store.read_pool()).await;
	sqlx::raw_sql(UNDO_V67).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V66).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V65).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V64).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V63_V62).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(
		"ALTER TABLE nav_submissions DROP COLUMN adopt_result;
		 ALTER TABLE nav_submissions DROP COLUMN adopt_detail;
		 ALTER TABLE invoices DROP COLUMN mail_optout;
		 DROP INDEX idx_invoice_replaces;
		 ALTER TABLE invoices DROP COLUMN replaces_invoice_id;
		 ALTER TABLE invoice_lines DROP COLUMN caller_priced;
		 DROP TABLE invoice_emails;
		 ALTER TABLE services DROP COLUMN product;
		 ALTER TABLE invoice_lines DROP COLUMN product;
		 ALTER TABLE seller_versions DROP COLUMN prior_revenue_year;
		 ALTER TABLE seller_versions DROP COLUMN prior_revenue_huf;
		 DROP TABLE spend_ledger;
		 CREATE TABLE llm_usage (
			id INTEGER NOT NULL PRIMARY KEY, at INTEGER NOT NULL, run_uid TEXT,
			account_id INTEGER, org_id INTEGER, subject TEXT, step TEXT NOT NULL,
			kind TEXT NOT NULL CHECK (kind IN ('llm','search','fetch','api')),
			provider TEXT NOT NULL, model TEXT NOT NULL, tokens_in INTEGER NOT NULL,
			tokens_out INTEGER NOT NULL, cost_micro_eur INTEGER NOT NULL,
			retry INTEGER NOT NULL CHECK (retry IN (0,1)));
		 CREATE INDEX idx_llm_usage_at ON llm_usage(at, cost_micro_eur);
		 CREATE INDEX idx_llm_usage_subject ON llm_usage(subject, at) WHERE subject IS NOT NULL;
		 ALTER TABLE spend_budgets RENAME TO llm_budgets;
		 ALTER TABLE spend_budget_windows RENAME TO llm_budget_windows;
		 ALTER TABLE invoices DROP COLUMN keep_draft;
		 DROP TABLE oauth_identities;
		 ALTER TABLE jobs DROP COLUMN confined_org_id;
		 ALTER TABLE jobs DROP COLUMN on_behalf_of;
		 ALTER TABLE jobs DROP COLUMN via_key_id;
		 ALTER TABLE memberships DROP COLUMN inherits;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	sqlx::query("UPDATE schema_version SET version = 48 WHERE module = ?")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	assert_eq!(shape(store.read_pool()).await, before);
}

#[tokio::test]
async fn a_v60_membership_inherits_after_the_upgrade() {
	let db = TmpDb::new("v60-inherits");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	sqlx::raw_sql(UNDO_V67).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V66).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V65).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V64).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V63_V62).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(
		"ALTER TABLE memberships DROP COLUMN inherits;
		 ALTER TABLE jobs DROP COLUMN confined_org_id;
		 ALTER TABLE jobs DROP COLUMN on_behalf_of;
		 ALTER TABLE jobs DROP COLUMN via_key_id;
		 INSERT INTO accounts (id, uid, email, created_at) VALUES (900, 'acc_m', 'm@e.st', 0);
		 INSERT INTO orgs (id, uid, kind, name, owner_account_id, created_at)
		   VALUES (900, 'org_m', 'SHARED', 'M', 900, 0);
		 INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		   VALUES (900, 900, 'ADMIN', 0, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	sqlx::query("UPDATE schema_version SET version = 60 WHERE module = ?")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let inherits: i64 = sqlx::query_scalar("SELECT inherits FROM memberships WHERE org_id = 900")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(inherits, 1, "an existing membership must keep inheriting");
}

/// Block 62 rebuilds `spend_budget_windows`; a v61 rolling window comes through it.
#[tokio::test]
async fn a_v61_budget_windows_keep_their_rows() {
	let db = TmpDb::new("v61-windows");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	let before = shape(store.read_pool()).await;
	sqlx::raw_sql(UNDO_V67).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V66).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V65).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V64).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V63_V62).execute(store.write_pool()).await.unwrap();
	sqlx::query("INSERT INTO spend_budget_windows VALUES ('s', 3600, 5, 0)")
		.execute(store.write_pool())
		.await
		.unwrap();
	sqlx::query("UPDATE schema_version SET version = 61 WHERE module = ?")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let row: (i64, Option<String>, i64) = sqlx::query_as(
		"SELECT window_secs, calendar, cap_micro_eur FROM spend_budget_windows WHERE subject = 's'",
	)
	.fetch_one(store.read_pool())
	.await
	.unwrap();
	assert_eq!(row, (3600, None, 5));
	assert_eq!(shape(store.read_pool()).await, before);
}

/// Block 64 rebuilds `blobs`; a v63 blob and every row pointing at it come through, unowned.
#[tokio::test]
async fn a_v63_blob_keeps_its_rows_and_gains_the_owner_check() {
	let db = TmpDb::new("v63-blobs");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	let before = shape(store.read_pool()).await;
	let root: i64 = sqlx::query_scalar("SELECT id FROM orgs WHERE kind = 'ROOT'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	// The referencing rows go in after the rebuild: the pool has FKs on, so `DROP TABLE blobs`
	// would cascade into them.
	sqlx::raw_sql(UNDO_V67).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V66).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V65).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V64).execute(store.write_pool()).await.unwrap();
	let seed = format!(
		"INSERT INTO blobs (id, uid, org_id, sha256, mime, size, created_at)
		   VALUES (900, 'blb_m', {root}, 'aa', 'application/pdf', 3, 0);
		 INSERT INTO blob_refs (blob_id, ref, created_at) VALUES (900, 'invoice:900', 0);
		 INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at)
		   VALUES (900, 'sel_m', {root}, '', 0);
		 INSERT INTO invoices (id, uid, org_id, seller_id, currency, created_at, updated_at)
		   VALUES (900, 'inv_m', {root}, 900, 'HUF', 0, 0);
		 INSERT INTO invoice_documents (invoice_id, blob_id, template_version, rendered_at)
		   VALUES (900, 900, 'v1', 0);
		 INSERT INTO documents (id, uid, org_id, template, job_key, blob_id, created_at)
		   VALUES (900, 'doc_m', {root}, 't', 'k', 900, 0);"
	);
	sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
		.execute(store.write_pool())
		.await
		.unwrap();
	sqlx::query("UPDATE schema_version SET version = 63 WHERE module = ?")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let row: (Option<i64>, Option<String>) =
		sqlx::query_as("SELECT org_id, owner_ref FROM blobs WHERE id = 900")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!(row, (Some(root), None));
	for table in ["blob_refs", "invoice_documents", "documents"] {
		let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT COUNT(*) FROM {table} WHERE blob_id = 900"
		)))
		.fetch_one(store.read_pool())
		.await
		.unwrap();
		assert_eq!(n, 1, "{table} lost its row");
	}
	let broken = sqlx::query("PRAGMA foreign_key_check")
		.fetch_all(store.read_pool())
		.await
		.unwrap();
	assert_eq!(broken.len(), 0, "foreign_key_check found dangling rows");
	for (uid, org, owner) in [("blb_both", Some(root), Some("rec_1")), ("blb_none", None, None)] {
		let refused = sqlx::query(
			"INSERT INTO blobs (uid, org_id, owner_ref, sha256, mime, size, created_at)
			 VALUES (?, ?, ?, 'bb', 'text/plain', 1, 0)",
		)
		.bind(uid)
		.bind(org)
		.bind(owner)
		.execute(store.write_pool())
		.await;
		assert!(refused.is_err(), "{uid} must fail the one-owner CHECK");
	}
	assert_eq!(shape(store.read_pool()).await, before);
}

/// Rewinds block 67: `invoices.source_ref`. Run before any older rewind.
const UNDO_V67: &str = "ALTER TABLE invoices DROP COLUMN source_ref;";

/// Rewinds block 66: the public-link download counters. Run before any older rewind.
const UNDO_V66: &str = "ALTER TABLE invoices DROP COLUMN downloaded_at;
	 ALTER TABLE invoices DROP COLUMN last_downloaded_at;
	 ALTER TABLE invoices DROP COLUMN download_count;";

/// Rewinds block 65: `services.unit_price` back to `NOT NULL`. Run before any older rewind.
/// Needs an empty `services`: the pool has FKs on, so `DROP TABLE services` would cascade into
/// `service_prices`.
const UNDO_V65: &str = "CREATE TABLE services_v64 (
		id INTEGER NOT NULL PRIMARY KEY, uid TEXT NOT NULL UNIQUE,
		org_id INTEGER NOT NULL REFERENCES orgs(id), code TEXT, name TEXT NOT NULL,
		description TEXT, unit TEXT NOT NULL DEFAULT 'db', unit_price INTEGER NOT NULL,
		vat_code TEXT NOT NULL
			CHECK (vat_code IN ('STD27','RED18','RED05','AAM','TAM','EUFAD37','HO','ATK')),
		active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
		created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, name_en TEXT,
		product INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1)));
	 DROP TABLE services;
	 ALTER TABLE services_v64 RENAME TO services;
	 CREATE UNIQUE INDEX idx_service_code   ON services(org_id, code);
	 CREATE INDEX        idx_service_active ON services(org_id, active, name);";

/// Block 65 rebuilds `services`; a v64 service and the rows pointing at it come through.
#[tokio::test]
async fn a_v64_service_keeps_its_rows_and_loses_not_null() {
	let db = TmpDb::new("v64-services");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	let before = shape(store.read_pool()).await;
	let root: i64 = sqlx::query_scalar("SELECT id FROM orgs WHERE kind = 'ROOT'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	sqlx::raw_sql(UNDO_V67).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V66).execute(store.write_pool()).await.unwrap();
	sqlx::raw_sql(UNDO_V65).execute(store.write_pool()).await.unwrap();
	let seed = format!(
		"INSERT INTO services (id, uid, org_id, code, name, unit_price, vat_code, created_at,
		   updated_at) VALUES (900, 'svc_m', {root}, 'M', 'M', 100, 'STD27', 0, 0);
		 INSERT INTO service_prices (service_id, currency, unit_price) VALUES (900, 'HUF', 100);
		 INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at)
		   VALUES (900, 'sel_m', {root}, '', 0);
		 INSERT INTO invoices (id, uid, org_id, seller_id, currency, created_at, updated_at)
		   VALUES (900, 'inv_m', {root}, 900, 'HUF', 0, 0);
		 INSERT INTO invoice_lines (invoice_id, line_no, service_id, description, unit, qty,
		   unit_price, net, vat_code, vat_rate_bp)
		   VALUES (900, 1, 900, 'M', 'db', 1000000, 100, 100, 'STD27', 2700);"
	);
	sqlx::raw_sql(sqlx::AssertSqlSafe(seed))
		.execute(store.write_pool())
		.await
		.unwrap();
	sqlx::query("UPDATE schema_version SET version = 64 WHERE module = ?")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	for table in ["service_prices", "invoice_lines"] {
		let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT COUNT(*) FROM {table} WHERE service_id = 900"
		)))
		.fetch_one(store.read_pool())
		.await
		.unwrap();
		assert_eq!(n, 1, "{table} lost its row");
	}
	let cleared = sqlx::query("UPDATE services SET unit_price = NULL WHERE id = 900")
		.execute(store.write_pool())
		.await
		.unwrap();
	assert_eq!(cleared.rows_affected(), 1, "the v64 service did not survive the upgrade");
	assert_eq!(shape(store.read_pool()).await, before);
}

/// Every row a v12 database already holds comes through the upgrade untouched.
#[tokio::test]
async fn a_v12_database_upgrades_keeping_its_rows() {
	let db = TmpDb::new("v13-keeps-rows");
	let store = open_v12(&db).await;

	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_a', 'a@e.st', 0);
		 INSERT INTO orgs (id, uid, kind, name, owner_account_id, created_at)
		   VALUES (1, 'org_root', 'ROOT', 'Platform', 1, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let (uid, email): (String, String) =
		sqlx::query_as("SELECT uid, email FROM accounts WHERE id = 1")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!((uid.as_str(), email.as_str()), ("acc_a", "a@e.st"));
	let root: String = sqlx::query_scalar("SELECT uid FROM orgs WHERE kind = 'ROOT'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(root, "org_root", "the root org was not replaced");
}

/// Every secret written before v15 was a global one, and it must still be found at org 0.
#[tokio::test]
async fn the_v15_upgrade_moves_every_secret_to_org_zero() {
	let db = TmpDb::new("v15-secrets");
	let store = open_v12(&db).await;
	sqlx::raw_sql(
		"INSERT INTO secrets (key, nonce, ciphertext, updated_at, updated_by)
		   VALUES ('auth.jwt_key', x'00', x'01', 7, NULL), ('pow.hmac_key', x'02', x'03', 8, 1);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let rows: Vec<(i64, String, Vec<u8>, i64)> =
		sqlx::query_as("SELECT org_id, key, ciphertext, updated_at FROM secrets ORDER BY key")
			.fetch_all(store.read_pool())
			.await
			.unwrap();
	assert_eq!(
		rows,
		vec![
			(0, "auth.jwt_key".to_owned(), vec![1], 7),
			(0, "pow.hmac_key".to_owned(), vec![3], 8)
		]
	);
	assert!(store.secret_get(0, "auth.jwt_key").await.unwrap().is_some());
}

/// v17's payment terms are NULL — "inherit" — on every row that existed before it.
#[tokio::test]
async fn the_v17_upgrade_leaves_existing_payment_terms_null() {
	let db = TmpDb::new("v17-terms");
	let store = open_v12(&db).await;
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_a', 'a@e.st', 0);
		 INSERT INTO orgs (id, uid, kind, name, owner_account_id, created_at)
		   VALUES (1, 'org_root', 'ROOT', 'Platform', 1, 0);
		 INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at)
		   VALUES (1, 'sel_a', 1, '', 0);
		 INSERT INTO billing_parties (id, uid, org_id, kind, name, country, created_at, updated_at)
		   VALUES (1, 'prt_a', 1, 'C', 'Vevo', 'HU', 0, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let seller: Option<i64> = sqlx::query_scalar("SELECT payment_days FROM sellers")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	let party: (Option<i64>, Option<String>) =
		sqlx::query_as("SELECT payment_days, payment_method FROM billing_parties")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!((seller, party), (None, (None, None)));
}

/// v18 split the old `vat_scheme = 'KATA'` into a VAT scheme and an income regime.
#[tokio::test]
async fn the_v18_upgrade_moves_kata_to_the_income_regime() {
	let db = TmpDb::new("v18-kata");
	let store = open_v12(&db).await;
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_a', 'a@e.st', 0);
		 INSERT INTO orgs (id, uid, kind, name, owner_account_id, created_at)
		   VALUES (1, 'org_root', 'ROOT', 'Platform', 1, 0);
		 INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at)
		   VALUES (1, 'sel_a', 1, '', 0);
		 INSERT INTO seller_versions (seller_ver, seller_id, status, name, tax_number, postcode,
		   city, street, vat_scheme, created_at, valid_from, superseded_at)
		   VALUES (1, 1, 'ARCHIVED', 'A', '12345678-1-42', '1111', 'Bp', 'U 1', 'KATA', 0, 1, 2),
		          (2, 1, 'CURRENT', 'A', '12345678-1-42', '1111', 'Bp', 'U 1', 'ALANYI_MENTES',
		           0, 2, NULL);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let rows: Vec<(String, String)> =
		sqlx::query_as("SELECT vat_scheme, income_regime FROM seller_versions ORDER BY seller_ver")
			.fetch_all(store.read_pool())
			.await
			.unwrap();
	assert_eq!(
		rows,
		vec![
			("NORMAL".to_owned(), "KATA".to_owned()),
			("ALANYI_MENTES".to_owned(), "NONE".to_owned())
		]
	);
}

/// Below the floor there is no block left to run, so a stamp would claim a shape the database does
/// not have. Refuse the whole migration instead, exactly as the runner refuses a newer build.
#[tokio::test]
async fn a_database_below_the_floor_is_refused_rather_than_stamped_forward() {
	let db = TmpDb::new("below-floor");
	let store = open_v12(&db).await;
	// `'saas'`: the v12 fixture predates the rename, and the refused migration rolls that back too.
	sqlx::query("UPDATE schema_version SET version = 11 WHERE module = 'saas'")
		.execute(store.write_pool())
		.await
		.unwrap();

	let err = store.migrate(&[FRAMEWORK]).await.unwrap_err().to_string();
	assert!(err.contains("11") && err.contains("12"), "both versions must be named: {err}");

	let version: i64 =
		sqlx::query_scalar("SELECT version FROM schema_version WHERE module = 'saas'")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!(version, 11, "a refused migration must not stamp");
	assert!(
		!has_table(store.read_pool(), "oauth_identities").await,
		"and must not have run its DDL"
	);
}

// ---------------------------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------------------------

/// Where the synthetic `toy` module records the `from` it was handed.
static SEEN: AtomicI64 = AtomicI64::new(-1);

async fn has_table(pool: &sqlx::SqlitePool, name: &str) -> bool {
	sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?")
		.bind(name)
		.fetch_one(pool)
		.await
		.unwrap()
		> 0
}

fn v1(conn: &mut sqlx::SqliteConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		SEEN.store(from, Ordering::SeqCst);
		sqlx::raw_sql("CREATE TABLE toy (id INTEGER PRIMARY KEY)")
			.execute(conn)
			.await
			.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

fn v2(conn: &mut sqlx::SqliteConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		SEEN.store(from, Ordering::SeqCst);
		sqlx::raw_sql("ALTER TABLE toy ADD COLUMN label TEXT")
			.execute(conn)
			.await
			.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

#[tokio::test]
async fn apply_is_handed_the_recorded_version_and_stamped_only_after_it_returns() {
	let db = TmpDb::new("from-handed-through");
	let store = open(&db).await;

	store.migrate(&[Module { name: "toy", version: 1, apply: v1 }]).await.unwrap();
	assert_eq!(SEEN.load(Ordering::SeqCst), 0, "a never-applied module must see from == 0");

	store.migrate(&[Module { name: "toy", version: 2, apply: v2 }]).await.unwrap();
	assert_eq!(SEEN.load(Ordering::SeqCst), 1, "an upgrade must see the recorded version");

	let version: i64 =
		sqlx::query_scalar("SELECT version FROM schema_version WHERE module = 'toy'")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!(version, 2);
}

static RUNS: AtomicI64 = AtomicI64::new(0);

fn counting(conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		RUNS.fetch_add(1, Ordering::SeqCst);
		sqlx::raw_sql("CREATE TABLE counted (id INTEGER PRIMARY KEY)")
			.execute(conn)
			.await
			.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

#[tokio::test]
async fn a_module_already_at_its_version_is_skipped_rather_than_reapplied() {
	let db = TmpDb::new("skip-applied");
	let store = open(&db).await;
	let m = Module { name: "counted", version: 1, apply: counting };

	store.migrate(&[m]).await.unwrap();
	store.migrate(&[m]).await.unwrap();

	// A second run would hit `table counted already exists`; the count says it was not even tried.
	assert_eq!(RUNS.load(Ordering::SeqCst), 1);
}

fn dupe(conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		sqlx::raw_sql("CREATE TABLE dupe (id INTEGER PRIMARY KEY)")
			.execute(conn)
			.await
			.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

#[tokio::test]
async fn a_duplicate_module_name_is_refused_rather_than_silently_skipped() {
	let db = TmpDb::new("duplicate-name");
	let store = open(&db).await;
	let m = Module { name: "dupe", version: 1, apply: dupe };

	let err = store.migrate(&[m, m]).await.unwrap_err().to_string();
	assert!(err.contains("dupe"), "the error must name the module: {err}");
	assert!(!has_table(store.read_pool(), "dupe").await, "neither pass may have run its DDL");
}

fn noop(_conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { Ok(()) })
}

#[tokio::test]
async fn a_database_from_a_newer_build_is_refused() {
	let db = TmpDb::new("newer-build");
	let store = open(&db).await;
	store
		.migrate(&[Module { name: "ahead", version: 1, apply: noop }])
		.await
		.unwrap();
	sqlx::query("UPDATE schema_version SET version = 7 WHERE module = 'ahead'")
		.execute(store.write_pool())
		.await
		.unwrap();

	let err = store
		.migrate(&[Module { name: "ahead", version: 2, apply: noop }])
		.await
		.unwrap_err()
		.to_string();
	assert!(err.contains('7') && err.contains('2'), "both versions must be named: {err}");
}

fn dangling(conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		sqlx::raw_sql(
			"CREATE TABLE parent (id INTEGER PRIMARY KEY);
			 CREATE TABLE child (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));
			 INSERT INTO child (id, parent_id) VALUES (1, 404);",
		)
		.execute(conn)
		.await
		.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

#[tokio::test]
async fn a_dangling_foreign_key_rolls_the_whole_migration_back() {
	let db = TmpDb::new("dangling-fk");
	let store = open(&db).await;

	let err = store
		.migrate(&[Module { name: "fk", version: 1, apply: dangling }])
		.await
		.unwrap_err()
		.to_string();
	assert!(err.contains("child"), "the error must name the offending table: {err}");
	assert!(!has_table(store.read_pool(), "child").await, "the transaction must have rolled back");
	// `schema_version` is created inside the same transaction, so its absence is the proof that
	// nothing was stamped.
	assert!(!has_table(store.read_pool(), "schema_version").await);
}

fn first(conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		sqlx::raw_sql("CREATE TABLE ordered_first (id INTEGER PRIMARY KEY)")
			.execute(conn)
			.await
			.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

/// Legal only if `first` already ran in the same transaction.
fn second(conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		sqlx::raw_sql(
			"CREATE VIEW ordered_view AS SELECT id FROM ordered_first;
			 SELECT * FROM ordered_view;",
		)
		.execute(conn)
		.await
		.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
		Ok(())
	})
}

fn boom(_conn: &mut sqlx::SqliteConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { Err(mintworks_core::error::Error::internal("boom")) })
}

#[tokio::test]
async fn modules_apply_in_list_order_inside_one_transaction() {
	let db = TmpDb::new("list-order");
	let store = open(&db).await;

	store
		.migrate(&[
			Module { name: "first", version: 1, apply: first },
			Module { name: "second", version: 1, apply: second },
		])
		.await
		.unwrap();
	assert!(has_table(store.read_pool(), "ordered_first").await);

	let rollback_db = TmpDb::new("list-order-rollback");
	let rollback = open(&rollback_db).await;
	rollback
		.migrate(&[
			Module { name: "first", version: 1, apply: first },
			Module { name: "boom", version: 1, apply: boom },
		])
		.await
		.unwrap_err();
	assert!(
		!has_table(rollback.read_pool(), "ordered_first").await,
		"a later module's failure must roll the earlier one back too"
	);
}

#[tokio::test]
async fn a_database_stamped_with_the_old_module_name_is_adopted_not_reinstalled() {
	let db = TmpDb::new("legacy-name");
	let store = open(&db).await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	sqlx::query("UPDATE schema_version SET module = 'saas' WHERE module = 'mintworks'")
		.execute(store.write_pool())
		.await
		.unwrap();
	sqlx::query("INSERT INTO settings (key, value, updated_at) VALUES ('marker', 'kept', 0)")
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let rows: Vec<(String, i64)> =
		sqlx::query_as("SELECT module, version FROM schema_version ORDER BY module")
			.fetch_all(store.read_pool())
			.await
			.unwrap();
	assert_eq!(rows, vec![(schema::MODULE_NAME.to_owned(), schema::VERSION)]);
	let marker: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'marker'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(marker, "kept");
}

// vim: ts=4
