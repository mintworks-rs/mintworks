// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `oauth_identities.uid`
	OauthIdentityId, "oid_"
);

// vim: ts=4
