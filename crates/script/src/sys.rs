// SPDX-License-Identifier: MPL-2.0
//! `sys::escalate(ctx)` — the script spelling of `Ctx::as_system`, and the only privilege
//! escalation a script has — plus `sys::in_org(ctx, orgUid)`, the only org switch, and
//! `sys::orgs(ctx)`, which lists the orgs a job can switch into, and `sys::each_org`,
//! which runs a closure in each of them.
//!
//! An application-level script *is* the composition root, and
//! `examples/booking/app-rust/src/bookings.rs` writes `ctx.clone().as_system("checkout")` in Rust
//! for exactly this call: the seller belongs to the root org, so a customer's own role never
//! covers raising the invoice their checkout just asked for. There is still no Rune constructor
//! for a `Ctx` — this derives one from the ctx an entry point handed out, so `Actor` stays
//! unmintable.

use mintworks_core::{
	Actor, app::App, auth_mw::require_framework, ctx::Ctx, error::Error, ids::OrgId, store::Role,
};
use rune::{
	ContextError, Module,
	runtime::{Function, Ref},
};

use crate::{ctx::ScriptCtx, error, tx::Bridged, value::ScriptError};

/// `Actor::System { source }` takes a `&'static str`, so the source is this constant and never
/// a script-supplied string — the rule the `err::` constructors need an intern table to keep.
pub(crate) const SOURCE: &str = "script.escalate";

/// The caller's ctx re-actored as the framework. `org_id` is kept and the caller is recorded in
/// `on_behalf_of`, so the call stays confined to the acting org and the audit trail still names
/// the user.
#[rune::function]
fn escalate(c: Ref<ScriptCtx>) -> Result<ScriptCtx, ScriptError> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	Ok(ScriptCtx::new(app, ctx.as_system(SOURCE)))
}

/// The source of every ctx [`in_org`] hands out.
pub(crate) const IN_ORG_SOURCE: &str = "script.in_org";

/// The ctx moved into the org `org_uid` names. A job or init handler gets a fresh system ctx
/// there (how it works for each org); any other caller keeps its actor and must be a member
/// of the org. An [`escalate`]d ctx is `E-AUTH-FORBIDDEN`: it is `System` only in its own org.
/// An unknown or suspended org, or one the caller is no member of, is `E-CORE-NOTFOUND`.
#[rune::function]
async fn in_org(c: Ref<ScriptCtx>, org_uid: Ref<str>) -> Result<ScriptCtx, ScriptError> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let uid = OrgId::parse(&org_uid).map_err(ScriptError)?;
	let ctx = match ctx.actor {
		Actor::System { .. } => {
			require_framework(&ctx).map_err(ScriptError)?;
			Ctx::system(IN_ORG_SOURCE)
		}
		_ => ctx,
	};
	let org = active_org(&app, &ctx, &uid).await.map_err(ScriptError)?;
	Ok(ScriptCtx::new(app, ctx.with_org(org)))
}

/// The id of the active org `org_uid` names, through `Auth`; unknown or suspended is
/// `E-CORE-NOTFOUND`. A system ctx passes the membership check; a user ctx must be a
/// member.
pub(crate) async fn active_org(app: &App, ctx: &Ctx, org_uid: &OrgId) -> Result<i64, Error> {
	mintworks_auth::Auth::from_app(app)?
		.member_on(ctx, org_uid, Role::Member)
		.await
		.map(|o| o.id)
		.map_err(|e| match e.parts().1 {
			"E-AUTH-SUSPENDED" | "E-AUTH-FORBIDDEN" => Error::NotFound,
			_ => e,
		})
}

/// The uids of the active orgs [`in_org`] accepts, minus the root org a system ctx already acts
/// in, for a job that works for each org. Framework only (`Auth::active_org_uids`), so a
/// request cannot enumerate orgs; ordering and paging are its too.
#[rune::function]
async fn orgs(c: Ref<ScriptCtx>) -> Result<Vec<String>, ScriptError> {
	let app = c.app()?.clone();
	let ctx = c.ctx().clone();
	drop(c);
	let auth = mintworks_auth::service_api::Auth::from_app(&app).map_err(ScriptError)?;
	let uids = auth.active_org_uids(&ctx).await.map_err(ScriptError)?;
	Ok(uids.into_iter().map(|u| u.as_str().to_owned()).collect())
}

/// `sys::each_org(ctx, only, |ctx| …)`: the closure once per org in a fresh system ctx there —
/// every [`orgs`] org for `None`, else the uids in `Some([..])`, an inactive or unknown one
/// skipped. Each org's error (a raised one or a VM fault) is collected as `(uid, error)` and the
/// loop goes on; the list comes back. Framework only, as [`orgs`] (`Auth::each_org`).
#[rune::function]
async fn each_org(
	c: Ref<ScriptCtx>,
	only: Option<Vec<String>>,
	f: Function,
) -> Result<Vec<(String, ScriptError)>, ScriptError> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let only = only
		.map(|uids| uids.iter().map(|u| OrgId::parse(u)).collect::<Result<Vec<_>, _>>())
		.transpose()
		.map_err(ScriptError)?;
	let auth = mintworks_auth::service_api::Auth::from_app(&app).map_err(ScriptError)?;
	let f = &f;
	let failed = auth
		.each_org(&ctx, IN_ORG_SOURCE, only, |org_ctx| {
			let call = f.async_send_call::<_, Bridged>((ScriptCtx::new(app.clone(), org_ctx),));
			async move {
				match call.await.into_result() {
					Err(e) => Err(error::runtime(e.to_string())),
					Ok(Bridged(v)) => v.map(drop),
				}
			}
		})
		.await
		.map_err(ScriptError)?;
	Ok(failed
		.into_iter()
		.map(|(u, e)| (u.as_str().to_owned(), ScriptError(e)))
		.collect())
}

/// Registers `sys::`. Never a member of the base set — an unregistered module is a *compile*
/// error in the script rather than a runtime permission check, which is the property that lets
/// an org-level profile exist at all (`io.rs`).
///
/// # Errors
/// Whatever Rune raises registering a module or a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["sys"])?;
	m.function_meta(escalate)?;
	m.function_meta(in_org)?;
	m.function_meta(orgs)?;
	m.function_meta(each_org)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use crate::{IoProfile, vm::Script};

	fn compiles(io: &IoProfile) -> bool {
		compiles_src(io, "pub fn main(ctx) { sys::escalate(ctx) }")
	}

	fn compiles_src(io: &IoProfile, body: &str) -> bool {
		let mut c = rune::Context::with_default_modules().unwrap();
		c.install(crate::ctx::module().unwrap()).unwrap();
		c.install(crate::value::module().unwrap()).unwrap();
		c.install(crate::spend::module().unwrap()).unwrap();
		for m in io.modules(&crate::io::TestSecrets::default()).unwrap() {
			c.install(m).unwrap();
		}
		let src = [("t".to_owned(), body.to_owned())];
		Script::compile(&c, &src, None).is_ok()
	}

	/// The gate is *registration*, not a runtime check: without `IoProfile.sys` the call is an
	/// unresolved item, which is the property that lets an org-level profile exist at all.
	#[test]
	fn escalate_is_unreachable_without_the_sys_module() {
		assert!(!compiles(&IoProfile::sandboxed()));
		assert!(compiles(&IoProfile { sys: true, ..IoProfile::default() }));
	}

	#[test]
	fn in_org_is_unreachable_without_the_sys_module() {
		let src = "pub async fn main(ctx) { sys::in_org(ctx, \"org_x\").await }";
		assert!(!compiles_src(&IoProfile::sandboxed(), src));
		assert!(compiles_src(&IoProfile { sys: true, ..IoProfile::default() }, src));
	}

	#[test]
	fn orgs_is_unreachable_without_the_sys_module() {
		let src = "pub async fn main(ctx) { sys::orgs(ctx).await }";
		assert!(!compiles_src(&IoProfile::sandboxed(), src));
		assert!(compiles_src(&IoProfile { sys: true, ..IoProfile::default() }, src));
	}

	#[test]
	fn each_org_is_unreachable_without_the_sys_module() {
		let src = "pub async fn main(ctx) { sys::each_org(ctx, None, |c| Ok(())).await }";
		assert!(!compiles_src(&IoProfile::sandboxed(), src));
		assert!(compiles_src(&IoProfile { sys: true, ..IoProfile::default() }, src));
	}

	#[test]
	fn usage_report_is_unreachable_without_the_sys_module() {
		let src =
			"pub async fn main(ctx) { spend::usage_report(ctx, #{ since: 0, by: [] }).await }";
		assert!(!compiles_src(&IoProfile::sandboxed(), src));
		assert!(compiles_src(&IoProfile { sys: true, ..IoProfile::default() }, src));
	}
}

// vim: ts=4
