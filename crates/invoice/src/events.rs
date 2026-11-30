// SPDX-License-Identifier: MPL-2.0
//! This crate's post-commit events, declared by [`crate::install`]; see `mintworks_core::hooks`.

use crate::ids::InvoiceId;
use mintworks_core::hooks::EventKind;
use serde::Serialize;

/// An invoice was issued (numbered and made immutable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Issued {
	pub invoice: InvoiceId,
}

impl EventKind for Issued {
	const NAME: &'static str = "invoice.issued";
}

// vim: ts=4
