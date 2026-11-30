// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `billing_parties.uid`
	PartyId, "prt_"
);

prefixed_id!(
	/// `sellers.uid`
	SellerId, "sel_"
);

prefixed_id!(
	/// `services.uid`
	ServiceId, "svc_"
);

prefixed_id!(
	/// `invoices.uid`
	InvoiceId, "inv_"
);

prefixed_id!(
	/// `invoice_emails.uid`: one attempt to mail an issued invoice to its buyer.
	MailId, "iml_"
);

// vim: ts=4
