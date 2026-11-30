// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `nav_batches.uid`: one NAV request. Also its `requestId`, so 30 chars is the limit:
	/// NAV's `EntityIdType` allows no more.
	NavBatchId, "nvb_"
);

// vim: ts=4
