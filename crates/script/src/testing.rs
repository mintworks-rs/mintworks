// SPDX-License-Identifier: MPL-2.0
//! `#[test]` discovery and the in-process client behind `mintworks test`.
//!
//! This lives inside the crate rather than in the binary because `ScriptApp::context` and
//! `Script`'s fields are private: nothing under `bin/` can build a unit or reach the module set
//! a bundle compiles against.

use std::sync::Arc;

use axum::http::Request;
use http_body_util::BodyExt as _;
use mintworks_core::{AppBuilder, error::ClResult};
use rune::{
	ContextError, Hash, Module, Value,
	compile::{CompileVisitor, MetaError, MetaRef, meta},
};

use serde_json::{Value as Json, json};

use crate::{
	Script, ScriptApp, ScriptCtx, error,
	value::{ScriptError, from_json, to_json},
};

/// One discovered `#[test]` function.
pub struct TestFn {
	/// The entry point [`Script::invoke`] takes.
	pub hash: Hash,
	/// The Rune item path, which is also what the filter matches and the runner prints.
	pub name: String,
}

/// Collects `#[test]` functions during compilation.
///
/// rune 0.14's `Options::test` is a no-op, so the attribute survives only as
/// `meta::Kind::Function { is_test: true }` passing through a visitor. Modelled on rune's own
/// `FunctionVisitor` (`src/cli/visitor.rs`), which is private to its CLI.
#[derive(Default)]
pub struct TestVisitor {
	found: Vec<TestFn>,
}

impl TestVisitor {
	#[must_use]
	pub fn into_tests(self) -> Vec<TestFn> {
		self.found
	}
}

impl CompileVisitor for TestVisitor {
	fn register_meta(&mut self, meta: MetaRef<'_>) -> Result<(), MetaError> {
		if let meta::Kind::Function { is_test: true, .. } = &meta.kind {
			self.found.push(TestFn { hash: meta.hash, name: meta.item.to_string() });
		}
		Ok(())
	}
}

/// What one test case can reach: the router the application actually serves, and whatever the
/// harness seeded into its own database before the case ran.
pub struct Harness {
	pub router: axum::Router,
	/// The built app, for helpers that seed an extension rather than a request (`llm_script`).
	pub app: mintworks_core::App,
	/// Handed to script as `test::session()`. The harness owns its shape; the runner in
	/// `bin/mintworks/src/test.rs` fills in `token`, `accountUid` and `orgUid`.
	pub session: Json,
}

tokio::task_local! {
	/// A Rune host function is a free `fn` that captures nothing, so the harness travels the
	/// same way an open transaction does — by task. One invocation is one VM on one task.
	static HARNESS: Arc<Harness>;

	/// `test::set_now`'s pin, read by `time::now`. Per task, so a route the case calls through
	/// `test::request` sees it; a job on the runner's own task does not.
	static NOW: std::cell::Cell<Option<i64>>;

	/// The case's `fs` root, which the shared bundle's `fs::` closures cannot capture: the bundle
	/// is compiled once per suite, a case's temp dir exists only for that case.
	static FS_ROOT: std::path::PathBuf;

	/// Set while `main` runs, which sees no `app.test_env` value, as in a served app.
	static DECLARING: ();
}

/// Runs `f`, the declaration pass.
pub(crate) async fn declaring<F: Future>(f: F) -> F::Output {
	DECLARING.scope((), f).await
}

/// Whether this task is inside [`declaring`].
pub(crate) fn is_declaring() -> bool {
	DECLARING.try_with(|()| ()).is_ok()
}

/// Runs `f` with `fs::` rooted at `root`.
pub(crate) async fn in_fs_root<F: Future>(root: std::path::PathBuf, f: F) -> F::Output {
	FS_ROOT.scope(root, f).await
}

/// The root [`in_fs_root`] set for this task, if any.
pub(crate) fn fs_root() -> Option<std::path::PathBuf> {
	FS_ROOT.try_with(Clone::clone).ok()
}

/// Runs `f` with `harness` reachable from `test::` host functions.
pub async fn with<F: Future>(harness: Arc<Harness>, f: F) -> F::Output {
	NOW.scope(std::cell::Cell::new(None), HARNESS.scope(harness, f)).await
}

/// The instant `test::set_now` pinned for this case, if any.
pub(crate) fn now_override() -> Option<i64> {
	NOW.try_with(std::cell::Cell::get).ok().flatten()
}

/// `test::set_now(ts)` — pins `time::now()` to `ts` for the rest of the case; `()` unpins it.
#[rune::function]
fn set_now(ts: Option<i64>) -> Result<(), ScriptError> {
	harness()?;
	NOW.try_with(|c| c.set(ts))
		.map_err(|_| ScriptError(error::runtime("test::set_now outside a test case")))
}

/// `test::system()` — a System ctx on the root org, source `script.test`: the ctx an
/// `app.every`/`app.job` handler gets, so a case can call one directly. `sys::in_org` accepts
/// it; a call made with it runs on the case's task, so `test::set_now` reaches it.
#[rune::function]
async fn system() -> Result<ScriptCtx, ScriptError> {
	let h = harness()?;
	let ctx = crate::jobs::system_ctx(&h.app, "script.test").await.map_err(ScriptError)?;
	Ok(ScriptCtx::new(h.app.clone(), ctx))
}

/// `test::nav_verdict(uid, verdict)` — records NAV's verdict (`DONE`, `WARN`, `REJECTED`,
/// `FAILED`) on invoice `uid`'s filing, filing it first (claim, post, sent) when it has none, so
/// a case can reach what follows a NAV answer without a NAV endpoint.
#[rune::function]
async fn nav_verdict(uid: String, verdict: String) -> Result<(), ScriptError> {
	use mintworks_core::prelude::Timestamp;
	use mintworks_invoice::ids::InvoiceId;
	use mintworks_invoice::store::InvoiceStore;
	use mintworks_nav::submission::{NavOp, NavVerdict};
	let h = harness()?;
	let fail = |m: String| ScriptError(error::runtime(format!("test::nav_verdict: {m}")));
	let verdict = match verdict.as_str() {
		"DONE" => NavVerdict::Done,
		"WARN" => NavVerdict::Warn,
		"REJECTED" => NavVerdict::Rejected,
		"FAILED" => NavVerdict::Failed,
		v => return Err(fail(format!("unknown verdict {v}"))),
	};
	let invoices = h
		.app
		.extensions
		.get::<Arc<dyn InvoiceStore>>()
		.cloned()
		.ok_or_else(|| fail("no InvoiceStore".into()))?;
	let inv = invoices
		.invoice_by_uid(None, &InvoiceId::parse(&uid)?)
		.await?
		.ok_or_else(|| fail(format!("no invoice {uid}")))?;
	let nav = mintworks_nav::store::store(&h.app)?;
	let now = Timestamp::now();
	let row = if let Some(f) = nav.filing_by_invoice(inv.id).await? {
		f.row
	} else {
		let (batch, _) = nav
			.claim_batch(inv.seller_id, NavOp::Create, &[inv.id], false)
			.await?
			.ok_or_else(|| fail("claim_batch got no row".into()))?;
		let row = nav
			.filing_by_invoice(inv.id)
			.await?
			.ok_or_else(|| fail("no filing after claim".into()))?
			.row;
		if !nav.begin_post(batch.id, "", &[(row.id, 1)], now).await?
			|| !nav.set_sent(batch.id, "TEST").await?
		{
			return Err(fail("could not send the batch".into()));
		}
		row
	};
	if !nav.finish(row.id, verdict, None, now).await? {
		return Err(fail("the filing is not awaiting a verdict".into()));
	}
	Ok(())
}

/// A bundle compiled for a suite: the discovery build makes it, every case's build reuses it.
///
/// What the `Context` captured is shared by all cases, so nothing in it may be per case: the
/// `fs::` root sits on each case's [`Script`], the harness and `test::set_now`'s pin travel by
/// task.
pub struct Suite {
	/// The bundle under this build's own limits ([`Script::share`]).
	pub script: Arc<Script>,
	pub tests: Arc<[TestFn]>,
	test_env: crate::io::TestEnv,
}

impl ScriptApp {
	/// [`install`](ScriptApp::install), plus the compiled bundle and its `#[test]` functions.
	/// `shared` is the discovery build's [`Suite`]; `None` compiles, and so discovers.
	///
	/// The router is *not* returned here: `AppBuilder::into_service` composes the same stack
	/// production serves, so a test meets the real rate limiter and the real error envelope.
	///
	/// # Errors
	/// As [`install`](ScriptApp::install).
	pub async fn install_tests<F>(
		self,
		builder: AppBuilder,
		features: F,
		shared: Option<&Suite>,
		fs_root: std::path::PathBuf,
	) -> ClResult<(AppBuilder, Suite)>
	where
		F: FnOnce(AppBuilder, &std::collections::BTreeSet<String>) -> ClResult<AppBuilder>,
	{
		let suite = if let Some(s) = shared {
			Suite {
				script: Arc::new(s.script.share()),
				tests: Arc::clone(&s.tests),
				test_env: Arc::clone(&s.test_env),
			}
		} else {
			let mut visitor = TestVisitor::default();
			let test_env = crate::io::TestEnv::default();
			let script = Arc::new(self.compile(&test_env, Some(&mut visitor))?);
			Suite { script, tests: visitor.into_tests().into(), test_env }
		};
		suite.script.set_fs_root(fs_root);
		let (script, test_env) = (Arc::clone(&suite.script), Arc::clone(&suite.test_env));
		let builder = self.install_compiled(builder, features, script, Some(test_env)).await?;
		Ok((builder, suite))
	}
}

/// Runs one case with `harness` in scope and maps its outcome.
///
/// The convention is rune's own (`src/cli/tests.rs`): a case that returns `None` failed, and
/// `Err((code, msg))` has already become a framework error inside [`Script::invoke`]. Anything
/// else — including the usual unit — passed.
///
/// # Errors
/// Whatever the case raised, or `E-SCRIPT-RUNTIME` for a `None` return.
pub async fn run_test(script: &Script, test: &TestFn, harness: Arc<Harness>) -> ClResult<()> {
	let value: Value = with(harness, script.invoke(test.hash, ())).await?;
	match rune::from_value::<Option<Value>>(value) {
		Ok(None) => Err(error::runtime("the test returned None")),
		_ => Ok(()),
	}
}

fn harness() -> Result<Arc<Harness>, ScriptError> {
	HARNESS
		.try_with(Arc::clone)
		.map_err(|_| ScriptError(error::runtime("test:: is only available under `mintworks test`")))
}

/// `test::request(method, path, token, body)` — one request against the app's own router.
///
/// Returns `#{status, body}`; `body` is `()` when the response carries none, which is what a
/// 204 answers with. A body that is not JSON also comes back as `text`. A non-2xx is *not* an error: asserting on the envelope is the point.
#[rune::function]
async fn request(
	method: String,
	path: String,
	token: Option<String>,
	body: Value,
) -> Result<Value, ScriptError> {
	send(method, path, token, body, Json::Null).await
}

/// `test::request_with(method, path, token, body, headers)` — `test::request` plus extra request
/// headers, `headers` an object of name → string (or `()` for none). It may override
/// `content-type`; a header named here is added after the defaults.
#[rune::function]
async fn request_with(
	method: String,
	path: String,
	token: Option<String>,
	body: Value,
	headers: Value,
) -> Result<Value, ScriptError> {
	send(method, path, token, body, to_json(&headers)?).await
}

async fn send(
	method: String,
	path: String,
	token: Option<String>,
	body: Value,
	headers: Json,
) -> Result<Value, ScriptError> {
	let h = harness()?;
	let body = match to_json(&body)? {
		Json::Null => Vec::new(),
		json => json.to_string().into_bytes(),
	};
	let extra = match headers {
		Json::Null => serde_json::Map::new(),
		Json::Object(map) => map,
		_ => {
			return Err(ScriptError(error::runtime(format!(
				"{method} {path}: headers must be an object of name -> string"
			))));
		}
	};

	let mut req = Request::builder().method(method.as_str()).uri(&path);
	if let Some(token) = token {
		req = req.header("authorization", format!("Bearer {token}"));
	}
	if !extra.keys().any(|k| k.eq_ignore_ascii_case("content-type")) {
		req = req.header("content-type", "application/json");
	}
	for (name, value) in &extra {
		let Json::String(value) = value else {
			return Err(ScriptError(error::runtime(format!(
				"{method} {path}: header {name} must be a string"
			))));
		};
		req = req.header(name.as_str(), value.as_str());
	}
	let req = req
		.body(axum::body::Body::from(body))
		.map_err(|e| ScriptError(error::runtime(format!("{method} {path}: {e}"))))?;

	let res = tower::ServiceExt::oneshot(h.router.clone(), req)
		.await
		.map_err(|e| ScriptError(error::runtime(format!("{method} {path}: {e}"))))?;
	let status = res.status();
	let bytes = res
		.into_body()
		.collect()
		.await
		.map_err(|e| ScriptError(error::runtime(format!("{method} {path}: {e}"))))?
		.to_bytes();
	// A non-JSON body (an SSE stream) is also handed back raw, as `text`.
	let out = match serde_json::from_slice::<Json>(&bytes) {
		Ok(body) => json!({ "status": i64::from(status.as_u16()), "body": body }),
		Err(_) => json!({
			"status": i64::from(status.as_u16()),
			"body": Json::Null,
			"text": String::from_utf8_lossy(&bytes),
		}),
	};
	from_json(&out).map_err(ScriptError)
}

/// `test::session()` — the account, org and bearer token the harness seeded for this case.
#[rune::function]
fn session() -> Result<Value, ScriptError> {
	from_json(&harness()?.session).map_err(ScriptError)
}

/// `test::llm_script(["text", #{toolCalls: [#{id, name, arguments}]}, …])` — queues canned
/// completions for every `fake`-kind provider, consumed one per provider call in order.
#[cfg(feature = "ai")]
#[rune::function]
fn llm_script(items: Value) -> Result<(), ScriptError> {
	use mintworks_llm::{Canned, LlmState, ToolCall};
	let h = harness()?;
	let state = h.app.extensions.get::<LlmState>().ok_or_else(|| {
		ScriptError(error::runtime("test::llm_script needs app.feature(\"llm\")"))
	})?;
	let Json::Array(items) = to_json(&items)? else {
		return Err(ScriptError(error::runtime("test::llm_script takes an array")));
	};
	for item in items {
		let canned = match item {
			Json::String(text) => Canned::text(text),
			Json::Object(mut o) => {
				let calls = o.remove("toolCalls").unwrap_or(Json::Null);
				let calls = calls.as_array().cloned().unwrap_or_default();
				let calls = calls
					.iter()
					.map(|c| ToolCall {
						id: c["id"].as_str().unwrap_or_default().to_owned(),
						name: c["name"].as_str().unwrap_or_default().to_owned(),
						arguments: c["arguments"].as_str().unwrap_or_default().to_owned(),
					})
					.collect();
				let mut canned = Canned::tool_calls(calls);
				o.get("text")
					.and_then(Json::as_str)
					.unwrap_or_default()
					.clone_into(&mut canned.text);
				canned
			}
			other => {
				return Err(ScriptError(error::runtime(format!(
					"test::llm_script: an item is a string or #{{text, toolCalls}}, not {other}"
				))));
			}
		};
		state.fake_queue().push(canned);
	}
	Ok(())
}

/// `test::llm_requests()` → `[#{messages, tools}]`: what the `fake` provider was sent since the
/// last call, oldest first. `messages` are in the OpenAI wire shape (`role`, `content`,
/// `tool_calls[].function.{name,arguments}`, `tool_call_id`); `tools` holds names.
#[cfg(feature = "ai")]
#[rune::function]
fn llm_requests() -> Result<Value, ScriptError> {
	use mintworks_llm::LlmState;
	let h = harness()?;
	let state = h.app.extensions.get::<LlmState>().ok_or_else(|| {
		ScriptError(error::runtime("test::llm_requests needs app.feature(\"llm\")"))
	})?;
	let out = state
		.fake_queue()
		.take_requests()
		.iter()
		.map(|r| {
			Ok(json!({
				"messages": serde_json::to_value(&r.messages)
					.map_err(|e| ScriptError(error::runtime(e.to_string())))?,
				"tools": r.tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
			}))
		})
		.collect::<Result<Vec<Json>, ScriptError>>()?;
	from_json(&Json::Array(out)).map_err(ScriptError)
}

/// `test::search_fixture(#{searches: [[#{title, url, snippet}, …], …], pages: [#{url, title, text}]})`
/// — feeds the `fake` search provider (one hit list per search, in order) and fetcher (by url).
#[cfg(feature = "ai")]
#[rune::function]
fn search_fixture(fixture: Value) -> Result<(), ScriptError> {
	use mintworks_search::{Fixtures, Page, SearchHit};
	#[derive(serde::Deserialize)]
	#[serde(deny_unknown_fields)]
	struct PageArg {
		url: String,
		#[serde(default)]
		title: String,
		text: String,
	}
	#[derive(serde::Deserialize)]
	#[serde(default, deny_unknown_fields)]
	#[derive(Default)]
	struct Arg {
		searches: Vec<Vec<SearchHit>>,
		pages: Vec<PageArg>,
	}
	let h = harness()?;
	let fixtures = h.app.extensions.get::<Fixtures>().ok_or_else(|| {
		ScriptError(error::runtime("test::search_fixture needs app.feature(\"search\")"))
	})?;
	let arg: Arg = serde_json::from_value(to_json(&fixture)?)
		.map_err(|e| ScriptError(error::runtime(format!("test::search_fixture: {e}"))))?;
	arg.searches.into_iter().for_each(|hits| fixtures.push_search(hits));
	for p in arg.pages {
		fixtures.put_page(Page { url: p.url, title: p.title, text: p.text, tokens: None });
	}
	Ok(())
}

/// The scripted `fake` gateway `mintworks test` registers (`recurring: true`): `start`,
/// `fetch_state` and `charge_recurring` each pop the next state `test::payments` queued, and
/// answer `PENDING` once the queue is empty. Refunds always succeed in full.
#[derive(Default)]
pub struct FakePayments {
	queue: std::sync::Mutex<std::collections::VecDeque<mintworks_billing::provider::PaymentState>>,
	seq: std::sync::atomic::AtomicU64,
}

impl FakePayments {
	fn pop(&self) -> mintworks_billing::provider::PaymentState {
		self.queue
			.lock()
			.ok()
			.and_then(|mut q| q.pop_front())
			.unwrap_or(mintworks_billing::provider::PaymentState::Pending)
	}

	fn started(&self, redirect: Option<String>) -> mintworks_billing::provider::StartedPayment {
		let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		mintworks_billing::provider::StartedPayment {
			provider_ref: format!("fake-{n}"),
			redirect_url: redirect,
			state: self.pop(),
		}
	}
}

#[async_trait::async_trait]
impl mintworks_billing::provider::PaymentProvider for FakePayments {
	fn id(&self) -> &'static str {
		"fake"
	}

	fn capabilities(&self) -> mintworks_billing::provider::ProviderCaps {
		mintworks_billing::provider::ProviderCaps {
			reservation: false,
			recurring: true,
			partial_refund: true,
		}
	}

	async fn start(
		&self,
		req: &mintworks_billing::provider::StartPayment,
	) -> ClResult<mintworks_billing::provider::StartedPayment> {
		Ok(self.started(Some(req.redirect_url.clone())))
	}

	async fn fetch_state(
		&self,
		_provider_ref: &str,
	) -> ClResult<mintworks_billing::provider::PaymentState> {
		Ok(self.pop())
	}

	async fn refund(
		&self,
		_provider_ref: &str,
		amount: mintworks_core::money::Money,
		_request_id: &str,
	) -> ClResult<mintworks_billing::provider::RefundResult> {
		Ok(mintworks_billing::provider::RefundResult {
			refunded: amount,
			state: mintworks_billing::provider::PaymentState::Succeeded,
		})
	}

	async fn charge_recurring(
		&self,
		_token: &str,
		_req: &mintworks_billing::provider::StartPayment,
	) -> ClResult<mintworks_billing::provider::StartedPayment> {
		Ok(self.started(None))
	}

	fn parse_callback(
		&self,
		_headers: &axum::http::HeaderMap,
		body: &[u8],
	) -> ClResult<mintworks_billing::provider::CallbackRef> {
		Ok(mintworks_billing::provider::CallbackRef {
			provider_ref: String::from_utf8_lossy(body).into_owned(),
		})
	}
}

/// `test::payments([#{state: "Succeeded"}, …])` — queues states for the `fake` gateway, one
/// per `start`/`fetch_state`/`charge_recurring` call. A state is `Succeeded` or `SUCCEEDED`.
#[rune::function]
fn payments(items: Value) -> Result<(), ScriptError> {
	let h = harness()?;
	let fake = h.app.extensions.get::<Arc<FakePayments>>().ok_or_else(|| {
		ScriptError(error::runtime("test::payments needs app.feature(\"billing\")"))
	})?;
	let Json::Array(items) = to_json(&items)? else {
		return Err(ScriptError(error::runtime("test::payments takes an array")));
	};
	let mut q = fake
		.queue
		.lock()
		.map_err(|_| ScriptError(error::runtime("test::payments: poisoned")))?;
	for item in items {
		let name = item["state"].as_str().unwrap_or_default();
		// `Succeeded` → `SUCCEEDED`, `AwaitingUser` → `AWAITING_USER`.
		let mut screaming = String::new();
		for (i, ch) in name.chars().enumerate() {
			if i > 0
				&& ch.is_ascii_uppercase()
				&& !name.chars().nth(i - 1).is_some_and(|p| p.is_ascii_uppercase() || p == '_')
			{
				screaming.push('_');
			}
			screaming.push(ch.to_ascii_uppercase());
		}
		let state = screaming.parse().map_err(|_| {
			ScriptError(error::runtime(format!("test::payments: unknown state '{name}'")))
		})?;
		q.push_back(state);
	}
	Ok(())
}

/// `test::signup(#{email, refCode})` — registers and activates `email` carrying the ref code, as a
/// browser would, and answers `#{token, accountUid, orgUid}` for the new account's own org.
/// Consents name the version currently published for `en` — `v1` when the app ships no `legal/`
/// (the harness seeds that), else the content hash `publish_legal` derives — for `TOS`, `PRIVACY`
/// and every required `app.consent` kind.
#[rune::function]
async fn signup(arg: Value) -> Result<Value, ScriptError> {
	let h = harness()?;
	let arg = to_json(&arg)?;
	let email = arg["email"].as_str().unwrap_or_default().to_owned();
	let fail = |e: mintworks_core::error::Error| ScriptError(e);
	let store = mintworks_auth::routes::store(&h.app).map_err(fail)?;
	let mut kinds =
		vec![mintworks_auth::store::LegalKind::Tos, mintworks_auth::store::LegalKind::Privacy];
	// Required `app.consent` kinds too, or registration refuses.
	for (kind, d) in mintworks_auth::consent::ConsentKinds::all(&h.app) {
		if d.required {
			kinds.push(kind);
		}
	}
	let now = mintworks_core::types::Timestamp::now();
	let mut consents = Vec::with_capacity(kinds.len());
	for kind in kinds {
		let version = store
			.current_legal_doc(kind.clone(), "en", now)
			.await
			.map_err(fail)?
			.map_or_else(|| "v1".to_owned(), |d| d.version);
		consents.push(json!({ "kind": kind.as_str(), "version": version }));
	}
	let consents = serde_json::from_value(Json::Array(consents))
		.map_err(|e| ScriptError(error::runtime(format!("test::signup: {e}"))))?;
	let auth = mintworks_auth::Auth::new(h.app.clone());
	// No `ip`: a caller that did not come off a socket owes no proof of work.
	let ctx = mintworks_core::ctx::Ctx::public("test.signup");
	auth.register(
		&ctx,
		&mintworks_auth::Registration {
			email: email.clone(),
			consents,
			ref_code: arg["refCode"].as_str().or_else(|| arg["ref"].as_str()).map(str::to_owned),
			..mintworks_auth::Registration::default()
		},
	)
	.await
	.map_err(fail)?;
	let account = store.account_by_email(&email).await.map_err(fail)?.ok_or_else(|| {
		ScriptError(error::runtime(format!("test::signup: {email} was not created")))
	})?;
	let token = mintworks_auth::activation_token(&h.app, &account).await.map_err(fail)?;
	let tokens = auth
		.activate(&ctx, &token, Some("correct horse battery".to_owned()))
		.await
		.map_err(fail)?;
	let body = serde_json::to_value(&tokens.body)
		.map_err(|e| ScriptError(error::runtime(format!("test::signup: {e}"))))?;
	from_json(&json!({
		"token": tokens.access_token,
		"accountUid": body["account"]["uid"],
		"orgUid": body["org"]["uid"],
	}))
	.map_err(ScriptError)
}

/// Installed only when compiling for tests, so a served bundle cannot reach it.
///
/// # Errors
/// Whatever Rune raises registering the functions.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["test"])?;
	m.function_meta(request)?;
	m.function_meta(request_with)?;
	m.function_meta(session)?;
	m.function_meta(payments)?;
	m.function_meta(signup)?;
	m.function_meta(set_now)?;
	m.function_meta(system)?;
	m.function_meta(nav_verdict)?;
	#[cfg(feature = "ai")]
	m.function_meta(llm_script)?;
	#[cfg(feature = "ai")]
	m.function_meta(llm_requests)?;
	#[cfg(feature = "ai")]
	m.function_meta(search_fixture)?;
	Ok(m)
}

// vim: ts=4
