// SPDX-License-Identifier: MPL-2.0
//! `SUBSCRIPTION_RENEW`: the periodic sweep that rolls due subs into their next period with a
//! renewal invoice, and moves unpaid ones to `PAST_DUE` and `SUSPENDED`. Time is the `now`
//! parameter, so tests drive [`renew_due`] directly.

use std::sync::Arc;

use mintworks_billing::provider::PaymentState;
use mintworks_core::app::App;
use mintworks_core::ctx::Ctx;
use mintworks_core::error::StatusCode;
use mintworks_core::job::{self, Job, Runner};
use mintworks_core::prelude::*;
use mintworks_core::refs::Refs;
use mintworks_core::store::CoreStore;
use mintworks_invoice::ids::InvoiceId;
use mintworks_invoice::service_api::{E_LOCKED, E_NOT_DRAFT};
use mintworks_invoice::store::InvoiceStatus;
use mintworks_invoice::{Invoice, Invoices, NewDraft, PaymentMethod, invoice_store};
use serde::Serialize;
use serde_json::json;
use time::{Date, Month, OffsetDateTime};

use crate::coupon;
use crate::quote;
use crate::service::Plans;
use crate::store::{
	Interval, LinkKind, NewPlanInvoice, Offer, OfferKind, PayMethod, PlanInvoice, SubStatus,
	Subscription,
};
use crate::subscribe::{self, DAY, period_ref, update};

pub const KIND: &str = "SUBSCRIPTION_RENEW";

const EVERY_SECS: i64 = 3600;

/// How often one period may be stornoed and billed afresh before [`renewal_invoice`] gives up.
const MAX_REBILLS: u32 = 8;

/// Template base name: `subscription_invoice.{hu.,}{html,txt}.hbs`.
const TEMPLATE: &str = "subscription_invoice";

/// An unissued CARD renewal: pay to keep the plan, no invoice yet.
const PAYMENT_DUE_TEMPLATE: &str = "subscription_payment_due";

/// A CARD trial's end is near: [`remind_trials`].
const TRIAL_ENDING_TEMPLATE: &str = "subscription_trial_ending";

pub const E_PAYMENT_OPEN: &str = "E-PLANS-PAYMENT-OPEN";

pub(crate) fn payment_open() -> Error {
	Error::coded(StatusCode::CONFLICT, E_PAYMENT_OPEN, "a payment of this period is open")
}

/// `AppBuilder::jobs(mintworks_plans::renew::register)`: the renewal sweep and the settlement
/// retry.
pub fn register(runner: &mut Runner, app: App) {
	let renew_app = app.clone();
	runner.register_periodic(KIND, EVERY_SECS, move |_job: Job| {
		let app = renew_app.clone();
		async move { Plans::from_app(&app)?.renew_due(&Ctx::system("plans"), Timestamp::now()).await }
	});
	runner.register(crate::events::SETTLED_KIND, move |job: Job| {
		let app = app.clone();
		async move { crate::events::settled_job(&app, &job.payload).await }
	});
}

/// Seeds the periodic sweep. Call once at boot.
pub async fn seed(store: &Arc<dyn CoreStore>) -> ClResult<()> {
	job::seed_periodic(store, KIND).await
}

/// `start` plus the offer's `interval × interval_count`, in calendar months (a year is 12),
/// the day clamped to the target month's length: Jan 31 + 1 month = Feb 28/29.
pub(crate) fn next_period_end(offer: &Offer, start: Timestamp) -> ClResult<Timestamp> {
	add_months(start, interval_months(offer)?)
}

/// The offer's billing interval in calendar months (a year is 12).
fn interval_months(offer: &Offer) -> ClResult<i64> {
	let count = offer.interval_count.unwrap_or(1);
	match offer.interval {
		Some(Interval::Month) => Ok(count),
		Some(Interval::Year) => {
			count.checked_mul(12).ok_or_else(|| Error::validation("amount out of range"))
		}
		None => Err(Error::internal(format!("offer '{}' has no interval", offer.code))),
	}
}

/// Coupon periods count renewals of the offer they were spent on: an interval switch
/// rescales what is left, rounded down (2 months → 0 years, 2 years → 24 months).
pub(crate) fn coupon_periods_on(
	left: Option<i64>,
	from: &Offer,
	to: &Offer,
) -> ClResult<Option<i64>> {
	let (old, new) = (interval_months(from)?, interval_months(to)?);
	let Some(n) = left.filter(|_| old != new) else { return Ok(left) };
	let months = n.checked_mul(old).ok_or_else(|| Error::validation("amount out of range"))?;
	Ok(Some(months / new.max(1)))
}

/// The period after one ending at `old_end`: whole intervals from `anchor`, never from the
/// clamped `old_end`, so Jan 31 → Feb 29 → Mar 31 rather than → Mar 29.
pub(crate) fn next_anchored_end(
	offer: &Offer,
	anchor: Timestamp,
	old_end: Timestamp,
) -> ClResult<Timestamp> {
	let step = next_period_end(offer, anchor)?;
	let months = months_between(anchor, step)?;
	let end = add_months(anchor, months_between(anchor, old_end)? + months)?;
	// An end off the anchor's grid (edited by hand, or an anchor after it) steps from itself.
	Ok(if end > old_end { end } else { next_period_end(offer, old_end)? })
}

/// Whole months from `from` to `to`: the largest `n` with `add_months(from, n) <= to`.
fn months_between(from: Timestamp, to: Timestamp) -> ClResult<i64> {
	let mut n = month_index(utc(to)?) - month_index(utc(from)?);
	while n > 0 && add_months(from, n)? > to {
		n -= 1;
	}
	Ok(n.max(0))
}

/// The offer's current per-seat price in `currency`.
pub(crate) fn seat_price(offer: &Offer, currency: &CurrencyCode) -> ClResult<Money> {
	offer
		.prices
		.iter()
		.find(|p| p.currency == *currency)
		.map(|p| p.amount)
		.ok_or_else(|| Error::validation(format!("offer '{}' has no {currency} price", offer.code)))
}

/// UTC calendar months, time of day kept, the day clamped to the target month's length.
fn add_months(t: Timestamp, months: i64) -> ClResult<Timestamp> {
	let at = utc(t)?;
	let total = month_index(at) - 1 + months;
	let range = || Error::internal("period end out of range");
	let year = i32::try_from(total.div_euclid(12)).map_err(|_| range())?;
	let month = u8::try_from(total.rem_euclid(12) + 1).map_err(|_| range())?;
	let month = Month::try_from(month).map_err(|_| range())?;
	let day = at.day().min(month.length(year));
	let date = Date::from_calendar_date(year, month, day).map_err(|_| range())?;
	Ok(Timestamp(at.replace_date(date).unix_timestamp()))
}

fn utc(t: Timestamp) -> ClResult<OffsetDateTime> {
	OffsetDateTime::from_unix_timestamp(t.0).map_err(|_| Error::internal("timestamp out of range"))
}

fn month_index(at: OffsetDateTime) -> i64 {
	i64::from(at.year()) * 12 + i64::from(u8::from(at.month()))
}

/// The job body. One sub's failure is logged and the sweep goes on; the next tick retries it,
/// and every step is idempotent on the period being opened.
pub(crate) async fn renew_due(plans: &Plans, now: Timestamp) -> ClResult<()> {
	if let Err(e) = settle_catch_up(plans, now).await {
		tracing::warn!(error = %e, "settlement catch-up failed");
	}
	for sub in plans.store.subs_due(now).await? {
		if let Err(e) = renew_one(plans, &sub).await {
			tracing::warn!(subscription = %sub.uid, error = %e, "renewal failed");
		}
	}
	if let Err(e) = remind_trials(plans, now).await {
		tracing::warn!(error = %e, "trial reminders failed");
	}
	sweep_status(plans, now).await
}

/// Re-enqueues the settle job of every plan invoice paid in the last week. Events are not
/// durable, so a crash before `events::on_settled` enqueued it lost the grants; the job's dedup key
/// is permanent, so an invoice already handled is a no-op.
// ponytail: catches up the settle only; a `first_payment` reward is still event-only.
async fn settle_catch_up(plans: &Plans, now: Timestamp) -> ClResult<()> {
	for (inv, pay) in plans.store.plan_invoices_paid_since(Timestamp(now.0 - 7 * DAY)).await? {
		let payload = serde_json::json!({ "payment": pay, "invoice": inv }).to_string();
		let key = format!("plans:settled:{inv}");
		job::enqueue(&plans.app.store, crate::events::SETTLED_KIND, &payload, Some(&key), now)
			.await?;
	}
	Ok(())
}

/// Invoice, link, grants and mail first, all keyed on the new period; the CAS save that
/// advances the period last, so a crash in between is redone by the next tick, not lost.
async fn renew_one(plans: &Plans, sub: &Subscription) -> ClResult<()> {
	let (old_start, old_end) = (sub.period_start, sub.period_end);
	if sub.cancel_at_period_end {
		update(plans, sub.id, |s| {
			// A resume racing the sweep cleared the flag; the next tick renews it instead.
			let due = s.cancel_at_period_end
				&& s.period_end == old_end
				&& s.status != SubStatus::Canceled;
			if due {
				s.status = SubStatus::Canceled;
			}
			due
		})
		.await?;
		return Ok(());
	}

	let (offer, qty, price, period) = renewal_terms(plans, sub).await?;
	let offer_id = offer.id;
	let (seen, billed) = (tier_of(sub), (offer_id, qty, price));
	let left = if offer_id == sub.offer_id {
		sub.coupon_periods_left
	} else {
		let cur = plans.store.offer_get(sub.offer_id).await?.ok_or(Error::NotFound)?;
		coupon_periods_on(sub.coupon_periods_left, &cur, &offer)?
	};
	let coupon =
		renewal_coupon(plans, &Subscription { coupon_periods_left: left, ..sub.clone() }, &offer)
			.await?;

	// A trial paid ahead (`activate`) made this period's draft already: the request id finds it.
	let inv = renewal_invoice(plans, sub, &offer, qty, price, coupon.as_ref(), period.0).await?;
	link_renewal(plans, sub, &inv, (offer_id, qty), period, coupon.is_some()).await?;
	subscribe::provisional(plans, sub, &offer, qty, period, inv.gross == Money::ZERO).await?;
	// A PENDING pay-ahead is not charged again, but mailed: its payment may still fail, and the
	// mail is deduped per period.
	if inv.gross != Money::ZERO
		&& (inv.status == InvoiceStatus::Pending || !charged(plans, sub, &inv, period.0).await)
	{
		mail(plans, sub, &offer, &inv, period).await?;
	}

	let saved = update(plans, sub.id, |s| {
		if s.period_start != old_start || s.status == SubStatus::Canceled {
			return false;
		}
		(s.period_start, s.period_end) = period;
		(s.offer_id, s.qty, s.price, s.next_offer_id, s.next_qty) =
			renewed_tier(tier_of(s), seen, billed);
		if s.offer_id == offer_id && offer_id != sub.offer_id {
			s.coupon_periods_left = left;
		}
		if coupon.is_some() {
			s.coupon_periods_left = s.coupon_periods_left.map(|n| n - 1);
		}
		if s.status == SubStatus::Trialing {
			s.status = SubStatus::Active;
		}
		true
	})
	.await?;
	let sys = Ctx::system("plans").with_org(sub.org_id);
	if saved.status == SubStatus::Canceled && saved.period_start != period.0 {
		// A cancel landed between the grants and the CAS: cut the period this pass granted.
		let r = period_ref(&sub.uid, period.0);
		mintworks_entitle::Entitle::from_app(&plans.app)?
			.cut_to(&sys, sub.org_id, mintworks_entitle::Source::Subscription, &r, Timestamp::now())
			.await?;
		return Ok(());
	}
	if saved.period_start == period.0 && (saved.offer_id, saved.qty, saved.price) != billed {
		let detail = serde_json::json!({ "invoice": inv.uid, "period_start": period.0.0 });
		let uid = Some(saved.uid.as_str());
		mintworks_core::audit::log(
			&plans.app.store,
			&sys,
			"subscription",
			uid,
			"RENEW_TIER_STALE",
			Some(detail),
		)
		.await;
	}
	// An unpaid CARD upgrade of the closed period can no longer apply; paid late it would take
	// the money for nothing. A PENDING one refuses the delete and `events::upgrade_paid` warns.
	let invoices = Invoices::from_app(&plans.app)?;
	let closed = plans.store.plan_invoice_upgrades(sub.id, old_start).await?;
	for up in closed.iter().filter(|u| u.period_start < Some(period.0)) {
		let draft = invoice_store(&plans.app)?.invoice_by_uid(None, &up.invoice_uid).await?;
		if draft.is_some_and(|i| i.status == InvoiceStatus::Draft)
			&& let Err(e) = invoices.delete_draft(&sys, up.invoice_uid.as_str()).await
		{
			tracing::warn!(invoice = %up.invoice_uid, error = %e, "stale upgrade draft kept");
		}
	}
	Ok(())
}

/// The RENEWAL link of `inv`, unless one exists.
async fn link_renewal(
	plans: &Plans,
	sub: &Subscription,
	inv: &Invoice,
	(offer_id, qty): (i64, i64),
	(start, end): (Timestamp, Timestamp),
	coupon: bool,
) -> ClResult<()> {
	if plans.store.plan_invoice_get(&inv.uid).await?.is_some() {
		return Ok(());
	}
	plans
		.store
		.plan_invoice_insert(&NewPlanInvoice {
			invoice_id: inv.id,
			subscription_id: Some(sub.id),
			offer_id,
			kind: LinkKind::Renewal,
			qty,
			period_start: Some(start),
			period_end: Some(end),
			coupon_ref_id: sub.coupon_ref_id.filter(|_| coupon),
			prev: None,
		})
		.await
}

/// What [`activate`] answers: the draft to pay, through the invoice pay route.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Activated {
	pub invoice_uid: InvoiceId,
}

/// What the renewal at `sub.period_end` bills: `(offer, qty, price, period)`. A queued tier
/// change takes effect here, at the offer's current price; otherwise the sub's own price.
/// The queued offer applies even if deactivated since: deactivation stops new sales, as for a
/// sub already on an inactive offer.
async fn renewal_terms(
	plans: &Plans,
	sub: &Subscription,
) -> ClResult<(Offer, i64, Money, (Timestamp, Timestamp))> {
	let offer_id = sub.next_offer_id.unwrap_or(sub.offer_id);
	let offer = plans.store.offer_get(offer_id).await?.ok_or(Error::NotFound)?;
	let price = match sub.next_offer_id {
		None => sub.price,
		Some(_) => seat_price(&offer, &sub.currency)?,
	};
	let period = (sub.period_end, next_anchored_end(&offer, sub.billing_anchor, sub.period_end)?);
	Ok((offer, sub.next_qty.unwrap_or(sub.qty), price, period))
}

/// A running trial's pay-ahead draft (or the invoice it became): the latest link, RENEWAL of
/// the period starting at the trial's end.
async fn pay_ahead_invoice(
	plans: &Plans,
	sub: &Subscription,
) -> ClResult<Option<(PlanInvoice, Invoice)>> {
	if sub.status != SubStatus::Trialing {
		return Ok(None);
	}
	let Some(link) = plans.store.plan_invoice_latest(sub.id).await? else { return Ok(None) };
	if link.kind != LinkKind::Renewal || link.period_start != Some(sub.period_end) {
		return Ok(None);
	}
	let inv = invoice_store(&plans.app)?.invoice_by_uid(None, &link.invoice_uid).await?;
	// A pay-ahead refunded on a call-off is stornoed for good: the period is unbilled again.
	Ok(inv.filter(|i| i.status != InvoiceStatus::Stornoed).map(|i| (link, i)))
}

/// A trial ending (canceled, or its switch taken back) loses its unpaid pay-ahead draft: paid
/// after a cancel it would take the money for nothing. A PENDING payment is left to settle;
/// `events::settled` refunds it. `true` when no pay-ahead remains.
pub(crate) async fn drop_pay_ahead(plans: &Plans, sub: &Subscription) -> ClResult<bool> {
	let Some((_, inv)) = pay_ahead_invoice(plans, sub).await? else { return Ok(true) };
	if inv.status != InvoiceStatus::Draft {
		return Ok(false);
	}
	let sys = Ctx::system("plans").with_org(sub.org_id);
	match Invoices::from_app(&plans.app)?.delete_draft(&sys, inv.uid.as_str()).await {
		// Deleted concurrently counts as dropped.
		Ok(()) | Err(Error::NotFound) => Ok(true),
		// A payment locked the draft after the read above.
		Err(e) if [E_LOCKED, E_NOT_DRAFT].contains(&e.parts().1) => Ok(false),
		Err(e) => Err(e),
	}
}

/// A CARD trial paid ahead: the draft of its first paid period, the very one the renewal at the
/// trial's end would make (same terms and `request_id`), linked as RENEWAL. `code` switches the
/// interval (same family and rank), queued in `next_offer_id` like any tier change, so the sub's
/// own price survives a switch back. Its settlement makes the sub ACTIVE on that period
/// (`events::period_paid`); left unpaid, the trial runs on and renews into it as usual.
pub(crate) async fn activate(
	plans: &Plans,
	ctx: &Ctx,
	uid: &str,
	code: Option<&str>,
) -> ClResult<Activated> {
	let sub = quote::own_sub(plans, ctx, uid).await?;
	if sub.status != SubStatus::Trialing
		|| sub.pay_method != PayMethod::Card
		|| sub.cancel_at_period_end
	{
		return Err(quote::change_invalid("only a running CARD trial can be paid ahead"));
	}
	let cur = plans.store.offer_get(sub.offer_id).await?.ok_or(Error::NotFound)?;
	let same_tier = |o: &Offer| {
		o.kind == OfferKind::Recurring
			&& cur.family.is_some()
			&& o.family == cur.family
			&& o.rank == cur.rank
	};
	if let Some(id) = sub.next_offer_id {
		let queued = plans.store.offer_get(id).await?.ok_or(Error::NotFound)?;
		if !same_tier(&queued) {
			return Err(quote::change_invalid("a plan change is queued"));
		}
	}
	let switch = match code {
		None => sub.next_offer_id,
		Some(c) if c == cur.code => None,
		Some(c) => {
			let o = plans
				.store
				.offer_by_code(cur.seller_org_id, c)
				.await?
				.filter(|o| o.active)
				.ok_or(Error::NotFound)?;
			if !same_tier(&o) {
				return Err(quote::change_invalid(
					"paying a trial ahead changes only its interval",
				));
			}
			Some(o.id)
		}
	};
	let mut next = sub.clone();
	next.next_offer_id = switch;
	let (offer, qty, price, period) = renewal_terms(plans, &next).await?;
	if let Some((_, inv)) = pay_ahead_invoice(plans, &sub).await? {
		match inv.status {
			InvoiceStatus::Pending => return Err(payment_open()),
			// Redrafted at current terms (a reprice, coupon or interval switch since): its
			// request id is freed for the new draft.
			InvoiceStatus::Draft => {
				if !drop_pay_ahead(plans, &sub).await? {
					return Err(payment_open());
				}
			}
			_ => return Err(quote::change_invalid("this period is invoiced already")),
		}
	}
	next.coupon_periods_left = coupon_periods_on(sub.coupon_periods_left, &cur, &offer)?;
	let coupon = renewal_coupon(plans, &next, &offer).await?;
	// A 100% coupon issues this draft at once with nothing to pay; the trial then
	// renews into it at its end, as it would have unpaid.
	let inv = renewal_invoice(plans, &next, &offer, qty, price, coupon.as_ref(), period.0).await?;
	link_renewal(plans, &next, &inv, (offer.id, qty), period, coupon.is_some()).await?;
	// A concurrent activate for the other interval drafted this period first.
	let linked = plans.store.plan_invoice_get(&inv.uid).await?.ok_or(Error::NotFound)?;
	if (linked.offer_id, linked.period_end) != (offer.id, Some(period.1)) {
		return Err(payment_open());
	}
	// The switch is saved last: a failure above leaves the sub as it was.
	let seen = sub.next_offer_id;
	update(plans, sub.id, |s| {
		let change = s.status == SubStatus::Trialing && s.next_offer_id == seen && seen != switch;
		if change {
			s.next_offer_id = switch;
		}
		change
	})
	.await?;
	Ok(Activated { invoice_uid: inv.uid })
}

/// `(offer_id, qty, price, next_offer_id, next_qty)`.
type Tier = (i64, i64, Money, Option<i64>, Option<i64>);

fn tier_of(s: &Subscription) -> Tier {
	(s.offer_id, s.qty, s.price, s.next_offer_id, s.next_qty)
}

/// The renewal applies the tier it billed only over the tier it read: a reprice or a queued
/// change that landed during the invoice and charge is kept, not reverted.
fn renewed_tier(fresh: Tier, seen: Tier, (offer_id, qty, price): (i64, i64, Money)) -> Tier {
	if fresh == seen { (offer_id, qty, price, None, None) } else { fresh }
}

/// Idempotent on `request_id = sub:{uid}:{period_start}`. TRANSFER is issued at once; CARD
/// stays a draft, which the stored recurrence (or the pay route) pays and so issues. A CARD
/// draft with nothing to pay is issued here too: no payment ever would, and [`paid`] needs it.
async fn renewal_invoice(
	plans: &Plans,
	sub: &Subscription,
	offer: &Offer,
	qty: i64,
	price: Money,
	coupon: Option<&coupon::Coupon>,
	start: Timestamp,
) -> ClResult<Invoice> {
	let sys = Ctx::system("plans").with_org(sub.org_id);
	let service = quote::service_of(plans, &sys, offer).await?;
	let line =
		quote::invoice_line(service.uid.as_str(), &quote::offer_line(&service, qty, price, coupon));
	let base = period_ref(&sub.uid, start);
	let store = invoice_store(&plans.app)?;
	let mut request_id = base.clone();
	// A stornoed invoice (a refunded call-off) keeps its request id: bill the period afresh.
	let mut n = 0;
	while let Some(i) = store.invoice_by_request_id(sub.org_id, &request_id).await? {
		if i.status != InvoiceStatus::Stornoed {
			break;
		}
		if n == MAX_REBILLS {
			return Err(Error::internal(format!("{base}: stornoed {MAX_REBILLS} times")));
		}
		n += 1;
		request_id = format!("{base}:{n}");
	}
	let req = NewDraft {
		request_id: Some(request_id),
		lines: vec![line],
		// CARD is stamped by billing when the charge starts (`E-INV-METHOD-RESERVED`).
		payment_method: (sub.pay_method == PayMethod::Transfer).then_some(PaymentMethod::Transfer),
		currency: Some(sub.currency.clone()),
		..NewDraft::default()
	};
	let invoices = Invoices::from_app(&plans.app)?;
	let inv = match sub.pay_method {
		PayMethod::Transfer => return invoices.issue_now(&sys, &req).await,
		PayMethod::Card => invoices.draft(&sys, &req).await?,
	};
	if inv.status == InvoiceStatus::Draft && inv.gross == Money::ZERO {
		return invoices.issue(&sys, inv.uid.as_str()).await;
	}
	Ok(inv)
}

/// Charges the stored card recurrence of a CARD sub; `true` when the gateway took it. A refusal
/// falls back to the pay-link mail and, unpaid, to PAST_DUE and dunning.
// ponytail: one attempt per period (the payment's request id is the period), no retry ladder.
async fn charged(plans: &Plans, sub: &Subscription, inv: &Invoice, start: Timestamp) -> bool {
	let (PayMethod::Card, Some(token), Some(provider)) =
		(sub.pay_method, &sub.recurrence_ref, &sub.provider)
	else {
		return false;
	};
	let sys = Ctx::system("plans").with_org(sub.org_id);
	let request_id = format!("rec:{}", period_ref(&sub.uid, start));
	let charge = match mintworks_billing::Billing::from_app(&plans.app) {
		Ok(b) => b.charge_recurring(&sys, &inv.uid, provider, token, &request_id).await,
		Err(e) => Err(e),
	};
	match charge {
		// A PENDING charge still gets the mail: deduped per period, a later success sends none.
		Ok(p)
			if matches!(
				p.status,
				PaymentState::Failed | PaymentState::Canceled | PaymentState::Expired
			) =>
		{
			drop_recurrence(plans, sub, token).await;
			false
		}
		Ok(p) => p.status == PaymentState::Succeeded,
		Err(e) => {
			tracing::warn!(subscription = %sub.uid, error = %e, "recurring charge failed");
			drop_recurrence(plans, sub, token).await;
			false
		}
	}
}

/// A refused recurrence is dropped, so the next pay-link payment enrols a card afresh: the
/// recurrence hooks act only while `recurrence_ref` is `None`.
async fn drop_recurrence(plans: &Plans, sub: &Subscription, token: &str) {
	let cleared = update(plans, sub.id, |s| {
		let stale = s.recurrence_ref.as_deref() == Some(token);
		if stale {
			(s.recurrence_ref, s.provider) = (None, None);
		}
		stale
	})
	.await;
	if let Err(e) = cleared {
		tracing::warn!(subscription = %sub.uid, error = %e, "refused recurrence kept");
	}
}

/// The coupon the next renewal applies: `None` when spent or invalid. A store error fails the
/// renewal (the next tick retries).
async fn renewal_coupon(
	plans: &Plans,
	sub: &Subscription,
	offer: &Offer,
) -> ClResult<Option<coupon::Coupon>> {
	let Some(id) = sub.coupon_ref_id.filter(|_| sub.coupon_periods_left != Some(0)) else {
		return Ok(None);
	};
	let Some(r) = Refs::from_app(&plans.app)?.by_id(id).await? else { return Ok(None) };
	let Some(seller) = invoice_store(&plans.app)?.seller_for_org(sub.org_id).await? else {
		return Ok(None);
	};
	match coupon::resolve(plans, seller.org_id, &r.code, &offer.code, &sub.currency).await {
		Ok(c) => Ok(Some(c)),
		Err(Error::Coded { code, .. }) if code == quote::E_COUPON_INVALID => Ok(None),
		Err(e) => Err(e),
	}
}

/// The pay-link / transfer mail to the invoice's billing party. Deduped on the period for good,
/// as dunning's reminders are.
async fn mail(
	plans: &Plans,
	sub: &Subscription,
	offer: &Offer,
	inv: &Invoice,
	(start, end): (Timestamp, Timestamp),
) -> ClResult<()> {
	let Some(party_id) = inv.billing_party_id else { return Ok(()) };
	let party = invoice_store(&plans.app)?.party_by_id(party_id).await?;
	let Some((to, name, country)) = party.and_then(|p| Some((p.email?, p.name, p.country))) else {
		tracing::debug!(invoice = %inv.uid.as_str(), "renewal invoice, but no buyer e-mail");
		return Ok(());
	};
	let owed = inv.gross.to_wire(&inv.currency);
	let (period_start, period_end) =
		(mintworks_invoice::date_of(start)?, mintworks_invoice::date_of(end)?);
	let mut vars = serde_json::Map::new();
	let mut set = |k: &str, v: serde_json::Value| vars.insert(k.to_owned(), v);
	set("name", json!(name));
	set("plan", json!(offer.name));
	set("period_start", json!(period_start));
	set("period_end", json!(period_end));
	set("amount", json!(owed.amount));
	set("currency", json!(owed.currency));
	// An unissued CARD draft is no invoice yet: the mail asks for the payment that issues one.
	let template = if inv.number.is_none() {
		let grace = plans.app.settings.int("plans.grace_days").await?;
		set("trial", json!(sub.status == SubStatus::Trialing));
		set("grace_until", json!(mintworks_invoice::date_of(Timestamp(start.0 + grace * DAY))?));
		set("pay_url", json!(pay_url(plans).await?));
		PAYMENT_DUE_TEMPLATE
	} else {
		set("invoice_number", json!(inv.number));
		set("invoice_uid", json!(inv.uid));
		set("due_date", json!(inv.due_date));
		TEMPLATE
	};
	let key = format!("subinv:{}:{}", sub.uid, start.0);
	let vars = serde_json::Value::Object(vars);
	enqueue_mail(plans, &to, &country, template, vars, &key, Timestamp::now()).await
}

/// A `SEND_EMAIL` job, in Hungarian for a HU buyer.
async fn enqueue_mail(
	plans: &Plans,
	to: &str,
	country: &str,
	template: &str,
	vars: serde_json::Value,
	key: &str,
	at: Timestamp,
) -> ClResult<()> {
	let payload = serde_json::json!({
		"to": to,
		"template": template,
		"lang": if country == "HU" { "hu" } else { "" },
		"vars": vars,
	})
	.to_string();
	job::enqueue(&plans.app.store, job::KIND_SEND_EMAIL, &payload, Some(key), at).await?;
	Ok(())
}

/// `BASE_URL` + `plans.pay_path`: the app page a subscription is paid from.
async fn pay_url(plans: &Plans) -> ClResult<String> {
	let path = plans.app.settings.text("plans.pay_path").await?;
	Ok(format!("{}{path}", plans.app.config.base_url.trim_end_matches('/')))
}

/// The trial-ending mail of every running CARD trial within `plans.trial_reminder_days` of its
/// end (0 = none), once per trial end. A trial paid ahead is ACTIVE, so it gets none.
async fn remind_trials(plans: &Plans, now: Timestamp) -> ClResult<()> {
	let days = plans.app.settings.int("plans.trial_reminder_days").await?;
	if days <= 0 {
		return Ok(());
	}
	for sub in plans.store.subs_with_status(&[SubStatus::Trialing]).await? {
		let left = sub.period_end.0 - now.0;
		if sub.pay_method != PayMethod::Card
			|| sub.cancel_at_period_end
			|| left <= 0
			|| left > days * DAY
		{
			continue;
		}
		if let Err(e) = remind_trial(plans, &sub, now).await {
			tracing::warn!(subscription = %sub.uid, error = %e, "trial reminder failed");
		}
	}
	Ok(())
}

async fn remind_trial(plans: &Plans, sub: &Subscription, now: Timestamp) -> ClResult<()> {
	let Some(party) = invoice_store(&plans.app)?.default_party(sub.org_id).await? else {
		return Ok(());
	};
	let Some(to) = party.email else { return Ok(()) };
	let (offer, qty, price, _) = renewal_terms(plans, sub).await?;
	let owed = trial_owed(plans, sub, &offer, qty, price).await?.to_wire(&sub.currency);
	let vars = serde_json::json!({
		"name": party.name,
		"plan": offer.name,
		"trial_end": mintworks_invoice::date_of(sub.period_end)?,
		"amount": owed.amount,
		"currency": owed.currency,
		"pay_url": pay_url(plans).await?,
	});
	let key = format!("trialend:{}:{}", sub.uid, sub.period_end.0);
	enqueue_mail(plans, &to, &party.country, TRIAL_ENDING_TEMPLATE, vars, &key, now).await
}

/// What the trial's end will charge: the pay-ahead draft when there is one, else what
/// [`renewal_invoice`] would bill on [`renewal_terms`].
async fn trial_owed(
	plans: &Plans,
	sub: &Subscription,
	offer: &Offer,
	qty: i64,
	price: Money,
) -> ClResult<Money> {
	if let Some((_, inv)) = pay_ahead_invoice(plans, sub).await? {
		return Ok(inv.gross);
	}
	let sys = Ctx::system("plans").with_org(sub.org_id);
	let service = quote::service_of(plans, &sys, offer).await?;
	let coupon = renewal_coupon(plans, sub, offer).await?;
	let line = quote::offer_line(&service, qty, price, coupon.as_ref());
	let step = Invoices::from_app(&plans.app)?
		.currency(&sys, Some(&sub.currency))
		.await?
		.price_round_step;
	Ok(mintworks_invoice::compute(std::slice::from_ref(&line), None, step)?.gross)
}

/// ACTIVE whose oldest unpaid invoice is unpaid past `plans.grace_days` → PAST_DUE; unpaid past
/// `plans.suspend_after_days` → SUSPENDED (`subs_due` skips it: renewals stop). A CARD
/// subscribe checkout still a draft past `payment.window_minutes` is canceled, freeing its family.
async fn sweep_status(plans: &Plans, now: Timestamp) -> ClResult<()> {
	let grace = plans.app.settings.int("plans.grace_days").await?;
	let suspend = plans.app.settings.int("plans.suspend_after_days").await?;
	let window = plans.app.settings.int("payment.window_minutes").await? * 60;
	let invoices = invoice_store(&plans.app)?;
	for sub in plans.store.subs_with_status(&[SubStatus::Active, SubStatus::PastDue]).await? {
		let Some(link) = plans.store.plan_invoice_latest(sub.id).await? else { continue };
		let Some(start) = link.period_start else { continue };
		let Some(inv) = invoices.invoice_by_uid(None, &link.invoice_uid).await? else { continue };
		if link.kind == LinkKind::Subscribe
			&& sub.pay_method == PayMethod::Card
			&& inv.status == InvoiceStatus::Draft
			&& now.0 >= start.0 + window
		{
			// The delete refuses while a payment is pending: that checkout may still complete.
			let sys = Ctx::system("plans").with_org(sub.org_id);
			if let Err(e) =
				Invoices::from_app(&plans.app)?.delete_draft(&sys, inv.uid.as_str()).await
			{
				tracing::warn!(subscription = %sub.uid, error = %e, "abandoned checkout kept");
				continue;
			}
			subscribe::cancel_own(plans, &sub).await?;
			continue;
		}
		// The oldest unpaid link, UPGRADE included: renewals go on while PAST_DUE, so the
		// latest one's start would restart the clock every period.
		let Some(start) = plans.store.plan_invoice_oldest_unpaid(sub.id).await? else {
			continue;
		};
		let Some(start) = start.period_start else { continue };
		let to = if now.0 >= start.0 + suspend * DAY {
			SubStatus::Suspended
		} else if now.0 >= start.0 + grace * DAY {
			SubStatus::PastDue
		} else {
			continue;
		};
		if to == sub.status {
			continue;
		}
		update(plans, sub.id, |s| {
			let live = matches!(s.status, SubStatus::Active | SubStatus::PastDue);
			let change = live && s.status != to;
			if change {
				s.status = to;
			}
			change
		})
		.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use time::macros::datetime;

	use super::*;

	#[test]
	fn month_end_anchor_does_not_drift() {
		let offer = Offer {
			id: 0,
			uid: crate::ids::OfferId::generate(),
			seller_org_id: 0,
			code: "m".into(),
			name: "m".into(),
			kind: crate::store::OfferKind::Recurring,
			service_id: 0,
			family: None,
			rank: 0,
			interval: Some(Interval::Month),
			interval_count: Some(1),
			validity_days: None,
			trial_days: 0,
			active: true,
			prices: vec![],
			entitlements: vec![],
			created_at: Timestamp(0),
			updated_at: Timestamp(0),
		};
		let at = |t: OffsetDateTime| Timestamp(t.unix_timestamp());
		let anchor = at(datetime!(2024-01-31 01:00 UTC));
		let mut end = next_period_end(&offer, anchor).unwrap();
		assert_eq!(end, at(datetime!(2024-02-29 01:00 UTC)));
		for want in [
			at(datetime!(2024-03-31 01:00 UTC)),
			at(datetime!(2024-04-30 01:00 UTC)),
			at(datetime!(2024-05-31 01:00 UTC)),
		] {
			end = next_anchored_end(&offer, anchor, end).unwrap();
			assert_eq!(end, want);
		}
	}

	#[test]
	fn a_reprice_during_renewal_is_not_reverted() {
		let seen = (1, 1, Money(500_000), None, None);
		let billed = (1, 1, Money(500_000));
		let repriced = (1, 1, Money(600_000), None, None);
		assert_eq!(renewed_tier(repriced, seen, billed), repriced);
		let queued = (1, 1, Money(500_000), Some(2), Some(1));
		assert_eq!(renewed_tier(queued, seen, billed), queued);
		let down = (1, 2, Money(500_000), Some(2), Some(1));
		assert_eq!(
			renewed_tier(down, down, (2, 1, Money(300_000))),
			(2, 1, Money(300_000), None, None)
		);
	}

	#[test]
	fn months_clamp_to_the_target_month() {
		let at = |t: OffsetDateTime| Timestamp(t.unix_timestamp());
		let jan31 = at(datetime!(2024-01-31 01:00 UTC));
		assert_eq!(add_months(jan31, 1).unwrap(), at(datetime!(2024-02-29 01:00 UTC)));
		assert_eq!(add_months(jan31, 13).unwrap(), at(datetime!(2025-02-28 01:00 UTC)));
		assert_eq!(add_months(jan31, 12).unwrap(), at(datetime!(2025-01-31 01:00 UTC)));
		assert_eq!(months_between(jan31, at(datetime!(2024-03-30 23:00 UTC))).unwrap(), 1);
	}
}

// vim: ts=4
