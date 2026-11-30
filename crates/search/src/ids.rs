// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `sources.uid`: one fetched web page, shared across orgs.
	SourceId, "src_"
);

// vim: ts=4
