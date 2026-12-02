// SPDX-License-Identifier: MPL-2.0
//! `entitle::` — `mintworks_entitle::Entitle` for script: checks, metered debits, grants, the
//! summary, and seat assignments against a `limit` key of the ctx's org (`seat_*`; switch the org
//! with `sys::in_org`). A refusal is the service's own 402 (`E-ENTITLE-DENIED`/`E-ENTITLE-EXHAUSTED`), raised as an
//! error.

use mintworks_core::ctx::Ctx;
use mintworks_entitle::{Entitle, GrantReq};
use rune::{ContextError, Module, Value, runtime::Ref};
use serde::{Deserialize, Serialize};

use crate::{
	ctx::ScriptCtx,
	error::R,
	tx,
	value::{ScriptError, de, out},
};

/// `entitle::has(ctx, key)` — `true` while the org holds the key, whatever its kind.
#[rune::function]
async fn has(c: Ref<ScriptCtx>, key: String) -> R<bool> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.has(&ctx, &key).await.map_err(ScriptError)
}

/// `entitle::limit(ctx, key)` — the largest active amount, or `()` with no grant.
#[rune::function]
async fn limit(c: Ref<ScriptCtx>, key: String) -> R<Option<i64>> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.limit(&ctx, &key).await.map_err(ScriptError)
}

/// `entitle::balance(ctx, key)` — a meter's balance; negative after an overdrawing `charge`.
#[rune::function]
async fn balance(c: Ref<ScriptCtx>, key: String) -> R<i64> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.balance(&ctx, &key).await.map_err(ScriptError)
}

/// `entitle::require(ctx, key)` — raises 402 `E-ENTITLE-DENIED` unless `has`.
#[rune::function]
async fn require(c: Ref<ScriptCtx>, key: String) -> R<()> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.require(&ctx, &key).await.map_err(ScriptError)
}

/// `entitle::consume(ctx, key, n, idem)` — the balance after, or 402 `E-ENTITLE-EXHAUSTED`.
#[rune::function]
async fn consume(c: Ref<ScriptCtx>, key: String, n: i64, idem: String) -> R<i64> {
	tx::outside_tx("entitle::")?;
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.consume(&ctx, &key, n, &idem).await.map_err(ScriptError)
}

/// `entitle::charge(ctx, key, n, idem)` — `consume` that may overdraw.
#[rune::function]
async fn charge(c: Ref<ScriptCtx>, key: String, n: i64, idem: String) -> R<i64> {
	tx::outside_tx("entitle::")?;
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	e.charge(&ctx, &key, n, &idem).await.map_err(ScriptError)
}

/// `entitle::grant(ctx, #{key, amount, validFrom?, validUntil?, source, sourceRef?})` — operator
/// or system only; the grant in its wire shape, the existing one on a repeated source.
#[rune::function]
async fn grant(c: Ref<ScriptCtx>, req: Value) -> R<Value> {
	tx::outside_tx("entitle::")?;
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	let req: GrantReq = de(&req, "entitle::grant")?;
	out(&e.grant(&ctx, &req).await.map_err(ScriptError)?)
}

/// `entitle::summary(ctx)` — `#{features, limits, meters}`, as `GET /api/entitlements`.
#[rune::function]
async fn summary(c: Ref<ScriptCtx>) -> R<Value> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	out(&e.summary(&ctx).await.map_err(ScriptError)?)
}

/// `#{key, account}` of `entitle::seat_assign`/`seat_release`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatArg {
	key: String,
	account: String,
}

/// `#{key}` of `entitle::seat_list`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatsArg {
	key: String,
}

/// The handle plus the ctx's org uid, which `Entitle`'s seat methods take explicitly.
async fn seat_handle(c: Ref<ScriptCtx>) -> R<(Entitle, Ctx, String)> {
	let auth = mintworks_auth::Auth::from_app(c.app()?).map_err(ScriptError)?;
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	let org = auth.org(&ctx).await.map_err(ScriptError)?.uid;
	Ok((e, ctx, org))
}

/// An `entitle::seat_list` row.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SeatRow<'a> {
	account: &'a str,
	assigned_at: i64,
}

/// An `entitle::seat_of_account` row.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountSeatRow<'a> {
	org: &'a str,
	key: &'a str,
	assigned_at: i64,
}

/// `entitle::seat_assign(ctx, #{key, account})` — `true` when newly seated, `false` when it
/// already was; 409 `E-ENTITLE-SEATS-FULL` past the org's limit. A core-DB write, so it joins
/// `tx::run`.
#[rune::function]
async fn seat_assign(c: Ref<ScriptCtx>, req: Value) -> R<bool> {
	let SeatArg { key, account } = de(&req, "entitle::seat_assign")?;
	let (e, ctx, org) = seat_handle(c).await?;
	e.seat_assign(&ctx, &org, &key, &account).await.map_err(ScriptError)
}

/// `entitle::seat_release(ctx, #{key, account})` — `false` (a no-op) when no seat was held. A
/// core-DB write, so it joins `tx::run`.
#[rune::function]
async fn seat_release(c: Ref<ScriptCtx>, req: Value) -> R<bool> {
	let SeatArg { key, account } = de(&req, "entitle::seat_release")?;
	let (e, ctx, org) = seat_handle(c).await?;
	e.seat_release(&ctx, &org, &key, &account).await.map_err(ScriptError)
}

/// `entitle::seat_list(ctx, #{key})` → `[#{account, assignedAt}]`, oldest first; unix seconds.
#[rune::function]
async fn seat_list(c: Ref<ScriptCtx>, req: Value) -> R<Value> {
	let SeatsArg { key } = de(&req, "entitle::seat_list")?;
	let (e, ctx, org) = seat_handle(c).await?;
	let rows = e.seats(&ctx, &org, &key).await.map_err(ScriptError)?;
	let items: Vec<_> = rows
		.iter()
		.map(|(acc, at)| SeatRow { account: acc.as_str(), assigned_at: at.0 })
		.collect();
	out(&items)
}

/// `entitle::seat_of_account(ctx, account)` → `[#{org, key, assignedAt}]` — for the account
/// itself, an operator or `System`; anyone else gets `E-CORE-NOTFOUND`.
#[rune::function]
async fn seat_of_account(c: Ref<ScriptCtx>, account: String) -> R<Value> {
	let (e, ctx) = c.handle(Entitle::from_app)?;
	drop(c);
	let rows = e.seats_of_account(&ctx, &account).await.map_err(ScriptError)?;
	let items: Vec<_> = rows
		.iter()
		.map(|(org, key, at)| AccountSeatRow { org: org.as_str(), key, assigned_at: at.0 })
		.collect();
	out(&items)
}

/// Registers `entitle::`.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["entitle"])?;
	m.function_meta(has)?;
	m.function_meta(limit)?;
	m.function_meta(balance)?;
	m.function_meta(require)?;
	m.function_meta(consume)?;
	m.function_meta(charge)?;
	m.function_meta(grant)?;
	m.function_meta(summary)?;
	m.function_meta(seat_assign)?;
	m.function_meta(seat_release)?;
	m.function_meta(seat_list)?;
	m.function_meta(seat_of_account)?;
	Ok(m)
}

// vim: ts=4
