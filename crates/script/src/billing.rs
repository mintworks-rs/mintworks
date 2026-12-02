// SPDX-License-Identifier: MPL-2.0
//! One function. `mintworks-billing` is otherwise routes and jobs — `billing.org` serves paying,
//! listing and refunding — but `Billing::start` is the one thing a mounted route cannot do:
//! be called *from* a handler, so a checkout answers with the gateway's `redirectUrl` in the
//! same response instead of costing the payer a second click.

use crate::api::*;

#[rune::function]
pub async fn pay(c: Ref<ScriptCtx>, invoice_uid: String, req: Value) -> R<Value> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	tx::outside_tx("billing::")?;
	let req = object(&req, "request")?;
	// No default: `Billing::start` mints a key when none is sent, while one pinned to the
	// invoice uid stays spent, so a retry after CANCELED never reaches the gateway.
	let request_id = str_of(&req, "requestId")?;
	let start = mintworks_billing::allocate::StartRequest {
		provider: req_str(&req, "provider")?,
		request_id,
		return_url: req_str(&req, "returnUrl")?,
		locale: str_of(&req, "locale")?,
	};
	drop(req);
	let uid = mintworks_invoice::ids::InvoiceId::parse(&invoice_uid).map_err(ScriptError)?;
	let (payment, redirect_url) = mintworks_billing::Billing::from_app(&app)
		.map_err(ScriptError)?
		.start(&ctx, &uid, start)
		.await
		.map_err(ScriptError)?;
	out(&json!({
		"paymentUid": payment.uid,
		"status": payment.status.as_str(),
		"redirectUrl": redirect_url,
	}))
}

/// Each payment on the invoice, re-asked at the gateway. `live` is membership of
/// `mintworks_billing::allocate::LIVE` and `moved` is a non-zero allocation — the two halves of
/// `examples/booking/app-rust/src/bookings.rs`'s discard refusal, kept here because `LIVE`
/// is a Rust constant a script must not restate.
#[rune::function]
pub async fn refresh_invoice(c: Ref<ScriptCtx>, invoice_uid: String) -> R<Value> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	tx::outside_tx("billing::")?;
	let uid = mintworks_invoice::ids::InvoiceId::parse(&invoice_uid).map_err(ScriptError)?;
	let billing = mintworks_billing::Billing::from_app(&app).map_err(ScriptError)?;
	out(&billing.refresh_invoice_view(&ctx, &uid).await.map_err(ScriptError)?)
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["billing"])?;
	m.function_meta(pay)?;
	m.function_meta(refresh_invoice)?;
	Ok(m)
}

// vim: ts=4
