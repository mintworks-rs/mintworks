// SPDX-License-Identifier: MPL-2.0
//! The runtime's authorization surface, driven through a real axum router: the `.public()` /
//! gated split, the org boundary, `dispatch`'s argument shapes and the `E-APP-*` raise.
//!
//! An integration test, not an inline `mod tests`: the `#[cfg(test)]` build of a crate is a
//! distinct crate from the one `mintworks-store-sqlite` links against, so the store impls would
//! not unify (`E0599`). The adapter is therefore a dev-dependency, a cycle Cargo permits.
//!
//! The harness is a real file database in a temp dir, never `sqlite::memory:` — an in-memory
//! URL gives each connection its own database.
//!
//! `examples/*/app*/tests.rn` is a second layer, not a replacement: it runs through
//! `mintworks test`, which neither `cargo test --all` nor the pre-commit hook invokes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::{
	Router,
	body::Body,
	http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use mintworks_appdb_sqlite::SqliteAppDb;
use mintworks_auth::store::AuthStore;
use mintworks_core::{
	App, AppBuilder, app::RouterScopeExt, auth_mw::RouteGate, config::Config, store::CoreStore,
};
use mintworks_invoice::{routes as invoice_routes, store::InvoiceStore};
use mintworks_nav::{NavOp, NavStore, NavVerdict};
use mintworks_script::{IoProfile, ScriptApp, TxBody, TxHook};
use mintworks_store_sqlite::{FRAMEWORK, SqliteStore};
use serde_json::{Value as Json, json};
use tower::ServiceExt;

const ACCOUNT: &str = "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0A";
const ORG_A: &str = "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C";
const ORG_B: &str = "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D";

/// One bundle covering every case below. `main` only declares; nothing here computes.
const SRC: &str = r#"
pub async fn main(app) {
	app.get("/api/ping", ping).public().tier("public");
	app.get("/api/pub-file", pub_file).public().tier("public");
	app.get("/api/org-currencies", org_currencies);
	app.post("/api/echo", echo);
	app.post("/api/echo-small", echo).max_body(16);
	app.post("/api/upload", upload).raw().max_body(4 * 1024 * 1024);
	app.get("/api/upload/{uid}", download);
	app.post("/api/upload-pdf", upload_pdf).raw();
	app.post("/api/blob-from", blob_from);
	app.post("/api/budgets", budgets);
	app.post("/api/boom", boom);
	app.post("/api/boom-tx", boom_tx);
	app.post("/api/caught", caught);
	app.get("/api/sudo", sudo);
	app.get("/api/files", files);
	app.table("ledger", #{ cols: #{ uid: "TEXT PRIMARY KEY", total: "INTEGER NOT NULL" } });
	app.get("/api/ledger", ledger);
	app.get("/api/framework-table", framework_table);
	app.post("/api/crossing", crossing);
	app.post("/api/nested", nested);
	app.post("/api/settings-in-tx", settings_in_tx);
	app.post("/api/tx-rollback", tx_rollback);
	app.post("/api/ddl", ddl);
}

pub async fn ledger(ctx, req) {
	#{ items: db::query(ctx, "SELECT uid, total FROM ledger", []).await? }
}

pub async fn framework_table(ctx, req) {
	#{ items: db::query(ctx, "SELECT count(*) AS n FROM invoices", []).await? }
}

pub async fn crossing(ctx, req) {
	tx::run(ctx, async |ctx| {
		db::exec(ctx, "INSERT INTO ledger (uid, total) VALUES ('led_1', 700)", []).await?;
		invoice::set_org_currency(ctx, "EUR", #{ convert: false }).await?;
		Err(err::conflict("boom"))
	}).await
}

pub async fn settings_in_tx(ctx, req) {
	tx::run(ctx, async |ctx| {
		settings::set(ctx, "app.any", "x", #{}).await?;
		Ok(())
	}).await
}

pub async fn nested(ctx, req) {
	tx::run(ctx, async |ctx| {
		db::exec(ctx, "INSERT INTO ledger (uid, total) VALUES ('led_2', 700)", []).await?;
		tx::run(ctx, |ctx| { Err(err::conflict("boom")) }).await
	}).await
}

pub async fn tx_rollback(ctx, req) {
	tx::run(ctx, async |ctx| {
		db::exec(ctx, "INSERT INTO ledger (uid, total) VALUES ('led_3', 700)", []).await?;
		Err(err::conflict("boom"))
	}).await
}

pub async fn ddl(ctx, req) {
	db::exec(ctx, "DROP TABLE ledger", []).await
}

pub async fn files(ctx, req) {
	fs::write("note.txt", "hi").await?;
	#{
		roundTrip: fs::read("note.txt").await?,
		traversal: match fs::read("../../etc/passwd").await { Ok(_) => "read", Err(_) => "refused" },
		absolute: match fs::read("/etc/passwd").await { Ok(_) => "read", Err(_) => "refused" },
		exists: match fs::exists("../../etc/passwd").await { Ok(_) => "read", Err(_) => "refused" },
	}
}

pub async fn ping(ctx, req) {
	#{ ok: true, actor: ctx.actor() }
}

pub async fn org_currencies(ctx, req) {
	#{ items: invoice::org_currencies(ctx).await? }
}

pub async fn echo(ctx, req) {
	#{ body: req.body, q: req.query, method: req.method, actor: ctx.actor() }
}

pub async fn upload(ctx, req) {
	let early = blob::put(ctx, req.body, #{ org: "org_00000000000000000000000000", mime: "x/y" })
		.await
		.is_err();
	let bad_cache = cache::put(ctx, "k", req.body, #{ mime: "" }).await.is_err();
	let uid = blob::put(ctx, req.body, #{ org: req.query.org, mime: "application/octet-stream" })
		.await?;
	let again = match blob::put(ctx, req.body, #{ org: req.query.org, mime: "x/y" }).await {
		Ok(_) => "stored",
		Err(_) => "refused",
	};
	let meta = blob::meta(ctx, uid).await?;
	log::warn("upload: stored");
	#{ uid: uid, again: again, early: early, badCache: bad_cache, meta: meta }
}

pub async fn blob_from(ctx, req) {
	let up = http::stream(#{ url: req.body.url }).await?;
	#{ uid: blob::put(ctx, up, #{ org: req.body.org, mime: "application/octet-stream" }).await? }
}

pub async fn budgets(ctx, req) {
	spend::set_budgets(sys::escalate(ctx)?, "s", [#{ window: "day", cap: 10 }, #{ window: 60, cap: 5 }]).await?;
	let refused = spend::set_budgets(sys::escalate(ctx)?, "s", [#{ window: "fortnight", cap: 1 }]).await.is_err();
	let ensured = spend::ensure_budgets(sys::escalate(ctx)?, "s", [#{ window: 60, cap: 5 }, #{ window: "day", cap: 10 }]).await?;
	let same = spend::ensure_budgets(ctx, "s", [#{ window: "day", cap: 10 }, #{ window: 60, cap: 5 }]).await.is_ok();
	let changed = spend::ensure_budgets(ctx, "s", [#{ window: 60, cap: 6 }]).await.is_err();
	spend::record(ctx, #{ provider: "p", step: "t", subject: "s", costMicroEur: 5 }).await?;
	let summary = spend::summarize(spend::windows(ctx, "s").await?)?;
	#{
		windows: spend::windows(ctx, "s").await?,
		refused: refused,
		ensured: ensured.len(),
		same: same,
		changed: changed,
		summary: summary,
	}
}

pub async fn upload_pdf(ctx, req) {
	blob::put(ctx, req.body, #{ org: req.query.org, mime: "application/pdf", sniff: true }).await?;
	#{}
}

pub async fn download(ctx, req) {
	resp::stream(blob::open(ctx, req.path.uid).await?, #{ cache_control: "max-age=60" })
}

pub async fn pub_file(ctx, req) {
	fs::write("pub.txt", "hi").await?;
	resp::stream(fs::open("pub.txt").await?, #{ cache_control: "public, max-age=60" })
}

pub async fn sudo(ctx, req) {
	#{ actor: sys::escalate(ctx)?.actor() }
}

pub async fn boom(ctx, req) {
	Err(err::app(418, "E-APP-TEAPOT", "no coffee here"))
}

pub async fn caught(ctx, req) {
	let app = match boom(ctx, req).await {
		Err(e) => #{ code: e.code(), status: e.status() },
		Ok(_) => #{},
	};
	let nf = err::not_found();
	let core = #{ code: nf.code(), status: nf.status() };
	let v = err::validation("E-APP-EMAIL", "bad email", #{ field: "email" });
	let field = #{ code: v.code(), status: v.status(), field: v.field() };
	#{ app: app, core: core, field: field }
}

pub async fn boom_tx(ctx, req) {
	tx::run(ctx, |ctx| {
		Err(err::app(418, "E-APP-TEAPOT", "no coffee here"))
	}).await
}
"#;

struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir = std::env::temp_dir()
			.join(format!("mintworks-script-test-{}-{name}", std::process::id()));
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

/// The `TmpDb` comes back too: dropping it deletes the database, so the caller has to hold it
/// for the length of the test.
async fn serve(name: &str, gate: RouteGate, consented: bool) -> (TmpDb, App, Router, SqliteStore) {
	serve_src(name, gate, consented, SRC, false).await
}

async fn serve_src(
	name: &str,
	gate: RouteGate,
	consented: bool,
	src: &str,
	suite: bool,
) -> (TmpDb, App, Router, SqliteStore) {
	let (db, builder, store) = install(name, gate, consented, src, suite).await;
	let (app, router) = builder.unwrap().into_service().await.unwrap();
	(db, app, router, store)
}

async fn install(
	name: &str,
	gate: RouteGate,
	consented: bool,
	src: &str,
	suite: bool,
) -> (TmpDb, mintworks_core::ClResult<AppBuilder>, SqliteStore) {
	let db = TmpDb::new(name);
	let store = SqliteStore::open(&db.config()).await.unwrap();
	store.migrate(&[FRAMEWORK]).await.unwrap();
	seed(&store, consented).await;
	let builder = build(&db, &store, gate, src, suite).await;
	(db, builder, store)
}

/// The app over an existing database: what a second boot of the same deployment builds.
/// Flagged like `llm.profile.`, which this harness does not register (`mintworks-llm` is `ai`-only).
static TEST_SETTINGS: &[mintworks_core::settings::SettingDef] = &[
	mintworks_core::settings::SettingDef::text("test.profile.", "", "A script-writable family.")
		.family()
		.script_writable()
		.operator_only(),
];

async fn build(
	db: &TmpDb,
	store: &SqliteStore,
	gate: RouteGate,
	src: &str,
	suite: bool,
) -> mintworks_core::ClResult<AppBuilder> {
	// The invoice bundles by hand, not `mintworks_invoice::install`: that seeds the MNB rate
	// fetch, and with workers on it would reach mnb.hu from a test.
	let builder = mintworks_auth::install(AppBuilder::new(), ())
		.config(db.config())
		.store(Arc::new(store.clone()) as Arc<dyn CoreStore>)
		.settings(mintworks_core::blob::SETTINGS)
		.settings(mintworks_invoice::SETTINGS)
		.settings(TEST_SETTINGS)
		.bundle("invoice.org_read", |g| invoice_routes::org_read(g).scope("invoice"))
		.bundle("invoice.org_manage", |g| invoice_routes::org_manage(g).scope("invoice"))
		.bundle("invoice.org_seller", |g| invoice_routes::org_seller(g).into())
		.bundle("invoice.public", |_| invoice_routes::public().scope("invoice"))
		.extension(Arc::new(store.clone()) as Arc<dyn AuthStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn InvoiceStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn NavStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn mintworks_entitle::EntitleStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn mintworks_plans::PlanStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn mintworks_core::refs::RefStore>)
		.extension(Arc::new(store.clone()) as Arc<dyn mintworks_spend::SpendStore>);
	let builder = mintworks_spend::install(builder, ());

	let script = ScriptApp::new(vec![("t.rn".to_owned(), src.to_owned())], db.0.clone())
		.gate(gate)
		.tx_hook(Arc::new(TestTxHook(store.clone())))
		.app_db(Arc::new(SqliteAppDb::new(db.0.join("app.db"))))
		.modules(vec![nap_module])
		// The wiremock upstreams `blob_from` reads listen on loopback.
		.io(IoProfile { http_hosts: vec!["127.0.0.1".into()], ..IoProfile::app(db.0.clone()) });

	if suite {
		let root = db.0.clone();
		script.install_tests(builder, |b, _| Ok(b), None, root).await.map(|(b, _)| b)
	} else {
		script.install(builder, |b, _| Ok(b)).await
	}
}

/// `tx::run`'s core-DB hook, the same shape `bin/mintworks/src/app.rs` registers: the raise inside a
/// block only reaches the wire once the hook has rolled back and handed the error on.
struct TestTxHook(SqliteStore);

#[async_trait::async_trait(?Send)]
impl TxHook for TestTxHook {
	async fn run(&self, _app: &App, body: TxBody<'_>) -> mintworks_core::ClResult<Json> {
		let tx = self.0.write_tx().await?;
		match SqliteStore::scope_writes(&tx, body).await {
			Ok(v) => {
				tx.commit().await?;
				Ok(v)
			}
			Err(e) => {
				let _ = tx.rollback().await;
				Err(e)
			}
		}
	}
}

/// An `ACTIVE` account, two orgs it owns, and — when `consented` — the gating documents plus
/// its acceptance of them. `consents_required` fails **closed**, so a run with no legal row at
/// all is exactly the "owes a consent" case the gate exists for.
async fn seed(store: &SqliteStore, consented: bool) {
	let pool = store.write_pool();
	sqlx::query(
		"INSERT INTO accounts (id, uid, email, status, created_at)
		 VALUES (1, ?, 'test@example.test', 'ACTIVE', 0)",
	)
	.bind(ACCOUNT)
	.execute(pool)
	.await
	.unwrap();
	for org in [ORG_A, ORG_B] {
		sqlx::query(
			"INSERT INTO orgs (uid, parent_id, kind, name, owner_account_id, created_at)
			 VALUES (?, (SELECT id FROM orgs WHERE kind = 'ROOT'), 'SHARED', 'T', 1, 0)",
		)
		.bind(org)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
			 VALUES ((SELECT id FROM orgs WHERE uid = ?), 1, 'OWNER', 0, 0)",
		)
		.bind(org)
		.execute(pool)
		.await
		.unwrap();
	}
	if !consented {
		return;
	}
	for kind in ["TOS", "PRIVACY"] {
		sqlx::query(
			"INSERT INTO legal_docs
			   (kind, locale, version, title, body, sha256, effective_from, created_at)
			 VALUES (?, 'en', 'v1', 't', 'b', 'deadbeef', 0, 0)",
		)
		.bind(kind)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO consents
			   (account_id, kind, legal_doc_id, doc_version, doc_sha256, granted, at)
			 SELECT 1, kind, id, version, sha256, 1, 0 FROM legal_docs WHERE kind = ?",
		)
		.bind(kind)
		.execute(pool)
		.await
		.unwrap();
	}
}

/// A real access token for the seeded account, minted against the app's own signing key — the
/// middleware verifies it exactly as it verifies a browser's.
async fn token(app: &App, org: &str) -> String {
	token_with(app, org, Some(mintworks_core::types::Timestamp::now().0), None).await
}

/// [`token`] with its `auth_at` and `imp` claims chosen: a stale or an impersonation token.
async fn token_with(app: &App, org: &str, auth_at: Option<i64>, imp: Option<&str>) -> String {
	let key = app
		.secrets
		.get_or_create(mintworks_core::auth_mw::JWT_SECRET_KEY, 32)
		.await
		.unwrap();
	let claims = mintworks_core::auth_mw::Claims {
		sub: ACCOUNT.to_owned(),
		org: Some(org.to_owned()),
		rol: Some("OWNER".to_owned()),
		opr: false,
		ep: 0,
		auth_at,
		ses: None,
		imp: imp.map(str::to_owned),
		typ: None,
		iat: 0,
		exp: i64::from(u32::MAX),
	};
	jsonwebtoken::encode(
		&jsonwebtoken::Header::default(),
		&claims,
		&jsonwebtoken::EncodingKey::from_secret(&key).unwrap(),
	)
	.unwrap()
}

async fn call(
	router: &Router,
	method: &str,
	path: &str,
	tok: Option<&str>,
	body: Option<&str>,
) -> (StatusCode, Json) {
	let mut req = Request::builder().method(method).uri(path);
	if let Some(t) = tok {
		req = req.header("authorization", format!("Bearer {t}"));
	}
	let req = match body {
		Some(b) => req
			.header("content-type", "application/json")
			.body(Body::from(b.to_owned()))
			.unwrap(),
		None => req.body(Body::empty()).unwrap(),
	};
	send(router, req).await
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, Json) {
	let res = router.clone().oneshot(req).await.unwrap();
	let status = res.status();
	let bytes = res.into_body().collect().await.unwrap().to_bytes();
	let json = if bytes.is_empty() { Json::Null } else { serde_json::from_slice(&bytes).unwrap() };
	(status, json)
}

/// `nap::nap(ms)`: the only way to make a script await for a set time.
#[rune::function]
async fn nap(ms: u64) {
	tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

fn nap_module() -> Result<rune::Module, rune::ContextError> {
	let mut m = rune::Module::with_item(["nap"])?;
	m.function_meta(nap)?;
	Ok(m)
}

fn err_code(json: &Json) -> &str {
	json.pointer("/error/errCode").and_then(Json::as_str).unwrap_or("")
}

#[tokio::test]
async fn a_public_route_needs_no_token_and_a_gated_one_does() {
	let (_db, app, router, _store) =
		serve("public-split", mintworks_auth::routes::consent_gate(), true).await;

	let (status, body) = call(&router, "GET", "/api/ping", None, None).await;
	assert_eq!(status, StatusCode::OK);
	// `.public()` drops the auth layer, so `dispatch` mints `Ctx::public("script")`.
	assert_eq!(body["actor"], "public");

	let (status, body) = call(&router, "POST", "/api/echo", None, Some("{}")).await;
	assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/echo", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(body["actor"], "user");

	// `sys::escalate` is the one privilege escalation a script has, and the kind is the only
	// thing `ctx.actor()` hands out — no org_id, no account_id.
	let (status, body) = call(&router, "GET", "/api/sudo", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["actor"], "system");
}

/// `ctx.require_step_up()` is the step-up a route owes before `sys::escalate`, which a `System`
/// ctx would otherwise pass unchecked; `ctx.impersonated()` survives the escalation.
#[tokio::test]
async fn require_step_up_refuses_stale_and_impersonation_tokens_before_escalating() {
	const CTX_SRC: &str = r#"
pub async fn main(app) {
	app.get("/api/who", who).auth("optional").tier("public");
	app.post("/api/guarded", guarded);
}

pub async fn who(ctx, req) {
	#{ actor: ctx.actor(), impersonated: ctx.impersonated() }
}

pub async fn guarded(ctx, req) {
	ctx.require_step_up().await?;
	let sys = sys::escalate(ctx)?;
	#{ actor: sys.actor(), impersonated: sys.impersonated() }
}
"#;
	let (_db, app, router, _store) =
		serve_src("ctx-stepup", mintworks_auth::routes::consent_gate(), true, CTX_SRC, false).await;

	let (status, body) = call(&router, "GET", "/api/who", None, None).await;
	assert_eq!((status, body["actor"].as_str()), (StatusCode::OK, Some("public")), "{body}");
	assert_eq!(body["impersonated"], false);

	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/guarded", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		(body["actor"].as_str(), &body["impersonated"]),
		(Some("system"), &Json::Bool(false))
	);

	let stale = Some(mintworks_core::types::Timestamp::now().0 - 24 * 3600);
	let tok = token_with(&app, ORG_A, stale, None).await;
	let (status, body) = call(&router, "POST", "/api/guarded", Some(&tok), None).await;
	assert_eq!((status, err_code(&body)), (StatusCode::UNAUTHORIZED, "E-AUTH-STEPUP"), "{body}");

	let tok = token_with(&app, ORG_A, None, Some(ACCOUNT)).await;
	let (status, body) = call(&router, "GET", "/api/who", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!((body["actor"].as_str(), &body["impersonated"]), (Some("user"), &Json::Bool(true)));
	let (status, body) = call(&router, "POST", "/api/guarded", Some(&tok), None).await;
	assert_eq!(
		(status, err_code(&body)),
		(StatusCode::FORBIDDEN, "E-AUTH-STEPUP-IMPOSSIBLE"),
		"{body}"
	);
}

/// `put_seller` is framework-only: `on_init` may call it, a request handler may not — not even
/// after `sys::escalate`, which is `Actor::System` confined to its own org.
#[tokio::test]
async fn escalating_does_not_satisfy_put_seller_but_on_init_does() {
	const GRANT: &str = r#"
pub async fn main(app) {
	app.on_init(init);
	app.get("/api/grant", grant);
}

pub async fn init(ctx) {
	invoice::put_seller(ctx, #{ seriesCode: "TST", navBaseUrl: "" }).await?;
}

pub async fn grant(ctx, req) {
	invoice::put_seller(sys::escalate(ctx)?, #{ seriesCode: "EVL", navBaseUrl: "" }).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, store) =
		serve_src("init-only", mintworks_auth::routes::consent_gate(), true, GRANT, false).await;
	let series: Vec<String> = sqlx::query_scalar("SELECT series_code FROM sellers")
		.fetch_all(store.read_pool())
		.await
		.unwrap();
	assert_eq!(series, ["TST"], "on_init did not mint the seller");

	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/grant", Some(&tok), None).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN");
}

/// The plain System ctx `on_init` gets passes `require_framework`: `delete_org` reaches the store's
/// own refusal rather than `E-AUTH-FORBIDDEN`, and `erase_account` anonymizes.
#[tokio::test]
async fn delete_org_and_erase_account_run_from_on_init() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.on_init(init);
}

pub async fn init(ctx) {
	match auth::delete_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await {
		Err(e) if e.code() == "E-AUTH-ORG-NOT-EMPTY" => {}
		Err(e) => return Err(e),
		Ok(_) => return Err(err::app(500, "E-APP-DELETED", "an org with a member was deleted")),
	}
	let erased = auth::erase_account(ctx, "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E").await?;
	if erased.status != "ANONYMIZED" {
		return Err(err::app(500, "E-APP-STATUS", "not anonymized"));
	}
}
"#;
	let (_db, builder, store) =
		install("system-erase", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	sqlx::query(
		"INSERT INTO accounts (id, uid, email, status, created_at)
		 VALUES (2, 'acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E', 'member@example.test', 'ACTIVE', 0);
		 INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES ((SELECT id FROM orgs WHERE uid = 'org_01JCZ5X8K9N7QW3M6R2T4V8Y0D'), 2, 'MEMBER', 0, 0)",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let _ = builder.unwrap().into_service().await.unwrap();
	let status: String = sqlx::query_scalar("SELECT status FROM accounts WHERE id = 2")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(status, "ANONYMIZED");
	let orgs: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM orgs WHERE uid = 'org_01JCZ5X8K9N7QW3M6R2T4V8Y0D'",
	)
	.fetch_one(store.read_pool())
	.await
	.unwrap();
	assert_eq!(orgs, 1, "the org survived the refused delete");
}

/// `put_seller` refuses the retired `navLogin` key, and a boot refresh keeps the login already on
/// the row — an org's, stored by `set_credentials`, which a reseed used to wipe.
#[tokio::test]
async fn put_seller_refuses_nav_login_and_keeps_the_stored_one() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.on_init(init);
}

pub async fn init(ctx) {
	if invoice::put_seller(ctx, #{ seriesCode: "OLD", navLogin: "techuser" }).await.is_ok() {
		return Err(err::app(500, "E-APP-NAVLOGIN", "navLogin was accepted"));
	}
	invoice::put_seller(ctx, #{ seriesCode: "NEW", navBaseUrl: "" }).await?;
}
"#;
	let (_db, builder, store) =
		install("put-seller", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	sqlx::query(
		"INSERT INTO sellers (id, uid, org_id, nav_base_url, nav_login, series_code, created_at)
		 SELECT id, 'sel_01JCZ5X8K9N7QW3M6R2T4V8Y0C', id, '', 'stored1', 'TST', 0
		 FROM orgs WHERE kind = 'ROOT'",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let _ = builder.unwrap().into_service().await.unwrap();
	let (series, login): (String, Option<String>) =
		sqlx::query_as("SELECT series_code, nav_login FROM sellers")
			.fetch_one(store.read_pool())
			.await
			.unwrap();
	assert_eq!(series, "NEW", "the refresh did not run");
	assert_eq!(login.as_deref(), Some("stored1"), "the refresh dropped the stored login");
}

/// `sys::in_org` moves an init or job handler's system ctx into another org, and `sys::orgs`
/// lists exactly the active seeded orgs to it; a request handler may switch only into an org
/// it is a member of, and never escalated, and may not list orgs. Declared `app.every`/`app.next`
/// kinds are seeded at boot — which is also the only thing that ever runs `ORG_GRANT` here.
#[tokio::test]
async fn in_org_serves_init_jobs_and_members_and_periodic_kinds_are_seeded() {
	const IN_ORG: &str = r#"
pub async fn main(app) {
	app.on_init(init);
	app.every("ORG_GRANT", 3600, grant);
	app.next("ORG_CHAIN", chain);
	app.get("/api/jump", jump);
	app.get("/api/jump-escalated", jump_escalated);
	app.get("/api/orgs", list_orgs);
}

pub async fn init(ctx) {
	let orgs = sys::orgs(ctx).await?;
	if orgs.len() != 2 || orgs[0] != "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C"
		|| orgs[1] != "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D" {
		return Err(err::app(500, "E-APP-ORGS", "sys::orgs is not [ORG_A, ORG_B]"));
	}
	if sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0Z").await.is_ok() {
		return Err(err::app(500, "E-APP-LEAK", "an unknown org resolved"));
	}
	let octx = sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C").await?;
	if auth::members(octx).await?.len() == 0 {
		return Err(err::app(500, "E-APP-MEMBERS", "auth::members is empty under sys::in_org"));
	}
	if auth::org(octx).await?.uid != "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C" {
		return Err(err::app(500, "E-APP-ORG", "auth::org is not the in_org org"));
	}
	invoice::put_seller(octx, #{ seriesCode: "INI", navBaseUrl: "" }).await?;
}

pub async fn grant(ctx, payload) {
	let octx = sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	invoice::put_seller(octx, #{ seriesCode: "JOB", navBaseUrl: "" }).await?;
}

pub async fn chain(ctx, payload) {
	4102444800
}

pub async fn jump(ctx, req) {
	sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	#{ ok: true }
}

pub async fn jump_escalated(ctx, req) {
	sys::in_org(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	#{ ok: true }
}

pub async fn list_orgs(ctx, req) {
	sys::orgs(ctx).await?;
	#{ ok: true }
}
"#;
	let (_db, builder, store) =
		install("in-org", mintworks_auth::routes::consent_gate(), true, IN_ORG, false).await;
	// Before boot, so `init`'s `sys::orgs` must leave a suspended org out.
	sqlx::query(
		"INSERT INTO orgs (uid, parent_id, kind, name, owner_account_id, status, created_at)
		 VALUES ('org_01JCZ5X8K9N7QW3M6R2T4V8Y0S', (SELECT id FROM orgs WHERE kind = 'ROOT'),
		         'SHARED', 'S', 1, 'SUSPENDED', 0)",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let (app, router) = builder.unwrap().into_service().await.unwrap();
	let org_of = |series: &'static str| {
		let store = store.clone();
		async move {
			sqlx::query_scalar::<_, String>(
				"SELECT o.uid FROM sellers s JOIN orgs o ON o.id = s.org_id WHERE s.series_code = ?",
			)
			.bind(series)
			.fetch_optional(store.read_pool())
			.await
			.unwrap()
		}
	};
	assert_eq!(org_of("INI").await.as_deref(), Some(ORG_A), "on_init did not act in ORG_A");

	// Nothing enqueues `ORG_GRANT` but the boot-time seed; the default workers run it.
	let mut job_org = None;
	for _ in 0..100 {
		job_org = org_of("JOB").await;
		if job_org.is_some() {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	assert_eq!(job_org.as_deref(), Some(ORG_B), "the seeded ORG_GRANT never acted in ORG_B");
	assert!(store.job_has_live("ORG_GRANT", None).await.unwrap());
	assert!(store.job_has_live("ORG_CHAIN", None).await.unwrap(), "app.next was not seeded");

	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/jump", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "a member's switch: {body}");
	for path in ["/api/jump-escalated", "/api/orgs"] {
		let (status, body) = call(&router, "GET", path, Some(&tok), None).await;
		assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
		assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN", "{path}");
	}
}

/// `sys::in_org` resolves its org through `Auth`: a suspended one is `E-CORE-NOTFOUND`, not
/// `E-AUTH-SUSPENDED`, the same as an unknown one.
#[tokio::test]
async fn in_org_a_suspended_org_is_not_found() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.on_init(init);
}

pub async fn init(ctx) {
	match sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0S").await {
		Err(e) if e.code() == "E-CORE-NOTFOUND" => {}
		Err(e) => return Err(err::app(500, "E-APP-LEAK", `in_org: ${e.code()}`)),
		Ok(_) => return Err(err::app(500, "E-APP-LEAK", "in_org entered a suspended org")),
	}
}
"#;
	let (_db, builder, store) =
		install("has-in-suspended", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	sqlx::query(
		"INSERT INTO orgs (uid, parent_id, kind, name, owner_account_id, status, created_at)
		 VALUES ('org_01JCZ5X8K9N7QW3M6R2T4V8Y0S', (SELECT id FROM orgs WHERE kind = 'ROOT'),
		         'SHARED', 'S', 1, 'SUSPENDED', 0)",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let _ = builder.unwrap().into_service().await.unwrap();
}

/// `jobs` has no org column, so a job id from a request would read across orgs: an init or job
/// handler may ask, under `sys::in_org` too, and a request handler may not, escalated or not.
#[tokio::test]
async fn jobs_status_serves_init_and_jobs_never_a_request() {
	const STATUS: &str = r#"
pub async fn main(app) {
	app.on_init(init);
	app.job("LATER", later);
	app.get("/api/status", status);
	app.get("/api/status-escalated", status_escalated);
}

pub async fn init(ctx) {
	let id = jobs::enqueue(ctx, "LATER", #{}, #{ run_at: 4102444800 }).await?.unwrap();
	let octx = sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C").await?;
	if jobs::status(ctx, id).await? != "PENDING" || jobs::status(octx, id).await? != "PENDING" {
		return Err(err::app(500, "E-APP-STATUS", "jobs::status did not answer"));
	}
}

pub async fn later(ctx, payload) {}

pub async fn status(ctx, req) {
	jobs::status(ctx, 1).await?;
	#{ ok: true }
}

pub async fn status_escalated(ctx, req) {
	jobs::status(sys::escalate(ctx)?, 1).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, _store) =
		serve_src("jobs-status", mintworks_auth::routes::consent_gate(), true, STATUS, false).await;
	let tok = token(&app, ORG_A).await;
	for path in ["/api/status", "/api/status-escalated"] {
		let (status, body) = call(&router, "GET", path, Some(&tok), None).await;
		assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
		assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN", "{path}");
	}
}

/// A job enqueued from a request runs escalated but confined to the enqueuer's org, so its
/// handler cannot `sys::in_org` elsewhere; an anonymous request has no org to confine it to.
#[tokio::test]
async fn a_request_enqueued_job_runs_confined_and_an_anonymous_enqueue_is_forbidden() {
	const CONFINE: &str = r#"
pub async fn main(app) {
	app.table("marks", #{ cols: #{ outcome: "TEXT NOT NULL" } });
	app.job("CONFINED", confined);
	app.get("/api/enqueue", enqueue);
	app.get("/api/enqueue-public", enqueue).public().tier("public");
	app.get("/api/marks", marks);
}

pub async fn enqueue(ctx, req) {
	jobs::enqueue(ctx, "CONFINED", #{}, #{}).await?;
	#{ ok: true }
}

pub async fn marks(ctx, req) {
	#{ items: db::query(ctx, "SELECT outcome FROM marks", []).await? }
}

pub async fn confined(ctx, payload) {
	match sys::in_org(ctx, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await {
		Err(e) if e.code() == "E-AUTH-FORBIDDEN" => {
			db::exec(ctx, "INSERT INTO marks (outcome) VALUES ('CNF')", []).await?;
		}
		Err(e) => return Err(err::app(500, "E-APP-LEAK", `in_org: ${e.code()}`)),
		Ok(octx) => {
			db::exec(octx, "INSERT INTO marks (outcome) VALUES ('LEAK')", []).await?;
		}
	}
}
"#;
	let (_db, app, router, store) =
		serve_src("jobs-confined", mintworks_auth::routes::consent_gate(), true, CONFINE, false)
			.await;
	let (status, body) = call(&router, "GET", "/api/enqueue-public", None, None).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN");

	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/enqueue", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let confined: String = sqlx::query_scalar(
		"SELECT o.uid FROM jobs j JOIN orgs o ON o.id = j.confined_org_id WHERE j.kind = 'CONFINED'",
	)
	.fetch_one(store.read_pool())
	.await
	.unwrap();
	assert_eq!(confined, ORG_A, "the job row is not confined to ORG_A");

	// The default workers run it; the marker reads `CNF` only once `in_org` refused.
	let mut marks = serde_json::Value::Null;
	for _ in 0..100 {
		(_, marks) = call(&router, "GET", "/api/marks", Some(&tok), None).await;
		if marks["items"].as_array().is_some_and(|a| !a.is_empty()) {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	assert_eq!(marks["items"], json!([{ "outcome": "CNF" }]), "the confined job escaped ORG_A");
}

/// The runner seeds an `app.every` chain itself; a script-queued copy would carry a request's
/// payload into a chain that re-enqueues forever.
#[tokio::test]
async fn jobs_enqueue_refuses_a_periodic_kind() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.every("TICK", 3600, tick);
	app.get("/api/enqueue", enqueue);
}

pub async fn enqueue(ctx, req) {
	jobs::enqueue(ctx, "TICK", #{}, #{}).await?;
	#{ ok: true }
}

pub async fn tick(ctx, payload) {}
"#;
	let (_db, app, router, store) =
		serve_src("jobs-periodic", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/enqueue", Some(&tok), None).await;
	assert_eq!(
		(status, err_code(&body)),
		(StatusCode::INTERNAL_SERVER_ERROR, "E-SCRIPT-RUNTIME"),
		"{body}"
	);
	// Not a total: the boot-seeded chain runs and reschedules, so it holds one row or two.
	let confined: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM jobs WHERE kind = 'TICK' AND confined_org_id IS NOT NULL",
	)
	.fetch_one(store.read_pool())
	.await
	.unwrap();
	assert_eq!(confined, 0);
}

/// An impersonation session acts as its target: a job it queued would outlive the session.
#[tokio::test]
async fn jobs_enqueue_refuses_an_impersonation_session() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.job("WORK", work);
	app.get("/api/enqueue", enqueue);
}

pub async fn enqueue(ctx, req) {
	jobs::enqueue(ctx, "WORK", #{}, #{}).await?;
	#{ ok: true }
}

pub async fn work(ctx, payload) {}
"#;
	let (_db, app, router, store) =
		serve_src("jobs-impersonated", mintworks_auth::routes::consent_gate(), true, SRC, false)
			.await;
	let tok = token_with(&app, ORG_A, None, Some(ACCOUNT)).await;
	let (status, body) = call(&router, "GET", "/api/enqueue", Some(&tok), None).await;
	assert_eq!((status, err_code(&body)), (StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN"), "{body}");
	let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'WORK'")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(jobs, 0);
}

/// Runs one `CONFINED` job, set up by `seed` and confined to the org `org_sql` selects (bound to
/// `ORG_A`) for `on_behalf_of`, until it records an error: `(err_code, status)`. A seeded
/// `key_job` API key is recorded as the key that queued it.
async fn confined_job_outcome(
	name: &str,
	seed: &str,
	org_sql: &str,
	on_behalf_of: Option<&str>,
) -> (Option<String>, String) {
	const SRC: &str = r#"
pub async fn main(app) {
	app.job("CONFINED", confined);
}

pub async fn confined(ctx, payload) {}
"#;
	let (_db, _app, _router, store) =
		serve_src(name, mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	let pool = store.write_pool();
	for stmt in seed.split(';').filter(|s| !s.trim().is_empty()) {
		sqlx::query(sqlx::AssertSqlSafe(
			stmt.replace("{ORG_A}", ORG_A).replace("{ACCOUNT}", ACCOUNT),
		))
		.execute(pool)
		.await
		.unwrap();
	}
	sqlx::query(sqlx::AssertSqlSafe(format!(
		"INSERT INTO jobs (kind, run_at, created_at, confined_org_id, on_behalf_of, via_key_id)
		 VALUES ('CONFINED', 0, 0, ({org_sql}), (SELECT id FROM accounts WHERE uid = ?),
		   (SELECT id FROM api_keys WHERE uid = 'key_job'))"
	)))
	.bind(ORG_A)
	.bind(on_behalf_of)
	.execute(pool)
	.await
	.unwrap();
	wait_job(store.read_pool(), "CONFINED").await
}

/// Polls the `kind` job until an attempt finished: `(err_code, status)`.
async fn wait_job(pool: &sqlx::SqlitePool, kind: &str) -> (Option<String>, String) {
	for _ in 0..100 {
		let row: Option<(Option<String>, String)> =
			sqlx::query_as("SELECT err_code, status FROM jobs WHERE kind = ?")
				.bind(kind)
				.fetch_optional(pool)
				.await
				.unwrap();
		if let Some(row) = row.filter(|r| r.0.is_some() || r.1 == "DONE") {
			return row;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	panic!("{kind} never finished an attempt");
}

/// The `key_job` API key on `{ORG_A}` for `{ACCOUNT}`.
const KEY_JOB: &str =
	"INSERT INTO api_keys (uid, org_id, account_id, name, prefix, key_hash, created_at)
	 SELECT 'key_job', o.id, a.id, 'k', 'jobjobjo', '', 0
	 FROM orgs o, accounts a WHERE o.uid = '{ORG_A}' AND a.uid = '{ACCOUNT}'";

/// The control for the gate below: a live org and a current member run the job.
#[tokio::test]
async fn a_confined_job_of_a_member_runs() {
	let (err, status) = confined_job_outcome(
		"jobs-member-runs",
		"",
		"SELECT id FROM orgs WHERE uid = ?",
		Some(ACCOUNT),
	)
	.await;
	assert_eq!((err, status.as_str()), (None, "DONE"));
}

/// A confined job of a suspended org fails at once: suspension is terminal for it.
#[tokio::test]
async fn a_confined_job_does_not_run_in_a_suspended_org() {
	let (err, status) = confined_job_outcome(
		"jobs-suspended",
		"UPDATE orgs SET status = 'SUSPENDED' WHERE uid = '{ORG_A}'",
		"SELECT id FROM orgs WHERE uid = ?",
		None,
	)
	.await;
	assert_eq!((err.as_deref(), status.as_str()), (Some("E-AUTH-FORBIDDEN"), "FAILED"));
}

/// The gate read only the org's own status: a child of a suspended parent ran its jobs.
#[tokio::test]
async fn a_confined_job_fails_under_a_suspended_ancestor() {
	let (err, status) = confined_job_outcome(
		"jobs-suspended-parent",
		"INSERT INTO orgs (uid, parent_id, kind, name, created_at)
		   VALUES ('org_child', (SELECT id FROM orgs WHERE uid = '{ORG_A}'), 'SHARED', 'Child', 0);
		 UPDATE orgs SET status = 'SUSPENDED' WHERE uid = '{ORG_A}'",
		"SELECT id FROM orgs WHERE uid = 'org_child' AND ? IS NOT NULL",
		None,
	)
	.await;
	assert_eq!((err.as_deref(), status.as_str()), (Some("E-AUTH-FORBIDDEN"), "FAILED"));
}

/// A gone org never comes back, so its job fails at once rather than spending its retries.
#[tokio::test]
async fn a_confined_job_of_a_gone_org_fails_terminally() {
	let (err, status) =
		confined_job_outcome("jobs-gone-org", "", "SELECT 999999 WHERE ? IS NOT NULL", None).await;
	assert_eq!((err.as_deref(), status.as_str()), (Some("E-AUTH-FORBIDDEN"), "FAILED"));
}

/// The job acts for its enqueuer: once they are no longer a member it must not run for them.
#[tokio::test]
async fn a_confined_job_of_a_removed_member_fails_without_running() {
	let (err, status) = confined_job_outcome(
		"jobs-removed-member",
		"DELETE FROM memberships WHERE account_id = (SELECT id FROM accounts WHERE uid = '{ACCOUNT}')",
		"SELECT id FROM orgs WHERE uid = ?",
		Some(ACCOUNT),
	)
	.await;
	assert_eq!((err.as_deref(), status.as_str()), (Some("E-AUTH-FORBIDDEN"), "FAILED"));
}

/// A job queued by an API key ran on after the key was revoked.
#[tokio::test]
async fn a_confined_job_of_a_revoked_key_fails_without_running() {
	for (name, revoke, want) in [
		("jobs-live-key", "", (None, "DONE")),
		(
			"jobs-revoked-key",
			"; UPDATE api_keys SET revoked_at = 1",
			(Some("E-AUTH-FORBIDDEN"), "FAILED"),
		),
		(
			"jobs-foreign-key",
			"; INSERT INTO orgs (uid, parent_id, kind, name, created_at)
			   VALUES ('org_other', (SELECT id FROM orgs WHERE kind = 'ROOT'), 'SHARED', 'O', 0);
			 UPDATE api_keys SET org_id = (SELECT id FROM orgs WHERE uid = 'org_other')",
			(Some("E-AUTH-FORBIDDEN"), "FAILED"),
		),
	] {
		let (err, status) = confined_job_outcome(
			name,
			&format!("{KEY_JOB}{revoke}"),
			"SELECT id FROM orgs WHERE uid = ?",
			Some(ACCOUNT),
		)
		.await;
		assert_eq!((err.as_deref(), status.as_str()), want, "{name}");
	}
}

/// A confined job's ctx carried no key, so a job it queued escaped the key's revocation.
#[tokio::test]
async fn a_job_queued_by_a_key_confined_job_dies_with_the_key() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.job("CONFINED", confined);
	app.job("SECOND", second);
}

pub async fn confined(ctx, payload) {
	jobs::enqueue(ctx, "SECOND", #{}, #{ run_at: 4102444800 }).await?;
}

pub async fn second(ctx, payload) {}
"#;
	let (_db, _app, _router, store) =
		serve_src("jobs-key-chain", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	let pool = store.write_pool();
	sqlx::query(sqlx::AssertSqlSafe(
		KEY_JOB.replace("{ORG_A}", ORG_A).replace("{ACCOUNT}", ACCOUNT),
	))
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO jobs (kind, run_at, created_at, confined_org_id, on_behalf_of, via_key_id)
		 VALUES ('CONFINED', 0, 0, (SELECT id FROM orgs WHERE uid = ?1),
		   (SELECT id FROM accounts WHERE uid = ?2), (SELECT id FROM api_keys WHERE uid = 'key_job'))",
	)
	.bind(ORG_A)
	.bind(ACCOUNT)
	.execute(pool)
	.await
	.unwrap();
	assert_eq!(wait_job(store.read_pool(), "CONFINED").await, (None, "DONE".to_owned()));
	sqlx::query(
		"UPDATE api_keys SET revoked_at = 1; UPDATE jobs SET run_at = 0 WHERE kind = 'SECOND'",
	)
	.execute(pool)
	.await
	.unwrap();
	let (err, st) = wait_job(store.read_pool(), "SECOND").await;
	assert_eq!((err.as_deref(), st.as_str()), (Some("E-AUTH-FORBIDDEN"), "FAILED"));
}

/// An optional route degrades to anonymous when the token's account is stale, rather than
/// answering an error the route never promised.
#[tokio::test]
async fn an_optional_route_treats_a_stale_epoch_token_as_anonymous() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.get("/api/who", who).auth("optional").tier("public");
}

pub async fn who(ctx, req) {
	#{ actor: ctx.actor() }
}
"#;
	let (_db, app, router, store) =
		serve_src("optional-stale", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	sqlx::query("UPDATE accounts SET token_epoch = 1 WHERE uid = ?")
		.bind(ACCOUNT)
		.execute(store.write_pool())
		.await
		.unwrap();
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/who", Some(&tok), None).await;
	assert_eq!((status, body["actor"].as_str()), (StatusCode::OK, Some("public")), "{body}");
}

/// An optional route drops a token that owes consent, but only under a gate: `RouteGate::none()`
/// publishes no documents, so nothing is owed and every user would otherwise turn anonymous.
#[tokio::test]
async fn an_optional_route_drops_unconsented_tokens_only_when_gated() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.get("/api/who", who).auth("optional").tier("public");
}

pub async fn who(ctx, req) {
	#{ actor: ctx.actor() }
}
"#;
	for (name, gate, want) in [
		("optional-gated", mintworks_auth::routes::consent_gate(), "public"),
		("optional-ungated", RouteGate::none(), "user"),
	] {
		let (_db, app, router, _store) = serve_src(name, gate, false, SRC, false).await;
		let tok = token(&app, ORG_A).await;
		let (status, body) = call(&router, "GET", "/api/who", Some(&tok), None).await;
		assert_eq!((status, body["actor"].as_str()), (StatusCode::OK, Some(want)), "{name} {body}");
	}
}

/// The deployment's NAV alerts are operator or boot-system only: an escalated request ctx is
/// `System` too, and must not reach them.
#[tokio::test]
async fn an_escalated_request_cannot_read_nav_alerts() {
	const ALERTS: &str = r#"
pub async fn main(app) {
	app.get("/api/alerts", alerts);
}

pub async fn alerts(ctx, req) {
	nav::alerts(sys::escalate(ctx)?).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, _store) =
		serve_src("nav-alerts", mintworks_auth::routes::consent_gate(), true, ALERTS, false).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/alerts", Some(&tok), None).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN");
}

/// `Plans` passes a `System` actor through `require_role`: an escalated ctx answers like an
/// admin of its own org, and cannot leave it through `sys::in_org`.
#[tokio::test]
async fn an_escalated_request_is_confined_to_its_own_org_in_plans() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.get("/api/activate", activate);
	app.get("/api/activate-other", activate_other);
}

pub async fn activate(ctx, req) {
	plans::activate(sys::escalate(ctx)?, "sub_01JCZ5X8K9N7QW3M6R2T4V8Y0F", None).await?;
	#{ ok: true }
}

pub async fn activate_other(ctx, req) {
	let other = sys::in_org(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	plans::activate(other, "sub_01JCZ5X8K9N7QW3M6R2T4V8Y0F", None).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, _store) =
		serve_src("plans-escalated", mintworks_auth::routes::consent_gate(), true, SRC, false)
			.await;
	let tok = token(&app, ORG_A).await;
	for (path, code) in [
		("/api/activate", "E-CORE-NOTFOUND"),
		("/api/activate-other", "E-AUTH-FORBIDDEN"),
	] {
		let (status, body) = call(&router, "GET", path, Some(&tok), None).await;
		assert_eq!(err_code(&body), code, "{path}: {status} {body}");
	}
}

/// An escalated ctx is `System` in its own org only: own-org reads answer, another org is
/// `E-CORE-NOTFOUND`, and account-role (operator) calls are `E-AUTH-FORBIDDEN`.
#[tokio::test]
async fn an_escalated_request_is_confined_to_its_own_org_in_the_auth_bindings() {
	const READS: &str = r#"
pub async fn main(app) {
	app.get("/api/members", members);
	app.get("/api/org-peers", org_peers);
	app.get("/api/org", org);
	app.get("/api/set-member-role", set_member_role);
	app.get("/api/create-invite-code", create_invite_code);
	app.get("/api/invite-codes", invite_codes);
	app.get("/api/set-account-role", set_account_role);
	app.get("/api/invite-account-role", invite_account_role);
	app.get("/api/accounts-with-role", accounts_with_role);
	app.get("/api/account-roles", account_roles);
	app.get("/api/accounts", accounts);
	app.get("/api/set-handle", set_handle);
	app.get("/api/account-lookup", account_lookup);
	app.get("/api/delete-org", delete_org);
	app.get("/api/erase-account", erase_account);
	app.entitlement("x", "feature");
	app.get("/api/entitle-has", entitle_has);
	app.get("/api/in-org-other", in_org_other);
}

pub async fn entitle_has(ctx, req) {
	entitle::has(sys::escalate(ctx)?, "x").await?;
	#{ ok: true }
}

pub async fn in_org_other(ctx, req) {
	entitle::has(sys::in_org(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?, "x").await?;
	#{ ok: true }
}

pub async fn account_lookup(ctx, req) {
	auth::account_lookup(sys::escalate(ctx)?, #{ uid: "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E" }).await?;
	#{ ok: true }
}

pub async fn delete_org(ctx, req) {
	auth::delete_org(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	#{ ok: true }
}

pub async fn erase_account(ctx, req) {
	auth::erase_account(sys::escalate(ctx)?, "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0A").await?;
	#{ ok: true }
}

pub async fn set_handle(ctx, req) {
	auth::set_handle(sys::escalate(ctx)?, "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E", "x").await?;
	#{ ok: true }
}

pub async fn set_member_role(ctx, req) {
	auth::set_member_role(sys::escalate(ctx)?, #{ org: "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D", account: "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E", appRole: "x" }).await?;
	#{ ok: true }
}

pub async fn create_invite_code(ctx, req) {
	auth::create_invite_code(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D", #{}).await?;
	#{ ok: true }
}

pub async fn invite_codes(ctx, req) {
	auth::invite_codes(sys::escalate(ctx)?, "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D").await?;
	#{ ok: true }
}

pub async fn set_account_role(ctx, req) {
	auth::set_account_role(sys::escalate(ctx)?, #{ account: "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E", role: "x", on: true }).await?;
	#{ ok: true }
}

pub async fn invite_account_role(ctx, req) {
	auth::invite_account_role(sys::escalate(ctx)?, #{ email: "x@e.st", role: "x" }).await?;
	#{ ok: true }
}

pub async fn accounts_with_role(ctx, req) {
	auth::accounts_with_role(sys::escalate(ctx)?, "x").await?;
	#{ ok: true }
}

pub async fn accounts(ctx, req) {
	auth::accounts(sys::escalate(ctx)?, []).await?;
	#{ ok: true }
}

pub async fn account_roles(ctx, req) {
	auth::account_roles(sys::escalate(ctx)?, "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E").await?;
	#{ ok: true }
}

pub async fn members(ctx, req) {
	auth::members(sys::escalate(ctx)?).await?;
	#{ ok: true }
}

pub async fn org_peers(ctx, req) {
	auth::org_peers(sys::escalate(ctx)?, #{ org: "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D", appRole: "x" }).await?;
	#{ ok: true }
}

pub async fn org(ctx, req) {
	auth::org(sys::escalate(ctx)?).await?;
	#{ ok: true }
}
"#;
	const OWN: Option<&str> = None;
	const OTHER: Option<&str> = Some("E-CORE-NOTFOUND");
	const OPERATOR: Option<&str> = Some("E-AUTH-FORBIDDEN");
	let (_db, app, router, _store) =
		serve_src("auth-reads", mintworks_auth::routes::consent_gate(), true, READS, false).await;
	let tok = token(&app, ORG_A).await;
	for (path, expect) in [
		("/api/members", OWN),
		("/api/entitle-has", OWN),
		("/api/in-org-other", OPERATOR),
		("/api/org", OWN),
		("/api/accounts", OWN),
		("/api/org-peers", OTHER),
		("/api/set-member-role", OTHER),
		("/api/create-invite-code", OTHER),
		("/api/invite-codes", OTHER),
		("/api/set-account-role", OPERATOR),
		("/api/invite-account-role", OPERATOR),
		("/api/accounts-with-role", OPERATOR),
		("/api/account-roles", OPERATOR),
		("/api/set-handle", OPERATOR),
		("/api/account-lookup", OPERATOR),
		("/api/delete-org", OPERATOR),
		("/api/erase-account", OPERATOR),
	] {
		let (status, body) = call(&router, "GET", path, Some(&tok), None).await;
		match expect {
			None => assert_eq!(status, StatusCode::OK, "{path}: {body}"),
			Some(code) => assert_eq!(err_code(&body), code, "{path}: {status} {body}"),
		}
	}
}

/// `seller_for_org` climbs to an ancestor, so an escalated org request would rewrite the
/// seller it inherits; the ancestor is another org, so it is `E-CORE-NOTFOUND`.
#[tokio::test]
async fn an_escalated_request_cannot_write_an_inherited_seller() {
	const WRITES: &str = r#"
pub async fn main(app) {
	app.get("/api/set-org-currency", set_org_currency);
	app.get("/api/seller-draft", seller_draft);
	app.get("/api/save-seller-draft", save_seller_draft);
	app.get("/api/publish-seller", publish_seller);
	app.get("/api/sync-seller", sync_seller);
}

pub async fn set_org_currency(ctx, req) {
	invoice::set_org_currency(sys::escalate(ctx)?, "EUR", #{ convert: false }).await?;
	#{ ok: true }
}

pub async fn seller_draft(ctx, req) {
	invoice::seller_draft(sys::escalate(ctx)?).await?;
	#{ ok: true }
}

pub async fn save_seller_draft(ctx, req) {
	invoice::save_seller_draft(sys::escalate(ctx)?, #{}).await?;
	#{ ok: true }
}

pub async fn publish_seller(ctx, req) {
	invoice::publish_seller(sys::escalate(ctx)?).await?;
	#{ ok: true }
}

pub async fn sync_seller(ctx, req) {
	invoice::sync_seller(sys::escalate(ctx)?, #{}).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, store) =
		serve_src("seller-writes", mintworks_auth::routes::consent_gate(), true, WRITES, false)
			.await;
	sqlx::query(
		"INSERT INTO sellers (id, uid, org_id, nav_base_url, series_code, created_at)
		 SELECT id, 'sel_01JCZ5X8K9N7QW3M6R2T4V8Y0C', id, '', 'TST', 0
		 FROM orgs WHERE kind = 'ROOT'",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let tok = token(&app, ORG_A).await;
	for path in [
		"/api/set-org-currency",
		"/api/seller-draft",
		"/api/save-seller-draft",
		"/api/publish-seller",
		"/api/sync-seller",
	] {
		let (status, body) = call(&router, "GET", path, Some(&tok), None).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
		assert_eq!(err_code(&body), "E-CORE-NOTFOUND", "{path}");
	}
}

/// A request handler attaches only its own org's blobs.
#[tokio::test]
async fn a_request_cannot_attach_another_orgs_blob() {
	const MAIL: &str = r#"
pub async fn main(app) {
	app.post("/api/mail", mail);
}

pub async fn mail(ctx, req) {
	let a = #{ sha256: req.body.sha, filename: "a.pdf", mime: "application/pdf" };
	email::send(ctx, #{ to: "x@example.test", template: "welcome", attachments: [a] }).await?;
	#{ ok: true }
}
"#;
	let (_db, app, router, store) =
		serve_src("mail-blob", mintworks_auth::routes::consent_gate(), true, MAIL, false).await;
	sqlx::query(
		"INSERT INTO blobs (uid, org_id, sha256, mime, size, created_at, unref_at)
		 VALUES ('blb_01JCZ5X8K9N7QW3M6R2T4V8Y0F', (SELECT id FROM orgs WHERE uid = ?), 'b0b',
		         'application/pdf', 1, 0, 0)",
	)
	.bind(ORG_B)
	.execute(store.write_pool())
	.await
	.unwrap();

	let tok = token(&app, ORG_A).await;
	let (status, body) =
		call(&router, "POST", "/api/mail", Some(&tok), Some(r#"{"sha":"b0b"}"#)).await;
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
	assert_eq!(err_code(&body), "E-CORE-NOTFOUND");
}

/// The invoice and NAV bindings over org A's seller, for the tests below.
const BILLING: &str = r#"
pub async fn main(app) {
	app.mount("invoice.org_read");
	app.mount("invoice.org_seller");
	app.mount("invoice.public");
	app.post("/api/app/vies", vies);
	app.post("/api/app/vies-public", vies).public().tier("public");
	app.post("/api/retry/{uid}", retry);
	app.post("/api/retry-escalated/{uid}", retry_escalated);
	app.get("/api/filing-escalated/{uid}", filing_escalated);
	app.get("/api/parties", parties);
	app.post("/api/org-currency", org_currency);
	app.get("/api/document/{uid}", document);
	app.post("/api/link/{uid}", link);
	app.post("/api/link-escalated/{uid}", link_escalated);
	app.post("/api/cc", cc);
}

pub async fn vies(ctx, req) {
	invoice::vies(ctx, req.body.id).await?
}

pub async fn retry(ctx, req) {
	nav::retry(ctx, req.path.uid).await?
}

pub async fn retry_escalated(ctx, req) {
	nav::retry(sys::escalate(ctx)?, req.path.uid).await?
}

pub async fn filing_escalated(ctx, req) {
	nav::filing(sys::escalate(ctx)?, req.path.uid).await?
}

pub async fn parties(ctx, req) {
	invoice::list_parties_page(ctx, #{ q: "Vevo", limit: 10 }).await?
}

pub async fn org_currency(ctx, req) {
	invoice::set_org_currency(ctx, "EUR", #{ convert: true, feeBp: 200 }).await?;
	invoice::set_org_currency(ctx, "EUR", #{ convert: false }).await?
}

pub async fn document(ctx, req) {
	invoice::document(ctx, req.path.uid).await?
}

pub async fn link(ctx, req) {
	#{ url: invoice::download_link(ctx, req.path.uid).await? }
}

pub async fn link_escalated(ctx, req) {
	#{ url: invoice::download_link(sys::escalate(ctx)?, req.path.uid).await? }
}

pub async fn cc(ctx, req) {
	#{ job: email::send(ctx, #{ to: "x@example.test", template: "welcome", cc: req.body.cc }).await? }
}
"#;

const INVOICE: &str = "inv_01JCZ5X8K9N7QW3M6R2T4V8Y0E";

/// `BILLING` over a seller and an issued, rendered invoice in org A: rows, not a real `issue`,
/// since only the bindings are under test.
async fn serve_billing(name: &str) -> (TmpDb, Router, SqliteStore, String) {
	serve_billing_src(name, BILLING).await
}

/// [`serve_billing`]'s rows under another script source.
async fn serve_billing_src(name: &str, src: &str) -> (TmpDb, Router, SqliteStore, String) {
	let (db, router, store, tok, _) = serve_billing_both(name, src).await;
	(db, router, store, tok)
}

/// [`serve_billing_src`] plus an org B token, for the cross-org negatives.
async fn serve_billing_both(name: &str, src: &str) -> (TmpDb, Router, SqliteStore, String, String) {
	let (db, app, router, store) =
		serve_src(name, mintworks_auth::routes::consent_gate(), true, src, false).await;
	let pool = store.write_pool();
	let org: i64 = sqlx::query_scalar("SELECT id FROM orgs WHERE uid = ?")
		.bind(ORG_A)
		.fetch_one(pool)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at) VALUES (1, ?, ?, '', 0)",
	)
	.bind(mintworks_invoice::ids::SellerId::generate().as_str())
	.bind(org)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO seller_versions (seller_ver, seller_id, status, name, tax_number, postcode,
		   city, street, vat_scheme, created_at, valid_from)
		 VALUES (1, 1, 'CURRENT', 'A', '12345678-1-42', '1111', 'Bp', 'U 1', 'NORMAL', 0, 0)",
	)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO billing_parties (id, uid, org_id, kind, name, country, created_at, updated_at)
		 VALUES (1, 'prt_01JCZ5X8K9N7QW3M6R2T4V8Y0B', ?, 'C', 'Vevo Zrt.', 'HU', 0, 0)",
	)
	.bind(org)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO invoices (id, uid, org_id, seller_id, seller_ver, status, number, issued_at,
		   fulfilment_date, buyer_name, currency, created_at, updated_at)
		 VALUES (1, ?, ?, 1, 1, 'ISSUED', 'A-1', 0, '2026-01-31', 'Vevo Zrt.', 'HUF', 0, 0)",
	)
	.bind(INVOICE)
	.bind(org)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO blobs (id, uid, org_id, sha256, mime, size, created_at)
		 VALUES (1, 'blb_01JCZ5X8K9N7QW3M6R2T4V8Y0P', ?, ?, 'application/pdf', 1, 0)",
	)
	.bind(org)
	.bind("9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08")
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO invoice_documents (invoice_id, kind, blob_id, template_version, rendered_at)
		 VALUES (1, 'PDF', 1, 't', 0)",
	)
	.execute(pool)
	.await
	.unwrap();
	store.currency_enable("EUR").await.unwrap();
	let tok = token(&app, ORG_A).await;
	let tok_b = token(&app, ORG_B).await;
	(db, router, store, tok, tok_b)
}

/// `invoice.org_manage` mounts beside a script route, and `invoice::timeline` reads the seeded
/// invoice: created and issued, and stornoable with no filing probe installed.
const MANAGE: &str = r#"
pub async fn main(app) {
	app.mount("invoice.org_manage");
	app.get("/api/app/timeline/{uid}", timeline);
}

pub async fn timeline(ctx, req) {
	invoice::timeline(ctx, req.path.uid).await?
}
"#;

#[tokio::test]
async fn org_manage_mounts_and_the_timeline_binding_reads() {
	let (_db, router, _store, tok) = serve_billing_src("rune-manage", MANAGE).await;

	let path = format!("/api/app/timeline/{INVOICE}");
	let (status, body) = call(&router, "GET", &path, Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let codes: Vec<&str> = body["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(|i| i["code"].as_str())
		.collect();
	assert_eq!(codes, ["CREATED", "ISSUED"], "{body}");
	assert_eq!(body["canStorno"]["ok"], true, "{body}");

	let (status, body) = call(&router, "GET", "/api/invoices/counts", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["drafts"], 0, "{body}");
}

/// `invoice::tax_limits` over org A's seller: `()` is this year, a number that year. `org_read`
/// owns `GET /api/invoices/tax-limits`, so the script routes sit under `/api/app`.
const TAX_LIMITS: &str = r#"
pub async fn main(app) {
	app.mount("invoice.org_read");
	app.get("/api/app/tax-limits", this_year);
	app.get("/api/app/tax-limits-2026", in_2026);
}

pub async fn this_year(ctx, req) {
	invoice::tax_limits(ctx, ()).await?
}

pub async fn in_2026(ctx, req) {
	invoice::tax_limits(ctx, 2026).await?
}
"#;

#[tokio::test]
async fn invoices_tax_limits_binding_reads_the_seller_regime() {
	let (_db, router, store, tok) = serve_billing_src("rune-tax-limits", TAX_LIMITS).await;

	let (status, body) = call(&router, "GET", "/api/app/tax-limits", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert!(body["year"].is_i64(), "{body}");
	assert_eq!(body["limits"], serde_json::json!([]), "{body}");

	sqlx::query("UPDATE seller_versions SET vat_scheme = 'ALANYI_MENTES'")
		.execute(store.write_pool())
		.await
		.unwrap();
	let (status, body) = call(&router, "GET", "/api/app/tax-limits-2026", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["year"], 2026, "{body}");
	assert_eq!(body["months"].as_array().unwrap().len(), 12, "{body}");
	assert_eq!(body["limits"][0]["kind"], "AAM", "{body}");
	assert_eq!(body["limits"][0]["fullLimit"], 20_000_000, "{body}");

	// The framework route answers beside it.
	let (status, body) =
		call(&router, "GET", "/api/invoices/tax-limits?year=2026", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["limits"][0]["kind"], "AAM", "{body}");
}

/// A fresh cache row, so `vies::check` never reaches the network.
#[tokio::test]
async fn invoices_vies_answers_an_org_and_refuses_public() {
	let (_db, router, store, tok) = serve_billing("rune-vies").await;
	store
		.vies_store(&mintworks_invoice::vies::ViesResult {
			eu_vat_id: "DE811907980".to_owned(),
			valid: true,
			name: Some("Kaufer GmbH".to_owned()),
			address: None,
			request_id: None,
			requester: None,
			checked_at: mintworks_core::types::Timestamp::now(),
			cached: false,
		})
		.await
		.unwrap();
	let id = r#"{"id":"DE811907980"}"#;

	let (status, body) = call(&router, "POST", "/api/app/vies", Some(&tok), Some(id)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!((&body["valid"], &body["name"]), (&Json::Bool(true), &"Kaufer GmbH".into()));

	let (status, body) = call(&router, "POST", "/api/app/vies-public", None, Some(id)).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	assert_eq!(err_code(&body), "E-AUTH-FORBIDDEN");
}

#[tokio::test]
async fn nav_retry_refiles_a_rejected_invoice_and_answers_the_filing() {
	let (_db, router, store, tok) = serve_billing("rune-nav-retry").await;
	let now = mintworks_core::types::Timestamp::now();
	let batch = store.claim_batch(1, NavOp::Create, &[1], false).await.unwrap().unwrap().0.id;
	let row = store.batch_rows(batch).await.unwrap()[0].id;
	assert!(store.begin_post(batch, "<x/>", &[(row, 1)], now).await.unwrap());
	assert!(store.set_sent(batch, "TX").await.unwrap());
	assert!(store.finish(row, NavVerdict::Rejected, Some(("X", "no")), now).await.unwrap());

	let path = format!("/api/retry/{INVOICE}");
	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["state"], "CLAIMED", "{body}");
	assert_eq!(body["verdict"], Json::Null, "{body}");
	let history = store.filings_by_invoice(1).await.unwrap();
	assert_eq!(history.len(), 2);
	assert_eq!(history[1].row.verdict, Some(NavVerdict::Rejected), "the verdict stands");
	assert!(history[1].row.resolved_at.is_some());

	// A second click finds the refiled row's job live, and files nothing more.
	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(store.filings_by_invoice(1).await.unwrap().len(), 2);

	assert!(store.cancel_filing(1, NavOp::Create, now).await.unwrap());
	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_eq!(err_code(&body), "E-NAV-NOT-RETRYABLE");
}

#[tokio::test]
async fn invoices_list_parties_page_answers_items_and_total() {
	let (_db, router, _store, tok) = serve_billing("rune-parties").await;
	let (status, body) = call(&router, "GET", "/api/parties", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["total"], 1, "{body}");
	assert_eq!(body["items"][0]["name"], "Vevo Zrt.", "{body}");
}

#[tokio::test]
async fn invoices_set_org_currency_keeps_the_fee_when_feebp_is_absent_on_opt_out() {
	let (_db, router, _store, tok) = serve_billing("rune-org-currency").await;
	let (status, body) = call(&router, "POST", "/api/org-currency", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body, serde_json::json!({ "code": "EUR", "convert": false, "feeBp": 200 }));
}

/// An escalated ctx reads and retries its own org's filing; from another org the invoice is
/// `E-CORE-NOTFOUND`.
#[tokio::test]
async fn an_escalated_ctx_reaches_only_its_own_orgs_filing() {
	let (_db, router, _store, tok, other) = serve_billing_both("rune-nav-escalated", BILLING).await;
	for (method, route) in [("POST", "retry-escalated"), ("GET", "filing-escalated")] {
		let path = format!("/api/{route}/{INVOICE}");
		let (status, body) = call(&router, method, &path, Some(&tok), Some("{}")).await;
		assert_eq!(status, StatusCode::OK, "{route}: {body}");
	}
	for (method, route) in [("POST", "retry-escalated"), ("GET", "filing-escalated")] {
		let path = format!("/api/{route}/{INVOICE}");
		let (status, body) = call(&router, method, &path, Some(&other), Some("{}")).await;
		assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {body}");
		assert_eq!(err_code(&body), "E-CORE-NOTFOUND", "{route}");
	}
}

/// A read must not write: only `invoice::download_link` adds a `refs` row.
#[tokio::test]
async fn invoices_document_reads_and_download_link_mints_one_ref() {
	let (_db, router, store, tok) = serve_billing("rune-document").await;
	let refs = async || -> i64 {
		sqlx::query_scalar("SELECT COUNT(*) FROM refs WHERE type = 'invoice_download'")
			.fetch_one(store.read_pool())
			.await
			.unwrap()
	};
	let path = format!("/api/document/{INVOICE}");
	let (status, body) = call(&router, "GET", &path, Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["invoice"]["uid"], INVOICE, "{body}");
	assert!(body.get("downloadUrl").is_none(), "{body}");
	assert_eq!(refs().await, 0);

	let path = format!("/api/link/{INVOICE}");
	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let url = body["url"].as_str().unwrap();
	assert!(url.contains("/api/public/invoices/") && url.ends_with("/pdf"), "{url}");
	assert!(!url.contains(INVOICE), "the code, not the uid: {url}");
	assert_eq!(refs().await, 1);
}

/// The seeded account is the fixture's one member of every org: this takes it down to MEMBER.
async fn demote(store: &SqliteStore) {
	sqlx::query("UPDATE memberships SET role = 'MEMBER' WHERE account_id = 1")
		.execute(store.write_pool())
		.await
		.unwrap();
}

#[tokio::test]
async fn invoices_download_link_needs_an_org_admin() {
	let (_db, router, store, tok) = serve_billing("rune-link-member").await;
	demote(&store).await;
	let path = format!("/api/link/{INVOICE}");
	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
	let minted: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM refs")
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert_eq!(minted, 0);
}

/// An escalated ctx mints a link only for its own org's invoice.
#[tokio::test]
async fn invoices_download_link_confines_an_escalated_ctx_to_its_org() {
	let (_db, router, store, tok, other) = serve_billing_both("rune-link-escalated", BILLING).await;
	let minted = async || -> i64 {
		sqlx::query_scalar("SELECT COUNT(*) FROM refs")
			.fetch_one(store.read_pool())
			.await
			.unwrap()
	};
	let path = format!("/api/link-escalated/{INVOICE}");
	let (status, body) = call(&router, "POST", &path, Some(&other), Some("{}")).await;
	assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
	assert_eq!(err_code(&body), "E-CORE-NOTFOUND");
	assert_eq!(minted().await, 0);

	let (status, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(minted().await, 1);
}

/// A link can be revoked, so the file must not outlive it in a cache; the app's own URL can.
#[tokio::test]
async fn the_public_pdf_is_not_cached_and_the_in_app_one_is() {
	let (db, router, _store, tok) = serve_billing("rune-pdf-cache").await;
	let file = mintworks_core::blob::blob_path(
		&db.config().data_dir,
		"9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
	)
	.unwrap();
	std::fs::create_dir_all(file.parent().unwrap()).unwrap();
	std::fs::write(&file, b"%PDF").unwrap();

	let path = format!("/api/link/{INVOICE}");
	let (_, body) = call(&router, "POST", &path, Some(&tok), Some("{}")).await;
	let url = body["url"].as_str().unwrap();
	let public = &url[url.find("/api/public/").unwrap()..];
	let in_app = format!("/api/invoices/{INVOICE}/pdf");
	for (uri, auth, cache) in [
		(public, None, "private, no-store"),
		(&in_app, Some(&tok), "private, max-age=31536000, immutable"),
	] {
		let mut req = Request::builder().uri(uri);
		if let Some(t) = auth {
			req = req.header("authorization", format!("Bearer {t}"));
		}
		let res = router.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
		assert_eq!(res.status(), StatusCode::OK, "{uri}");
		assert_eq!(res.headers()["cache-control"], cache, "{uri}");
	}
}

/// An `AMOUNT` is money on the wire, a `PERCENT` is basis points; each leaves the other null.
#[tokio::test]
async fn the_invoice_view_splits_its_discount_by_kind() {
	let (_db, router, store, tok) = serve_billing("invoice-discount-wire").await;
	let path = format!("/api/invoices/{INVOICE}");
	let set = "UPDATE invoices SET discount_kind = ?, discount_value = ? WHERE uid = ?";
	for (kind, value) in [("AMOUNT", 1500), ("PERCENT", 1000)] {
		sqlx::query(set)
			.bind(kind)
			.bind(value)
			.bind(INVOICE)
			.execute(store.write_pool())
			.await
			.unwrap();
		let (status, body) = call(&router, "GET", &path, Some(&tok), None).await;
		assert_eq!(status, StatusCode::OK, "{body}");
		assert_eq!(body["discountKind"], kind, "{body}");
		if kind == "AMOUNT" {
			let fixed = serde_json::json!({ "amount": "15.00", "currency": "HUF" });
			assert_eq!(body["discountFixed"], fixed, "{body}");
			assert!(body["discountValue"].is_null(), "{body}");
		} else {
			assert_eq!(body["discountValue"], 1000, "{body}");
			assert!(body["discountFixed"].is_null(), "{body}");
		}
	}
}

/// The only way an org already running opts in: the upgrade leaves conversion off for it.
#[tokio::test]
async fn the_seller_currency_routes_opt_in_and_refuse_a_member() {
	let (_db, router, store, tok) = serve_billing("seller-currencies").await;
	let path = "/api/seller/currencies/EUR";
	let put = Some(r#"{"convert":true,"feeBp":150}"#);
	let (status, body) = call(&router, "PUT", path, Some(&tok), put).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let row = serde_json::json!({ "code": "EUR", "convert": true, "feeBp": 150 });
	assert_eq!(body, row);

	demote(&store).await;
	let (status, body) = call(&router, "GET", "/api/seller/currencies", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["items"], serde_json::json!([row]), "{body}");
	let (status, body) = call(&router, "PUT", path, Some(&tok), put).await;
	assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn email_send_queues_cc_and_refuses_a_bad_one() {
	let (_db, router, store, tok) = serve_billing("rune-email-cc").await;
	let (status, body) =
		call(&router, "POST", "/api/cc", Some(&tok), Some(r#"{"cc":["a@example.test"]}"#)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let payload: String = sqlx::query_scalar("SELECT payload FROM jobs WHERE id = ?")
		.bind(body["job"].as_i64().unwrap())
		.fetch_one(store.read_pool())
		.await
		.unwrap();
	assert!(payload.contains("a@example.test"), "{payload}");

	let (status, body) =
		call(&router, "POST", "/api/cc", Some(&tok), Some(r#"{"cc":["not an address"]}"#)).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// An `app.next` chain is seeded once: one whose handler returned `()` stays ended on reboot.
#[tokio::test]
async fn an_ended_next_chain_is_not_reseeded_on_boot() {
	const ONCE: &str = r#"
pub async fn main(app) {
	app.next("ONE_SHOT", once);
}

pub async fn once(ctx, payload) {
}
"#;
	let (db, _app, _router, store) =
		serve_src("next-once", mintworks_auth::routes::consent_gate(), true, ONCE, false).await;
	for _ in 0..100 {
		if !store.job_has_live("ONE_SHOT", None).await.unwrap() {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	assert!(!store.job_has_live("ONE_SHOT", None).await.unwrap(), "the seeded chain never ran");

	let builder = build(&db, &store, mintworks_auth::routes::consent_gate(), ONCE, false).await;
	let _service = builder.unwrap().into_service().await.unwrap();
	assert!(!store.job_has_live("ONE_SHOT", None).await.unwrap(), "the reboot revived the chain");
}

/// `ScriptApp::gate(RouteGate::none())` is the opt-out for a deployment that publishes no legal
/// documents: it drops the consent check, never authentication.
#[tokio::test]
async fn route_gate_none_drops_consent_but_not_auth() {
	let (_db, app, gated, _store) =
		serve("gate-on", mintworks_auth::routes::consent_gate(), false).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&gated, "POST", "/api/echo", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::FORBIDDEN);
	assert_eq!(err_code(&body), "E-AUTH-CONSENT-REQUIRED");

	let (_db, app, ungated, _store) = serve("gate-off", RouteGate::none(), false).await;
	let (status, _) = call(&ungated, "POST", "/api/echo", None, Some("{}")).await;
	assert_eq!(status, StatusCode::UNAUTHORIZED);
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&ungated, "POST", "/api/echo", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["actor"], "user");
}

/// The script database is separate: a framework table is not off-limits, it is not there.
#[tokio::test]
async fn db_cannot_reach_the_framework_db() {
	let (_db, app, router, _store) =
		serve("db-framework", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "GET", "/api/framework-table", Some(&tok), None).await;
	assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
}

#[tokio::test]
async fn a_tx_writing_both_databases_rolls_both_back_on_error() {
	let (_db, app, router, store) =
		serve("db-crossing", mintworks_auth::routes::consent_gate(), true).await;
	// `set_org_currency` needs org A's seller and an enabled non-base currency to succeed.
	sqlx::query(
		"INSERT INTO sellers (uid, org_id, nav_base_url, created_at)
		 VALUES (?, (SELECT id FROM orgs WHERE uid = ?), '', 0)",
	)
	.bind(mintworks_invoice::ids::SellerId::generate().as_str())
	.bind(ORG_A)
	.execute(store.write_pool())
	.await
	.unwrap();
	store.currency_enable("EUR").await.unwrap();
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/crossing", Some(&tok), None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_ledger_empty(&router, &tok).await;
	let (status, body) = call(&router, "GET", "/api/org-currencies", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["items"], serde_json::json!([]), "core-DB write survived the rollback");
}

/// The settings cache is invalidated before commit, so a rollback would leave a phantom value.
#[tokio::test]
async fn settings_set_inside_tx_run_is_refused() {
	let (_db, app, router, _store) =
		serve("settings-in-tx", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/settings-in-tx", Some(&tok), None).await;
	assert_eq!(err_code(&body), mintworks_script::E_TX_REMOTE, "{status} {body}");
}

#[tokio::test]
async fn a_nested_tx_rollback_rolls_the_outer_back() {
	let (_db, app, router, _store) =
		serve("db-nested", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/nested", Some(&tok), None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_ledger_empty(&router, &tok).await;
}

#[tokio::test]
async fn tx_run_rolls_back() {
	let (_db, app, router, _store) =
		serve("db-rollback", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/tx-rollback", Some(&tok), None).await;
	assert_eq!(status, StatusCode::CONFLICT, "{body}");
	assert_ledger_empty(&router, &tok).await;
}

#[tokio::test]
async fn db_exec_refuses_ddl() {
	let (_db, app, router, _store) =
		serve("db-ddl", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/ddl", Some(&tok), None).await;
	assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
	assert_eq!(err_code(&body), "E-SCRIPT-DB");
}

async fn assert_ledger_empty(router: &Router, tok: &str) {
	let (status, body) = call(router, "GET", "/api/ledger", Some(tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["items"], serde_json::json!([]));
}

/// A body is parsed as JSON only under a JSON media type: a `text/plain` POST is what a
/// cross-site form can send without a preflight.
#[tokio::test]
async fn a_non_json_content_type_is_refused() {
	let (_db, app, router, _store) =
		serve("content-type", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let post = |ct: &str| {
		Request::builder()
			.method("POST")
			.uri("/api/echo")
			.header("authorization", format!("Bearer {tok}"))
			.header("content-type", ct)
			.body(Body::from("{}"))
			.unwrap()
	};

	let (status, body) = send(&router, post("text/plain")).await;
	assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
	assert_eq!(err_code(&body), "E-CORE-UNSUPPORTED");

	let (status, body) = send(&router, post("application/merge-patch+json")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_body_past_max_body_is_a_coded_413() {
	let (_db, app, router, _store) =
		serve("max-body", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let big = r#"{"n":"0123456789abcdef"}"#;
	let (status, body) = call(&router, "POST", "/api/echo-small", Some(&tok), Some(big)).await;
	assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
	assert_eq!(err_code(&body), "E-SCRIPT-TOOLARGE");
}

/// A `.raw()` body is spooled to disk, so it may pass the 2 MiB a buffered body is held to.
#[tokio::test]
async fn a_raw_route_stores_a_body_past_two_mib() {
	let (_db, app, router, _store) =
		serve("raw-upload", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let bytes: Vec<u8> = (0..3 * 1024 * 1024).map(|i: u32| (i % 251) as u8).collect();
	let req = Request::builder()
		.method("POST")
		.uri(format!("/api/upload?org={ORG_A}"))
		.header("authorization", format!("Bearer {tok}"))
		.header("content-type", "application/octet-stream")
		.body(Body::from(bytes.clone()))
		.unwrap();
	let (status, body) = send(&router, req).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["again"], "refused");
	assert_eq!(body["early"], true, "an unknown org fails before the body is taken");
	assert_eq!(body["badCache"], true, "a bad cache::put mime fails before the body is taken");
	assert_eq!(body["meta"], json!({ "mime": "application/octet-stream", "size": bytes.len() }));
	let uid = body["uid"].as_str().unwrap();
	let req = Request::builder()
		.uri(format!("/api/upload/{uid}"))
		.header("authorization", format!("Bearer {tok}"))
		.body(Body::empty())
		.unwrap();
	let res = router.clone().oneshot(req).await.unwrap();
	assert_eq!(res.status(), StatusCode::OK);
	assert_eq!(res.headers()["cache-control"], "private, max-age=60");
	// Not assert_eq!: a failure would dump the multi-MB body.
	let same = res.into_body().collect().await.unwrap().to_bytes() == bytes;
	assert!(same, "downloaded body differs from the upload");
}

/// `blob::adopt` is for init/job handlers and confined to the ctx's org: a request handler is
/// refused, a job in another org finds nothing, and once a job adopts the blob in its own org
/// that org's members no longer reach it.
#[tokio::test]
async fn blob_adopt_is_job_only_and_hides_the_blob_from_its_org() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.post("/api/upload", upload).raw();
	app.post("/api/adopt", adopt_req);
	app.get("/api/meta/{uid}", meta);
	app.job("ADOPT", adopt_job);
	app.job("ADOPT_ELSEWHERE", adopt_job);
}

pub async fn upload(ctx, req) {
	#{ uid: blob::put(ctx, req.body, #{ org: req.query.org, mime: "x/y" }).await? }
}

pub async fn adopt_req(ctx, req) {
	blob::adopt(ctx, req.body.uid, "rec_1").await?;
	#{}
}

pub async fn meta(ctx, req) {
	blob::meta(ctx, req.path.uid).await?
}

pub async fn adopt_job(ctx, payload) {
	blob::adopt(sys::in_org(ctx, payload.org).await?, payload.uid, "rec_1").await?;
}
"#;
	let (_db, app, router, store) =
		serve_src("blob-adopt", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	let tok = token(&app, ORG_A).await;
	let req = Request::builder()
		.method("POST")
		.uri(format!("/api/upload?org={ORG_A}"))
		.header("authorization", format!("Bearer {tok}"))
		.header("content-type", "application/octet-stream")
		.body(Body::from("abc"))
		.unwrap();
	let (status, body) = send(&router, req).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let uid = body["uid"].as_str().unwrap().to_owned();
	let payload = json!({ "uid": uid, "org": ORG_A }).to_string();

	let (status, body) = call(&router, "POST", "/api/adopt", Some(&tok), Some(&payload)).await;
	assert_eq!((status, err_code(&body)), (StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN"), "{body}");

	let elsewhere = json!({ "uid": uid, "org": ORG_B }).to_string();
	let job = async |kind: &str, payload: &str| {
		sqlx::query("INSERT INTO jobs (kind, payload, run_at, created_at) VALUES (?, ?, 0, 0)")
			.bind(kind)
			.bind(payload)
			.execute(store.write_pool())
			.await
			.unwrap();
		wait_job(store.read_pool(), kind).await
	};
	let (code, _) = job("ADOPT_ELSEWHERE", &elsewhere).await;
	assert_eq!(code.as_deref(), Some("E-CORE-NOTFOUND"));
	assert_eq!(job("ADOPT", &payload).await, (None, "DONE".to_owned()));
	let (status, body) = call(&router, "GET", &format!("/api/meta/{uid}"), Some(&tok), None).await;
	assert_eq!((status, err_code(&body)), (StatusCode::NOT_FOUND, "E-CORE-NOTFOUND"), "{body}");
}

/// `blob::put` of an `http::stream` reply spools its body; a non-2xx or encoded reply is refused
/// unread.
#[tokio::test]
async fn a_blob_is_put_from_an_upstream_stream() {
	use wiremock::{Mock, ResponseTemplate, matchers::path};
	let (_db, app, router, _store) =
		serve("blob-from", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let server = wiremock::MockServer::builder().start().await;
	let bytes: Vec<u8> = (0..1_100_000u32).map(|i| (i % 251) as u8).collect();
	Mock::given(path("/ok"))
		.respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
		.mount(&server)
		.await;
	Mock::given(path("/gone"))
		.respond_with(ResponseTemplate::new(404))
		.mount(&server)
		.await;
	Mock::given(path("/gz"))
		.respond_with(
			ResponseTemplate::new(200)
				.insert_header("content-encoding", "gzip")
				.set_body_bytes(b"x".to_vec()),
		)
		.mount(&server)
		.await;
	let put =
		|at: &str| json!({ "url": format!("{}{at}", server.uri()), "org": ORG_A }).to_string();

	let (status, body) =
		call(&router, "POST", "/api/blob-from", Some(&tok), Some(&put("/ok"))).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let req = Request::builder()
		.uri(format!("/api/upload/{}", body["uid"].as_str().unwrap()))
		.header("authorization", format!("Bearer {tok}"))
		.body(Body::empty())
		.unwrap();
	let res = router.clone().oneshot(req).await.unwrap();
	assert_eq!(res.status(), StatusCode::OK);
	// Not assert_eq!: a failure would dump the multi-MB body.
	let same = res.into_body().collect().await.unwrap().to_bytes() == bytes;
	assert!(same, "downloaded body differs from the upload");

	let (status, body) =
		call(&router, "POST", "/api/blob-from", Some(&tok), Some(&put("/gone"))).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.to_string().contains("the upstream answered 404"), "{body}");

	let (status, body) =
		call(&router, "POST", "/api/blob-from", Some(&tok), Some(&put("/gz"))).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert!(body.to_string().contains("gzip-encoded"), "{body}");

	app.settings.set("blob.max_org_bytes", "1048576", None).await.unwrap();
	let (status, body) =
		call(&router, "POST", "/api/blob-from", Some(&tok), Some(&put("/ok"))).await;
	assert_eq!(err_code(&body), "E-CORE-QUOTA", "{status} {body}");
}

/// `spend::set_budgets`/`windows` round-trip a rolling and a calendar window through `Window`'s
/// serde shape, and an unknown calendar unit is refused.
#[tokio::test]
async fn spend_windows_take_seconds_or_a_calendar_unit() {
	let (_db, app, router, _store) =
		serve("spend-windows", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	let (status, body) = call(&router, "POST", "/api/budgets", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["refused"], true);
	let ws = body["windows"].as_array().unwrap();
	assert_eq!(ws.len(), 2, "{body}");
	assert_eq!(ws[0]["window"], 60, "rolling first");
	assert_eq!(ws[1]["window"], "day");
	assert!(ws[1]["resetsAt"].is_i64(), "{body}");
	assert!(ws[0].get("resetsAt").is_some(), "{body}");
	assert_eq!((body["ensured"].clone(), body["same"].clone()), (json!(2), json!(true)));
	assert_eq!(body["changed"], true, "an unescalated rewrite is refused");
	// 5 of the 60 s window's 5 spent: paused until the booking ages out; the day is half full.
	let summary = &body["summary"];
	assert_eq!(summary["paused"], true, "{body}");
	assert_eq!(summary["reopenAt"], ws[0]["reopenAt"], "{body}");
	assert!(summary["reopenAt"].is_i64(), "{body}");
	let pct: Vec<_> = summary["list"].as_array().unwrap().iter().map(|w| &w["percent"]).collect();
	assert_eq!(pct, [&json!(100), &json!(50)]);
}

/// `blob::put(…, #{sniff: true})` refuses a body whose magic bytes are not of `mime`.
#[tokio::test]
async fn a_sniffed_put_refuses_a_body_of_another_type() {
	let (_db, app, router, _store) =
		serve("upload-pdf", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;
	for (bytes, ok) in [(&b"<html>not a pdf"[..], false), (&b"%PDF-1.7\n%%EOF"[..], true)] {
		let req = Request::builder()
			.method("POST")
			.uri(format!("/api/upload-pdf?org={ORG_A}"))
			.header("authorization", format!("Bearer {tok}"))
			.header("content-type", "application/octet-stream")
			.body(Body::from(bytes.to_vec()))
			.unwrap();
		let (status, body) = send(&router, req).await;
		assert_eq!(status.is_success(), ok, "{status} {body}");
	}
}

#[tokio::test]
async fn a_streamed_cache_control_is_verbatim_public_and_private_authed() {
	let (_db, _app, router, _store) =
		serve("pub-file", mintworks_auth::routes::consent_gate(), true).await;
	let req = Request::builder().uri("/api/pub-file").body(Body::empty()).unwrap();
	let res = router.clone().oneshot(req).await.unwrap();
	assert_eq!(res.status(), StatusCode::OK);
	assert_eq!(res.headers()["cache-control"], "public, max-age=60");
}

#[tokio::test]
async fn a_raised_max_body_without_raw_fails_the_boot() {
	let src = r#"
pub async fn main(app) {
	app.post("/api/big", big).max_body(3 * 1024 * 1024);
}
pub async fn big(ctx, req) { #{} }
"#;
	let (_db, builder, _store) =
		install("big-buffered", mintworks_auth::routes::consent_gate(), true, src, false).await;
	let Err(e) = builder else { panic!("a buffered 3 MiB body booted") };
	assert!(e.to_string().contains("requires .raw()"), "{e}");
}

#[tokio::test]
async fn dispatch_hands_the_handler_path_query_and_body() {
	let (_db, app, router, _store) =
		serve("dispatch", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) =
		call(&router, "POST", "/api/echo?a=1&b=two", Some(&tok), Some(r#"{"n":3}"#)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["body"]["n"], 3);
	assert_eq!(body["q"]["a"], "1");
	assert_eq!(body["q"]["b"], "two");
	assert_eq!(body["method"], "POST");

	// An empty body is `Null`, not a parse failure: a POST with nothing to say is legitimate.
	let (status, body) = call(&router, "POST", "/api/echo", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(body["body"], Json::Null);

	let (status, body) = call(&router, "POST", "/api/echo", Some(&tok), Some("{not json")).await;
	assert_eq!(status, StatusCode::BAD_REQUEST);
	assert_eq!(err_code(&body), "E-CORE-VALIDATION");
}

/// `IoProfile::app` confines `fs` to the application directory — for a `mintworks` bundle, where
/// its `.rn` sources live. Driven through the binding, which closes over the profile.
#[tokio::test]
async fn the_fs_module_is_confined_to_the_profiles_root() {
	let (_db, app, router, _store) =
		serve("fs-root", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) = call(&router, "GET", "/api/files", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["roundTrip"], "hi");
	assert_eq!(body["traversal"], "refused");
	assert_eq!(body["absolute"], "refused");
	assert_eq!(body["exists"], "refused");
}

/// A declared `E-APP-*` keeps both halves on the wire: the code the bundle raised and the
/// status it declared for it.
#[tokio::test]
async fn a_declared_app_code_reaches_the_wire_with_its_status() {
	let (_db, app, router, _store) =
		serve("app-code", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) = call(&router, "POST", "/api/boom", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::IM_A_TEAPOT);
	assert_eq!(err_code(&body), "E-APP-TEAPOT");
	assert_eq!(body.pointer("/error/errStr").and_then(Json::as_str), Some("no coffee here"));
}

/// A script reads a caught error's `code()`, `status()` and `field()`, for an app code and a core one.
#[tokio::test]
async fn a_script_reads_a_caught_errors_code_and_status() {
	let (_db, app, router, _store) =
		serve("caught", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) = call(&router, "POST", "/api/caught", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["app"]["code"], "E-APP-TEAPOT");
	assert_eq!(body["app"]["status"], 418);
	assert_eq!(body["core"]["code"], "E-CORE-NOTFOUND");
	assert_eq!(body["core"]["status"], 404);
	assert_eq!(body["field"], json!({"code": "E-APP-EMAIL", "status": 400, "field": "email"}));
}

/// An `err::app` raised inside `tx::run` keeps its code and status across the boundary.
#[tokio::test]
async fn an_app_code_raised_inside_tx_run_keeps_its_code_and_status() {
	let (_db, app, router, _store) =
		serve("app-code-tx", mintworks_auth::routes::consent_gate(), true).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) = call(&router, "POST", "/api/boom-tx", Some(&tok), Some("{}")).await;
	assert_eq!(status, StatusCode::IM_A_TEAPOT, "{body}");
	assert_eq!(err_code(&body), "E-APP-TEAPOT");
	assert_eq!(body.pointer("/error/errStr").and_then(Json::as_str), Some("no coffee here"));
}

#[tokio::test]
async fn a_script_job_cannot_replace_a_framework_kind() {
	let src = r#"
pub async fn main(app) {
	app.job("SWEEP_JOBS", sweep);
}

pub async fn sweep(ctx, payload) {
	()
}
"#;
	let (_db, builder, _store) =
		install("job-clash", mintworks_auth::routes::consent_gate(), true, src, false).await;
	let Err(e) = builder.unwrap().into_service().await else {
		panic!("a script job overriding SWEEP_JOBS booted");
	};
	assert!(e.to_string().contains("SWEEP_JOBS"), "{e}");
}

#[tokio::test]
async fn a_declared_setting_default_reaches_settings() {
	let src = r#"
pub async fn main(app) {
	app.setting_default("admin.alert_email", "ops@example.test");
}
"#;
	let (_db, app, _router, _store) =
		serve_src("setting-default", mintworks_auth::routes::consent_gate(), true, src, false)
			.await;
	assert_eq!(app.settings.text("admin.alert_email").await.unwrap(), "ops@example.test");
}

#[tokio::test]
async fn script_timeout_ms_from_settings_bounds_a_route() {
	let src = r#"
pub async fn main(app) {
	app.setting_default("script.timeout_ms", "200");
	app.get("/api/nap", slow).public().tier("public");
}

pub async fn slow(ctx, req) {
	nap::nap(400).await;
	Ok(#{})
}
"#;
	let (_db, _app, router, _store) =
		serve_src("limits-timeout", mintworks_auth::routes::consent_gate(), true, src, false).await;
	let (_, body) = call(&router, "GET", "/api/nap", None, None).await;
	assert_eq!(err_code(&body), "E-SCRIPT-TIMEOUT", "{body}");
}

#[tokio::test]
async fn req_headers_reach_the_script_without_credentials() {
	let src = r#"
pub async fn main(app) {
	app.get("/api/headers", headers).public().tier("public");
}

pub async fn headers(ctx, req) {
	let out = req.headers;
	out["(ip)"] = req.ip;
	Ok(out)
}
"#;
	let (_db, app, router, _store) =
		serve_src("req-headers", mintworks_auth::routes::consent_gate(), true, src, false).await;
	let tok = token(&app, ORG_A).await;
	let req = Request::builder()
		.method("GET")
		.uri("/api/headers")
		.header("authorization", format!("Bearer {tok}"))
		.header("cookie", "sid=1")
		.header("x-qr-secret", "s3cret")
		.header("x-api-key", "k")
		.header("x-auth-token", "t")
		.header("x-session-id", "s")
		.header("x-hub-signature-256", "sha256=ab")
		.header("x-jwt-assertion", "j")
		.header("x-access-key", "ak")
		.header("x-csrf-token", "c")
		.header("if-match", "\"v3\"")
		.header("x-custom", "a")
		.header("x-custom", "b")
		.header("x-forwarded-for", "1.2.3.4")
		.header("x-real-ip", "1.2.3.4")
		.header("forwarded", "for=1.2.3.4")
		.extension(axum::extract::ConnectInfo(std::net::SocketAddr::from(([10, 0, 0, 7], 1))))
		.body(Body::empty())
		.unwrap();
	let (status, body) = send(&router, req).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["(ip)"], "10.0.0.7", "the peer, not a spoofed forwarding header");
	assert_eq!(body["if-match"], "\"v3\"");
	assert_eq!(body["x-custom"], "a, b");
	assert_eq!(body["x-hub-signature-256"], "sha256=ab", "a webhook HMAC is visible");
	for hidden in [
		"authorization",
		"cookie",
		"x-qr-secret",
		"x-api-key",
		"x-auth-token",
		"x-session-id",
		"x-csrf-token",
		"x-jwt-assertion",
		"x-access-key",
		"x-forwarded-for",
		"x-real-ip",
		"forwarded",
	] {
		assert!(body.get(hidden).is_none(), "{hidden} leaked: {body}");
	}
}

#[tokio::test]
async fn script_budget_from_settings_bounds_a_route() {
	let src = r#"
pub async fn main(app) {
	app.setting_default("script.budget", "1000");
	app.get("/api/spin", spin).public().tier("public");
}

pub async fn spin(ctx, req) {
	let n = 0;
	while n < 100000 {
		n += 1;
	}
	Ok(#{ n })
}
"#;
	let (_db, _app, router, _store) =
		serve_src("limits-budget", mintworks_auth::routes::consent_gate(), true, src, false).await;
	let (_, body) = call(&router, "GET", "/api/spin", None, None).await;
	assert_eq!(err_code(&body), "E-SCRIPT-BUDGET", "{body}");
}

#[tokio::test]
async fn a_setting_default_for_an_undeclared_key_fails_the_boot() {
	let src = r#"
pub async fn main(app) {
	app.setting_default("no.such_key", "1");
}
"#;
	let (_db, builder, _store) = install(
		"setting-default-unknown",
		mintworks_auth::routes::consent_gate(),
		true,
		src,
		false,
	)
	.await;
	let Err(e) = builder.unwrap().into_service().await else {
		panic!("an undeclared setting default booted");
	};
	assert!(e.to_string().contains("no.such_key"), "{e}");
}

#[tokio::test]
async fn a_setting_default_registered_twice_fails_the_boot() {
	let src = r#"
pub async fn main(app) {
	app.setting_default("admin.alert_email", "a@example.test");
	app.setting_default("admin.alert_email", "a@example.test");
}
"#;
	let (_db, builder, _store) =
		install("setting-default-twice", mintworks_auth::routes::consent_gate(), true, src, false)
			.await;
	let Err(e) = builder.unwrap().into_service().await else {
		panic!("a duplicate setting default booted");
	};
	assert!(e.to_string().contains("registered twice"), "{e}");
}

#[tokio::test]
async fn a_test_setting_declared_twice_fails_the_install() {
	let src = r#"pub async fn main(app) { app.test_setting("app.x", "1"); app.test_setting("app.x", "2"); }"#;
	let (_db, builder, _store) =
		install("test-setting-twice", mintworks_auth::routes::consent_gate(), true, src, true)
			.await;
	let Err(e) = builder else {
		panic!("a repeated test_setting installed");
	};
	assert!(e.to_string().contains("declared twice"), "{e}");
}

#[tokio::test]
async fn a_bad_or_duplicate_account_role_fails_the_install() {
	for (name, body, want) in [
		(
			"account-role-twice",
			r#"app.account_role("teacher"); app.account_role("teacher");"#,
			"declared twice",
		),
		("account-role-bad-name", r#"app.account_role("Teacher");"#, "must match"),
	] {
		let src = format!("pub async fn main(app) {{ {body} }}");
		let (_db, builder, _store) =
			install(name, mintworks_auth::routes::consent_gate(), true, &src, true).await;
		let Err(e) = builder else {
			panic!("{name} installed");
		};
		assert!(e.to_string().contains(want), "{e}");
	}
}

#[tokio::test]
async fn a_test_setting_reaches_a_secret_only_under_the_suite() {
	let src = r#"
pub async fn main(app) {
	app.secret("app.mw_test_setting_probe");
	app.test_setting("app.mw_test_setting_probe", "from-suite");
	app.get("/api/probe", probe).public().tier("public");
}

pub async fn probe(ctx, req) {
	#{ value: secret::get(ctx, "app.mw_test_setting_probe").await? }
}
"#;
	// The probe's env name is unique to this test and never set in the process, so `Null` means
	// the served app did not consult the test value.
	let gate = mintworks_auth::routes::consent_gate;
	let (_db, _app, router, _store) =
		serve_src("test-setting-served", gate(), true, src, false).await;
	let (status, body) = call(&router, "GET", "/api/probe", None, None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["value"], Json::Null);

	let (_db, _app, router, _store) =
		serve_src("test-setting-suite", gate(), true, src, true).await;
	let (status, body) = call(&router, "GET", "/api/probe", None, None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["value"], "from-suite");
}

#[tokio::test]
async fn settings_get_reads_framework_keys_and_base_url_but_set_stays_app_only() {
	let src = r#"
pub async fn main(app) {
	app.get("/api/probe", probe).public().tier("public");
}

pub async fn probe(ctx, req) {
	#{
		base: settings::get(ctx, "base_url", #{}).await?,
		mode: settings::get(ctx, "auth.registration", #{}).await?,
		set_refused: settings::set(ctx, "auth.registration", "closed", #{}).await.is_err(),
	}
}
"#;
	let gate = mintworks_auth::routes::consent_gate;
	let (_db, app, router, _store) =
		serve_src("settings-framework", gate(), true, src, false).await;
	let (status, body) = call(&router, "GET", "/api/probe", None, None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["base"], app.config.base_url.as_str());
	assert_eq!(body["mode"], "open");
	assert_eq!(body["set_refused"], true);
}

#[tokio::test]
async fn settings_set_writes_a_script_writable_key_for_the_operator_only() {
	let src = r#"
pub async fn main(app) {
	app.on_init(init);
	app.get("/api/read", read);
	app.post("/api/write", write);
	app.post("/api/other", other);
}

pub async fn init(ctx) {
	settings::set(ctx, "test.profile.boot", "from-init", #{}).await?;
}

pub async fn read(ctx, req) {
	#{
		boot: settings::get(ctx, "test.profile.boot", #{}).await?,
		x: settings::get(ctx, "test.profile.x", #{}).await?,
	}
}

pub async fn write(ctx, req) {
	settings::set(ctx, "test.profile.x", "from-route", #{}).await?;
	#{ ok: true }
}

pub async fn other(ctx, req) {
	settings::set(ctx, "script.timeout_ms", "1000", #{}).await?;
	#{ ok: true }
}
"#;
	let gate = mintworks_auth::routes::consent_gate;
	let (_db, app, router, store) =
		serve_src("settings-script-writable", gate(), true, src, false).await;
	let tok = token(&app, ORG_A).await;

	let (status, body) = call(&router, "POST", "/api/write", Some(&tok), None).await;
	assert_eq!((status, err_code(&body)), (StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN"), "{body}");

	let (status, body) = call(&router, "POST", "/api/other", Some(&tok), None).await;
	assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
	assert_eq!(
		body.pointer("/error/errStr").and_then(Json::as_str),
		Some("script.timeout_ms: settings::set writes app.* keys only")
	);

	sqlx::query(
		"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at) \
		 SELECT id, ?, 'ADMIN', 0, 0 FROM orgs WHERE kind = 'ROOT'",
	)
	.bind(1_i64)
	.execute(store.write_pool())
	.await
	.unwrap();
	let (status, body) = call(&router, "POST", "/api/write", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let (status, body) = call(&router, "GET", "/api/read", Some(&tok), None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!((&body["boot"], &body["x"]), (&json!("from-init"), &json!("from-route")));
}

#[cfg(feature = "ai")]
#[test]
fn llm_profiles_are_script_writable_and_operator_only() {
	let def = mintworks_llm::SETTINGS.iter().find(|d| d.key == "llm.profile.").unwrap();
	assert!(def.prefix && def.script_writable && def.operator_only);
}

#[tokio::test]
async fn an_env_scoped_setting_default_follows_deployment_env() {
	let src = r#"
pub async fn main(app) {
	app.setting_default_for("test", "admin.alert_email", "test@example.test");
}
"#;
	let (_db, app, _router, _store) =
		serve_src("setting-default-for", mintworks_auth::routes::consent_gate(), true, src, false)
			.await;
	assert_eq!(app.settings.text("admin.alert_email").await.unwrap(), "");
	app.settings.set("deployment.env", "test", None).await.unwrap();
	assert_eq!(app.settings.text("admin.alert_email").await.unwrap(), "test@example.test");
}

/// Script routes: one public, one authed, one `.scope("x")`, one `.raw()`, one escalating.
/// `auth.authenticated` is mounted only so `mint` can reach `POST /api/api-keys`.
const MATRIX_SRC: &str = r#"
pub async fn main(app) {
	app.mount("auth.authenticated");
	app.get("/api/m/public", ok).public().tier("public");
	app.get("/api/m/authed", ok);
	app.get("/api/m/scoped", ok).scope("x");
	app.post("/api/m/raw", ok).raw();
	app.get("/api/m/escalated", escalated);
	app.get("/api/m/escalated-members", escalated_members);
	app.get("/api/m/escalated-role", escalated_role);
}

pub async fn ok(ctx, req) {
	#{ ok: true }
}

pub async fn escalated(ctx, req) {
	nav::retry(sys::escalate(ctx)?, "inv_01JCZ5X8K9N7QW3M6R2T4V8Y0E").await?
}

pub async fn escalated_members(ctx, req) {
	auth::members(sys::escalate(ctx)?).await?
}

pub async fn escalated_role(ctx, req) {
	let grant = #{ account: "acc_01JCZ5X8K9N7QW3M6R2T4V8Y0E", role: "x", on: true };
	auth::set_account_role(sys::escalate(ctx)?, grant).await?
}
"#;

/// A real key through `POST /api/api-keys` (the session token carries a fresh `auth_at`).
async fn mint(router: &Router, tok: &str, name: &str, scopes: &[&str]) -> String {
	let body = serde_json::json!({ "name": name, "scopes": scopes }).to_string();
	let (status, json) = call(router, "POST", "/api/api-keys", Some(tok), Some(&body)).await;
	assert!(status.is_success(), "minting {name} {scopes:?}: {status} {json}");
	json["key"].as_str().unwrap().to_owned()
}

/// `([METHOD ]path, subject, expected errCode)`; `None` is a 2xx. Subjects: `anon`, `session`, `key_xr`
/// (`x:read`), `key_xw` (`x:write` only), `tampered` (a session token with a broken signature).
const MECH: &[(&str, &str, Option<&str>)] = &[
	("/api/m/public", "anon", None),
	("/api/m/public", "session", None),
	("/api/m/public", "key_xr", None),
	("/api/m/public", "key_xw", None),
	("/api/m/public", "tampered", None),
	("/api/m/authed", "anon", Some("E-AUTH-TOKEN")),
	("/api/m/authed", "session", None),
	("/api/m/authed", "key_xr", Some("E-AUTH-SCOPE")),
	("/api/m/authed", "key_xw", Some("E-AUTH-SCOPE")),
	("/api/m/authed", "tampered", Some("E-AUTH-TOKEN")),
	("/api/m/scoped", "anon", Some("E-AUTH-TOKEN")),
	("/api/m/scoped", "session", None),
	("/api/m/scoped", "key_xw", Some("E-AUTH-SCOPE")),
	("/api/m/scoped", "tampered", Some("E-AUTH-TOKEN")),
	("POST /api/m/raw", "anon", Some("E-AUTH-TOKEN")),
	("POST /api/m/raw", "session", None),
	("POST /api/m/raw", "tampered", Some("E-AUTH-TOKEN")),
	("POST /api/m/raw", "key_xw", Some("E-AUTH-SCOPE")),
	("/api/m/escalated", "session", Some("E-CORE-NOTFOUND")),
	("/api/m/escalated-members", "session", None),
	("/api/m/escalated-role", "session", Some("E-AUTH-FORBIDDEN")),
];

/// The intended policy where the server is known to disagree: `consent::gate` reads `Claims`,
/// which a key request lacks, so a correctly scoped key gets `E-AUTH-TOKEN`.
const MECH_RED: &[(&str, &str, Option<&str>)] = &[("/api/m/scoped", "key_xr", None)];

async fn run_mech(name: &str, rows: &[(&str, &str, Option<&str>)]) {
	let (_db, app, router, _store) =
		serve_src(name, mintworks_auth::routes::consent_gate(), true, MATRIX_SRC, false).await;
	let session = token(&app, ORG_A).await;
	let key_xr = mint(&router, &session, "xr", &["x:read"]).await;
	let key_xw = mint(&router, &session, "xw", &["x:write"]).await;
	let (head, sig) = session.rsplit_once('.').unwrap();
	let flipped = if sig.starts_with('A') { 'B' } else { 'A' };
	let tampered = format!("{head}.{flipped}{}", &sig[1..]);

	let mut fails = Vec::new();
	for &(path, subject, expect) in rows {
		let tok = match subject {
			"anon" => None,
			"session" => Some(session.as_str()),
			"key_xr" => Some(key_xr.as_str()),
			"key_xw" => Some(key_xw.as_str()),
			"tampered" => Some(tampered.as_str()),
			other => panic!("unknown subject {other}"),
		};
		let (method, path) = path.split_once(' ').unwrap_or(("GET", path));
		let (status, body) = call(&router, method, path, tok, None).await;
		let ok = match expect {
			None => status.is_success(),
			Some(code) => err_code(&body) == code,
		};
		if !ok {
			fails.push(format!("{path} as {subject}: expected {expect:?}, got {status} {body}"));
		}
	}
	assert!(fails.is_empty(), "{}", fails.join("\n"));
}

#[tokio::test]
async fn script_route_mechanism_rows() {
	run_mech("mech", MECH).await;
}

#[tokio::test]
async fn script_route_mechanism_rows_red() {
	run_mech("mech-red", MECH_RED).await;
}

/// The keys every `app.oauth_provider` test below declares, so only the declaration differs.
const OAUTH_KEYS: &str = r#"
	app.setting("app.idp_id", #{ scope: "global", type: "text", "default": "" });
	app.secret("app.idp_secret");
"#;

#[tokio::test]
async fn an_oidc_and_an_oauth2_provider_install_oauth_providers() {
	use mintworks_auth::{OauthProviders, ProviderKind, Verified};
	let src = format!(
		r#"pub async fn main(app) {{ {OAUTH_KEYS}
	app.oauth_provider("oidp", #{{ issuer: "https://id.example.test", clientId: "app.idp_id", clientSecret: "app.idp_secret" }});
	app.oauth_provider("plain", #{{ authorizeUrl: "https://p.example.test/auth", tokenUrl: "https://p.example.test/token",
		userinfoUrl: "https://p.example.test/me", scope: "profile", subject: "id", email: "mail", emailVerified: true,
		autoLink: false, clientId: "app.idp_id", clientSecret: "app.idp_secret" }});
}}"#
	);
	let (_db, app, _router, _store) =
		serve_src("oauth-providers", mintworks_auth::routes::consent_gate(), true, &src, false)
			.await;
	let providers = app.extensions.get::<OauthProviders>().expect("no OauthProviders installed");
	let [oidp, plain] = providers.0.as_slice() else {
		panic!("{} providers installed", providers.0.len());
	};
	assert_eq!((oidp.name.as_str(), oidp.client_id_key), ("oidp", "app.idp_id"));
	assert_eq!(oidp.client_secret_key, "app.idp_secret");
	assert!(
		matches!(&oidp.kind, ProviderKind::Oidc { issuer } if issuer == "https://id.example.test")
	);
	assert_eq!(plain.name, "plain");
	assert!(oidp.auto_link, "autoLink defaults to true");
	assert!(!plain.auto_link);
	assert!(matches!(
		&plain.kind,
		ProviderKind::Oauth2 { subject, email, email_verified: Verified::Trusted, .. }
			if subject == "id" && email == "mail"
	));
}

#[tokio::test]
async fn a_bad_oauth_provider_declaration_fails_the_install() {
	let ids = r#"clientId: "app.idp_id", clientSecret: "app.idp_secret""#;
	let oauth2 = r#"authorizeUrl: "https://p.example.test/a", tokenUrl: "https://p.example.test/t",
		userinfoUrl: "https://p.example.test/u", scope: "s", subject: "id""#;
	for (name, body, want) in [
		(
			"oauth-missing-field",
			format!(r#"app.oauth_provider("p", #{{ {oauth2}, {ids} }});"#),
			"are all required",
		),
		(
			"oauth-issuer-mixed",
			format!(
				r#"app.oauth_provider("p", #{{ issuer: "https://id.example.test", tokenUrl: "https://p.example.test/t", {ids} }});"#
			),
			"issuer excludes the OAuth2 endpoint and field keys",
		),
		(
			"oauth-undeclared-id",
			r#"app.oauth_provider("p", #{ issuer: "https://id.example.test", clientId: "app.nope", clientSecret: "app.idp_secret" });"#
				.to_owned(),
			"clientId 'app.nope' is not an app.setting",
		),
		(
			"oauth-undeclared-secret",
			r#"app.oauth_provider("p", #{ issuer: "https://id.example.test", clientId: "app.idp_id", clientSecret: "app.nope" });"#
				.to_owned(),
			"clientSecret 'app.nope' is not a declared app.secret",
		),
		(
			"oauth-twice",
			format!(
				r#"app.oauth_provider("p", #{{ issuer: "https://id.example.test", {ids} }});
				app.oauth_provider("p", #{{ issuer: "https://id.example.test", {ids} }});"#
			),
			"is declared twice",
		),
	] {
		let src = format!("pub async fn main(app) {{ {OAUTH_KEYS} {body} }}");
		let (_db, builder, _store) =
			install(name, mintworks_auth::routes::consent_gate(), true, &src, true).await;
		let Err(e) = builder else {
			panic!("{name} installed");
		};
		assert!(e.to_string().contains(want), "{name}: {e}");
	}
}

#[tokio::test]
async fn app_hook_on_an_account_hook_name_fails_the_install() {
	let src = r#"pub async fn main(app) { app.hook("auth.account_export", |ctx, input| ()); }"#;
	let (_db, builder, _store) =
		install("hook-account", mintworks_auth::routes::consent_gate(), true, src, true).await;
	let Err(e) = builder else {
		panic!("app.hook(\"auth.account_export\") installed");
	};
	assert!(
		e.to_string().contains(
			r#"app.hook("auth.account_export") is not supported; use app.on_account_export"#
		),
		"{e}"
	);
}

/// The stdlib primitives over one app: IANA conversion across a DST switch, the id minter,
/// and the request helpers (`req.require`/`req.int`/`req.patch`).
const STDLIB: &str = r#"
pub async fn main(app) {
	app.get("/api/tz", tz).public().tier("public");
	app.get("/api/id", id).public().tier("public");
	app.post("/api/req/{n}", reqs).public().tier("public");
}

pub async fn tz(ctx, req) {
	let bad = match time::to_local(0, "Mars/Olympus") { Ok(_) => "", Err(e) => e.code() };
	#{
		summer: time::to_local(1782907200, "Europe/Budapest")?,
		after: time::from_local("2026-03-29T06:00:00", "Europe/Budapest")?,
		before: time::from_local("2026-03-28T06:00:00", "Europe/Budapest")?,
		bad,
	}
}

pub async fn id(ctx, req) {
	let bad = match ids::new("org_") { Ok(_) => "", Err(e) => e.code() };
	#{ id: ids::new("sub_")?, bad }
}

pub async fn reqs(ctx, req) {
	#{ name: req.require("name")?, n: req.int("n")?, limit: req.int("limit")?,
	   patch: req.patch(["name", "note", "gone"])? }
}
"#;

#[tokio::test]
async fn time_to_local_and_from_local_cross_budapest_dst() {
	let (_db, _app, router, _store) =
		serve_src("stdlib-tz", mintworks_auth::routes::consent_gate(), true, STDLIB, false).await;
	let (status, body) = call(&router, "GET", "/api/tz", None, None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(body["summer"], "2026-07-01T14:00:00");
	assert_eq!(body["after"], 1_774_756_800, "06:00 CEST is 04:00Z");
	assert_eq!(body["before"], 1_774_674_000, "06:00 CET is 05:00Z");
	assert_eq!(body["bad"], "E-CORE-VALIDATION");
}

#[tokio::test]
async fn ids_new_mints_an_app_prefix_and_refuses_a_core_one() {
	let (_db, _app, router, _store) =
		serve_src("stdlib-ids", mintworks_auth::routes::consent_gate(), true, STDLIB, false).await;
	let (status, body) = call(&router, "GET", "/api/id", None, None).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	let id = body["id"].as_str().unwrap();
	assert!(id.starts_with("sub_") && id.len() == 30, "{id}");
	assert_eq!(body["bad"], "E-CORE-VALIDATION");
}

#[tokio::test]
async fn req_helpers_require_parse_ints_and_keep_patch_three_state() {
	let (_db, _app, router, _store) =
		serve_src("stdlib-req", mintworks_auth::routes::consent_gate(), true, STDLIB, false).await;
	let ok = r#"{"name":"x","note":null,"other":1}"#;
	let (status, body) = call(&router, "POST", "/api/req/7?limit=20", None, Some(ok)).await;
	assert_eq!(status, StatusCode::OK, "{body}");
	assert_eq!(
		(body["name"].clone(), body["n"].clone(), body["limit"].clone()),
		("x".into(), 7.into(), 20.into())
	);
	assert_eq!(body["patch"], serde_json::json!({ "name": "x", "note": null }));

	for (path, body) in [
		("/api/req/7?limit=20", Some(r#"{"note":1}"#)),
		("/api/req/7?limit=20", None),
		("/api/req/x?limit=20", Some(ok)),
		("/api/req/7", Some(ok)),
	] {
		let (status, json) = call(&router, "POST", path, None, body).await;
		assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body:?}: {json}");
		assert_eq!(err_code(&json), "E-CORE-VALIDATION");
	}
}

/// `sys::each_org` runs its closure in each active org with that org's system ctx; ORG_A's
/// failure is collected and ORG_B still runs after it; an unknown uid in `Some([..])` is skipped.
#[tokio::test]
async fn each_org_isolates_one_orgs_error_and_skips_an_unknown_one() {
	const SRC: &str = r#"
pub async fn main(app) {
	app.on_init(init);
}

pub async fn init(ctx) {
	let failed = sys::each_org(ctx, None, async |t| {
		if auth::org(t).await?.uid == "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C" {
			return Err(err::app(500, "E-APP-A", "a fails"));
		}
		invoice::put_seller(t, #{ seriesCode: "EB", navBaseUrl: "" }).await?;
		Ok(())
	}).await?;
	if failed.len() != 1 || failed[0].0 != "org_01JCZ5X8K9N7QW3M6R2T4V8Y0C"
		|| failed[0].1.code() != "E-APP-A" {
		return Err(err::app(500, "E-APP-FAILED", "each_org did not collect ORG_A alone"));
	}
	let only = ["org_01JCZ5X8K9N7QW3M6R2T4V8Y0Z", "org_01JCZ5X8K9N7QW3M6R2T4V8Y0D"];
	if sys::each_org(ctx, Some(only), async |t| Ok(())).await?.len() != 0 {
		return Err(err::app(500, "E-APP-ONLY", "an unknown org was not skipped"));
	}
}
"#;
	let (_db, _app, _router, store) =
		serve_src("each-org", mintworks_auth::routes::consent_gate(), true, SRC, false).await;
	let org = sqlx::query_scalar::<_, String>(
		"SELECT o.uid FROM sellers s JOIN orgs o ON o.id = s.org_id WHERE s.series_code = 'EB'",
	)
	.fetch_optional(store.read_pool())
	.await
	.unwrap();
	assert_eq!(org.as_deref(), Some(ORG_B), "ORG_B did not run after ORG_A failed");
}

#[tokio::test]
async fn a_bad_member_role_declaration_fails_the_install() {
	for (name, body) in [
		("member-role-one-arg", r#"app.member_role("tutor");"#),
		("member-role-four-args", r#"app.member_role("tutor", "ADMIN", #{}, 1);"#),
		("member-role-int-rank", r#"app.member_role("tutor", 1);"#),
		("member-role-int-inherit", r#"app.member_role("tutor", "ADMIN", #{ inherit: 1 });"#),
		("member-role-unknown-key", r#"app.member_role("tutor", "ADMIN", #{ inherits: false });"#),
	] {
		let src = format!("pub async fn main(app) {{ {body} }}");
		let (_db, builder, _store) =
			install(name, mintworks_auth::routes::consent_gate(), true, &src, true).await;
		let Err(e) = builder else {
			panic!("{name} installed");
		};
		assert!(e.to_string().contains("member_role"), "{name}: {e}");
	}
}

/// `app.member_role` lets the rank reach a child org by default; `#{inherit: false}` stops it
/// at the org the role was set on. Set through `auth::set_member_role`, so the declared flag is
/// what reaches `memberships.inherits`.
#[tokio::test]
async fn an_app_role_rank_reaches_a_child_org_unless_declared_not_to() {
	const CHILD: &str = "org_01JCZ5X8K9N7QW3M6R2T4V8Y0H";
	for (role, reaches) in [("teacher", true), ("tutor", false)] {
		let src = format!(
			r#"
pub async fn main(app) {{
	app.member_role("teacher", "ADMIN");
	app.member_role("tutor", "ADMIN", #{{ inherit: false }});
	app.get("/api/admin", admin).role("org:admin");
	app.on_init(init);
}}

pub async fn init(ctx) {{
	auth::set_member_role(ctx, #{{ org: "{ORG_A}", account: "{ACCOUNT}", appRole: "{role}" }}).await?;
}}

pub async fn admin(ctx, req) {{
	#{{ ok: true }}
}}
"#
		);
		let (_db, builder, store) = install(
			&format!("inherit-{role}"),
			mintworks_auth::routes::consent_gate(),
			true,
			&src,
			false,
		)
		.await;
		let pool = store.write_pool();
		// The seeded OWNER row is not settable: make it a plain MEMBER, and hang CHILD under ORG_A.
		sqlx::query(
			"UPDATE memberships SET role = 'MEMBER' WHERE org_id = (SELECT id FROM orgs WHERE uid = ?)",
		)
		.bind(ORG_A)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO orgs (uid, parent_id, kind, name, owner_account_id, created_at)
			 VALUES (?, (SELECT id FROM orgs WHERE uid = ?), 'SHARED', 'C', 1, 0)",
		)
		.bind(CHILD)
		.bind(ORG_A)
		.execute(pool)
		.await
		.unwrap();
		let (app, router) = builder.unwrap().into_service().await.unwrap();
		let tok = token(&app, CHILD).await;
		let (status, json) = call(&router, "GET", "/api/admin", Some(&tok), None).await;
		if reaches {
			assert_eq!(status, StatusCode::OK, "{role}: {json}");
		} else {
			assert_eq!(
				(status, err_code(&json)),
				(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN"),
				"{role}"
			);
		}
	}
}

// vim: ts=4
