// SPDX-License-Identifier: MPL-2.0
//! Sells what `mintworks-entitle` grants: an offer catalogue, quote → checkout through
//! `mintworks-invoice` and `mintworks-billing`, rewards, coupons and subscriptions.

#![forbid(unsafe_code)]

use mintworks_core::app::AppBuilder;
use mintworks_core::settings::SettingDef;

mod admin;
mod catalogue;
mod checkout;
mod coupon;
pub mod events;
pub mod ids;
mod invite_gate;
mod quote;
pub mod renew;
mod rewards;
mod routes;
mod service;
mod store;
mod subscribe;

pub use admin::{AdminCancelReq, RefundMode, RepriceReq, SubsFilter};
pub use catalogue::{OfferCatalogue, OfferDef, reconcile, reconcile_with};
pub use checkout::{Checkout, CheckoutReq};
pub use invite_gate::MeterInviteGate;
pub use quote::E_CHANGE_INVALID;
pub use quote::{Quote, QuoteLine, QuoteReq};
pub use rewards::Side;
pub use routes::routes;
pub use service::{OfferView, Plans};
pub use store::{
	Interval, LinkKind, LinkOutcome, NewOffer, NewPlanInvoice, NextPeriodEnd, Offer,
	OfferEntitlement, OfferKind, OfferPrice, PayMethod, PlanInvoice, PlanStore, SubStatus,
	Subscription, SubscriptionView,
};

/// This crate's declared settings, registered with
/// `AppBuilder::settings(mintworks_plans::SETTINGS)`.
pub static SETTINGS: &[SettingDef] = &[
	SettingDef::int(
		"plans.grace_days",
		"3",
		"Days a subscription period's grants outlast its start while its invoice is unpaid.",
	)
	.range(0, 60),
	SettingDef::int(
		"plans.suspend_after_days",
		"14",
		"Days an unpaid period invoice may stay open before the subscription is suspended.",
	)
	.range(1, 365),
	SettingDef::int(
		"plans.trial_reminder_days",
		"3",
		"Days before a CARD trial ends that its pay reminder is mailed; 0 = none.",
	)
	.range(0, 60),
	SettingDef::text(
		"plans.pay_path",
		"/settings/subscription",
		"The app page (after BASE_URL) a subscription's pay mails link to.",
	)
	.check(check_pay_path),
	SettingDef::choice(
		"plans.reward_on",
		&["manual", "first_payment"],
		"manual",
		"When a ref use's reward offers are granted automatically.",
	),
	// `plans.reward.<ref_type>.inviter|invitee`: the reward offer code; blank = none.
	SettingDef::text("plans.reward.", "", "A ref type's reward offer code, per side.").family(),
];

/// `plans.quote_key` signs quote tokens; minted on first use.
pub static SECRETS: &[&str] = &["plans.quote_key"];

/// What [`install`] takes: the declared offers.
#[derive(Default)]
pub struct PlansConfig {
	pub offers: Vec<OfferDef>,
}

/// Registers [`SETTINGS`], [`SECRETS`], the declared offers and their boot reconcile, the
/// renewal job and its first row, the billing [`RecurrenceHook`](mintworks_billing::provider::RecurrenceHook),
/// this crate's events and the grant/cut subscribers. The store is registered separately, as
/// `.extension(Arc::new(store) as Arc<dyn PlanStore>)`, and so is `mintworks-auth`'s
/// `Arc<dyn AuthStore>`, without which the boot fails. `on_init`s run in registration order, so
/// call this after whatever seeds the `services` the offers name.
pub fn install(builder: AppBuilder, cfg: PlansConfig) -> AppBuilder {
	builder
		// Scoped inside: `plans`, the offers list public.
		.bundle("plans", routes::routes)
		.settings(SETTINGS)
		.secrets(SECRETS)
		.extension(std::sync::Arc::new(events::Recurrence)
			as std::sync::Arc<dyn mintworks_billing::provider::RecurrenceHook>)
		.jobs(renew::register)
		.on_init(|app: mintworks_core::App| async move { renew::seed(&app.store).await })
		.extension(OfferCatalogue(std::sync::Arc::new(cfg.offers)))
		.on_init(reconcile)
		.id_prefix(ids::OfferId::PREFIX, "mintworks-plans")
		.id_prefix(ids::SubscriptionId::PREFIX, "mintworks-plans")
		.event::<events::SubscriptionChanged>()
		.event::<events::SubscriptionTierChanged>()
		.event::<events::SubscriptionRepriced>()
		.on::<mintworks_billing::events::PaymentSettled, _, _>(events::on_settled)
		.on::<mintworks_billing::events::PaymentRefunded, _, _>(events::on_refunded)
}

/// A path on this site: `//host`, `@host` or a `\` would turn `BASE_URL` + path into another
/// origin in a mail link.
fn check_pay_path(raw: &str) -> mintworks_core::ClResult<()> {
	let bad = |c: char| c == '\\' || c == '@' || c.is_whitespace();
	if !raw.starts_with('/') || raw.starts_with("//") || raw.contains(bad) {
		return Err(mintworks_core::Error::validation(
			"plans.pay_path must be a path starting with /",
		));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	#[test]
	fn pay_path_is_a_local_path() {
		assert!(super::check_pay_path("/settings/subscription").is_ok());
		for bad in ["@evil.com", "//evil.com", ".evil.com", "/a\\b", "/a b", "/x@evil.com"] {
			assert!(super::check_pay_path(bad).is_err(), "{bad}");
		}
	}
}

// vim: ts=4
