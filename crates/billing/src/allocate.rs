// SPDX-License-Identifier: MPL-2.0
//! The service half of payments: starting one, applying a state the gateway reported, and the
//! operator's manual entry and allocation.
//!
//! **No transition is decided by a read-then-write here.** Every one names the statuses it may
//! leave and hands them to the store, whose `WHERE` does the guarding inside its own
//! transaction — the callback endpoint is public and a gateway retries, so two copies of the
//! same ping may be in flight at once and only one of them may settle.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mintworks_core::app::App;
use mintworks_core::ctx::{Actor, Ctx};
use mintworks_core::error::{Retry, StatusCode};
use mintworks_core::event::{self, Event};
use mintworks_core::prelude::*;
use mintworks_core::store::Role;
use mintworks_core::{audit, ids};
use mintworks_invoice::Invoices;
use mintworks_invoice::store::{Buyer, Invoice, InvoiceStatus, PaymentMethod};
use serde::Serialize;

use crate::provider::{
	PaymentAddress, PaymentItem, PaymentState, RecurrenceHook, StartPayment, StartedPayment,
	providers,
};
use crate::store::{BillingStore, NewPayment, Payment, Settlement, store};

fn pay(status: StatusCode, code: &'static str, msg: &'static str) -> Error {
	Error::coded(status, code, msg)
}

/// Where a state sits on the one-way walk `Pending → AwaitingUser → Reserved → Authorized`.
/// `None` is terminal: the money either landed or it did not, and neither answer is revisited.
fn rank(s: PaymentState) -> Option<u8> {
	match s {
		PaymentState::Pending => Some(0),
		PaymentState::AwaitingUser => Some(1),
		PaymentState::Reserved => Some(2),
		PaymentState::Authorized => Some(3),
		_ => None,
	}
}

/// The statuses money may be allocated from: the gateway (or the operator's own entry) says it
/// arrived. Anything else would mark an invoice paid with money that never landed —
/// `Settlement { from: vec![payment.status], to: payment.status }` makes every status
/// self-legal, so the store's guard cannot catch this one.
const ALLOCATABLE: [PaymentState; 2] = [PaymentState::Succeeded, PaymentState::PartiallySucceeded];

/// A payment the gateway has not finished with. Public because a consumer deciding what a
/// still-open payment forbids needs the same list.
pub const LIVE: [PaymentState; 4] = [
	PaymentState::Pending,
	PaymentState::AwaitingUser,
	PaymentState::Reserved,
	PaymentState::Authorized,
];

/// The `from` guard for a move to `to`: every status it may legally be made from. A terminal
/// target is reachable from any live status; a live one only from an earlier live one, so a
/// callback that arrives out of order cannot walk a payment backwards.
fn from_states(to: PaymentState) -> Vec<PaymentState> {
	match rank(to) {
		Some(r) => LIVE.iter().copied().filter(|s| rank(*s).is_some_and(|x| x < r)).collect(),
		None => LIVE.to_vec(),
	}
}

/// Apply the status the gateway reported. It never arrives in the callback body — it is read
/// back with `fetch_state` — and this function is the only path by which a gateway moves a
/// payment.
pub async fn apply_state(app: &App, payment: &Payment, state: PaymentState) -> ClResult<()> {
	let bstore = store(app)?;
	if payment.status == state {
		return Ok(());
	}
	if state != PaymentState::Succeeded {
		// `PartiallySucceeded` lands here too and deliberately allocates nothing: `fetch_state`
		// answers with a status and no amount, so allocating `payments.amount` would overstate
		// it. The operator allocates the real figure through `POST .../payments/{uid}/allocations`.
		let from = from_states(state);
		// Nothing may move to PENDING, so there is no legal `from`: a gateway reporting it is a
		// replay.
		if from.is_empty() {
			return Ok(());
		}
		if !bstore.advance_status(payment.id, state, &from).await? {
			tracing::debug!(payment = %payment.uid.as_str(), %state, "state not applied");
			return Ok(());
		}
		// The money is never coming, so the lock this payment took has nothing behind it: the
		// invoice is an editable cart again and `Pay again` / `Discard draft` work. Only on the
		// move we just made — a replay must not unlock a draft somebody has since re-locked.
		if matches!(state, PaymentState::Failed | PaymentState::Canceled | PaymentState::Expired) {
			unlock_invoice(app, &bstore, payment).await?;
		}
		return Ok(());
	}
	settle_full(app, &bstore, payment).await
}

/// `SUCCEEDED`: the whole payment settles the invoice it was opened for.
async fn settle_full(app: &App, bstore: &Arc<dyn BillingStore>, payment: &Payment) -> ClResult<()> {
	let mut from = from_states(PaymentState::Succeeded);
	// `PartiallySucceeded` on top of the live walk: it is terminal, so `from_states` cannot name
	// it, and without it a gateway that reported a partial and then the full capture settled
	// nothing at all — the same terminal-to-terminal exception `refund::REFUNDABLE` documents.
	from.push(PaymentState::PartiallySucceeded);
	// `Expired` too, and not as the gateway's word alone: it may be the sweep's own verdict on a
	// gateway that never resolved the payment, and a gateway that captured in the meantime is the
	// truth and still has to settle — without it the payer was charged and nothing recorded it.
	from.push(PaymentState::Expired);

	let links = bstore.allocations(payment.id).await?;
	let link = match links.len() {
		0 => {
			// No zero link row, so nothing knows which invoice this is. The money is real, so the
			// status still moves; `A-PAY-UNALLOCATED` is what surfaces it to an operator.
			tracing::warn!(payment = %payment.uid.as_str(), "SUCCEEDED with no invoice to settle");
			bstore.advance_status(payment.id, PaymentState::Succeeded, &from).await?;
			return Ok(());
		}
		1 => &links[0],
		n => {
			// `allocations` orders by `invoice_id`, never by insertion, so picking one settles
			// whichever sorts first — an operator's hand-allocated invoice rather than this
			// payment's own. The money is recorded; `A-PAY-UNALLOCATED` carries the rest to a human.
			tracing::warn!(
				payment = %payment.uid.as_str(),
				allocations = n,
				"SUCCEEDED against more than one invoice; the remainder is left to an operator"
			);
			bstore.advance_status(payment.id, PaymentState::Succeeded, &from).await?;
			return Ok(());
		}
	};
	let org = org_uid(app, payment.org_id).await?;
	issue_if_unissued(app, link.invoice_id).await?;
	let was_paid = paid_uid(app, link.invoice_id).await.is_some();

	let s = Settlement {
		payment_id: payment.id,
		from,
		to: PaymentState::Succeeded,
		invoice_id: link.invoice_id,
		// The link row already holds whatever an operator allocated by hand, and `settle` adds
		// to it rather than replacing it, so only the remainder may be sent.
		amount: payment.amount - link.amount,
		at: Timestamp::now(),
		allocated_by: None,
		// The same ceiling re-checked inside `settle`'s transaction: `link.amount` was read on a
		// reader connection, so a hand allocation racing this one could push the sum past what
		// the payment holds.
		ceiling: Some(Money(payment.amount.0 - payment.refunded_amount.0)),
		// The gateway already took the money; an overpayment is recorded, not refused.
		invoice_ceiling: None,
	};
	if !bstore.settle(&s).await? {
		tracing::debug!(payment = %payment.uid.as_str(), "settle did not apply; replay or conflict");
	} else if !was_paid && let Some(invoice) = paid_uid(app, link.invoice_id).await {
		event::emit(app, Event::PaymentSettled { payment: payment.uid.clone(), invoice, org });
	}
	Ok(())
}

/// The invoice's uid when it is `PAID` now. After a commit, so a failed read is logged rather
/// than failing a settlement that already happened.
async fn paid_uid(app: &App, invoice_id: i64) -> Option<ids::InvoiceId> {
	let read =
		async { mintworks_invoice::service_api::store(app)?.invoice_by_id(invoice_id).await };
	match read.await {
		Ok(Some(i)) if i.status == InvoiceStatus::Paid => Some(i.uid),
		Ok(_) => None,
		Err(e) => {
			tracing::warn!(error = %e, invoice_id, "cannot re-read the invoice after settling");
			None
		}
	}
}

/// The payer org's uid for the event, read before any write: a failed read after the commit
/// would drop the event that grants what was paid for.
pub(crate) async fn org_uid(app: &App, org_id: i64) -> ClResult<ids::OrgId> {
	store(app)?.org_uid_by_id(org_id).await?.ok_or(Error::NotFound)
}

/// A draft has no final `gross` and `BillingStore::settle` refuses it outright, so it is issued
/// before the settlement rather than by a job after it — the money has already arrived, and a
/// deferred issue would leave the callback with nothing to allocate against.
///
/// Through [`Invoices`] rather than `issue::run`, so the `ISSUE` audit row is written. The
/// `Ctx` is `System`, which `require_stepup` exempts: nobody is at a keyboard here.
///
/// [`Ctx::system`] and not [`Ctx::as_system`] deliberately, unlike [`start`]: this takes only
/// `&App`, and the one user-facing path that reaches it goes through `refresh`, which takes no
/// `Ctx` to escalate.
async fn issue_if_unissued(app: &App, invoice_id: i64) -> ClResult<()> {
	let istore = mintworks_invoice::service_api::store(app)?;
	let Some(invoice) = istore.invoice_by_id(invoice_id).await? else {
		return Ok(());
	};
	// `Pending` is this payment's own lock and issues from here — one transaction, no unlocked
	// window a concurrent `delete_draft` could reach. `payment_method` is already `CARD`:
	// [`start`] stamps it beside the lock through `begin_card_payment`.
	if !matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Pending) {
		return Ok(());
	}
	let sys = Ctx::system("payment").with_org(invoice.org_id);
	let invoices = Invoices::new(app.clone());
	// A dead payment the gateway captured late finds the draft unlocked, and `issue` refuses an
	// unlocked CARD draft (`E-INV-CARD-UNPAID`), so it is re-locked first. Only CARD: a TRANSFER
	// draft issues unlocked, and a lock left by a failed issue froze it for good.
	let locked = invoice.status == InvoiceStatus::Draft
		&& invoice.payment_method == PaymentMethod::Card
		&& invoices.lock(&sys, invoice.uid.as_str()).await?;
	if let Err(e) = invoices.issue(&sys, invoice.uid.as_str()).await {
		if locked && let Err(fault) = invoices.unlock(&sys, invoice.uid.as_str()).await {
			tracing::warn!(error = %fault, invoice = %invoice.uid.as_str(), "unlock after a failed issue failed");
		}
		return Err(e);
	}
	Ok(())
}

/// `PENDING -> DRAFT` for the invoice a dead payment was opened against: the cart is editable
/// again, so `Pay again`, `Pay another way` and `Discard draft` all work.
async fn unlock_invoice(
	app: &App,
	bstore: &Arc<dyn BillingStore>,
	payment: &Payment,
) -> ClResult<()> {
	let Some(link) = bstore.allocations(payment.id).await?.into_iter().next() else {
		return Ok(());
	};
	let istore = mintworks_invoice::service_api::store(app)?;
	let Some(invoice) = istore.invoice_by_id(link.invoice_id).await? else {
		return Ok(());
	};
	// A resurrected `CANCELED` row is not the only payment for this invoice: a newer gateway
	// payment may hold the lock, and unlocking here would let the draft be edited while a card
	// charge for the old total is in flight. The guard only withholds an unlock, so the worst
	// case is a lock that stays one tick longer.
	if bstore
		.payments_by_invoice(invoice.org_id, invoice.id)
		.await?
		.iter()
		.any(|p| p.id != payment.id && LIVE.contains(&p.status))
	{
		return Ok(());
	}
	if invoice.status != InvoiceStatus::Pending {
		return Ok(());
	}
	let sys = Ctx::system("payment").with_org(invoice.org_id);
	Invoices::new(app.clone()).unlock(&sys, invoice.uid.as_str()).await?;
	Ok(())
}

/// What `POST /api/invoices/{uid}/pay` asks for, already parsed.
#[derive(Debug, Clone)]
pub struct StartRequest {
	pub provider: String,
	/// The idempotency key. Generated when the caller sends none.
	pub request_id: Option<String>,
	pub return_url: String,
	pub locale: Option<String>,
}

/// Open a gateway payment for an invoice's unpaid remainder.
///
/// Idempotent on `payments.request_id`, which is `UNIQUE (org_id, request_id)`: a retried
/// start finds the payment it already made instead of opening a second one at the gateway.
pub async fn start(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
	req: StartRequest,
) -> ClResult<(Payment, Option<String>)> {
	let org_id = ctx.org()?;
	// Buyer-side: opening a payment is a member's act on their own org's invoice. Until now the
	// only gate was `Invoices::patch`'s seller-admin check, which refused a MEMBER wherever the
	// seller org *is* the buyer org, and which the system escalation below now bypasses.
	mintworks_core::auth_mw::require_role(app, ctx, Role::Member).await?;
	let istore = mintworks_invoice::service_api::store(app)?;

	let invoice = istore.invoice_by_uid(Some(org_id), invoice_uid).await?.ok_or(Error::NotFound)?;
	let charge = charge_of(app, &invoice).await?;

	let provider = providers(app)?.get(&req.provider).ok_or_else(|| {
		pay(StatusCode::BAD_REQUEST, "E-PAY-PROVIDER", "unknown payment provider")
	})?;
	// The gateway sends the payer wherever this points, so it may only point back at us. A bare
	// `starts_with` is not that test: it let `https://app.invalid.evil.tld/` through.
	let base = app.config.base_url.trim_end_matches('/');
	let under_base = req.return_url.strip_prefix(base).is_some_and(|rest| {
		rest.is_empty() || rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('#')
	});
	if !under_base {
		return Err(pay(
			StatusCode::BAD_REQUEST,
			"E-PAY-RETURN-URL",
			"returnUrl must be under the application's base URL",
		));
	}

	let request_id = req.request_id.unwrap_or_else(|| ids::PaymentId::generate().into_string());
	if let Some(existing) = reuse(app, org_id, &request_id, &invoice).await? {
		let url = existing.redirect_url.clone();
		return Ok((existing, url));
	}
	let payment = open_row(app, org_id, provider.id(), &request_id, &invoice, charge).await?;

	// Gateways run 3DS risk scoring on the item block, so it is built rather than sent empty, and
	// they cross-check it: `ItemTotal` must be `Quantity × UnitPrice` and the items must sum to the
	// total. Both are met by one unit at the line's *gross* with the quantity folded into the name
	// — a line's `unit_price` is net, so the invoice's own pair contradicts itself on the wire.
	let items = istore.invoice_lines(invoice.id).await?;
	let mut lines_gross: i128 = 0;
	let mut items: Vec<PaymentItem> = items
		.into_iter()
		.map(|l| {
			lines_gross += i128::from(l.gross.0);
			PaymentItem {
				name: format!("{} × {} {}", l.qty.to_decimal_string(), l.unit, l.description),
				description: l.note,
				qty: Qty(1_000_000),
				unit: "db".to_string(),
				unit_price: l.gross,
				total: l.gross,
			}
		})
		.collect();
	// A partially paid invoice charges less than its lines come to, and the HUF round-up above
	// charges a little more; either way the difference is one balancing item, because a gateway
	// rejects a `Start` whose items and total disagree.
	let balance = mintworks_core::money::bounded(
		i64::try_from(i128::from(charge.0) - lines_gross)
			.map_err(|_| Error::validation("amount out of range"))?,
	)?;
	if balance != 0 {
		items.push(PaymentItem {
			name: if balance < 0 { "Korábbi részfizetés" } else { "Kerekítés" }.to_string(),
			description: None,
			qty: Qty(1_000_000),
			unit: "db".to_string(),
			unit_price: Money(balance),
			total: Money(balance),
		});
	}
	let payer_email = match invoice.billing_party_id {
		Some(id) => istore.party_by_id(id).await?.and_then(|p| p.email),
		None => None,
	};
	// Read once, before the gateway is asked: the row's deadline is `now + window` from the
	// moment the gateway accepts, not a value read back from it.
	let window_secs = app.settings.int("payment.window_minutes").await? * 60;
	let recurrence = match app.extensions.get::<Arc<dyn RecurrenceHook>>().cloned() {
		Some(hook) if provider.capabilities().recurring => {
			hook.recurrence_for(app, invoice_uid).await?
		}
		_ => None,
	};

	let started = provider
		.start(&StartPayment {
			request_id,
			amount: charge,
			currency: invoice.currency.clone(),
			redirect_url: req.return_url,
			callback_url: format!("{}/api/webhook/{}", app.config.base_url, provider.id()),
			locale: req.locale.unwrap_or_else(|| "hu-HU".to_string()),
			payer_email,
			reserve: false,
			window_secs,
			items,
			billing: Some(PaymentAddress {
				name: invoice.buyer_name.clone(),
				country: invoice.buyer_country.clone(),
				postcode: invoice.buyer_postcode.clone(),
				city: invoice.buyer_city.clone(),
				street: invoice.buyer_street.clone(),
			}),
			recurrence,
		})
		.await;
	let payment = finish(app, ctx, payment, &invoice, started, window_secs).await?;
	let url = payment.redirect_url.clone();
	Ok((payment, url))
}

/// Charge a stored card recurrence (`token`, a [`StartPayment::recurrence`] an earlier
/// payment initiated) for an invoice's unpaid remainder, payer absent. System callers only.
///
/// Idempotent on `request_id`, as [`start`] is: a repeated call answers the payment it already
/// made, whatever its status, so a failed charge is not retried under the same key.
pub async fn charge_recurring(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
	provider_id: &str,
	token: &str,
	request_id: &str,
) -> ClResult<Payment> {
	if !matches!(ctx.actor, Actor::System { .. }) {
		return Err(Error::coded(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN", "system callers only"));
	}
	let org_id = ctx.org()?;
	let istore = mintworks_invoice::service_api::store(app)?;
	let invoice = istore.invoice_by_uid(Some(org_id), invoice_uid).await?.ok_or(Error::NotFound)?;
	// Before the payable checks: a retry after the charge paid the invoice answers that charge.
	if let Some(existing) = reuse(app, org_id, request_id, &invoice).await? {
		return Ok(existing);
	}
	let charge = charge_of(app, &invoice).await?;
	let provider = providers(app)?
		.get(provider_id)
		.filter(|p| p.capabilities().recurring)
		.ok_or_else(|| {
			pay(StatusCode::BAD_REQUEST, "E-PAY-PROVIDER", "no recurring payment provider")
		})?;
	let payment = open_row(app, org_id, provider.id(), request_id, &invoice, charge).await?;
	let name = invoice.number.clone().unwrap_or_else(|| invoice_uid.to_string());
	let window_secs = app.settings.int("payment.window_minutes").await? * 60;
	let started = provider
		.charge_recurring(
			token,
			&StartPayment {
				request_id: request_id.to_string(),
				amount: charge,
				currency: invoice.currency.clone(),
				redirect_url: app.config.base_url.clone(),
				callback_url: format!("{}/api/webhook/{}", app.config.base_url, provider.id()),
				locale: "hu-HU".to_string(),
				payer_email: None,
				reserve: false,
				window_secs,
				items: vec![PaymentItem {
					name,
					description: None,
					qty: Qty(1_000_000),
					unit: "db".to_string(),
					unit_price: charge,
					total: charge,
				}],
				billing: None,
				recurrence: None,
			},
		)
		.await;
	finish(app, ctx, payment, &invoice, started, window_secs).await
}

/// The invoice's unpaid remainder as a gateway charge, refusing a stornoed or paid one.
async fn charge_of(app: &App, invoice: &Invoice) -> ClResult<Money> {
	if invoice.status == InvoiceStatus::Stornoed {
		return Err(pay(StatusCode::CONFLICT, "E-PAY-NOT-PAYABLE", "this invoice is stornoed"));
	}
	let remainder = invoice.gross - invoice.paid_amount;
	if remainder.0 <= 0 {
		return Err(pay(StatusCode::CONFLICT, "E-PAY-NOT-PAYABLE", "this invoice is already paid"));
	}
	// Gateways take whole units and nothing rounds an invoice total: round **up** to the currency's
	// step (down leaves the invoice short of gross forever); the surplus allocates as overpayment.
	let cur = mintworks_invoice::service_api::store(app)?
		.currency_get(invoice.currency.as_str())
		.await?
		.ok_or_else(|| Error::internal(format!("currency '{}' has no row", invoice.currency)))?;
	mintworks_invoice::currency::round_up_to_step(remainder, cur.price_round_step)
}

/// The payment already made under `request_id`, whatever its status: the caller reads
/// `payment.status` and decides, and a spent key never opens a second gateway payment. Same
/// org, same key, *other* invoice is a conflict: it would pay invoice A off B's page.
async fn reuse(
	app: &App,
	org_id: i64,
	request_id: &str,
	invoice: &Invoice,
) -> ClResult<Option<Payment>> {
	let bstore = store(app)?;
	let Some(existing) = bstore.payment_by_request_id(org_id, request_id).await? else {
		return Ok(None);
	};
	if !bstore
		.allocations(existing.id)
		.await?
		.iter()
		.any(|a| a.invoice_id == invoice.id)
	{
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-NOT-PAYABLE",
			"this request id belongs to another invoice",
		));
	}
	Ok(Some(existing))
}

/// The PENDING payment row, after the draft's own checks: refused after the row and the
/// gateway, the charge stood against a draft that could never issue.
async fn open_row(
	app: &App,
	org_id: i64,
	provider: &str,
	request_id: &str,
	invoice: &Invoice,
	charge: Money,
) -> ClResult<Payment> {
	if invoice.status == InvoiceStatus::Draft {
		mintworks_invoice::service_api::check_card_dates(invoice)?;
		let istore = mintworks_invoice::service_api::store(app)?;
		let seller = istore.seller_by_id(invoice.seller_id).await?.ok_or(Error::NotFound)?;
		mintworks_invoice::service_api::check_seller_open(&seller)?;
	}
	store(app)?
		.create_payment(&NewPayment {
			org_id,
			kind: provider.to_ascii_uppercase(),
			provider: Some(provider.to_string()),
			provider_ref: None,
			request_id: Some(request_id.to_string()),
			status: PaymentState::Pending,
			amount: charge,
			currency: invoice.currency.clone(),
			ext_ref: None,
			note: None,
			created_by: None,
			invoice_id: Some(invoice.id),
		})
		.await
}

/// Records what the gateway answered on `payment`: FAILED on a refusal, else the reference,
/// the deadline, the draft's card lock and the state.
async fn finish(
	app: &App,
	ctx: &Ctx,
	mut payment: Payment,
	invoice: &Invoice,
	started: ClResult<StartedPayment>,
	window_secs: i64,
) -> ClResult<Payment> {
	let bstore = store(app)?;
	let started = match started {
		Ok(s) => s,
		Err(e) => {
			// The row already holds the UNIQUE `request_id`, so leaving it PENDING makes every
			// retry look like a payment in flight. FAILED is what lets the caller start over.
			let _ = bstore
				.advance_status(
					payment.id,
					PaymentState::Failed,
					&from_states(PaymentState::Failed),
				)
				.await;
			return Err(e);
		}
	};

	// One `now + window` for both the stored row and the view handed back.
	let expires_at = Timestamp(Timestamp::now().0 + window_secs);
	// `false` means the row already carried a reference: a gateway payment exists that nothing
	// in our database points at, so somebody has to go and find it.
	if !bstore
		.set_started(
			payment.id,
			&started.provider_ref,
			started.redirect_url.as_deref(),
			Some(expires_at),
		)
		.await?
	{
		tracing::warn!(
			payment = %payment.uid.as_str(),
			provider_ref = %started.provider_ref,
			"set_started: the payment already had a gateway reference"
		);
	}
	// Both writes record the same fact — the gateway has accepted a charge for this draft's
	// total — so they go together, and only now: a gateway that refused leaves nothing stamped
	// and nothing locked. `payment_method` is frozen at issue, so a card sale unstamped would
	// file `TRANSFER` at NAV forever. Only a DRAFT: an ISSUED invoice paid by card is
	// immutable, and correcting its method afterwards means a helyesbítő számla.
	//
	// ponytail: provider-backed ⇒ CARD, assumed rather than declared — a non-card gateway
	// would need a method on `PaymentProvider`, not worth it for one implementation.
	if invoice.status == InvoiceStatus::Draft {
		// Escalated: the method stamp and the lock are the framework marking a gateway charge it
		// started, not the caller's edit, and the gate is the *seller's* org.
		let sys = ctx.clone().as_system("payment");
		Invoices::new(app.clone())
			.begin_card_payment(&sys, invoice.uid.as_str())
			.await?;
	}
	payment.provider_ref = Some(started.provider_ref);
	payment.redirect_url.clone_from(&started.redirect_url);
	payment.expires_at = Some(expires_at);
	// Through `apply_state`, not `advance_status`: a gateway that captures synchronously answers
	// `Start` with SUCCEEDED, and moving only the status left the payer charged against an
	// invoice still reading ISSUED with nothing but the zero link row.
	if started.state != PaymentState::Pending {
		apply_state(app, &payment, started.state).await?;
	}
	payment.status = started.state;
	Ok(payment)
}

/// Ask the gateway what a live payment's state really is, and apply it.
///
/// The callback is a signal only — the gateway's own `fetch_state` is what decides, and it is
/// to be asked when the payer returns. A gateway that cannot reach `callback_url` at all (any
/// deployment whose `BASE_URL` is not public) makes the return the only signal there is.
///
/// Two callers, one ask each: the return leg ([`refresh_invoice`], once per visit) and the
/// sweep. The SPA's 2 s poll is [`for_invoice`], which reads nothing but our own tables.
pub async fn refresh(app: &App, payment: &Payment) -> ClResult<Payment> {
	let (Some(id), Some(provider_ref)) = (&payment.provider, &payment.provider_ref) else {
		return Ok(payment.clone());
	};
	// Terminal: the answer has arrived and is not revisited. `CANCELED` included — the gateway
	// said it, and a gateway does not un-cancel.
	if rank(payment.status).is_none() {
		return Ok(payment.clone());
	}
	let Some(provider) = providers(app)?.get(id) else {
		tracing::debug!(payment = %payment.uid.as_str(), provider = %id, "provider not registered");
		return Ok(payment.clone());
	};
	let state = match provider.fetch_state(provider_ref).await {
		Ok(s) => s,
		Err(e) => {
			tracing::warn!(payment = %payment.uid.as_str(), error = %e, "fetch_state failed");
			// [`refresh_invoice`] renders the row it already has rather than a 500, but the sweep
			// cannot tell a stale row from a settled one, so an outage — and only an outage — is
			// handed on for it to stop on.
			if e.retry() == Retry::Backoff {
				return Err(e);
			}
			return Ok(payment.clone());
		}
	};
	apply_state(app, payment, state).await?;
	Ok(store(app)?.payment(payment.id).await?.unwrap_or_else(|| payment.clone()))
}

/// Every payment opened against one invoice, newest first — what the invoice page reads on a
/// cold visit, since the gateway's return URL carries no query string.
///
/// **Served from our own tables: this read does not touch the gateway.** The page polls it every
/// two seconds to notice a webhook land; the gateway's quota belongs to [`refresh_invoice`].
pub async fn for_invoice(app: &App, ctx: &Ctx, invoice_uid: &InvoiceId) -> ClResult<Vec<Payment>> {
	invoice_payments(app, Some(ctx.org()?), invoice_uid).await.map(|(_, p)| p)
}

/// The invoice in `scope` (`None`: any org) and every payment opened against it.
async fn invoice_payments(
	app: &App,
	scope: Option<i64>,
	invoice_uid: &InvoiceId,
) -> ClResult<(Invoice, Vec<Payment>)> {
	let invoice = mintworks_invoice::service_api::store(app)?
		.invoice_by_uid(scope, invoice_uid)
		.await?
		.ok_or(Error::NotFound)?;
	let payments = store(app)?.payments_by_invoice(invoice.org_id, invoice.id).await?;
	Ok((invoice, payments))
}

/// [`for_invoice`] with every live row re-asked of its gateway first: the return leg, and what a
/// caller about to move money reads to be sure nothing is still open at the gateway.
///
/// **A caller that reads the invoice too must re-read it after this call.** The two reads race,
/// and the invoice one answers from before the settlement this triggers — so a page that fires
/// both at once renders the invoice as it was, unnumbered and unpaid.
pub async fn refresh_invoice(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
) -> ClResult<Vec<Payment>> {
	refresh_all(app, for_invoice(app, ctx, invoice_uid).await?).await
}

/// [`refresh_invoice`] on any org's invoice, for the operator: scoped by the invoice's own org,
/// since a plans checkout bills the buyer's org rather than the operator's. No step-up: it only
/// re-reads the gateway.
// Shares the AUTHENTICATED limiter with refresh_invoice; add a per-route bucket if gateway quota bites.
pub async fn operator_refresh_invoice(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
) -> ClResult<Vec<RefreshedPayment>> {
	mintworks_core::auth_mw::require_operator(app, ctx).await?;
	let (invoice, rows) = invoice_payments(app, None, invoice_uid).await?;
	let out = refreshed(app, refresh_all(app, rows).await?).await?;
	let owner = ctx.clone().with_org(invoice.org_id);
	audit::log(&app.store, &owner, "invoice", Some(invoice.uid.as_str()), "OPERATOR_REFRESH", None)
		.await;
	Ok(out)
}

/// One payment of a refreshed invoice: the shape of the Rune `billing::refresh_invoice`.
#[derive(Debug, Serialize)]
pub struct RefreshedPayment {
	pub uid: PaymentId,
	pub status: String,
	pub live: bool,
	/// Any of its money is allocated to an invoice.
	pub moved: bool,
}

/// `rows` as [`RefreshedPayment`]s, with one allocation read for all of them.
pub async fn refreshed(app: &App, rows: Vec<Payment>) -> ClResult<Vec<RefreshedPayment>> {
	let ids: Vec<i64> = rows.iter().map(|p| p.id).collect();
	let allocations = store(app)?.allocations_for(&ids).await?;
	let moved: HashSet<i64> =
		allocations.iter().filter(|a| a.amount.0 != 0).map(|a| a.payment_id).collect();
	Ok(rows
		.into_iter()
		.map(|p| RefreshedPayment {
			moved: moved.contains(&p.id),
			live: LIVE.contains(&p.status),
			status: p.status.as_str().to_owned(),
			uid: p.uid,
		})
		.collect())
}

async fn refresh_all(app: &App, rows: Vec<Payment>) -> ClResult<Vec<Payment>> {
	let mut out = Vec::with_capacity(rows.len());
	for p in &rows {
		// A gateway outage must not turn the invoice page into a 500: the row already read is
		// what renders, and the sweep is what asks again.
		match refresh(app, p).await {
			Ok(p) => out.push(p),
			Err(e) if e.retry() == Retry::Backoff => out.push(p.clone()),
			Err(e) => return Err(e),
		}
	}
	Ok(out)
}

/// One page of the org's payments with their allocations. `GET /api/payments`.
///
/// Both reads in one call so a page costs one read each rather than one per row; not re-asked
/// of the gateway, unlike [`refresh_invoice`] — a list view is not a return leg and would be as
/// many round trips as rows.
pub async fn list(
	app: &App,
	ctx: &Ctx,
	filter: &crate::store::PaymentFilter<'_>,
) -> ClResult<(Vec<Payment>, Vec<crate::store::PaymentAllocation>)> {
	let bstore = store(app)?;
	let rows = bstore.list_payments(Some(ctx.org()?), filter).await?;
	let ids: Vec<i64> = rows.iter().map(|p| p.id).collect();
	let allocations = bstore.allocations_for(&ids).await?;
	Ok((rows, allocations))
}

/// [`list`] over every org, or one buyer org by uid: the operator's seller-side view.
pub async fn operator_list(
	app: &App,
	ctx: &Ctx,
	org: Option<&OrgId>,
	filter: &crate::store::PaymentFilter<'_>,
) -> ClResult<(Vec<Payment>, Vec<crate::store::PaymentAllocation>, HashMap<i64, Buyer>)> {
	mintworks_core::auth_mw::require_operator(app, ctx).await?;
	let bstore = store(app)?;
	let org_id = match org {
		Some(uid) => Some(bstore.org_id_by_uid(uid).await?.ok_or(Error::NotFound)?),
		None => None,
	};
	let rows = bstore.list_payments(org_id, filter).await?;
	let ids: Vec<i64> = rows.iter().map(|p| p.id).collect();
	let allocations = bstore.allocations_for(&ids).await?;
	let buyers =
		mintworks_invoice::service_api::buyers_by_org(app, rows.iter().map(|p| p.org_id)).await?;
	Ok((rows, allocations, buyers))
}

/// The allocations of payments already read through [`payment`], [`for_invoice`] or [`start`],
/// in one read for all of them. `ctx` is not re-checked: the rows were scoped by the call that
/// produced them.
pub async fn allocations_of(
	app: &App,
	_ctx: &Ctx,
	payments: &[Payment],
) -> ClResult<Vec<crate::store::PaymentAllocation>> {
	let ids: Vec<i64> = payments.iter().map(|p| p.id).collect();
	store(app)?.allocations_for(&ids).await
}

/// One payment, re-asked of its gateway. `GET /api/payments/{uid}` — the return leg for a caller
/// that holds the payment's own id, and what the invoice page calls once per live row.
pub async fn payment(app: &App, ctx: &Ctx, uid: &PaymentId) -> ClResult<Payment> {
	let p = store(app)?
		.payment_by_uid(Some(ctx.org()?), uid)
		.await?
		.ok_or(Error::NotFound)?;
	match refresh(app, &p).await {
		Ok(fresh) => Ok(fresh),
		// A throttled gateway must not turn a read into a 502: the stored row is what renders,
		// and the sweep is what asks again. Same fallback as `refresh_invoice`.
		Err(e) if e.retry() == Retry::Backoff => Ok(p),
		Err(e) => Err(e),
	}
}

/// One line of a manual entry's `allocations`, or the body of the allocation route.
#[derive(Debug, Clone)]
pub struct Allocation {
	pub invoice_uid: InvoiceId,
	pub amount: Money,
	/// The currency the caller declared on the wire. Checked against the *payment*, not only
	/// the invoice: a refund or allocation posted as EUR against a HUF payment used to move
	/// HUF and answer 200, because the handler parsed the code and dropped it.
	pub currency: CurrencyCode,
}

/// What `POST /api/admin/payments` asks for, already parsed.
#[derive(Debug, Clone)]
pub struct ManualPayment {
	pub org_uid: OrgId,
	pub kind: String,
	pub amount: Money,
	pub currency: CurrencyCode,
	pub received_at: Timestamp,
	pub ext_ref: Option<String>,
	pub note: Option<String>,
	pub allocations: Vec<Allocation>,
}

/// Operator entry of money that arrived outside any gateway — a bank transfer, almost always.
///
/// The row is born `SUCCEEDED`: nothing is pending, the operator is looking at the statement.
///
/// **Operator-only and step-up**, gated here rather than in the route bundle for the reason
/// [`crate::routes::operator`] gives: the bundle is the part a consumer may leave unmounted.
/// The gate is also what makes reading `req.org_uid` off the wire legitimate — an operator
/// is not confined to `ctx.org_id`.
pub async fn manual(app: &App, ctx: &Ctx, req: ManualPayment) -> ClResult<Payment> {
	mintworks_core::auth_mw::require_operator(app, ctx).await?;
	mintworks_core::auth_mw::require_stepup(app, ctx).await?;
	if req.amount.0 <= 0 {
		return Err(pay(StatusCode::BAD_REQUEST, "E-PAY-AMOUNT", "amount must be positive"));
	}
	let bstore = store(app)?;
	let org_id = bstore.org_id_by_uid(&req.org_uid).await?.ok_or(Error::NotFound)?;
	// Every allocation checked before the payment row exists: the loop below commits one at a
	// time, so a failure on the second used to leave a half-applied entry on the screen.
	check_allocations(app, org_id, &req).await?;

	let payment = bstore
		.create_payment(&NewPayment {
			org_id,
			kind: req.kind,
			provider: None,
			provider_ref: None,
			request_id: None,
			status: PaymentState::Succeeded,
			amount: req.amount,
			currency: req.currency,
			ext_ref: req.ext_ref,
			note: req.note,
			created_by: ctx.actor.account_id(),
			invoice_id: None,
		})
		.await?;

	audit::log(&app.store, ctx, "payment", Some(payment.uid.as_str()), "PAYMENT_MANUAL", None)
		.await;

	// One `settle` per invoice, so a two-invoice transfer is two transactions rather than one:
	// the store's atomic unit is a payment against *an* invoice, and widening it to a list
	// would make every caller pay for a case almost none of them has.
	for a in req.allocations {
		allocate_to(app, ctx, &bstore, &payment, &a, req.received_at).await?;
	}
	bstore.payment(payment.id).await?.ok_or(Error::NotFound)
}

/// A bank transfer received on `paid_on` (`YYYY-MM-DD`, not after the Budapest today) against
/// one issued TRANSFER invoice: a `SUCCEEDED` payment row allocated in the same transaction, so
/// a refusal leaves no payment behind and later allocations and refunds — which recompute
/// `paid_amount` from the allocations — keep it. `amount` defaults to what is outstanding.
/// Admin on the seller's org; no step-up.
///
/// `request_id` makes a retry idempotent: the same key against the same invoice answers with
/// the payment it already made, against another invoice `E-CORE-CONFLICT`.
///
/// Allocated at `paid_on T12:00:00Z`: noon UTC is the same Budapest day in both seasons, which
/// the cash-basis limits bucket `paid_at` by.
pub async fn record_transfer(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
	amount: Option<Money>,
	paid_on: &str,
	request_id: Option<&str>,
) -> ClResult<Payment> {
	mintworks_invoice::numbering::check_date(paid_on)?;
	let invoice = Invoices::new(app.clone()).invoice(ctx, invoice_uid.as_str()).await?;
	let istore = mintworks_invoice::service_api::store(app)?;
	let seller = istore.seller_by_id(invoice.seller_id).await?.ok_or(Error::NotFound)?;
	mintworks_core::auth_mw::require_role_on(app, ctx, seller.org_id, Role::Admin).await?;
	let bstore = store(app)?;
	// Before the amount checks: a retry of a transfer that paid the invoice off must not read
	// as an overpayment.
	if let Some(rid) = request_id
		&& let Some(p) = bstore.payment_by_request_id(invoice.org_id, rid).await?
	{
		return replayed(&bstore, p, invoice.id).await;
	}
	if invoice.kind == mintworks_invoice::store::InvoiceKind::Storno
		|| !matches!(invoice.status, InvoiceStatus::Issued | InvoiceStatus::Paid)
	{
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-NOT-PAYABLE",
			"this invoice cannot take a payment",
		));
	}
	mintworks_invoice::service_api::require_transfer(&invoice)?;
	// Same-shape `YYYY-MM-DD` strings compare as dates; before the issue date is allowed.
	if paid_on > mintworks_invoice::date_of(Timestamp::now())?.as_str() {
		return Err(pay(StatusCode::BAD_REQUEST, "E-PAY-FUTURE", "paidOn cannot be in the future"));
	}
	let amount = amount.unwrap_or(invoice.gross - invoice.paid_amount);
	if amount.0 <= 0 {
		return Err(pay(StatusCode::BAD_REQUEST, "E-PAY-AMOUNT", "amount must be positive"));
	}
	outstanding_allows(app, &invoice, amount).await?;
	let at = Timestamp::parse_rfc3339(&format!("{paid_on}T12:00:00Z"))
		.ok_or_else(|| Error::internal("paidOn did not form a timestamp"))?;
	let org = org_uid(app, invoice.org_id).await?;

	let new = NewPayment {
		org_id: invoice.org_id,
		kind: "TRANSFER".into(),
		provider: None,
		provider_ref: None,
		request_id: request_id.map(str::to_string),
		status: PaymentState::Succeeded,
		amount,
		currency: invoice.currency.clone(),
		ext_ref: None,
		note: None,
		created_by: ctx.actor.account_id(),
		invoice_id: Some(invoice.id),
	};
	let s = Settlement {
		payment_id: 0,
		from: vec![PaymentState::Succeeded],
		to: PaymentState::Succeeded,
		invoice_id: invoice.id,
		amount,
		at,
		allocated_by: ctx.actor.account_id(),
		ceiling: None,
		invoice_ceiling: Some(invoice_ceiling(app, &invoice).await?),
	};
	let payment = match (bstore.create_settled_payment(&new, &s).await, request_id) {
		(Ok(Some(p)), _) => p,
		(Ok(None), _) => return Err(exceeds_outstanding(&invoice)),
		// A concurrent retry under the same key committed first.
		(Err(Error::Conflict(_)), Some(rid)) => {
			let p = bstore
				.payment_by_request_id(invoice.org_id, rid)
				.await?
				.ok_or_else(|| Error::conflict("this payment request has already been made"))?;
			return replayed(&bstore, p, invoice.id).await;
		}
		(Err(e), _) => return Err(e),
	};
	audit::log(&app.store, ctx, "payment", Some(payment.uid.as_str()), "PAYMENT_MANUAL", None)
		.await;
	audit::log(&app.store, ctx, "payment", Some(payment.uid.as_str()), "PAYMENT_ALLOCATE", None)
		.await;
	if invoice.status != InvoiceStatus::Paid
		&& let Some(paid) = paid_uid(app, invoice.id).await
	{
		event::emit(
			app,
			Event::PaymentSettled { payment: payment.uid.clone(), invoice: paid, org },
		);
	}
	Ok(payment)
}

/// The payment an earlier call under the same `request_id` made, when it was for this invoice.
async fn replayed(
	bstore: &Arc<dyn BillingStore>,
	payment: Payment,
	invoice_id: i64,
) -> ClResult<Payment> {
	if bstore.allocations(payment.id).await?.iter().any(|a| a.invoice_id == invoice_id) {
		Ok(payment)
	} else {
		Err(Error::conflict("this requestId was already used for another payment"))
	}
}

/// [`record_transfer`] from the wire: `POST /api/invoices/{uid}/payments/manual` and Rune's
/// `invoices::record_payment` both answer with the invoice this returns.
pub async fn record_transfer_view(
	app: &App,
	ctx: &Ctx,
	invoice_uid: &InvoiceId,
	amount: Option<&MoneyWire>,
	paid_on: &str,
	request_id: Option<&str>,
) -> ClResult<mintworks_invoice::FullInvoice> {
	let inv = Invoices::new(app.clone());
	let amount = match amount {
		Some(w) => Some(mintworks_invoice::money_in(
			w,
			&inv.invoice_currency(ctx, invoice_uid.as_str()).await?,
		)?),
		None => None,
	};
	record_transfer(app, ctx, invoice_uid, amount, paid_on, request_id).await?;
	let row = inv.invoice(ctx, invoice_uid.as_str()).await?;
	inv.hydrate(ctx, row, true).await
}

/// The same refusals [`allocate_to`] makes, made against every line of a manual entry before
/// any of it is written. Every one of them, because past `create_payment` a refusal is a
/// committed `SUCCEEDED` payment nobody allocated — money only `A-PAY-UNALLOCATED` will
/// surface, 48 hours later.
async fn check_allocations(app: &App, org_id: i64, req: &ManualPayment) -> ClResult<()> {
	/// One transfer settling more invoices than this is a data-entry mistake, not a payment.
	/// It is also what keeps `total` inside `i64`: `MAX_MINOR` is 1e15 and release builds trap
	/// on overflow.
	const MAX_ALLOCATIONS: usize = 200;

	if req.allocations.len() > MAX_ALLOCATIONS {
		return Err(Error::validation("too many allocations"));
	}
	let istore = mintworks_invoice::service_api::store(app)?;
	let mut seen: Vec<&str> = Vec::with_capacity(req.allocations.len());
	let mut total: i64 = 0;
	for a in &req.allocations {
		// Positive, not merely non-zero: a manual entry records money arriving. Reversing an
		// allocation is `POST /api/admin/payments/{uid}/allocations`, where negatives stay legal.
		if a.amount.0 <= 0 {
			return Err(pay(StatusCode::BAD_REQUEST, "E-PAY-AMOUNT", "amount must be positive"));
		}
		if seen.contains(&a.invoice_uid.as_str()) {
			return Err(pay(
				StatusCode::CONFLICT,
				"E-PAY-ALREADY-ALLOCATED",
				"this entry allocates to the same invoice twice",
			));
		}
		seen.push(a.invoice_uid.as_str());
		total += a.amount.0;
		let invoice = istore
			.invoice_by_uid(Some(org_id), &a.invoice_uid)
			.await?
			.ok_or(Error::NotFound)?;
		if invoice.currency != req.currency || a.currency != req.currency {
			return Err(pay(
				StatusCode::BAD_REQUEST,
				"E-PAY-CURRENCY",
				"the payment and the invoice are in different currencies",
			));
		}
		// `settle` matches only `ISSUED`/`PAID`, so a stornoed invoice came back from
		// `allocate_to` as `E-PAY-ALLOC-EXCEEDS` — past the commit, and about the wrong thing.
		if invoice.status == InvoiceStatus::Stornoed {
			return Err(pay(StatusCode::CONFLICT, "E-PAY-NOT-PAYABLE", "this invoice is stornoed"));
		}
		outstanding_allows(app, &invoice, a.amount).await?;
	}
	if total > req.amount.0 {
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-ALLOC-EXCEEDS",
			"allocations would exceed the payment",
		));
	}
	Ok(())
}

/// `POST /api/admin/payments/{uid}/allocations`. A negative `amount` reverses an earlier
/// allocation — there is no delete route, because removing the row would destroy the trail.
///
/// **Operator-only and step-up**, as [`manual`] is.
pub async fn allocate(
	app: &App,
	ctx: &Ctx,
	payment_uid: &PaymentId,
	req: &Allocation,
) -> ClResult<()> {
	mintworks_core::auth_mw::require_operator(app, ctx).await?;
	mintworks_core::auth_mw::require_stepup(app, ctx).await?;
	let bstore = store(app)?;
	// Not `ctx.org()`: the gate above is the authorization, and `allocate_to` scopes the
	// invoice by `payment.org_id`, which is the org that owns the money.
	let payment = bstore.payment_by_uid(None, payment_uid).await?.ok_or(Error::NotFound)?;
	allocate_to(app, ctx, &bstore, &payment, req, Timestamp::now()).await
}

/// A positive allocation may not drive an invoice past its own `gross`.
///
/// The tolerance is one `price_round_step`, and it is load-bearing rather than slack: a
/// gateway that takes whole forints is charged `round_up_to_step(remainder, step)` in
/// [`start`], so a HUF invoice is deliberately overpaid by up to 99 fillér and that surplus
/// still has to be allocatable. On every invoice, not only old ones: `vat::compute` steps the
/// group *VAT* and never the net, so a discounted or fractional-quantity HUF line leaves fillér
/// in the gross.
async fn outstanding_allows(
	app: &App,
	invoice: &mintworks_invoice::store::Invoice,
	amount: Money,
) -> ClResult<()> {
	if amount.0 <= 0 {
		return Ok(());
	}
	if invoice.paid_amount.0 + amount.0 > invoice_ceiling(app, invoice).await?.0 {
		return Err(exceeds_outstanding(invoice));
	}
	Ok(())
}

/// The most `paid_amount` may reach: `gross` plus one `price_round_step`, for the reason
/// [`outstanding_allows`] gives. Handed to `settle` too, which re-checks it in its transaction.
async fn invoice_ceiling(
	app: &App,
	invoice: &mintworks_invoice::store::Invoice,
) -> ClResult<Money> {
	let istore = mintworks_invoice::service_api::store(app)?;
	let tolerance = istore
		.currency_get(invoice.currency.as_str())
		.await?
		.map_or(1, |c| c.price_round_step);
	Ok(Money(invoice.gross.0 + tolerance))
}

fn exceeds_outstanding(invoice: &mintworks_invoice::store::Invoice) -> Error {
	Error::coded(
		StatusCode::CONFLICT,
		"E-PAY-ALLOC-EXCEEDS",
		format!(
			"this invoice has {} outstanding of {}",
			(invoice.gross - invoice.paid_amount).to_decimal_string(),
			invoice.gross.to_decimal_string()
		),
	)
}

async fn allocate_to(
	app: &App,
	ctx: &Ctx,
	bstore: &Arc<dyn BillingStore>,
	payment: &Payment,
	req: &Allocation,
	at: Timestamp,
) -> ClResult<()> {
	let istore = mintworks_invoice::service_api::store(app)?;
	let invoice = istore
		.invoice_by_uid(Some(payment.org_id), &req.invoice_uid)
		.await?
		.ok_or(Error::NotFound)?;
	if invoice.currency != payment.currency || req.currency != payment.currency {
		return Err(pay(
			StatusCode::BAD_REQUEST,
			"E-PAY-CURRENCY",
			"the payment and the invoice are in different currencies",
		));
	}
	outstanding_allows(app, &invoice, req.amount).await?;

	if !ALLOCATABLE.contains(&payment.status) {
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-STATE",
			"this payment has not arrived; only a settled one may be allocated",
		));
	}

	let existing = bstore.allocations(payment.id).await?;
	let allocated: i64 = existing.iter().map(|a| a.amount.0).sum();
	// Minus what went back: a partial refund lowers the allocation sum but not the payment.
	if allocated + req.amount.0 > payment.amount.0 - payment.refunded_amount.0 {
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-ALLOC-EXCEEDS",
			"allocations would exceed the payment",
		));
	}
	// A zero row is the link `create_payment` wrote, not an allocation, so `settled == 0` is the
	// "not allocated yet" test rather than the row's absence.
	let settled: i64 =
		existing.iter().filter(|a| a.invoice_id == invoice.id).map(|a| a.amount.0).sum();
	if req.amount.0 == 0 {
		return Err(pay(StatusCode::BAD_REQUEST, "E-PAY-AMOUNT", "amount must not be zero"));
	}
	if req.amount.0 > 0 && settled != 0 {
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-ALREADY-ALLOCATED",
			"this payment already settles this invoice; reverse it with a negative amount",
		));
	}
	if req.amount.0 < 0 && settled + req.amount.0 < 0 {
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-ALLOC-EXCEEDS",
			"the reversal is larger than what this payment allocated to the invoice",
		));
	}

	let org = org_uid(app, payment.org_id).await?;
	issue_if_unissued(app, invoice.id).await?;
	let s = Settlement {
		payment_id: payment.id,
		from: vec![payment.status],
		to: payment.status,
		invoice_id: invoice.id,
		amount: req.amount,
		at,
		allocated_by: ctx.actor.account_id(),
		// The Rust check above is a read-then-write on a reader connection: two concurrent
		// allocations of the whole payment both saw zero allocated. `settle`'s own transaction
		// re-checks this same ceiling, which is what actually serialises them.
		ceiling: Some(Money(payment.amount.0 - payment.refunded_amount.0)),
		invoice_ceiling: if req.amount.0 > 0 {
			Some(invoice_ceiling(app, &invoice).await?)
		} else {
			None
		},
	};
	if !bstore.settle(&s).await? {
		// The status guard passed on the way in, so a `false` here is either the ceiling this
		// call brought or a racing writer that took the headroom first.
		return Err(pay(
			StatusCode::CONFLICT,
			"E-PAY-ALLOC-EXCEEDS",
			"the payment moved, the invoice is not payable, or the allocations would exceed it",
		));
	}
	audit::log(&app.store, ctx, "payment", Some(payment.uid.as_str()), "PAYMENT_ALLOCATE", None)
		.await;
	if invoice.status != InvoiceStatus::Paid
		&& let Some(invoice) = paid_uid(app, invoice.id).await
	{
		event::emit(app, Event::PaymentSettled { payment: payment.uid.clone(), invoice, org });
	}
	Ok(())
}

// vim: ts=4
