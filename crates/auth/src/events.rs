// SPDX-License-Identifier: MPL-2.0
//! This crate's post-commit events, declared by [`crate::install`]; see `mintworks_core::hooks`.

use mintworks_core::hooks::EventKind;
use mintworks_core::ids::{AccountId, OrgId, RefId};
use serde::Serialize;

/// `org` is the account's personal org; `ref_uid` the ref it was admitted with (wire `refUid`),
/// whose use is `(ref, account)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountActivated {
	pub account: AccountId,
	pub org: OrgId,
	pub ref_uid: Option<RefId>,
}

impl EventKind for AccountActivated {
	const NAME: &'static str = "auth.account_activated";
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipAccepted {
	pub org: OrgId,
	pub account: AccountId,
}

impl EventKind for MembershipAccepted {
	const NAME: &'static str = "auth.membership_accepted";
}

/// An admin removed `account` from `org`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipRemoved {
	pub org: OrgId,
	pub account: AccountId,
}

impl EventKind for MembershipRemoved {
	const NAME: &'static str = "auth.membership_removed";
}

// vim: ts=4
