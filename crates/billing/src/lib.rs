// SPDX-License-Identifier: MPL-2.0
//! Payments for Mintworks: money arrives from somewhere, and some of it settles an
//! invoice.
//!
//! Two boundaries meet here and neither is crossed. The gateway is behind
//! [`provider::PaymentProvider`], implemented in `adapters/payment-barion` and
//! registered through the `Extensions` type-map, so no gateway's name, URL or status string
//! appears in this crate. Persistence is behind [`store::BillingStore`], implemented in
//! `adapters/store-sqlite`, so no SQL and no `sqlx` type appears either.

#![forbid(unsafe_code)]

use std::collections::HashMap;

use mintworks_core::App;
use mintworks_core::ctx::Ctx;
use mintworks_core::prelude::*;
use mintworks_invoice::ids::InvoiceId;
use mintworks_invoice::store::Buyer;

use crate::ids::PaymentId;

pub const E_PROVIDER: &str = "E-BILLING-PROVIDER";
pub const E_PROVIDER_DOWN: &str = "E-BILLING-PROVIDER-DOWN";
pub const E_CAPABILITY: &str = "E-BILLING-CAPABILITY";
pub const E_STATE: &str = "E-BILLING-STATE";
pub const E_AMOUNT: &str = "E-BILLING-AMOUNT";
pub const E_FUTURE: &str = "E-BILLING-FUTURE";
pub const E_CURRENCY: &str = "E-BILLING-CURRENCY";
pub const E_ROUNDING: &str = "E-BILLING-ROUNDING";
pub const E_ALLOC_EXCEEDS: &str = "E-BILLING-ALLOC-EXCEEDS";
pub const E_ALREADY_ALLOCATED: &str = "E-BILLING-ALREADY-ALLOCATED";
pub const E_NOT_PAYABLE: &str = "E-BILLING-NOT-PAYABLE";
pub const E_RETURN_URL: &str = "E-BILLING-RETURN-URL";
pub const A_UNALLOCATED: &str = "A-BILLING-UNALLOCATED";
pub const A_REFUND_UNRECORDED: &str = "A-BILLING-REFUND-UNRECORDED";

pub mod allocate;
pub mod dunning;
pub mod events;
pub mod ids;
pub mod provider;
mod refund;
pub mod routes;
pub mod store;
pub mod sweep;
pub mod webhook;

pub use allocate::{Allocation, ManualPayment, StartRequest};

/// What [`install`] takes: the gateways, registered as an extension even when empty, because
/// every billing route reads it.
pub struct BillingConfig {
	pub providers: PaymentProviders,
}

/// Registers [`SETTINGS`], the providers, the alert source, the dunning and sweep jobs and
/// their first rows; declares [`events`], so a Rune `app.on_event("billing.…")` validates with
/// no Rust subscriber, and the [`ids`] prefix. The `Arc<dyn BillingStore>` extension and a
/// gateway adapter's own secrets stay the application's.
pub fn install(builder: AppBuilder, cfg: BillingConfig) -> AppBuilder {
	use mintworks_core::app::RouterScopeExt;
	builder
		.bundle("billing.public", |_| routes::public().scope("billing"))
		.bundle("billing.org", |g| routes::org(g).scope("billing"))
		.bundle("billing.org_manage", |g| routes::org_manage(g).scope("billing"))
		// Unscoped like `nav.operator`: a root admin's key holds every scope, and these reads span
		// every org with no step-up to stop it.
		.bundle("billing.operator", |g| routes::operator(g).into())
		.settings(SETTINGS)
		.extension(std::sync::Arc::new(cfg.providers))
		.alerts(alerts)
		.jobs(|runner, app| {
			dunning::register(runner, app.clone());
			sweep::register(runner, app);
		})
		// `register` installs handlers only. With no first job the periodic chains never start,
		// so an abandoned card payment never expires and its invoice stays PENDING forever.
		.on_init(|app: App| async move {
			dunning::seed(&app.store).await?;
			sweep::seed(&app.store).await
		})
		.id_prefix(ids::PaymentId::PREFIX, "mintworks-billing")
		.event::<events::PaymentSettled>()
		.event::<events::PaymentRefunded>()
}

/// The billing service handle: every payment operation, `&Ctx` first. Wraps the
/// [`allocate`], [`refund`](mod@refund) and [`dunning`] functions, which keep their own
/// authorization; a `_ctx` a method ignores is there for a uniform signature.
#[derive(Clone)]
pub struct Billing {
	app: App,
}

impl Billing {
	/// # Errors
	/// `Error::Internal` when no [`BillingStore`] was registered.
	pub fn from_app(app: &App) -> ClResult<Self> {
		store::store(app)?;
		Ok(Self { app: app.clone() })
	}

	/// Applies a provider-reported state to `payment`, allocating on success.
	///
	/// # Errors
	/// Propagates the store write and the allocation.
	pub async fn apply_state(
		&self,
		ctx: &Ctx,
		payment: &Payment,
		state: PaymentState,
	) -> ClResult<()> {
		mintworks_core::auth_mw::require_framework(ctx)?;
		allocate::apply_state(&self.app, payment, state).await
	}

	/// Opens a gateway payment for an invoice; the second value is the redirect URL.
	///
	/// # Errors
	/// See [`allocate::start`].
	pub async fn start(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
		req: StartRequest,
	) -> ClResult<(Payment, Option<String>)> {
		allocate::start(&self.app, ctx, invoice_uid, req).await
	}

	/// Charges a stored recurring token against an invoice.
	///
	/// # Errors
	/// See [`allocate::charge_recurring`].
	pub async fn charge_recurring(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
		provider_id: &str,
		token: &str,
		request_id: &str,
	) -> ClResult<Payment> {
		allocate::charge_recurring(&self.app, ctx, invoice_uid, provider_id, token, request_id)
			.await
	}

	/// Re-reads one payment's state from its provider.
	///
	/// # Errors
	/// See [`allocate::refresh`].
	pub async fn refresh(&self, ctx: &Ctx, payment: &Payment) -> ClResult<Payment> {
		mintworks_core::auth_mw::require_framework(ctx)?;
		allocate::refresh(&self.app, payment).await
	}

	/// # Errors
	/// See [`allocate::for_invoice`].
	pub async fn for_invoice(&self, ctx: &Ctx, invoice_uid: &InvoiceId) -> ClResult<Vec<Payment>> {
		allocate::for_invoice(&self.app, ctx, invoice_uid).await
	}

	/// # Errors
	/// See [`allocate::refresh_invoice`].
	pub async fn refresh_invoice(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
	) -> ClResult<Vec<Payment>> {
		allocate::refresh_invoice(&self.app, ctx, invoice_uid).await
	}

	/// # Errors
	/// See [`allocate::operator_refresh_invoice`].
	pub async fn operator_refresh_invoice(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
	) -> ClResult<Vec<RefreshedPayment>> {
		allocate::operator_refresh_invoice(&self.app, ctx, invoice_uid).await
	}

	/// [`Self::refresh_invoice`] shaped for a script: each payment's `live`/`moved`.
	///
	/// # Errors
	/// See [`allocate::refresh_invoice`].
	pub async fn refresh_invoice_view(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
	) -> ClResult<Vec<RefreshedPayment>> {
		let rows = allocate::refresh_invoice(&self.app, ctx, invoice_uid).await?;
		allocate::refreshed(&self.app, rows).await
	}

	/// # Errors
	/// See [`allocate::list`].
	pub async fn list(
		&self,
		ctx: &Ctx,
		filter: &store::PaymentFilter<'_>,
	) -> ClResult<(Vec<Payment>, Vec<PaymentAllocation>)> {
		allocate::list(&self.app, ctx, filter).await
	}

	/// # Errors
	/// See [`allocate::operator_list`].
	pub async fn operator_list(
		&self,
		ctx: &Ctx,
		org: Option<&OrgId>,
		filter: &store::PaymentFilter<'_>,
	) -> ClResult<(Vec<Payment>, Vec<PaymentAllocation>, HashMap<i64, Buyer>)> {
		allocate::operator_list(&self.app, ctx, org, filter).await
	}

	/// # Errors
	/// See [`allocate::allocations_of`].
	pub(crate) async fn allocations_of(
		&self,
		ctx: &Ctx,
		payments: &[Payment],
	) -> ClResult<Vec<PaymentAllocation>> {
		allocate::allocations_of(&self.app, ctx, payments).await
	}

	/// # Errors
	/// See [`allocate::payment`].
	pub async fn payment(&self, ctx: &Ctx, uid: &PaymentId) -> ClResult<Payment> {
		allocate::payment(&self.app, ctx, uid).await
	}

	/// # Errors
	/// See [`allocate::manual`].
	pub async fn manual(&self, ctx: &Ctx, req: ManualPayment) -> ClResult<Payment> {
		allocate::manual(&self.app, ctx, req).await
	}

	/// # Errors
	/// See [`allocate::record_transfer`].
	pub async fn record_transfer(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
		amount: Option<Money>,
		paid_on: &str,
		request_id: Option<&str>,
	) -> ClResult<Payment> {
		allocate::record_transfer(&self.app, ctx, invoice_uid, amount, paid_on, request_id).await
	}

	/// # Errors
	/// See [`allocate::record_transfer_view`].
	pub async fn record_transfer_view(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
		amount: Option<&MoneyWire>,
		paid_on: &str,
		request_id: Option<&str>,
	) -> ClResult<mintworks_invoice::FullInvoice> {
		allocate::record_transfer_view(&self.app, ctx, invoice_uid, amount, paid_on, request_id)
			.await
	}

	/// # Errors
	/// See [`allocate::allocate`].
	pub async fn allocate(
		&self,
		ctx: &Ctx,
		payment_uid: &PaymentId,
		req: &Allocation,
	) -> ClResult<()> {
		allocate::allocate(&self.app, ctx, payment_uid, req).await
	}

	/// Operator-only and step-up; `amount` `None` refunds the whole remainder.
	///
	/// # Errors
	/// See [`refund::refund`].
	pub async fn refund(
		&self,
		ctx: &Ctx,
		payment_uid: &PaymentId,
		amount: Option<(Money, CurrencyCode)>,
		reason: Option<String>,
	) -> ClResult<Payment> {
		refund::refund(&self.app, ctx, payment_uid, amount, reason).await
	}

	/// Issued invoices past due and not fully paid, oldest first; `org_id` `None` is every org.
	///
	/// # Errors
	/// Propagates the store read.
	pub async fn aging(
		&self,
		ctx: &Ctx,
		org_id: Option<i64>,
		limit: i64,
	) -> ClResult<Vec<OverdueInvoice>> {
		mintworks_core::auth_mw::require_framework(ctx)?;
		dunning::aging(&self.app, org_id, limit).await
	}

	/// One pass of the dunning reminder sweep, without the job runner.
	///
	/// # Errors
	/// See [`dunning::sweep`].
	pub async fn sweep(&self, ctx: &Ctx) -> ClResult<()> {
		mintworks_core::auth_mw::require_framework(ctx)?;
		dunning::sweep(&self.app).await
	}

	/// The registered gateways and what each can do, sorted by id.
	///
	/// # Errors
	/// `Error::Internal` when no [`PaymentProviders`] was registered.
	pub fn providers(&self, _ctx: &Ctx) -> ClResult<Vec<(String, ProviderCaps)>> {
		provider::list_providers(&self.app)
	}

	/// [`Self::start`] with the payment as its wire view.
	///
	/// # Errors
	/// See [`allocate::start`].
	pub async fn start_view(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
		req: StartRequest,
	) -> ClResult<(routes::PaymentView, Option<String>)> {
		let (payment, redirect_url) = self.start(ctx, invoice_uid, req).await?;
		Ok((routes::hydrate(self, ctx, payment).await?, redirect_url))
	}

	/// [`Self::list`] as a wire page; the cursor is set when the page came back full.
	///
	/// # Errors
	/// See [`allocate::list`].
	pub async fn list_view(
		&self,
		ctx: &Ctx,
		filter: &store::PaymentFilter<'_>,
	) -> ClResult<routes::Page<routes::PaymentView>> {
		let (rows, allocations) = self.list(ctx, filter).await?;
		let next_cursor = routes::next_cursor(&rows, filter.limit);
		Ok(routes::Page { items: routes::hydrate_all(rows, allocations), next_cursor })
	}

	/// [`Self::operator_list`] as a wire page, each payment with its buyer org.
	///
	/// # Errors
	/// See [`allocate::operator_list`].
	pub async fn operator_list_view(
		&self,
		ctx: &Ctx,
		org: Option<&OrgId>,
		filter: &store::PaymentFilter<'_>,
	) -> ClResult<routes::Page<routes::OperatorPaymentView>> {
		let (rows, allocations, buyers) = self.operator_list(ctx, org, filter).await?;
		let next_cursor = routes::next_cursor(&rows, filter.limit);
		let items = routes::hydrate_operator(rows, allocations, &buyers);
		Ok(routes::Page { items, next_cursor })
	}

	/// [`Self::payment`] as its wire view.
	///
	/// # Errors
	/// See [`allocate::payment`].
	pub async fn payment_view(&self, ctx: &Ctx, uid: &PaymentId) -> ClResult<routes::PaymentView> {
		let payment = self.payment(ctx, uid).await?;
		routes::hydrate(self, ctx, payment).await
	}

	/// [`Self::for_invoice`] as wire views, allocations read once for all of them.
	///
	/// # Errors
	/// See [`allocate::for_invoice`].
	pub async fn for_invoice_view(
		&self,
		ctx: &Ctx,
		invoice_uid: &InvoiceId,
	) -> ClResult<Vec<routes::PaymentView>> {
		let rows = self.for_invoice(ctx, invoice_uid).await?;
		let allocations = self.allocations_of(ctx, &rows).await?;
		Ok(routes::hydrate_all(rows, allocations))
	}

	/// [`Self::manual`] with the payment as its wire view.
	///
	/// # Errors
	/// See [`allocate::manual`].
	pub async fn manual_view(
		&self,
		ctx: &Ctx,
		req: ManualPayment,
	) -> ClResult<routes::PaymentView> {
		let payment = self.manual(ctx, req).await?;
		routes::hydrate(self, ctx, payment).await
	}

	/// [`Self::refund`] with the payment as its wire view.
	///
	/// # Errors
	/// See [`refund::refund`].
	pub async fn refund_view(
		&self,
		ctx: &Ctx,
		payment_uid: &PaymentId,
		amount: Option<(Money, CurrencyCode)>,
		reason: Option<String>,
	) -> ClResult<routes::PaymentView> {
		let payment = self.refund(ctx, payment_uid, amount, reason).await?;
		routes::hydrate(self, ctx, payment).await
	}
}

pub use allocate::{LIVE, RefreshedPayment};
pub use provider::{
	CallbackRef, PaymentAddress, PaymentItem, PaymentProvider, PaymentProviders, PaymentState,
	ProviderCaps, RefundResult, StartPayment, StartedPayment,
};
pub use store::{
	BillingStore, NewPayment, OverdueInvoice, Payment, PaymentAllocation, RefundRecord, Settlement,
};

/// `A-BILLING-UNALLOCATED`: money that arrived and settles no invoice. A `SUCCEEDED` or
/// `PARTIALLY_SUCCEEDED` payment whose allocations do not cover it is a customer who has been
/// charged and an invoice still reading unpaid — `allocate::settle_full` only writes a
/// `tracing::warn` when the link row is missing or ambiguous, and a partial allocates nothing
/// by design, so this is the standing record for all three.
///
/// # Errors
/// Propagates the store read; `Error::Internal` when no [`BillingStore`] was registered.
pub async fn alerts(app: mintworks_core::App) -> ClResult<Vec<mintworks_core::alert::Alert>> {
	// 48 h: shorter and every payment in flight over a long weekend raises it.
	let bstore = store::store(&app)?;
	let (count, since) =
		bstore.unallocated_payments(Timestamp(Timestamp::now().0 - 48 * 3600)).await?;
	let mut out = Vec::new();
	if count > 0 {
		out.push(mintworks_core::alert::Alert {
			code: A_UNALLOCATED,
			severity: mintworks_core::alert::Severity::Warn,
			count,
			message: format!(
				"{count} payment(s) succeeded more than 48 hours ago and settle no invoice: the \
				 payer was charged and the invoice still reads unpaid"
			),
			since,
			link: Some("/api/admin/payments".into()),
		});
	}

	// `Error`, not `Warn`: the gateway paid out and nothing in our tables records it, so the
	// figure an operator reads is wrong and their retry sends the money a second time.
	let (count, since) = bstore.refund_discrepancies().await?;
	if count > 0 {
		out.push(mintworks_core::alert::Alert {
			code: A_REFUND_UNRECORDED,
			severity: mintworks_core::alert::Severity::Error,
			count,
			message: format!(
				"{count} refund(s) were made at the gateway but not recorded: `refundedAmount` \
				 understates what was given back, and retrying one pays it out again"
			),
			since,
			link: Some("/api/admin/payments".into()),
		});
	}
	Ok(out)
}

use mintworks_core::app::AppBuilder;
use mintworks_core::settings::SettingDef;

/// This crate's declared settings, registered with
/// `AppBuilder::settings(mintworks_billing::SETTINGS)`.
pub static SETTINGS: &[SettingDef] = &[
	// A family, not a key per gateway: `mintworks-billing` is gateway-agnostic by invariant, so no
	// gateway may be named under `crates/` — the payment adapter owns the spelling below
	// `payment.` and the registry only has to admit it. Text, like `ratelimit.`: a family has
	// one declaration, so a per-gateway value the adapter parses itself is the price.
	//
	// There is deliberately no per-gateway environment override: `deployment.env` is the one
	// flag. If one is ever genuinely needed, this family already admits `payment.<gw>.base_url`
	// with no registry change.
	SettingDef::text("payment.", "", "A payment adapter's own key; the adapter owns the spelling.")
		.family(),
	// An exact key under the `payment.` family above, which is legal and is the shape
	// `ratelimit.default` already has under `ratelimit.`: `Registry::definition` consults the
	// exact map before scanning families, so this key carves itself out and every other
	// `payment.*` still falls to the family's text default.
	SettingDef::int(
		"payment.window_minutes",
		"10",
		"How long a gateway payment stays open before it expires. Also how long a payer who \
		 closed the gateway tab waits before they may pay another way.",
	)
	.range(1, 1440),
	// `SettingDef` has no list type, so the list is text and `dunning::schedule` parses it.
	SettingDef::text(
		"dunning.schedule_days",
		"3,10,20",
		"Days after the due date a reminder is sent; empty disables dunning.",
	),
];

// vim: ts=4
