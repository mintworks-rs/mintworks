// SPDX-License-Identifier: MPL-2.0
//! This crate's post-commit events, declared by [`crate::install`]; see `mintworks_core::hooks`.

use crate::ids::PaymentId;
use mintworks_core::hooks::EventKind;
use mintworks_core::ids::OrgId;
use mintworks_core::money::{CurrencyCode, Money, MoneyWire};
use mintworks_invoice::ids::InvoiceId;
use serde::{Serialize, Serializer};

/// A payment left an invoice fully paid. `org` is the payer's org (the payment row's org), where
/// the invoice lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentSettled {
	pub payment: PaymentId,
	pub invoice: InvoiceId,
	pub org: OrgId,
}

impl EventKind for PaymentSettled {
	const NAME: &'static str = "billing.payment_settled";
}

/// `invoice` is `None` when the refund came out of the payment's unallocated part; `org` is the
/// payer's org, as on [`PaymentSettled`]. `refunded_before` is the payment's refunded total
/// before this refund (wire `refundedBefore`), so it is unique per refund of a payment. On the
/// wire both amounts are `{amount, currency}` and `currency` has no field of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaymentRefunded {
	pub payment: PaymentId,
	pub invoice: Option<InvoiceId>,
	pub org: OrgId,
	pub amount: Money,
	pub refunded_before: Money,
	pub currency: CurrencyCode,
}

impl Serialize for PaymentRefunded {
	fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		#[derive(Serialize)]
		#[serde(rename_all = "camelCase")]
		struct Wire<'a> {
			payment: &'a PaymentId,
			invoice: &'a Option<InvoiceId>,
			org: &'a OrgId,
			amount: MoneyWire,
			refunded_before: MoneyWire,
		}
		Wire {
			payment: &self.payment,
			invoice: &self.invoice,
			org: &self.org,
			amount: self.amount.to_wire(&self.currency),
			refunded_before: self.refunded_before.to_wire(&self.currency),
		}
		.serialize(s)
	}
}

impl EventKind for PaymentRefunded {
	const NAME: &'static str = "billing.payment_refunded";
}

// vim: ts=4
