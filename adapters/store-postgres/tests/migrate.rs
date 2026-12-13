// SPDX-License-Identifier: MPL-2.0
//! The migration runner itself, driven by synthetic [`Module`]s, plus the framework module's
//! fresh create and its upgrade chain. No older-version fixture exists: [`rewind_to_v11`] builds
//! the old shape from a fresh database by undoing `migrations.rs`'s newest blocks.
//!
//! Skips every test when `PG_TEST_URL` is unset.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::{AtomicI64, Ordering};

use common::TestDb;
use mintworks_store_postgres::{FRAMEWORK, Fut, Module, PgStore, schema};
use sqlx::PgConnection;

macro_rules! test_db {
	() => {
		match TestDb::new().await {
			Some(db) => db,
			None => return,
		}
	};
}

async fn has_table(store: &PgStore, name: &str) -> bool {
	sqlx::query_scalar::<_, i64>(
		"SELECT count(*) FROM information_schema.tables
		  WHERE table_schema = current_schema() AND table_name = $1",
	)
	.bind(name)
	.fetch_one(store.read_pool())
	.await
	.unwrap()
		> 0
}

async fn ddl(conn: &mut PgConnection, sql: &'static str) -> mintworks_core::ClResult<()> {
	sqlx::raw_sql(sql)
		.execute(conn)
		.await
		.map_err(|e| mintworks_core::error::Error::internal(e.to_string()))?;
	Ok(())
}

#[tokio::test]
async fn a_fresh_database_gets_the_framework_schema_and_a_rerun_is_a_no_op() {
	let db = test_db!();
	let store = db.open().await;

	store.migrate(&[FRAMEWORK]).await.unwrap();
	assert!(has_table(&store, "jobs").await);
	store.migrate(&[FRAMEWORK]).await.unwrap();

	let version: i64 = sqlx::query_scalar("SELECT version FROM schema_version WHERE module = $1")
		.bind(schema::MODULE_NAME)
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(version, schema::VERSION);
}

static SEEN: AtomicI64 = AtomicI64::new(-1);

/// Undoes blocks 12–38 of `migrations.rs` and stamps v11. A new block needs its undo added here.
/// Block 19 rebuilds the filing tables, so the stubs carry only what blocks 13 and 17 touch.
async fn rewind_to_v11(store: &PgStore) {
	sqlx::raw_sql(
		"ALTER TABLE seller_versions DROP COLUMN prior_revenue_year, DROP COLUMN prior_revenue_huf;
		 ALTER TABLE services DROP COLUMN product;
		 ALTER TABLE invoice_lines DROP COLUMN product;
		 ALTER TABLE invoice_lines DROP COLUMN caller_priced;
		 ALTER TABLE invoices DROP COLUMN mail_optout;
		 ALTER TABLE invoices DROP COLUMN replaces_invoice_id;
		 DROP TABLE invoice_emails;
		 ALTER TABLE seller_versions DROP COLUMN cash_accounting;
		 ALTER TABLE billing_parties DROP COLUMN emails, DROP COLUMN currency;
		 ALTER TABLE services DROP COLUMN name_en;
		 ALTER TABLE vies_checks DROP COLUMN requester;
		 DROP TABLE service_prices;
		 DROP TABLE org_currencies;
		 DROP TABLE nav_batch_xml, nav_submissions, nav_batches, nav_seller_holds;
		 CREATE TABLE nav_submissions (invoice_id BIGINT, op TEXT, resolved_at BIGINT);
		 CREATE TABLE nav_submission_xml (id BIGINT);
		 CREATE UNIQUE INDEX idx_nav_submission_live ON nav_submissions(invoice_id, op);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	undo_v39(store).await;
	undo_v38(store).await;
	undo_v37(store).await;
	undo_v36(store).await;
	undo_v35(store).await;
	undo_v34(store).await;
	undo_v33(store).await;
	undo_v32_to_v30(store).await;
	undo_v29(store).await;
	undo_v28(store).await;
	undo_v27(store).await;
	undo_v26(store).await;
	sqlx::query("UPDATE schema_version SET version = 11 WHERE module = $1")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();
}

// Copy of migrations.rs's list; the v26 round-trip test fails if they drift.
const FLAGS_V26: [(&str, &str, Option<&str>); 22] = [
	("currencies", "enabled", Some("TRUE")),
	("consents", "granted", Some("TRUE")),
	("ref_uses", "held", Some("FALSE")),
	("vies_checks", "valid", None),
	("sellers", "test_mode", Some("FALSE")),
	("seller_series", "is_default", Some("FALSE")),
	("seller_versions", "small_business", Some("FALSE")),
	("seller_versions", "cash_accounting", Some("FALSE")),
	("billing_parties", "is_default", Some("FALSE")),
	("services", "active", Some("TRUE")),
	("services", "product", Some("FALSE")),
	("org_currencies", "convert", Some("FALSE")),
	("invoices", "test_mode", Some("FALSE")),
	("invoices", "mail_optout", Some("FALSE")),
	("invoice_lines", "caller_priced", Some("FALSE")),
	("invoice_lines", "product", Some("FALSE")),
	("invoice_emails", "manual", None),
	("nav_submissions", "electronic", None),
	("llm_usage", "retry", None),
	("offers", "active", Some("TRUE")),
	("offer_entitlements", "per_seat", Some("FALSE")),
	("subscriptions", "cancel_at_period_end", Some("FALSE")),
];

/// Undoes blocks 32–30: the PDF rows back on `sha256`/`bytes` (30 drops `IF EXISTS`).
async fn undo_v32_to_v30(store: &PgStore) {
	sqlx::raw_sql(
		"DROP INDEX idx_invoice_documents_blob;
		 ALTER TABLE invoice_documents DROP COLUMN blob_id,
			ADD COLUMN sha256 TEXT NOT NULL, ADD COLUMN bytes BIGINT NOT NULL;
		 CREATE INDEX idx_invoice_document_sha ON invoice_documents(sha256);
		 DROP INDEX idx_documents_blob;
		 ALTER TABLE documents DROP COLUMN blob_id, ADD COLUMN sha256 TEXT, ADD COLUMN bytes BIGINT;
		 CREATE INDEX idx_documents_sha ON documents(sha256);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 39: `invoices.source_ref`.
async fn undo_v39(store: &PgStore) {
	sqlx::raw_sql("ALTER TABLE invoices DROP COLUMN source_ref;")
		.execute(store.write_pool())
		.await
		.unwrap();
}

/// Undoes block 38: the public-link download counters.
async fn undo_v38(store: &PgStore) {
	sqlx::raw_sql(
		"ALTER TABLE invoices DROP COLUMN downloaded_at, DROP COLUMN last_downloaded_at,
			DROP COLUMN download_count;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 37: a service without a catalogue price.
async fn undo_v37(store: &PgStore) {
	sqlx::raw_sql("ALTER TABLE services ALTER COLUMN unit_price SET NOT NULL;")
		.execute(store.write_pool())
		.await
		.unwrap();
}

/// Undoes block 36: blob ownership.
async fn undo_v36(store: &PgStore) {
	sqlx::raw_sql(
		"ALTER TABLE blobs DROP CONSTRAINT blobs_one_owner, DROP COLUMN owner_ref,
		 ALTER COLUMN org_id SET NOT NULL;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 35: the cache table.
async fn undo_v35(store: &PgStore) {
	sqlx::raw_sql("DROP TABLE cache_entries;")
		.execute(store.write_pool())
		.await
		.unwrap();
}

/// Undoes block 34: the calendar budget windows, back to the `(subject, window_secs)` key.
async fn undo_v34(store: &PgStore) {
	sqlx::raw_sql(
		"DROP INDEX idx_spend_budget_windows_window;
		 ALTER TABLE spend_budget_windows DROP CONSTRAINT spend_budget_windows_window_check,
			DROP COLUMN calendar,
			ALTER COLUMN window_secs SET NOT NULL,
			ADD CONSTRAINT spend_budget_windows_window_secs_check CHECK (window_secs > 0),
			ADD PRIMARY KEY (subject, window_secs);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 33: `memberships.inherits` and the job origin columns.
async fn undo_v33(store: &PgStore) {
	sqlx::raw_sql(
		"ALTER TABLE memberships DROP COLUMN inherits;
		 ALTER TABLE jobs DROP COLUMN confined_org_id, DROP COLUMN on_behalf_of, DROP COLUMN via_key_id;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 29: the OAuth identity table.
async fn undo_v29(store: &PgStore) {
	sqlx::raw_sql("DROP TABLE oauth_identities")
		.execute(store.write_pool())
		.await
		.unwrap();
}

/// Undoes block 28: the draft keep-alive flag.
async fn undo_v28(store: &PgStore) {
	sqlx::raw_sql("ALTER TABLE invoices DROP COLUMN keep_draft")
		.execute(store.write_pool())
		.await
		.unwrap();
}

/// Undoes block 27: the spend tables back to their `llm_*` names and shape.
async fn undo_v27(store: &PgStore) {
	sqlx::raw_sql(
		"ALTER TABLE spend_ledger RENAME TO llm_usage;
		 ALTER TABLE llm_usage RENAME COLUMN ref_uid TO run_uid;
		 ALTER TABLE llm_usage RENAME COLUMN units_in TO tokens_in;
		 ALTER TABLE llm_usage RENAME COLUMN units_out TO tokens_out;
		 UPDATE llm_usage SET model = '' WHERE model IS NULL;
		 ALTER TABLE llm_usage ALTER COLUMN model SET NOT NULL,
			DROP CONSTRAINT spend_ledger_kind_check,
			ADD CONSTRAINT llm_usage_kind_check CHECK (kind IN ('llm','search','fetch','api'));
		 ALTER INDEX spend_ledger_pkey RENAME TO llm_usage_pkey;
		 ALTER INDEX idx_spend_ledger_at RENAME TO idx_llm_usage_at;
		 ALTER INDEX idx_spend_ledger_subject RENAME TO idx_llm_usage_subject;
		 ALTER TABLE spend_budgets RENAME TO llm_budgets;
		 ALTER INDEX spend_budgets_pkey RENAME TO llm_budgets_pkey;
		 ALTER TABLE llm_budgets RENAME CONSTRAINT spend_budgets_budget_micro_eur_check
			TO llm_budgets_budget_micro_eur_check;
		 ALTER TABLE spend_budget_windows RENAME TO llm_budget_windows;
		 ALTER INDEX spend_budget_windows_pkey RENAME TO llm_budget_windows_pkey;
		 ALTER TABLE llm_budget_windows RENAME CONSTRAINT spend_budget_windows_window_secs_check
			TO llm_budget_windows_window_secs_check;
		 ALTER TABLE llm_budget_windows RENAME CONSTRAINT spend_budget_windows_cap_micro_eur_check
			TO llm_budget_windows_cap_micro_eur_check;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Undoes block 26: the flags still present back to BIGINT 0/1, skipping the ones an earlier
/// undo already dropped.
async fn undo_v26(store: &PgStore) {
	sqlx::raw_sql(
		"DROP INDEX idx_seller_series_default;
		 DROP INDEX idx_billing_party_default;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	for (table, col, default) in FLAGS_V26 {
		let present: bool = sqlx::query_scalar(
			"SELECT EXISTS (SELECT 1 FROM information_schema.columns
			  WHERE table_schema = current_schema() AND table_name = $1 AND column_name = $2)",
		)
		.bind(table)
		.bind(col)
		.fetch_one(store.write_pool())
		.await
		.unwrap();
		if !present {
			continue;
		}
		let set_default = default
			.map(|d| match d {
				"TRUE" => format!(", ALTER COLUMN {col} SET DEFAULT 1"),
				"FALSE" => format!(", ALTER COLUMN {col} SET DEFAULT 0"),
				other => panic!("unexpected flag default {other}"),
			})
			.unwrap_or_default();
		sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
			"ALTER TABLE {table} ALTER COLUMN {col} DROP DEFAULT,
				ALTER COLUMN {col} TYPE BIGINT USING {col}::int{set_default},
				ADD CHECK ({col} IN (0,1))"
		)))
		.execute(store.write_pool())
		.await
		.unwrap();
	}
	sqlx::raw_sql(
		"CREATE UNIQUE INDEX idx_seller_series_default ON seller_series(seller_id)
			WHERE is_default = 1;
		 CREATE UNIQUE INDEX idx_billing_party_default ON billing_parties(org_id)
			WHERE is_default = 1;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
}

/// Every column, index and CHECK, one sorted line each; ordinal position is left out, because
/// `ADD COLUMN` can only append.
async fn shape(store: &PgStore) -> Vec<String> {
	sqlx::query_scalar(
		"SELECT concat_ws(' ', table_name, column_name, data_type, is_nullable, column_default)
		   FROM information_schema.columns WHERE table_schema = current_schema()
		 UNION ALL
		 SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema()
		 UNION ALL
		 SELECT conrelid::regclass || ' ' || pg_get_constraintdef(oid) FROM pg_constraint
		  WHERE contype = 'c' AND connamespace = current_schema()::regnamespace
		 ORDER BY 1",
	)
	.fetch_all(store.read_pool())
	.await
	.unwrap()
}

#[tokio::test]
async fn an_upgraded_database_reaches_the_same_shape_as_a_fresh_install() {
	let upgraded_db = test_db!();
	let upgraded = upgraded_db.open().await;
	upgraded.migrate(&[FRAMEWORK]).await.unwrap();
	rewind_to_v11(&upgraded).await;
	upgraded.migrate(&[FRAMEWORK]).await.unwrap();

	let fresh_db = test_db!();
	let fresh = fresh_db.open().await;
	fresh.migrate(&[FRAMEWORK]).await.unwrap();

	let (a, b) = (shape(&upgraded).await, shape(&fresh).await);
	let missing: Vec<_> = b.iter().filter(|l| !a.contains(l)).collect();
	let extra: Vec<_> = a.iter().filter(|l| !b.contains(l)).collect();
	assert!(
		missing.is_empty() && extra.is_empty(),
		"upgraded != fresh install: missing {missing:#?}, unexpected {extra:#?}"
	);
}

#[tokio::test]
async fn a_v32_membership_inherits_after_the_upgrade() {
	let db = test_db!();
	let store = db.open().await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	undo_v39(&store).await;
	undo_v38(&store).await;
	undo_v37(&store).await;
	undo_v36(&store).await;
	undo_v35(&store).await;
	undo_v34(&store).await;
	undo_v33(&store).await;
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (900, 'acc_m', 'm@e.st', 0);
		 INSERT INTO orgs (id, uid, kind, name, owner_account_id, created_at)
		   VALUES (900, 'org_m', 'SHARED', 'M', 900, 0);
		 INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		   VALUES (900, 900, 'ADMIN', 0, 0);
		 UPDATE schema_version SET version = 32 WHERE module = 'mintworks';",
	)
	.execute(store.write_pool())
	.await
	.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let inherits: bool = sqlx::query_scalar("SELECT inherits FROM memberships WHERE org_id = 900")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert!(inherits, "an existing membership must keep inheriting");
}

/// Block 36 adds `owner_ref`; a v35 blob and every row pointing at it come through, org-owned,
/// and the one-owner check holds.
#[tokio::test]
async fn a_v35_blob_keeps_its_rows_and_gains_the_owner_check() {
	let db = test_db!();
	let store = db.open().await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	undo_v39(&store).await;
	undo_v38(&store).await;
	undo_v37(&store).await;
	undo_v36(&store).await;
	let root: i64 = sqlx::query_scalar("SELECT id FROM orgs WHERE kind = 'ROOT'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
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
	sqlx::query("UPDATE schema_version SET version = 35 WHERE module = $1")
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
	// FKs are never off on PostgreSQL, so a surviving row is one whose reference still holds.
	for table in ["blob_refs", "invoice_documents", "documents"] {
		let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
			"SELECT COUNT(*) FROM {table} WHERE blob_id = 900"
		)))
		.fetch_one(store.read_pool())
		.await
		.unwrap();
		assert_eq!(n, 1, "{table} lost its row");
	}
	for (uid, org, owner) in [("blb_both", Some(root), Some("rec_1")), ("blb_none", None, None)] {
		let res = sqlx::query(
			"INSERT INTO blobs (uid, org_id, owner_ref, sha256, mime, size, created_at)
			 VALUES ($1, $2, $3, 'bb', 'application/pdf', 3, 0)",
		)
		.bind(uid)
		.bind(org)
		.bind(owner)
		.execute(store.write_pool())
		.await;
		assert!(res.is_err(), "{uid} must fail the one-owner check");
	}
}

/// Block 37 drops `NOT NULL` from `services.unit_price`; a v36 service comes through.
#[tokio::test]
async fn a_v36_service_keeps_its_row_and_loses_not_null() {
	let db = test_db!();
	let store = db.open().await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	undo_v39(&store).await;
	undo_v38(&store).await;
	undo_v37(&store).await;
	sqlx::raw_sql(
		"INSERT INTO services (id, uid, org_id, code, name, unit_price, vat_code, created_at,
		   updated_at)
		   VALUES (900, 'svc_m', (SELECT id FROM orgs WHERE kind = 'ROOT'), 'M', 'M', 100,
		   'STD27', 0, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	sqlx::query("UPDATE schema_version SET version = 36 WHERE module = $1")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	let cleared = sqlx::query("UPDATE services SET unit_price = NULL WHERE id = 900")
		.execute(store.write_pool())
		.await
		.unwrap();
	assert_eq!(cleared.rows_affected(), 1, "the v36 service did not survive the upgrade");
}

#[tokio::test]
async fn a_v25_database_keeps_its_flag_values_as_booleans() {
	let db = test_db!();
	let store = db.open().await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	undo_v39(&store).await;
	undo_v38(&store).await;
	undo_v37(&store).await;
	undo_v36(&store).await;
	undo_v35(&store).await;
	undo_v34(&store).await;
	undo_v33(&store).await;
	undo_v32_to_v30(&store).await;
	undo_v29(&store).await;
	undo_v28(&store).await;
	undo_v27(&store).await;
	undo_v26(&store).await;
	sqlx::query("UPDATE schema_version SET version = 25 WHERE module = $1")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();
	store.migrate(&[FRAMEWORK]).await.unwrap();

	sqlx::query("INSERT INTO currencies (code) VALUES ('CHF')")
		.execute(store.write_pool())
		.await
		.unwrap();
	let enabled: Vec<(String, bool)> = sqlx::query_as(
		"SELECT code, enabled FROM currencies WHERE code IN ('HUF', 'EUR', 'CHF') ORDER BY code",
	)
	.fetch_all(store.read_pool())
	.await
	.unwrap();
	// The seeds were 1 and 0; CHF takes the restored default.
	assert_eq!(enabled, [("CHF".into(), true), ("EUR".into(), false), ("HUF".into(), true)]);
}

/// Block 20 runs only from v19: older databases get the columns from block 19's `schema::NAV`.
#[tokio::test]
async fn a_v19_database_gains_the_comparison_columns() {
	let db = test_db!();
	let store = db.open().await;
	store.migrate(&[FRAMEWORK]).await.unwrap();
	let before = shape(&store).await;
	sqlx::raw_sql(
		"ALTER TABLE nav_submissions DROP COLUMN adopt_result, DROP COLUMN adopt_detail;
		 ALTER TABLE invoices DROP COLUMN mail_optout;
		 ALTER TABLE invoices DROP COLUMN replaces_invoice_id;
		 ALTER TABLE invoice_lines DROP COLUMN caller_priced;
		 DROP TABLE invoice_emails;
		 ALTER TABLE services DROP COLUMN product;
		 ALTER TABLE invoice_lines DROP COLUMN product;
		 ALTER TABLE seller_versions DROP COLUMN prior_revenue_year, DROP COLUMN prior_revenue_huf;",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	undo_v39(&store).await;
	undo_v38(&store).await;
	undo_v37(&store).await;
	undo_v36(&store).await;
	undo_v35(&store).await;
	undo_v34(&store).await;
	undo_v33(&store).await;
	undo_v32_to_v30(&store).await;
	undo_v29(&store).await;
	undo_v28(&store).await;
	undo_v27(&store).await;
	sqlx::query("UPDATE schema_version SET version = 19 WHERE module = $1")
		.bind(schema::MODULE_NAME)
		.execute(store.write_pool())
		.await
		.unwrap();

	store.migrate(&[FRAMEWORK]).await.unwrap();

	assert_eq!(shape(&store).await, before);
}

fn v1(conn: &mut PgConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		SEEN.store(from, Ordering::SeqCst);
		ddl(conn, "CREATE TABLE toy (id BIGINT PRIMARY KEY)").await
	})
}

fn v2(conn: &mut PgConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		SEEN.store(from, Ordering::SeqCst);
		ddl(conn, "ALTER TABLE toy ADD COLUMN label TEXT").await
	})
}

#[tokio::test]
async fn apply_is_handed_the_recorded_version_and_stamped_only_after_it_returns() {
	let db = test_db!();
	let store = db.open().await;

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

fn counting(conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		RUNS.fetch_add(1, Ordering::SeqCst);
		ddl(conn, "CREATE TABLE counted (id BIGINT PRIMARY KEY)").await
	})
}

#[tokio::test]
async fn a_module_already_at_its_version_is_skipped_rather_than_reapplied() {
	let db = test_db!();
	let store = db.open().await;
	let m = Module { name: "counted", version: 1, apply: counting };

	store.migrate(&[m]).await.unwrap();
	store.migrate(&[m]).await.unwrap();

	assert_eq!(RUNS.load(Ordering::SeqCst), 1);
}

fn dupe(conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { ddl(conn, "CREATE TABLE dupe (id BIGINT PRIMARY KEY)").await })
}

#[tokio::test]
async fn a_duplicate_module_name_is_refused_rather_than_silently_skipped() {
	let db = test_db!();
	let store = db.open().await;
	let m = Module { name: "dupe", version: 1, apply: dupe };

	let err = store.migrate(&[m, m]).await.unwrap_err().to_string();
	assert!(err.contains("dupe"), "the error must name the module: {err}");
	assert!(!has_table(&store, "dupe").await, "neither pass may have run its DDL");
}

fn noop(_conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { Ok(()) })
}

#[tokio::test]
async fn a_database_from_a_newer_build_is_refused() {
	let db = test_db!();
	let store = db.open().await;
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

/// A deferred FK, so the violation surfaces at the runner's commit rather than at the `INSERT`.
fn dangling(conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move {
		ddl(
			conn,
			"CREATE TABLE parent (id BIGINT PRIMARY KEY);
			 CREATE TABLE child (id BIGINT PRIMARY KEY,
			     parent_id BIGINT REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
			 INSERT INTO child (id, parent_id) VALUES (1, 404);",
		)
		.await
	})
}

#[tokio::test]
async fn a_dangling_foreign_key_rolls_the_whole_migration_back() {
	let db = test_db!();
	let store = db.open().await;

	let err = store
		.migrate(&[Module { name: "fk", version: 1, apply: dangling }])
		.await
		.unwrap_err()
		.to_string();
	assert!(err.contains("child"), "the error must name the offending table: {err}");
	assert!(!has_table(&store, "child").await, "the transaction must have rolled back");
	assert!(!has_table(&store, "schema_version").await);
}

fn first(conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { ddl(conn, "CREATE TABLE ordered_first (id BIGINT PRIMARY KEY)").await })
}

/// Legal only if `first` already ran in the same transaction.
fn second(conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(
		async move { ddl(conn, "CREATE VIEW ordered_view AS SELECT id FROM ordered_first").await },
	)
}

fn boom(_conn: &mut PgConnection, _from: i64) -> Fut<'_> {
	Box::pin(async move { Err(mintworks_core::error::Error::internal("boom")) })
}

#[tokio::test]
async fn modules_apply_in_list_order_inside_one_transaction() {
	let db = test_db!();
	let store = db.open().await;

	store
		.migrate(&[
			Module { name: "first", version: 1, apply: first },
			Module { name: "second", version: 1, apply: second },
		])
		.await
		.unwrap();
	assert!(has_table(&store, "ordered_first").await);

	let rollback_db = test_db!();
	let rollback = rollback_db.open().await;
	rollback
		.migrate(&[
			Module { name: "first", version: 1, apply: first },
			Module { name: "boom", version: 1, apply: boom },
		])
		.await
		.unwrap_err();
	assert!(
		!has_table(&rollback, "ordered_first").await,
		"a later module's failure must roll the earlier one back too"
	);
}

// vim: ts=4
