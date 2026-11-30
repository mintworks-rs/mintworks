// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `offers.uid`: one sellable offer.
	OfferId, "ofr_"
);

prefixed_id!(
	/// `subscriptions.uid`: one org's subscription to a recurring offer.
	SubscriptionId, "sub_"
);

// vim: ts=4
