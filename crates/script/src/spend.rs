// SPDX-License-Identifier: MPL-2.0
//! `spend::` — `mintworks-spend` for script: the operator's outgoing-spend ledger and budgets.
//!
//! Compiled into every build, not only `ai`; without a registered `SpendStore` a call fails
//! `E-SPEND-CONFIG`.

use mintworks_core::error::{Error, StatusCode};
use mintworks_core::ids::AccountId;
use mintworks_core::prelude::Timestamp;
use mintworks_core::{App, Ctx};
use mintworks_spend::{UsageDim, UsageQuery, UsageRow};
use rune::{ContextError, Module, Value, runtime::Ref};
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::{
	ctx::ScriptCtx,
	error::{R, bad},
	tx,
	value::{ScriptError, arg, from_json, to_json, wire},
};

/// `spend::check(ctx, subject?)` — refuses a paid call before it is made: `E-SPEND-BUDGET` once
/// the subject's budget or a window is spent, `E-SPEND-CEILING` past the deployment's daily ceiling.
#[rune::function]
async fn check(c: Ref<ScriptCtx>, subject: Option<String>) -> R<()> {
	tx::outside_tx("spend::")?;
	let app = c.app()?.clone();
	drop(c);
	mintworks_spend::check(&app, subject.as_deref()).await.map_err(ScriptError)
}

/// `spend::set_budget(ctx, subject, micro_eur)` — the subject's lifetime budget; past it a call
/// fails `E-SPEND-BUDGET`.
#[rune::function]
async fn set_budget(c: Ref<ScriptCtx>, subject: String, micro_eur: i64) -> R<()> {
	tx::outside_tx("spend::")?;
	let app = c.app()?.clone();
	drop(c);
	mintworks_spend::set_budget(&app, &subject, micro_eur)
		.await
		.map_err(ScriptError)
}

/// `spend::forget_subject(ctx, subject)` — drops the subject's budget and windows and unlinks its
/// ledger rows, keeping the spend; for `app.on_account_erase` when a subject names an account.
#[rune::function]
async fn forget_subject(c: Ref<ScriptCtx>, subject: String) -> R<()> {
	tx::outside_tx("spend::")?;
	let app = c.app()?.clone();
	drop(c);
	mintworks_spend::forget_subject(&app, &subject).await.map_err(ScriptError)
}

/// `spend::usage(ctx, subject)` → `#{spent, budget}` in micro-EUR; `budget` is `()` when uncapped.
#[rune::function]
async fn usage(c: Ref<ScriptCtx>, subject: String) -> R<Value> {
	let app = c.app()?.clone();
	drop(c);
	let (spent, budget) = mintworks_spend::usage(&app, &subject).await.map_err(ScriptError)?;
	from_json(&json!({ "spent": spent, "budget": budget })).map_err(ScriptError)
}

/// One `#{window, cap}` entry of `spend::set_budgets`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WindowArg {
	window: i64,
	cap: i64,
}

/// `spend::set_budgets(ctx, subject, [#{window, cap}])` — replaces the subject's rolling windows
/// (`window` in seconds, `cap` in micro-EUR). `[]` removes them; `cap: 0` refuses every call.
#[rune::function]
async fn set_budgets(c: Ref<ScriptCtx>, subject: String, windows: Value) -> R<()> {
	tx::outside_tx("spend::")?;
	let app = c.app()?.clone();
	drop(c);
	let ws: Vec<WindowArg> = arg("spend::set_budgets", &windows)?;
	let ws: Vec<(i64, i64)> = ws.into_iter().map(|w| (w.window, w.cap)).collect();
	mintworks_spend::set_budgets(&app, &subject, &ws).await.map_err(ScriptError)
}

/// `spend::windows(ctx, subject)` → `[#{window, cap, spent, oldest}]`, ordered by `window`;
/// `oldest` is the unix seconds of the oldest booking inside the window, or `()`.
#[rune::function]
async fn windows(c: Ref<ScriptCtx>, subject: String) -> R<Value> {
	let app = c.app()?.clone();
	drop(c);
	let ws = mintworks_spend::windows(&app, &subject).await.map_err(ScriptError)?;
	let out: Vec<WindowRow> = ws
		.into_iter()
		.map(|w| WindowRow {
			window: w.window_secs,
			cap: w.cap,
			spent: w.spent,
			oldest: w.oldest.map(|t| t.0),
		})
		.collect();
	wire(out)
}

/// A `spend::windows` row.
#[derive(Serialize)]
struct WindowRow {
	window: i64,
	cap: i64,
	spent: i64,
	oldest: Option<i64>,
}

/// The `#{…}` argument of `spend::record`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RecordArgs {
	provider: String,
	#[serde(default)]
	model: Option<String>,
	step: String,
	#[serde(default)]
	kind: Option<String>,
	#[serde(default)]
	subject: Option<String>,
	#[serde(default)]
	units: Option<i64>,
	cost_micro_eur: i64,
}

/// `spend::record(ctx, #{provider, model?, step, kind?, subject?, units?, costMicroEur})` — books
/// a paid call as a ledger row of `kind` (default `"api"`, `units` in `units_in`), attributed to
/// the ctx's account and org.
#[rune::function]
async fn record(c: Ref<ScriptCtx>, args: Value) -> R<()> {
	tx::outside_tx("spend::")?;
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let a: RecordArgs =
		serde_json::from_value(to_json(&args)?).map_err(|e| bad(format!("spend::record: {e}")))?;
	if a.cost_micro_eur < 0 || a.units.is_some_and(|u| u < 0) {
		return Err(bad("spend::record: costMicroEur and units cannot be negative"));
	}
	let row = UsageRow {
		at: Timestamp::now(),
		ref_uid: None,
		account_id: ctx.actor.account_id(),
		org_id: ctx.org_id,
		subject: a.subject,
		step: a.step,
		kind: a.kind.unwrap_or_else(|| "api".into()),
		provider: a.provider,
		model: a.model,
		units_in: a.units.unwrap_or(0),
		units_out: 0,
		cost_micro_eur: a.cost_micro_eur,
		retry: false,
	};
	mintworks_spend::record(&app, &row).await.map_err(ScriptError)
}

/// The ledger an actor may read: an operator or system ctx the deployment-wide one (`None`), an
/// org Admin or Owner their org's; anyone else is `E-AUTH-FORBIDDEN`.
async fn usage_scope(app: &App, ctx: &Ctx) -> R<Option<i64>> {
	Ok(match ctx.actor {
		mintworks_core::Actor::Operator { .. } | mintworks_core::Actor::System { .. } => None,
		_ => {
			let org = ctx.org().map_err(ScriptError)?;
			let role = match ctx.actor.account_id() {
				Some(me) => mintworks_auth::routes::store(app)
					.map_err(ScriptError)?
					.accepted_membership_role(org, me)
					.await
					.map_err(ScriptError)?,
				None => None,
			};
			if !matches!(
				role,
				Some(mintworks_core::store::Role::Admin | mintworks_core::store::Role::Owner)
			) {
				return Err(ScriptError(Error::coded(
					StatusCode::FORBIDDEN,
					"E-AUTH-FORBIDDEN",
					"insufficient role",
				)));
			}
			Some(org)
		}
	})
}

/// The `#{…}` argument of `spend::spent`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpentArgs {
	subject: String,
	since: i64,
}

/// `spend::spent(ctx, #{subject, since})` → the subject's micro-EUR since `since`, every kind
/// summed, within the ledger [`usage_scope`] grants.
#[rune::function]
async fn spent(c: Ref<ScriptCtx>, args: Value) -> R<i64> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let org_id = usage_scope(&app, &ctx).await?;
	let a: SpentArgs =
		serde_json::from_value(to_json(&args)?).map_err(|e| bad(format!("spend::spent: {e}")))?;
	let q = UsageQuery {
		since: Timestamp(a.since),
		until: None,
		by: Vec::new(),
		org_id,
		subject: Some(a.subject),
		kind: None,
		account_id: None,
	};
	let groups = mintworks_spend::store(&app)
		.map_err(ScriptError)?
		.usage_grouped(&q)
		.await
		.map_err(ScriptError)?;
	Ok(groups.first().map_or(0, |g| g.micro_eur))
}

/// The `#{…}` argument of `spend::usage_report`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportArgs {
	since: i64,
	#[serde(default)]
	until: Option<i64>,
	#[serde(default)]
	by: Vec<String>,
	#[serde(default)]
	subject: Option<String>,
	#[serde(default)]
	kind: Option<String>,
	#[serde(default)]
	account: Option<String>,
}

/// `spend::usage_report(ctx, #{since, until?, by, subject?, kind?, account?})` with
/// `by ⊆ ["provider", "model", "step", "day", "subject", "account"]`
/// → `[#{provider?, model?, step?, day?, subject?, account?, calls, input, output, microEur}]`,
/// every ledger kind summed unless `kind` (the caller's tag: `llm`, `search`, `fetch`, `api`, …)
/// narrows it; `account` is an `acc_…` uid in and out. An operator or system ctx reads the
/// deployment-wide ledger, an org Admin or Owner their org's; anyone else is `E-AUTH-FORBIDDEN`.
#[rune::function]
async fn usage_report(c: Ref<ScriptCtx>, args: Value) -> R<Value> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let org_id = usage_scope(&app, &ctx).await?;
	let args: ReportArgs = serde_json::from_value(to_json(&args)?)
		.map_err(|e| bad(format!("spend::usage_report: {e}")))?;
	let by = args
		.by
		.iter()
		.map(|d| match d.as_str() {
			"provider" => Ok(UsageDim::Provider),
			"model" => Ok(UsageDim::Model),
			"step" => Ok(UsageDim::Step),
			"day" => Ok(UsageDim::Day),
			"subject" => Ok(UsageDim::Subject),
			"account" => Ok(UsageDim::Account),
			other => Err(bad(format!("spend::usage_report: unknown `by` key {other}"))),
		})
		.collect::<Result<Vec<_>, _>>()?;
	if args.kind.as_deref() == Some("") {
		return Err(bad("spend::usage_report: kind cannot be empty"));
	}
	let auth = mintworks_auth::routes::store(&app).map_err(ScriptError)?;
	let account_id = match &args.account {
		None => None,
		Some(uid) => {
			let uid = AccountId::parse(uid).map_err(ScriptError)?;
			// An unknown uid matches no row, rather than telling the caller it does not exist.
			match auth.account_by_uid(&uid).await.map_err(ScriptError)? {
				Some(a) => Some(a.id),
				None => return from_json(&Json::Array(Vec::new())).map_err(ScriptError),
			}
		}
	};
	let q = UsageQuery {
		since: Timestamp(args.since),
		until: args.until.map(Timestamp),
		by,
		org_id,
		subject: args.subject,
		kind: args.kind,
		account_id,
	};
	let groups = mintworks_spend::store(&app)
		.map_err(ScriptError)?
		.usage_grouped(&q)
		.await
		.map_err(ScriptError)?;
	let mut rows = Vec::with_capacity(groups.len());
	for g in groups {
		let mut row = json!({
			"calls": g.calls,
			"input": g.input,
			"output": g.output,
			"microEur": g.micro_eur,
		});
		for (key, v) in [
			("provider", g.provider),
			("model", g.model),
			("step", g.step),
			("day", g.day),
			("subject", g.subject),
		] {
			if let Some(v) = v {
				row[key] = Json::String(v);
			}
		}
		// One lookup per account group; batch if reports grow.
		if let Some(id) = g.account_id
			&& let Some(a) = auth.account_by_id(id).await.map_err(ScriptError)?
		{
			row["account"] = Json::String(a.uid.as_str().to_owned());
		}
		rows.push(row);
	}
	from_json(&Json::Array(rows)).map_err(ScriptError)
}

/// Registers `spend::`.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["spend"])?;
	m.function_meta(check)?;
	m.function_meta(set_budget)?;
	m.function_meta(forget_subject)?;
	m.function_meta(usage)?;
	m.function_meta(set_budgets)?;
	m.function_meta(windows)?;
	m.function_meta(record)?;
	m.function_meta(spent)?;
	Ok(m)
}

/// Registers `spend::usage_report`, installed only under `IoProfile.sys`: the report spans the
/// caller's org (the whole deployment for an operator), not the script's own calls.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn sys_module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["spend"])?;
	m.function_meta(usage_report)?;
	Ok(m)
}

// vim: ts=4
