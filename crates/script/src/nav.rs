// SPDX-License-Identifier: MPL-2.0
//! Reads, plus `retry` (step-up gated): it revives the job that owes the filing's next step, or
//! refiles a `REJECTED`/`FAILED` filing as a new row in a new batch. `submit`, `cancel_filing`,
//! `resolve_filing`, `attach_transaction`, `confirm_not_filed`, `confirm_ours`, `acknowledge_held`,
//! `list_filings`, `filing_archives` and `audit_export` are deliberately unbound: filing is the
//! framework's own job chain, and a script reaching past it would be filing invoices by hand into a
//! statutory system.

use crate::api::*;

#[rune::function]
pub async fn filing(c: Ref<ScriptCtx>, invoice_uid: String) -> R<Value> {
	let (nav, ctx) = c.handle(mintworks_nav::Nav::from_app)?;
	drop(c);
	tx::outside_tx("nav::")?;
	filing_out(nav.filing(&ctx, &invoice_uid).await.map_err(ScriptError)?)
}

/// `nav::retry(ctx, uid)` — `Nav::retry`; the `nav::filing` shape afterwards.
#[rune::function]
pub async fn retry(c: Ref<ScriptCtx>, invoice_uid: String) -> R<Value> {
	let (nav, ctx) = c.handle(mintworks_nav::Nav::from_app)?;
	drop(c);
	tx::outside_tx("nav::")?;
	filing_out(nav.retry(&ctx, &invoice_uid).await.map_err(ScriptError)?)
}

fn filing_out(filing: Option<mintworks_nav::NavFiling>) -> R<Value> {
	match filing {
		None => Ok(Value::from(())),
		Some(f) => out(&mintworks_nav::routes::filing_json(&f)),
	}
}

#[rune::function]
pub async fn lookup_tax_number(c: Ref<ScriptCtx>, tax_number: String) -> R<Value> {
	let (nav, ctx) = c.handle(mintworks_nav::Nav::from_app)?;
	drop(c);
	tx::outside_tx("nav::")?;
	let t = nav.lookup_tax_number(&ctx, &tax_number).await.map_err(ScriptError)?;
	let address = t
		.address
		.map(|a| json!({ "postcode": a.postcode, "city": a.city, "street": a.street }));
	out(&json!({ "valid": t.valid, "name": t.name, "taxNumber": t.tax_number, "address": address }))
}

/// `nav::test_credentials(ctx)` — `Nav::test_credentials`: one `tokenExchange` with the acting
/// org's stored credentials, `#{validTo}`. Admin on the seller org, step-up.
#[rune::function]
pub async fn test_credentials(c: Ref<ScriptCtx>) -> R<Value> {
	let (nav, ctx) = c.handle(mintworks_nav::Nav::from_app)?;
	drop(c);
	tx::outside_tx("nav::")?;
	out(&nav.test_credentials(&ctx).await.map_err(ScriptError)?)
}

/// `nav::alerts(ctx)` — the deployment's NAV alerts in the core `Alert` shape. They describe
/// the deployment seller (the root org's), not the caller's org, so operator or system only.
#[rune::function]
pub async fn alerts(c: Ref<ScriptCtx>) -> R<Value> {
	let app = c.app()?.clone();
	if !matches!(c.ctx().actor, mintworks_core::Actor::Operator { .. }) {
		mintworks_core::auth_mw::require_framework(c.ctx()).map_err(ScriptError)?;
	}
	drop(c);
	tx::outside_tx("nav::")?;
	out(&mintworks_nav::alerts(app).await.map_err(ScriptError)?)
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["nav"])?;
	m.function_meta(filing)?;
	m.function_meta(retry)?;
	m.function_meta(alerts)?;
	m.function_meta(lookup_tax_number)?;
	m.function_meta(test_credentials)?;
	Ok(m)
}

// vim: ts=4
