// SPDX-License-Identifier: MPL-2.0
//! Script job and init handlers, registered onto the framework's one job runner.
//!
//! The `Ctx` a handler receives is minted here, never by the script: `Actor::System` is the most
//! privileged actor there is, so its `source` is interned to `&'static str` **at load time**
//! from the registered name and can carry nothing computed during a call.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use mintworks_auth::hooks::{AccountErase, AccountExport, ExportInput, OrgDeleted};
use mintworks_auth::store::AccountStatus;
use mintworks_core::{
	App, AppBuilder, Ctx, Error,
	error::ClResult,
	hooks::NamedHookFn,
	ids::{AccountId, OrgId},
	job::{Job, JobOrigin, Next, Runner},
	types::Timestamp,
};
use rune::{
	ContextError, Hash, Module, Value,
	runtime::{FromValue, Function, Ref, RuntimeError},
};

use crate::{
	ScriptCtx, ScriptRuntime, error,
	routes::{AccountHook, Decl, Decls, intern},
	value::{ScriptError, to_json},
	vm::Script,
};

/// How a declared job is scheduled.
pub enum Schedule {
	/// `app.job(kind, h)` — enqueued by something else.
	Once,
	/// `app.every(kind, secs, h)` — each completion re-enqueues the same payload.
	Every(i64),
	/// `app.next(kind, h)` — the handler decides its own next run.
	Next,
}

pub struct JobDecl {
	pub kind: String,
	pub entry: Hash,
	pub schedule: Schedule,
}

#[rune::function(instance)]
pub(crate) fn job(this: &Decl, kind: String, handler: Function) {
	this.push_job(JobDecl { kind, entry: handler.type_hash(), schedule: Schedule::Once });
}

#[rune::function(instance)]
pub(crate) fn every(this: &Decl, kind: String, every_secs: i64, handler: Function) {
	this.push_job(JobDecl {
		kind,
		entry: handler.type_hash(),
		schedule: Schedule::Every(every_secs),
	});
}

#[rune::function(instance)]
pub(crate) fn next(this: &Decl, kind: String, handler: Function) {
	this.push_job(JobDecl { kind, entry: handler.type_hash(), schedule: Schedule::Next });
}

#[rune::function(instance)]
pub(crate) fn on_init(this: &Decl, handler: Function) {
	this.push_init(handler.type_hash());
}

/// `app.on_event(kind, fn(ctx, event))` — `kind` a declared dotted event name (`invoice.issued`),
/// `event` its JSON (fields plus `kind`). An undeclared name fails the boot.
#[rune::function(instance)]
pub(crate) fn on_event(this: &Decl, kind: String, handler: Function) {
	this.push_event(kind, handler.type_hash());
}

/// `app.hook(name, fn(ctx, input))` — `name` a declared hook point (`invoice.before_issue`), `input`
/// its JSON. Returning `Err(err::…)` (or failing) vetoes the operation. An undeclared name fails
/// the boot.
#[rune::function(instance)]
pub(crate) fn hook(this: &Decl, name: String, handler: Function) {
	this.push_hook(name, handler.type_hash());
}

/// `app.on_account_export(fn(ctx, account_uid))` — the returned value is the export's `"script"`
/// section.
#[rune::function(instance)]
pub(crate) fn on_account_export(this: &Decl, handler: Function) {
	this.push_account_hook(AccountHook::Export, handler.type_hash());
}

/// `app.on_account_erase(fn(ctx, account_uid))` — runs before the account is anonymised, and
/// again on a retried erasure, so it must be idempotent.
#[rune::function(instance)]
pub(crate) fn on_account_erase(this: &Decl, handler: Function) {
	this.push_account_hook(AccountHook::Erase, handler.type_hash());
}

/// `app.on_org_deleted(fn(ctx, org_uid))` — runs after a shared org is deleted; an error is
/// logged by the caller, never retried.
#[rune::function(instance)]
pub(crate) fn on_org_deleted(this: &Decl, handler: Function) {
	this.push_account_hook(AccountHook::OrgDeleted, handler.type_hash());
}

/// The `source` an init handler's `System` ctx carries. A job's is its registered kind — the
/// name that also appears in the `jobs` table — but `on_init` declares no name of its own.
pub const INIT_SOURCE: &str = "script.on_init";

/// Registers every declared job handler on `runner`.
///
/// # Errors
/// `E-SCRIPT-COMPILE` when a job kind will not intern, or is already registered.
pub fn register(
	runner: &mut Runner,
	app: &App,
	script: &Arc<Script>,
	decls: &Decls,
) -> ClResult<()> {
	for decl in &decls.jobs {
		// A Rust consumer may override a kind on purpose; a script silently replacing
		// `SWEEP_JOBS` or `SEND_EMAIL` is a typo, not a decision.
		if runner.contains(&decl.kind) {
			return Err(crate::error::compile(format!(
				"job kind '{}' is already registered by the framework",
				decl.kind
			)));
		}
		// One `&'static str` serves as both the runner's `kind` and the ctx's `source`: the
		// runner holds kinds for the process's life, so interning is what they need anyway.
		let kind = intern(&decl.kind)?;
		let (script, app, entry) = (Arc::clone(script), app.clone(), decl.entry);
		match decl.schedule {
			Schedule::Once => runner.register(kind, move |job| {
				let (script, app) = (Arc::clone(&script), app.clone());
				async move { run::<Discard>(&script, entry, &app, kind, job).await.map(|_| ()) }
			}),
			Schedule::Every(secs) => runner.register_periodic(kind, secs, move |job| {
				let (script, app) = (Arc::clone(&script), app.clone());
				async move { run::<Discard>(&script, entry, &app, kind, job).await.map(|_| ()) }
			}),
			Schedule::Next => runner.register_next(kind, move |job| {
				let (script, app) = (Arc::clone(&script), app.clone());
				async move { run::<Rescheduled>(&script, entry, &app, kind, job).await.map(|r| r.0) }
			}),
		}
		runner.confinable(kind);
	}
	Ok(())
}

/// A job or init handler acts for the deployment's root org. `Ctx::system` leaves `org_id`
/// unset and `Ctx::org()` then raises `E-AUTH-FORBIDDEN`, so without this *every* org-scoped
/// call fails from `on_init`. A handler working for an org moves with `sys::in_org`.
pub(crate) async fn system_ctx(app: &App, source: &'static str) -> ClResult<Ctx> {
	Ok(Ctx::system(source).with_org(app.store.root_org_id().await?))
}

/// A confined job runs as `sys::escalate` would have left its enqueuer: System, but only in
/// the origin org, so `sys::in_org`/`sys::orgs`/operator calls refuse.
async fn confined_ctx(app: &App, kind: &str, source: &'static str, o: JobOrigin) -> ClResult<Ctx> {
	let gone = |why: &str| {
		Err(Error::coded(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN", format!("job {kind}: {why}")))
	};
	let Some(acc) = o.on_behalf_of else {
		return gone("it acts for no account");
	};
	let active = mintworks_auth::routes::store(app)?
		.account_by_id(acc)
		.await?
		.is_some_and(|a| a.status == AccountStatus::Active);
	// `org_role` is `None` for a gone or suspended org too: terminal, the job does not wait.
	if !active || app.store.org_role(acc, o.org_id).await?.is_none() {
		return gone("the account it acts for is no longer a member of a live org");
	}
	// Org and account too: SQLite may reuse a deleted key's rowid.
	if let Some(k) = o.key_id
		&& !app.store.api_key_by_id(k).await?.is_some_and(|key| {
			key.usable(Timestamp::now()) && key.org_id == o.org_id && key.account_id == acc
		}) {
		return gone("the API key that queued it is no longer valid");
	}
	Ok(Ctx {
		escalated: true,
		on_behalf_of: o.on_behalf_of,
		via_key_id: o.key_id,
		..Ctx::system(source).with_org(o.org_id)
	})
}

async fn run<T: FromValue>(
	script: &Script,
	entry: Hash,
	app: &App,
	source: &'static str,
	job: Job,
) -> ClResult<T> {
	let payload = payload(&job)?;
	let ctx = match job.origin {
		Some(o) => confined_ctx(app, &job.kind, source, o).await?,
		None => system_ctx(app, source).await?,
	};
	let ctx = ScriptCtx::new(app.clone(), ctx);
	script.invoke(entry, (ctx, crate::routes::Arg(payload))).await
}

/// An empty payload is legitimately absent; a non-empty one that is not JSON is an error, not
/// a `Null` the handler runs against — swallowing it marked the row done instead of retrying.
fn payload(job: &Job) -> ClResult<serde_json::Value> {
	if job.payload.trim().is_empty() {
		return Ok(serde_json::Value::Null);
	}
	serde_json::from_str(&job.payload)
		.map_err(|e| crate::error::runtime(format!("job {}: payload is not JSON: {e}", job.kind)))
}

/// Runs every declared `on_init` handler, in declaration order.
///
/// # Errors
/// Whatever a handler raises; a failing init fails the boot, as `AppBuilder::on_init` intends.
pub async fn init(script: &Script, app: &App, entries: &[Hash]) -> ClResult<()> {
	let source = intern(INIT_SOURCE)?;
	for entry in entries {
		let ctx = ScriptCtx::new(app.clone(), system_ctx(app, source).await?);
		let _: Discard = script.invoke(*entry, (ctx,)).await?;
	}
	Ok(())
}

/// The `source` an event handler's `System` ctx carries.
pub const EVENT_SOURCE: &str = "script.on_event";

/// Runs the `app.on_event` handlers declared for one kind, in declaration order, on that
/// event's JSON. Registered by name, so `mintworks_core::hooks::emit` runs it after the
/// subscribers registered before it and logs its error, never raising it.
///
/// # Errors
/// The first handler's error; the handlers after it do not run.
pub async fn dispatch(
	script: &Script,
	app: &App,
	entries: &[Hash],
	payload: serde_json::Value,
) -> ClResult<()> {
	for entry in entries {
		let ctx = ScriptCtx::new(app.clone(), system_ctx(app, intern(EVENT_SOURCE)?).await?);
		let _: Discard = script.invoke(*entry, (ctx, crate::routes::Arg(payload.clone()))).await?;
	}
	Ok(())
}

/// Registers each `app.hook(name, fn)` by name, in declaration order.
///
/// The body runs on the operation's task — so an owner's in-tx transaction, which is
/// task-scoped, is the one its framework writes join — under the operation's own `Ctx`. Inside
/// such a transaction its deadline is `script.tx_timeout_ms`, as it holds the writer.
pub fn hooks(
	mut builder: AppBuilder,
	script: &Arc<Script>,
	hooks: &[(String, Hash)],
) -> AppBuilder {
	for (name, entry) in hooks {
		let (script, entry) = (Arc::clone(script), *entry);
		let f: NamedHookFn = Arc::new(move |app: App, ctx: Ctx, input: serde_json::Value| {
			let script = Arc::clone(&script);
			Box::pin(async move { hook_call(&script, &app, ctx, entry, input).await })
				as Pin<Box<dyn Future<Output = ClResult<()>> + Send>>
		});
		builder = builder.hook_named(name.clone(), f);
	}
	builder
}

async fn hook_call(
	script: &Script,
	app: &App,
	ctx: Ctx,
	entry: Hash,
	input: serde_json::Value,
) -> ClResult<()> {
	let deadline = if crate::tx::in_block() {
		let ms = app.settings.int("script.tx_timeout_ms").await?;
		Some(Duration::from_millis(u64::try_from(ms).unwrap_or(crate::tx::DEFAULT_TX_TIMEOUT_MS)))
	} else {
		None
	};
	let args = (ScriptCtx::new(app.clone(), ctx), crate::routes::Arg(input));
	let _: Discard = script.invoke_with(entry, args, deadline).await?;
	Ok(())
}

/// The `source` an account hook's `System` ctx carries.
pub const ACCOUNT_SOURCE: &str = "script.account_data";

/// Registers the script's `app.on_account_export/erase/on_org_deleted` handlers on
/// `mintworks-auth`'s hook points; the export's section is `"script"`.
pub fn account_hooks(
	mut builder: AppBuilder,
	script: &Arc<Script>,
	export: Option<Hash>,
	erase: Option<Hash>,
	org_deleted: Option<Hash>,
) -> AppBuilder {
	if let Some(entry) = export {
		let script = Arc::clone(script);
		builder = builder.hook::<AccountExport, _, _>(move |app, _, input: ExportInput| {
			let script = Arc::clone(&script);
			async move {
				let section = account_call::<Json>(&script, &app, entry, input.account.as_str());
				input.section("script", section.await?.0?)
			}
		});
	}
	if let Some(entry) = erase {
		let script = Arc::clone(script);
		builder = builder.hook::<AccountErase, _, _>(move |app, _, acc: AccountId| {
			let script = Arc::clone(&script);
			async move { account_call::<Discard>(&script, &app, entry, acc.as_str()).await.map(|_| ()) }
		});
	}
	if let Some(entry) = org_deleted {
		let script = Arc::clone(script);
		builder = builder.hook::<OrgDeleted, _, _>(move |app, _, org: OrgId| {
			let script = Arc::clone(&script);
			async move {
				// Logged, not returned: an `Err` would skip the implementations after this one.
				if let Err(e) = account_call::<Discard>(&script, &app, entry, org.as_str()).await {
					tracing::error!(org = org.as_str(), "script org_deleted: {e}");
				}
				Ok(())
			}
		});
	}
	builder
}

async fn account_call<T: FromValue>(
	script: &Script,
	app: &App,
	entry: Hash,
	uid: &str,
) -> ClResult<T> {
	let ctx = ScriptCtx::new(app.clone(), system_ctx(app, intern(ACCOUNT_SOURCE)?).await?);
	script.invoke(entry, (ctx, uid.to_owned())).await
}

/// A handler's return value as JSON, converted inside `FromValue` for the reason `Discard` gives.
struct Json(ClResult<serde_json::Value>);

impl FromValue for Json {
	fn from_value(value: Value) -> Result<Self, RuntimeError> {
		Ok(Self(crate::value::to_json(&value)))
	}
}

/// A handler's return value, thrown away. `rune::Value` is not `Send`, so the future of an
/// `invoke::<Value>` cannot be the `Send` one the job runner needs.
struct Discard;

impl FromValue for Discard {
	fn from_value(_: Value) -> Result<Self, RuntimeError> {
		Ok(Self)
	}
}

/// What an `app.next` handler returns: a unix timestamp to run again at, or `()` for done.
struct Rescheduled(Next);

impl FromValue for Rescheduled {
	fn from_value(value: Value) -> Result<Self, RuntimeError> {
		// Only `()` means done: any other non-integer is an error, never a silently ended chain.
		if crate::api::is_unit(&value) {
			return Ok(Self(Next::Done));
		}
		Ok(Self(Next::Again { at: Timestamp(i64::from_value(value)?) }))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn job(payload: &str) -> Job {
		Job { id: 1, kind: "k".to_owned(), payload: payload.to_owned(), attempts: 0, origin: None }
	}

	#[test]
	fn a_malformed_payload_is_an_error() {
		assert!(payload(&job("")).unwrap().is_null());
		assert!(payload(&job("  ")).unwrap().is_null());
		assert_eq!(payload(&job(r#"{"a":1}"#)).unwrap(), serde_json::json!({ "a": 1 }));
		assert_eq!(payload(&job("{not json")).unwrap_err().parts().1, crate::E_RUNTIME);
	}

	#[test]
	fn a_non_timestamp_reschedule_is_an_error() {
		let at = |v: Value| Rescheduled::from_value(v).map(|r| r.0);
		assert!(matches!(at(Value::from(90i64)).unwrap(), Next::Again { at: Timestamp(90) }));
		assert!(matches!(at(Value::from(())).unwrap(), Next::Done));
		assert!(at(rune::to_value("90").unwrap()).is_err());
	}
}

/// `jobs::enqueue(ctx, kind, payload, #{run_at?, dedup_key?})` — queues one run of an `app.job`
/// kind. A row write, so allowed inside `tx::run`, where it lands only on commit. Answers the job id, or `()` when `dedup_key` is already queued.
/// Through `job::enqueue_as`: from a request ctx the job runs confined to that ctx's org, and
/// an anonymous ctx is `E-AUTH-FORBIDDEN`.
#[rune::function]
async fn enqueue(
	c: Ref<ScriptCtx>,
	kind: String,
	payload: Value,
	opts: Value,
) -> Result<Option<i64>, ScriptError> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let declared = app
		.extensions
		.get::<ScriptRuntime>()
		.is_some_and(|rt| rt.job_kinds.contains(&kind));
	if !declared {
		return Err(ScriptError(error::runtime(format!(
			"jobs::enqueue: {kind} is not a kind this app declared with app.job"
		))));
	}
	let payload = serde_json::to_string(&to_json(&payload)?)
		.map_err(|e| ScriptError(error::runtime(format!("jobs::enqueue payload: {e}"))))?;
	let opts = to_json(&opts)?;
	let run_at = match &opts["run_at"] {
		serde_json::Value::Null => Timestamp::now(),
		v => Timestamp(v.as_i64().ok_or_else(|| {
			ScriptError(error::runtime("jobs::enqueue: run_at must be unix seconds"))
		})?),
	};
	let dedup = opts["dedup_key"].as_str();
	// Core refuses these too, but as a 500; the script's key is the script's bug.
	if let Some(p) = dedup.and_then(mintworks_core::job::reserved_key_prefix) {
		return Err(ScriptError(error::runtime(format!(
			"jobs::enqueue: dedup_key prefix '{p}' is reserved"
		))));
	}
	mintworks_core::job::enqueue_as(&app.store, &ctx, &kind, &payload, dedup, run_at)
		.await
		.map_err(ScriptError)
}

/// `jobs::status(ctx, id)` — the status of the job `id` (`PENDING`, `RUNNING`, `DONE`, `FAILED`,
/// ...), as `jobs::enqueue` and `email::send` answered it, or `()` when the row is gone. Retention
/// reclaims a finished unkeyed row, so `()` does not say how the job ended.
///
/// Job and init handlers only, because `jobs` has no org to scope a read to: a request handler or
/// an escalated ctx is refused with `E-AUTH-FORBIDDEN` (`require_framework`).
#[rune::function]
async fn status(c: Ref<ScriptCtx>, id: i64) -> Result<Value, ScriptError> {
	mintworks_core::auth_mw::require_framework(c.ctx()).map_err(ScriptError)?;
	let app = c.app()?.clone();
	drop(c);
	let status = app.store.job_status(id).await.map_err(ScriptError)?;
	crate::value::from_json(&status.into()).map_err(ScriptError)
}

/// # Errors
/// Whatever Rune raises registering the function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["jobs"])?;
	m.function_meta(enqueue)?;
	m.function_meta(status)?;
	Ok(m)
}

// vim: ts=4
