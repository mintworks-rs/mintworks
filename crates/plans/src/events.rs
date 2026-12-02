// SPDX-License-Identifier: MPL-2.0
//! The event subscribers and this crate's own events. The subscribers grant a purchase's
//! entitlements when its invoice is paid, and cut them when the payment is refunded in full. A partial refund cuts nothing. A paid subscription
//! period's grants are written (or extended) to `period_end`, and a paid CARD upgrade applies
//! its tier. It also fires the `plans.reward_on` rewards.
//!
//! Events are not durable, so a settlement is also enqueued as [`SETTLED_KIND`], a minute out:
//! the job redoes it if the inline pass failed or the process died. Every step is replayable.

use std::sync::Arc;

use mintworks_billing::ids::PaymentId;
use mintworks_invoice::ids::InvoiceId;

use crate::ids::SubscriptionId;
use async_trait::async_trait;
use mintworks_billing::events::{PaymentRefunded, PaymentSettled};
use mintworks_billing::provider::{RecurrenceHook, providers};
use mintworks_core::app::App;
use mintworks_core::ctx::Ctx;
use mintworks_core::hooks::{EventKind, emit};
use mintworks_core::job;
use mintworks_core::prelude::*;
use mintworks_entitle::{Entitle, GrantReq, Source};
use mintworks_invoice::store::InvoiceStatus;
use mintworks_invoice::{Invoices, invoice_store};
use serde::{Serialize, Serializer};

use crate::service::Plans;
use crate::store::{LinkKind, PayMethod, PlanInvoice, SubStatus, Subscription};
use crate::subscribe::{self, period_ref};

const DAY: i64 = 86_400;

/// The settlement retry, registered by [`crate::renew::register`]. Payload
/// `{"payment": uid, "invoice": uid}`, deduped on the invoice for good.
pub const SETTLED_KIND: &str = "PLANS_SETTLED";

/// How long the job waits for the inline pass before redoing it.
const SETTLED_RETRY_SECS: i64 = 60;

/// `from`/`to` are `subscriptions.status` values (`TRIALING`, `ACTIVE`, …).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionChanged {
	pub subscription: SubscriptionId,
	pub from: String,
	pub to: String,
}

impl EventKind for SubscriptionChanged {
	const NAME: &'static str = "plans.subscription_changed";
}

/// An upgrade applied now: the sub's offer and/or seats moved up mid-period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionTierChanged {
	pub subscription: SubscriptionId,
}

impl EventKind for SubscriptionTierChanged {
	const NAME: &'static str = "plans.subscription_tier_changed";
}

/// An operator rewrote the sub's price; it is billed from the next renewal. On the wire `price`
/// is `{amount, currency}` and `currency` has no field of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionRepriced {
	pub subscription: SubscriptionId,
	pub price: Money,
	pub currency: CurrencyCode,
}

impl Serialize for SubscriptionRepriced {
	fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		#[derive(Serialize)]
		struct Wire<'a> {
			subscription: &'a SubscriptionId,
			price: MoneyWire,
		}
		Wire { subscription: &self.subscription, price: self.price.to_wire(&self.currency) }
			.serialize(s)
	}
}

impl EventKind for SubscriptionRepriced {
	const NAME: &'static str = "plans.subscription_repriced";
}

/// Registered by [`crate::install`] as `.on::<PaymentSettled>(events::on_settled)`.
pub async fn on_settled(app: App, ev: PaymentSettled) -> ClResult<()> {
	let PaymentSettled { payment, invoice, .. } = &ev;
	let payload = serde_json::json!({ "payment": payment, "invoice": invoice }).to_string();
	let key = format!("plans:settled:{invoice}");
	let at = Timestamp(Timestamp::now().0 + SETTLED_RETRY_SECS);
	let _ = job::enqueue(&app.store, SETTLED_KIND, &payload, Some(&key), at).await?;
	let done = settled(&app, payment, invoice).await;
	// A failed settlement must not starve the rewards; the job retries both.
	let rewarded = crate::rewards::first_payment(&app, payment, invoice).await;
	done.and(rewarded)
}

/// Registered by [`crate::install`] as `.on::<PaymentRefunded>(events::on_refunded)`.
// No retry for a lost refund cut; add a job when one is observed.
pub async fn on_refunded(app: App, ev: PaymentRefunded) -> ClResult<()> {
	match &ev.invoice {
		Some(invoice) => refunded(&app, invoice).await,
		None => Ok(()),
	}
}

fn purchase_ref(invoice: &InvoiceId) -> String {
	format!("inv:{invoice}")
}

/// The [`SETTLED_KIND`] job body; `renew::settle_catch_up` re-enqueues it after a crash.
pub(crate) async fn settled_job(app: &App, payload: &str) -> ClResult<()> {
	#[derive(serde::Deserialize)]
	struct Settled {
		payment: PaymentId,
		invoice: InvoiceId,
	}
	let p: Settled = serde_json::from_str(payload)
		.map_err(|e| Error::internal(format!("{SETTLED_KIND} payload: {e}")))?;
	settled(app, &p.payment, &p.invoice).await?;
	crate::rewards::first_payment(app, &p.payment, &p.invoice).await
}

/// Idempotent: a grant is unique on `(org, key, source, source_ref)`, extensions only move
/// later, and each status write is a guarded CAS.
async fn settled(app: &App, payment: &PaymentId, invoice: &InvoiceId) -> ClResult<()> {
	let plans = Plans::from_app(app)?;
	let Some(link) = plans.store.plan_invoice_get(invoice).await? else {
		return Ok(());
	};
	// A coupon's use is held by the draft until here, so an abandoned checkout releases it.
	mintworks_core::refs::Refs::from_app(app)?.settle(link.invoice_id).await?;
	match link.kind {
		LinkKind::Purchase => {}
		LinkKind::Subscribe => {
			// Recurrence first: a caller that waits on the extended grants may renew straight away.
			store_recurrence(&plans, &link, payment).await?;
			return period_paid(&plans, &link, payment).await;
		}
		LinkKind::Renewal => {
			if refund_called_off(&plans, &link, payment).await? {
				return Ok(());
			}
			// A CARD trial's first payment is its first renewal: it starts the recurrence.
			store_recurrence(&plans, &link, payment).await?;
			return period_paid(&plans, &link, payment).await;
		}
		LinkKind::Upgrade => return upgrade_paid(&plans, &link).await,
	}
	grant_purchase(app, &link, invoice).await
}

/// The pay-ahead of the period at `start` was called off: its trial is canceled and the sub never
/// moved onto that period.
pub(crate) fn called_off(sub: &Subscription, start: Timestamp) -> bool {
	let canceled = sub.status == SubStatus::Canceled
		|| (sub.status == SubStatus::Trialing && sub.cancel_at_period_end);
	// Not `start > now`: a pay-ahead settling after the trial's end was still never delivered,
	// while a late-paid renewal has its sub moved onto `start` already.
	canceled && sub.period_end <= start
}

/// A pay-ahead (a RENEWAL link of a period the sub never moved onto) settled after its trial
/// was canceled: refunded in full and stornoed, the sub left as it is. `true` when that was the
/// case; both steps are idempotent, so a retry or a replay finishes what an earlier pass began.
async fn refund_called_off(
	plans: &Plans,
	link: &PlanInvoice,
	payment: &PaymentId,
) -> ClResult<bool> {
	let (Some(sub_id), Some(start)) = (link.subscription_id, link.period_start) else {
		return Ok(false);
	};
	let sub = plans.store.sub_get(sub_id).await?.ok_or(Error::NotFound)?;
	if !called_off(&sub, start) {
		return Ok(false);
	}
	let pay = mintworks_billing::store::store(&plans.app)?
		.payment_by_uid(None, payment)
		.await?
		.ok_or(Error::NotFound)?;
	let ctx = Ctx::system("plans").with_org(link.org_id);
	let reason = format!("pay-ahead of canceled {}", sub.uid);
	// `Refunded` only once nothing is left to give back: a replay refunds nothing twice.
	if pay.status != mintworks_billing::provider::PaymentState::Refunded {
		let why = Some(reason.clone());
		mintworks_billing::Billing::from_app(&plans.app)?
			.refund(&ctx, payment, None, why)
			.await?;
	}
	// A refund never alters the invoice: the storno is what stops dunning and NAV seeing a sale.
	let inv = invoice_store(&plans.app)?
		.invoice_by_uid(None, &link.invoice_uid)
		.await?
		.ok_or(Error::NotFound)?;
	if inv.status != InvoiceStatus::Stornoed {
		Invoices::from_app(&plans.app)?
			.storno_queued(&ctx, inv.uid.as_str(), &reason)
			.await?;
	}
	Ok(true)
}

/// A purchase's grants, from settlement or (nothing to pay) from checkout itself.
pub(crate) async fn grant_purchase(
	app: &App,
	link: &PlanInvoice,
	invoice: &InvoiceId,
) -> ClResult<()> {
	let plans = Plans::from_app(app)?;
	let offer = plans.store.offer_get(link.offer_id).await?.ok_or(Error::NotFound)?;
	let ctx = Ctx::system("plans").with_org(link.org_id);
	let now = Timestamp::now();
	let valid_until = offer.validity_days.map(|d| Timestamp(now.0 + d * DAY));
	let entitle = Entitle::from_app(app)?;
	// The offer's current entitlements, not the ones at sale time.
	for e in &offer.entitlements {
		let amount = if e.per_seat { e.amount.checked_mul(link.qty) } else { Some(e.amount) }
			.ok_or_else(|| Error::validation("entitlement amount out of range"))?;
		entitle
			.grant_to(
				&ctx,
				link.org_id,
				&GrantReq {
					key: e.key.clone(),
					amount,
					valid_from: Some(now),
					valid_until,
					source: Source::Purchase,
					source_ref: Some(purchase_ref(invoice)),
				},
			)
			.await?;
	}
	Ok(())
}

/// Grants written inline at issue are provisional; this writes them when missing (a CARD
/// SUBSCRIBE is issued inside its own settlement) and extends them all to `period_end`. A
/// CANCELED sub's grants were cut on purpose: a late or replayed settlement leaves them be.
async fn period_paid(plans: &Plans, link: &PlanInvoice, payment: &PaymentId) -> ClResult<()> {
	let (Some(sub_id), Some(start), Some(end)) =
		(link.subscription_id, link.period_start, link.period_end)
	else {
		return Ok(());
	};
	let sub = plans.store.sub_get(sub_id).await?.ok_or(Error::NotFound)?;
	if sub.status == SubStatus::Canceled {
		return Ok(());
	}
	let offer = plans.store.offer_get(link.offer_id).await?.ok_or(Error::NotFound)?;
	let r = period_ref(&sub.uid, start);
	let (org, src) = (link.org_id, Source::Subscription);
	let tier = (&offer, link.qty);
	let ctx = Ctx::system("plans").with_org(link.org_id);
	// A trial paid ahead (`renew::activate`) is ACTIVE on the paid period from here, on the tier
	// the renewal would have applied; the trial's own grants still run to that end.
	if link.kind == LinkKind::Renewal && sub.status == SubStatus::Trialing {
		let coupon = link.coupon_ref_id.is_some();
		let switched = (link.offer_id != sub.offer_id)
			.then(|| crate::renew::seat_price(&offer, &sub.currency))
			.transpose()?;
		let left = if switched.is_some() {
			let cur = plans.store.offer_get(sub.offer_id).await?.ok_or(Error::NotFound)?;
			crate::renew::coupon_periods_on(sub.coupon_periods_left, &cur, &offer)?
		} else {
			sub.coupon_periods_left
		};
		let saved = subscribe::update(plans, sub_id, |s| {
			let ahead =
				s.status == SubStatus::Trialing && s.period_end == start && !s.cancel_at_period_end;
			if ahead {
				s.status = SubStatus::Active;
				(s.period_start, s.period_end) = (start, end);
				(s.offer_id, s.qty, s.next_offer_id, s.next_qty) =
					(link.offer_id, link.qty, None, None);
				if let Some(p) = switched {
					s.price = p;
					s.coupon_periods_left = left;
				}
				// The renewal would have spent one of the coupon's periods on it.
				if coupon {
					s.coupon_periods_left = s.coupon_periods_left.map(|n| n - 1);
				}
			}
			ahead
		})
		.await?;
		// A cancel that landed after `settled`'s `refund_called_off` read refused the CAS.
		let took = saved.status == SubStatus::Active && saved.period_start == start;
		if !took && refund_called_off(plans, link, payment).await? {
			return Ok(());
		}
		// Not called off, yet the sub never moved onto the paid period (its trial end moved):
		// no grant for a period it is not on.
		if saved.period_start != start {
			tracing::warn!(subscription = %sub.uid, invoice = %link.invoice_uid,
				"a pay-ahead was paid for a period the sub is not on; refund it");
			let detail = serde_json::json!({ "subscription": sub.uid });
			mintworks_core::audit::log(
				&plans.app.store,
				&ctx,
				"invoice",
				Some(link.invoice_uid.as_str()),
				"PAY_AHEAD_STALE",
				Some(detail),
			)
			.await;
			return Ok(());
		}
	}
	subscribe::grant_period(&plans.app, org, tier, None, true, src, &r, start, Some(end)).await?;
	Entitle::from_app(&plans.app)?
		.extend_to(&ctx, link.org_id, Source::Subscription, &r, Some(end))
		.await?;
	// Only a payment that leaves nothing unpaid brings a PAST_DUE or SUSPENDED sub back: the
	// dunning sweep reads the same oldest-unpaid link and would demote it again.
	if plans.store.plan_invoice_oldest_unpaid(sub_id).await?.is_none() {
		let now = Timestamp::now();
		let restart = (now, crate::renew::next_period_end(&offer, now)?);
		let saved = subscribe::update(plans, sub_id, |s| {
			let back = matches!(s.status, SubStatus::PastDue | SubStatus::Suspended);
			// A resume after the period ended restarts it now: the gap is never billed.
			if s.status == SubStatus::Suspended && s.period_end <= now {
				(s.period_start, s.period_end) = restart;
				s.billing_anchor = now;
			}
			if back {
				s.status = SubStatus::Active;
			}
			back
		})
		.await?;
		// Re-keyed so the sub, its grants and this link name one window: `cancel_now` and the
		// refund find the restarted period by the sub's `period_start`.
		if (saved.period_start, saved.period_end) == restart && start != restart.0 {
			let new_ref = period_ref(&sub.uid, restart.0);
			let until = Some(restart.1);
			subscribe::grant_period(
				&plans.app, org, tier, None, true, src, &new_ref, restart.0, until,
			)
			.await?;
			plans
				.store
				.plan_invoice_set_period(link.invoice_id, restart.0, restart.1)
				.await?;
			Entitle::from_app(&plans.app)?.cut_to(&ctx, org, src, &r, restart.0).await?;
		}
	}
	Ok(())
}

/// A paid upgrade's grants (written here for CARD) run to the link's `period_end`. A CARD
/// upgrade's tier applies here, and only while the sub still holds the tier it replaced: a
/// replay finds it applied, and a sub that moved on (renewed, canceled) is left alone.
async fn upgrade_paid(plans: &Plans, link: &PlanInvoice) -> ClResult<()> {
	let (Some(sub_id), Some(start), Some(end)) =
		(link.subscription_id, link.period_start, link.period_end)
	else {
		return Ok(());
	};
	let sub = plans.store.sub_get(sub_id).await?.ok_or(Error::NotFound)?;
	if sub.status == SubStatus::Canceled {
		return Ok(());
	}
	let inv = invoice_store(&plans.app)?
		.invoice_by_uid(None, &link.invoice_uid)
		.await?
		.ok_or(Error::NotFound)?;
	// TRANSFER applied the tier at checkout. The request id, not `payment_method`: an unpaid
	// CARD draft carries the TRANSFER default, and the sub's tier may have moved on since.
	let suffix = format!(":{}", PayMethod::Transfer.as_str());
	let applied = inv.request_id.is_some_and(|r| r.ends_with(&suffix));
	// Stale before any grant: a sub that renewed or moved off `prev` must not get this tier.
	if sub.period_end != end || (link.prev != Some((sub.offer_id, sub.qty)) && !applied) {
		// The money is taken with no tier change. Surfaced, not refunded:
		// `mintworks_billing::refund` needs an operator with step-up.
		tracing::warn!(subscription = %sub.uid, invoice = %link.invoice_uid,
			"an upgrade was paid after its period renewed or its tier moved on; refund it");
		let ctx = Ctx::system("plans").with_org(link.org_id);
		let detail = serde_json::json!({ "subscription": sub.uid });
		mintworks_core::audit::log(
			&plans.app.store,
			&ctx,
			"invoice",
			Some(link.invoice_uid.as_str()),
			"UPGRADE_PAID_STALE",
			Some(detail),
		)
		.await;
		return Ok(());
	}
	// Grants before the tier: a crash between them replays with the sub still on `prev`.
	crate::checkout::grant_upgrade(plans, link, &sub.uid, true, start, end).await?;
	let r = crate::checkout::upgrade_ref(&sub.uid, &link.invoice_uid);
	let ctx = Ctx::system("plans").with_org(link.org_id);
	Entitle::from_app(&plans.app)?
		.extend_to(&ctx, link.org_id, Source::Subscription, &r, Some(end))
		.await?;
	if applied {
		return Ok(());
	}
	let offer = plans.store.offer_get(link.offer_id).await?.ok_or(Error::NotFound)?;
	let price = crate::renew::seat_price(&offer, &sub.currency)?;
	let (prev, tier) = (link.prev, (link.offer_id, link.qty));
	let saved = subscribe::update(plans, sub_id, |s| {
		let apply = s.status != SubStatus::Canceled && prev == Some((s.offer_id, s.qty));
		if apply {
			(s.offer_id, s.qty, s.price) = (tier.0, tier.1, price);
			(s.next_offer_id, s.next_qty) = (None, None);
		}
		apply
	})
	.await?;
	if (saved.offer_id, saved.qty) == tier {
		emit(&plans.app, SubscriptionTierChanged { subscription: saved.uid });
	}
	Ok(())
}

/// Answers the sub uid for a SUBSCRIBE or RENEWAL invoice of a CARD sub with no recurrence yet,
/// so its first paid invoice initiates the card recurrence renewals charge. The app registers
/// it as `Arc<dyn RecurrenceHook>`.
pub struct Recurrence;

#[async_trait]
impl RecurrenceHook for Recurrence {
	async fn recurrence_for(&self, app: &App, invoice: &InvoiceId) -> ClResult<Option<String>> {
		let plans = Plans::from_app(app)?;
		let Some(link) = plans.store.plan_invoice_get(invoice).await? else { return Ok(None) };
		let Some(sub_id) = link
			.subscription_id
			.filter(|_| matches!(link.kind, LinkKind::Subscribe | LinkKind::Renewal))
		else {
			return Ok(None);
		};
		let sub = plans.store.sub_get(sub_id).await?.ok_or(Error::NotFound)?;
		let wants = sub.pay_method == PayMethod::Card && sub.recurrence_ref.is_none();
		// Fresh per enrolment: a gateway may refuse a reused id. `store_recurrence` stores the same.
		Ok(wants.then(|| format!("{}:{}", sub.uid, invoice)))
	}
}

/// After a CARD SUBSCRIBE settles through a recurring-capable gateway, the recurrence
/// [`Recurrence`] asked for exists there: record it, so renewals charge it.
async fn store_recurrence(plans: &Plans, link: &PlanInvoice, payment: &PaymentId) -> ClResult<()> {
	let app = &plans.app;
	if app.extensions.get::<Arc<dyn RecurrenceHook>>().is_none() {
		return Ok(());
	}
	let Some(sub_id) = link.subscription_id else { return Ok(()) };
	let pay = mintworks_billing::store::store(app)?.payment_by_uid(None, payment).await?;
	let Some(provider) = pay.and_then(|p| p.provider) else { return Ok(()) };
	if !providers(app)?.get(&provider).is_some_and(|p| p.capabilities().recurring) {
		return Ok(());
	}
	subscribe::update(plans, sub_id, |s| {
		let set = s.pay_method == PayMethod::Card && s.recurrence_ref.is_none();
		if set {
			let rec = format!("{}:{}", s.uid, link.invoice_uid);
			(s.recurrence_ref, s.provider) = (Some(rec), Some(provider.clone()));
		}
		set
	})
	.await?;
	Ok(())
}

async fn refunded(app: &App, invoice: &InvoiceId) -> ClResult<()> {
	let plans = Plans::from_app(app)?;
	let Some(link) = plans.store.plan_invoice_get(invoice).await? else {
		return Ok(());
	};
	if link.kind != LinkKind::Purchase {
		return Ok(());
	}
	let inv = invoice_store(app)?
		.invoice_by_uid(None, invoice)
		.await?
		.ok_or(Error::NotFound)?;
	if inv.paid_amount != Money::ZERO {
		return Ok(());
	}
	let ctx = Ctx::system("plans").with_org(link.org_id);
	Entitle::from_app(app)?
		.cut_to(&ctx, link.org_id, Source::Purchase, &purchase_ref(invoice), Timestamp::now())
		.await?;
	Ok(())
}

// vim: ts=4
