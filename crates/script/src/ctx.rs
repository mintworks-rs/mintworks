// SPDX-License-Identifier: MPL-2.0
//! `Ctx` as an opaque Rune handle: read accessors and the step-up check, and no constructor
//! script can reach.

use mintworks_core::{Actor, App, ClResult, Ctx};
use rune::{Any, ContextError, Module, runtime::Ref};

use crate::value::ScriptError;

/// What a script holds when a handler hands it a `ctx`.
///
/// The `App` travels with the `Ctx` because a Rune host function is a free `fn` that captures
/// nothing, and every bound service method needs one to build its handle. It is the same `App`
/// inside a `tx::run` block as outside: the transaction is joined by task, not by handle.
///
/// There is no Rune constructor for this type and there must never be one — that is what makes
/// `Actor` unmintable from script, and `Actor::System` is the most privileged actor there is.
#[derive(Clone, Any)]
pub struct ScriptCtx {
	app: App,
	ctx: Ctx,
}

impl ScriptCtx {
	/// Rust-only. The route, job and init entry points mint one; script cannot.
	#[must_use]
	pub fn new(app: App, ctx: Ctx) -> Self {
		Self { app, ctx }
	}

	/// Infallible: a call inside `tx::run` joins the transaction whichever ctx made it. The
	/// `Result` only keeps the call sites uniform.
	#[allow(clippy::unnecessary_wraps)]
	pub fn app(&self) -> Result<&App, ScriptError> {
		Ok(&self.app)
	}

	#[must_use]
	pub fn ctx(&self) -> &Ctx {
		&self.ctx
	}

	/// A feature's service handle plus an owned ctx, so the caller can drop the non-`Send` `Ref`
	/// before its first `.await`.
	pub(crate) fn handle<T>(
		&self,
		from_app: impl FnOnce(&App) -> ClResult<T>,
	) -> crate::error::R<(T, Ctx)> {
		Ok((from_app(&self.app).map_err(ScriptError)?, self.ctx.clone()))
	}
}

/// `ctx.actor()` — the actor kind, as a string.
///
/// The kind is all a script gets. `ctx.org()` and `ctx.account()` are also specified to return
/// uids, and neither is bound: `Ctx` carries only the internal
/// `org_id` / `account_id`, handing those to script would put a primary key somewhere a script
/// can echo it into a response, and `mintworks-core` has no id-to-uid accessor to convert with. A
/// script that needs the org's uid reads `auth::org(ctx).uid`.
#[rune::function(instance)]
fn actor(this: &ScriptCtx) -> &'static str {
	match this.ctx.actor {
		Actor::User { .. } => "user",
		Actor::Operator { .. } => "operator",
		Actor::Key { .. } => "key",
		Actor::System { .. } => "system",
		Actor::Public { .. } => "public",
	}
}

/// `ctx.impersonated()` — whether an operator is reading as this account. An escalated ctx
/// keeps the flag.
#[rune::function(instance)]
fn impersonated(this: &ScriptCtx) -> bool {
	this.ctx.impersonated
}

/// `ctx.require_step_up()` — `auth_mw::require_stepup` on this ctx: 401 `E-AUTH-STEPUP` when the
/// credential is stale, 403 `E-AUTH-STEPUP-IMPOSSIBLE` with none behind it (key, impersonation,
/// public). Call it before `sys::escalate`: a `System` ctx always passes.
#[rune::function(instance)]
async fn require_step_up(this: Ref<ScriptCtx>) -> Result<(), ScriptError> {
	let (app, ctx) = (this.app.clone(), this.ctx.clone());
	drop(this);
	mintworks_core::auth_mw::require_stepup(&app, &ctx).await.map_err(ScriptError)
}

/// Registers the `ctx` handle and its accessors.
///
/// # Errors
/// Whatever Rune raises registering the type or a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::new();
	m.ty::<ScriptCtx>()?;
	m.function_meta(actor)?;
	m.function_meta(impersonated)?;
	m.function_meta(require_step_up)?;
	Ok(m)
}

// vim: ts=4
