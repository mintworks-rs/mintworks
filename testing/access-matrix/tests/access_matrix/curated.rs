// SPDX-License-Identifier: MPL-2.0
//! The curated layer: rows the level layers' oracle cannot express, each judged against its own
//! `expect`. This file is the truth.

use axum::http::{HeaderValue, Method};
use mintworks_auth::store::{AuthStore, NewOauthIdentity, NewWebauthnCredential, OrgKind, Role};
use mintworks_billing::provider::PaymentState;
use mintworks_billing::store::{BillingStore, NewPayment};
use mintworks_core::blob::blob_path;
use mintworks_core::ids::RefId;
use mintworks_core::prelude::*;
use mintworks_core::refs::{NewRef, RefStatus, RefStore};
use mintworks_invoice::ids::InvoiceId;
use mintworks_invoice::store::{InvoiceDocument, PartyPatch};
use mintworks_invoice::{InvoiceStore, PartyKind};
use serde_json::json;

use crate::fixture::{Fixture, call, fixture, on_rt, req};
use crate::levels::{Caller, caller, listed};
use crate::objects::{ObjKind, OrgTag, account, make};
use crate::oracle::{Expect, Outcome};
use crate::report::Report;
use crate::routes::routes;
use crate::subjects::{Subject, account_of, special};

/// The object a row acts on. Every mutating row gets a fresh one, so a wrongly allowed delete
/// never takes a canonical object (or org) away from the other layers.
#[derive(Clone, Copy, Debug)]
pub enum O {
	/// `A:Kind` / `B:Kind`: the canonical object (`fx.obj`).
	Canon(ObjKind, OrgTag),
	/// `new O:Kind`. For `Org`, a child of O owned by O's owner.
	New(ObjKind, OrgTag),
	/// `new child:Org`: a SHARED child of A whose owner is a stranger, so A's roles are inherited.
	Child,
	/// `cred(X)`: a WebAuthn credential row of X's account; [`OWN`] is the caller's.
	Cred(&'static str),
	/// `ident(X)`: an `oauth_identities` row of X's account; [`OWN`] is the caller's.
	Ident(&'static str),
	/// An `invoice_download` ref of A, keyed by uid; the listing is searched for its code.
	DownloadLink,
	/// An `invoice_download` ref on a real issued invoice and its PDF, keyed by code.
	InvoiceLink(LinkState),
	/// `new A:IssuedInvoice + a payment on it`; the listing is searched for the payment.
	Paid,
	/// A live QR session from `POST /api/auth/qr/init`.
	Qr,
	/// `qr?`: a session id nobody issued.
	QrUnknown,
	/// A fresh accepted `ADMIN` of the root org, keyed by uid, its email for [`B::TargetEmail`].
	RootAdmin,
	/// The same, as a plain `MEMBER`.
	RootMember,
	/// A fresh accepted, inheriting `ADMIN` of A, keyed by uid, its email for [`B::TargetEmail`].
	AdminA,
	/// The root org itself, keyed by uid.
	RootOrg,
}

/// What is wrong with an [`O::InvoiceLink`], if anything: only this one fact differs per row.
#[derive(Clone, Copy, Debug)]
pub enum LinkState {
	Live,
	Revoked,
	Expired,
	/// On the suspended org, with the invoice moved there.
	Suspended,
}

pub const OWN: &str = "own";

/// The request body: the route table's, or one the row needs to say something specific.
#[derive(Clone, Copy, Debug)]
pub enum B {
	Table,
	/// `switch-org {X}`.
	Switch(OrgTag),
	/// member_a's *access* token as `refreshToken`.
	RefreshWithAccess,
	/// A consent grant that deserialises, so the request reaches the service rather than dying
	/// in `Json` extraction (a non-authz 4xx, which `classify` reads as Allow).
	Consent,
	/// An `ADMIN` invite, so a root-org grant reaches `guard_root_grant`.
	AdminInvite,
	/// `{email}` of the row's object, for `DELETE /api/org/members`.
	TargetEmail,
}

#[derive(Clone, Copy, Debug)]
pub struct Row {
	pub id: &'static str,
	/// A roster name, or a builder name [`special`] knows.
	pub subject: &'static str,
	/// `"METHOD /path"`, exactly as the route table spells it.
	pub route: &'static str,
	pub object: Option<O>,
	pub expect: Outcome,
	/// `Allow, listed` / `Allow, unlisted`.
	pub listed: Option<bool>,
	pub body: B,
	pub why: &'static str,
}

const fn row(
	id: &'static str,
	subject: &'static str,
	route: &'static str,
	object: Option<O>,
	expect: Outcome,
	why: &'static str,
) -> Row {
	Row { id, subject, route, object, expect, listed: None, body: B::Table, why }
}

impl Row {
	const fn listed(mut self, l: bool) -> Self {
		self.listed = Some(l);
		self
	}
	const fn body(mut self, b: B) -> Self {
		self.body = b;
		self
	}
}

const ALLOW: Outcome = Outcome::Allow;
const TOKEN: Outcome = Outcome::Deny("E-AUTH-TOKEN");
const KEY_REVOKED: Outcome = Outcome::Deny("E-AUTH-KEY-REVOKED");
const SUSPENDED: Outcome = Outcome::Deny("E-AUTH-SUSPENDED");
const SCOPE: Outcome = Outcome::Deny("E-AUTH-SCOPE");
const CONSENT: Outcome = Outcome::Deny("E-AUTH-CONSENT-REQUIRED");
const FORBIDDEN: Outcome = Outcome::Deny("E-AUTH-FORBIDDEN");
const STEPUP: Outcome = Outcome::Deny("E-AUTH-STEPUP");
const IMPOSSIBLE: Outcome = Outcome::Deny("E-AUTH-STEPUP-IMPOSSIBLE");
const NOTFOUND: Outcome = Outcome::Deny("E-CORE-NOTFOUND");
const PUBLIC_PDF: &str = "GET /api/public/invoices/{code}/pdf";

use ObjKind::{Account, ApiKey, Document, DraftInvoice, Filing, Invite, IssuedInvoice, Legal, Org};
use OrgTag::{A, A1, B as OB, S};

// Row-table shorthands for `Row.object: Option<O>`.
#[allow(clippy::unnecessary_wraps)]
const fn new(k: ObjKind, t: OrgTag) -> Option<O> {
	Some(O::New(k, t))
}
#[allow(clippy::unnecessary_wraps)]
const fn canon(k: ObjKind, t: OrgTag) -> Option<O> {
	Some(O::Canon(k, t))
}
#[allow(clippy::unnecessary_wraps)]
const fn cred(who: &'static str) -> Option<O> {
	Some(O::Cred(who))
}

#[allow(clippy::unnecessary_wraps)]
const fn ident(who: &'static str) -> Option<O> {
	Some(O::Ident(who))
}

const QR_STATUS: &str = "GET /api/auth/qr/{sessionId}/status";
const QR_DETAILS: &str = "GET /api/auth/qr/{sessionId}/details";
const QR_RESPOND: &str = "POST /api/auth/qr/{sessionId}/respond";
const WA_PATCH: &str = "PATCH /api/auth/wa/credentials/{credentialId}";
const WA_DELETE: &str = "DELETE /api/auth/wa/credentials/{credentialId}";
const SWITCH: &str = "POST /api/auth/switch-org";
const INVITE_ACCEPT: &str = "POST /api/org/invites/{code}/accept";
const KEY_PATCH: &str = "PATCH /api/api-keys/{uid}";
const KEY_DELETE: &str = "DELETE /api/api-keys/{uid}";
const SETTING_PUT: &str = "PUT /api/account/settings/{key}";
const ACCOUNT_PATCH: &str = "PATCH /api/account";
const OAUTH_CONNECT: &str = "POST /api/account/oauth/{provider}/connect";
const OAUTH_UNLINK: &str = "DELETE /api/account/oauth/{uid}";

#[rustfmt::skip]
pub const ROWS: &[Row] = &[
	// 1. Seller org (invoices filed under an ancestor's seller)
	row("CU-01", "admin_a1", "POST /api/invoices", None, FORBIDDEN, "seller-admin is checked on the seller's org (A), not the acting org (§1.8 seller-admin)"),
	row("CU-02", "admin_a_on_a1", "POST /api/invoices", None, ALLOW, "A's admin reaches the seller resolved from A1's ancestors (§1.8)"),
	row("CU-03", "admin_a1", "POST /api/invoices/{uid}/issue", new(DraftInvoice, A1), FORBIDDEN, "a customer org \"reads its invoices and may not issue them\" (§1.8)"),
	row("CU-04", "admin_a_on_a1", "POST /api/invoices/{uid}/issue", new(DraftInvoice, A1), ALLOW, "the mutation resolves from the invoice's `seller_id` (§invoices)"),
	row("CU-05", "admin_a1", "PATCH /api/invoices/{uid}", new(DraftInvoice, A1), FORBIDDEN, "every invoice mutation is seller-admin (§invoices)"),
	row("CU-06", "admin_a1", "POST /api/invoices/{uid}/storno", new(IssuedInvoice, A1), FORBIDDEN, "the level rung precedes step-up, so step-up never reveals the route (D-2)"),
	row("CU-07", "member_a1", "GET /api/invoices/{uid}", new(DraftInvoice, A1), ALLOW, "reads are filtered by `org_id`, the workspace the invoice lives in (§invoices)"),
	row("CU-08", "admin_a", "POST /api/invoices/{uid}/issue", new(DraftInvoice, A1), NOTFOUND, "lookup is by the workspace `org_id` (A1), not the issuer, so acting on A does not find it (§invoices)"),
	row("CU-09", "owner_b", "GET /api/invoices/{uid}", new(DraftInvoice, A1), NOTFOUND, "cross-org (D-2 object)"),
	row("CU-10", "admin_a1", "GET /api/seller", None, ALLOW, "the seller is resolved by the ancestor walk (§seller)"),
	row("CU-11", "admin_a1", "PUT /api/seller", None, FORBIDDEN, "seller-admin on A (§1.8)"),
	row("CU-12", "admin_a1", "GET /api/nav/credentials", None, FORBIDDEN, "seller-admin on A (§1.8)"),
	row("CU-13", "key_a_all", "GET /api/invoices/{uid}", new(DraftInvoice, A1), NOTFOUND, "\"a key reaches no other org, ancestor or descendant\" (§api-keys)"),
	// 2. Org owner
	row("CU-14", "owner_b", "DELETE /api/orgs/{uid}", new(Org, A), NOTFOUND, "no membership on the named org (D-2 level OrgOwner)"),
	row("CU-15", "admin_a", "DELETE /api/orgs/{uid}", new(Org, A), NOTFOUND, "no direct membership on the minted child; `owner_of` does not inherit (RC-17)"),
	row("CU-16", "member_a", "DELETE /api/orgs/{uid}", new(Org, A), NOTFOUND, "same rule as CU-15"),
	row("CU-17", "admin_a_on_a1", "DELETE /api/orgs/{uid}", new(Org, A1), NOTFOUND, "same rule as CU-15"),
	row("CU-18", "owner_a", "DELETE /api/orgs/{uid}", Some(O::Child), NOTFOUND, "OWNER of the parent is not OWNER of the child: `owner_of` reads a direct membership (RC-17)"),
	row("CU-19", "operator", "DELETE /api/orgs/{uid}", new(Org, OB), NOTFOUND, "operator power is not ownership, and it has no direct membership on the child (RC-17)"),
	row("CU-20", "admin_a", "POST /api/org/transfer-ownership", None, FORBIDDEN, "not OWNER of the acting org (D-2)"),
	row("CU-21", "admin_a", "PUT /api/seller/closed", None, FORBIDDEN, "the named org is the seller's org (A); admin is not owner (Rev OrgOwner)"),
	row("CU-22", "admin_a1", "PUT /api/seller/closed", None, FORBIDDEN, "A is the seller of admin_a1's own org, so no membership there is 403 (RC-24)"),
	row("CU-23", "foreign_org_tok", "DELETE /api/orgs/{uid}", new(Org, OB), NOTFOUND, "a non-member `org` claim gains nothing; no membership on B (D-7b)"),
	row("CU-24", "foreign_org_tok", "GET /api/org", None, FORBIDDEN, "the claim resolves to `org_id = None`, giving \"no org selected\" (D-7b, `ctx.rs:145`)"),
	// 3. Step-up
	row("CU-25", "owner_a", "POST /api/api-keys", None, ALLOW, "fresh `auth_at` (§step-up)"),
	row("CU-26", "owner_a_stale", "POST /api/api-keys", None, STEPUP, "stale `auth_at`: re-authenticate (§step-up)"),
	row("CU-27", "impersonation", "POST /api/api-keys", None, IMPOSSIBLE, "an impersonation token has no `auth_at` (§9.4)"),
	row("CU-28", "key_a_all", "POST /api/api-keys", None, SCOPE, "the route is unscoped, so a key fails at the scope rung before step-up (D-2 order)"),
	row("CU-29", "no_authat_tok", "POST /api/api-keys", None, IMPOSSIBLE, "a session without `auth_at` can never pass step-up (§step-up)"),
	row("CU-30", "owner_a_stale", "POST /api/auth/step-up", None, ALLOW, "step-up is the remedy, so it cannot require step-up itself (§4.x)"),
	row("CU-31", "owner_a_stale", "GET /api/org", None, ALLOW, "staleness matters only on step-up routes (§1.8)"),
	row("CU-32", "owner_a_stale", "POST /api/invoices/{uid}/storno", new(IssuedInvoice, A), STEPUP, "storno is in the step-up set (§4 revisions)"),
	row("CU-33", "key_a_all", "POST /api/invoices/{uid}/storno", new(IssuedInvoice, A), IMPOSSIBLE, "scope passes and the key has no `auth_at` (D-2)"),
	// 4. Impersonation
	row("CU-34", "impersonation", "GET /api/auth/me", None, ALLOW, "acts as the target (§9.4)"),
	row("CU-35", "impersonation", "GET /api/org", None, ALLOW, "the target's membership on A (§9.4)"),
	row("CU-36", "impersonation", "PATCH /api/org", None, FORBIDDEN, "only the target's role (MEMBER) applies; `imp` = operator adds nothing (§9.4)"),
	row("CU-37", "impersonation", "GET /api/org/members", None, FORBIDDEN, "same rule as CU-36"),
	row("CU-38", "impersonation", "GET /api/admin/subscriptions", None, FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-39", "impersonation", "POST /api/admin/accounts/{uid}/status", new(Account, A), FORBIDDEN, "level precedes step-up (D-2)"),
	row("CU-271", "impersonation", "GET /api/admin/settings", None, FORBIDDEN, "same rule as CU-38"),
	row("CU-272", "root_operator_stale", "PUT /api/admin/settings/{key}", None, STEPUP, "a global setting write is a step-up action"),
	row("CU-40", "impersonation", "GET /api/account/export", None, IMPOSSIBLE, "\"no step-up route is reachable while impersonating\" (§9.4)"),
	// 5. Tokens
	row("CU-41", "totp_pending", "GET /api/auth/me", None, TOKEN, "`totpToken` \"is not an access token\" (§4.2)"),
	row("CU-42", "refresh_tok", "GET /api/auth/me", None, TOKEN, "a `typ: refresh` token is not an access token (§token)"),
	row("CU-43", "anon", "POST /api/auth/refresh", None, TOKEN, "an access token is not a refresh token (§4.x refresh)").body(B::RefreshWithAccess),
	row("CU-44", "no_org_tok", "GET /api/auth/me", None, ALLOW, "`/me` needs no org"),
	row("CU-45", "no_org_tok", "GET /api/org", None, FORBIDDEN, "\"no org selected\" (`ctx.rs:145`)"),
	row("CU-46", "no_org_tok", "GET /api/invoices", None, FORBIDDEN, "same rule as CU-45, on a scoped bundle"),
	row("CU-47", "ep_tok", "GET /api/auth/me", None, TOKEN, "`ep` mismatch: \"token superseded\" (§token). No roster subject covers this (Rev no-`ep`)"),
	row("CU-48", "ghost_tok", "GET /api/auth/me", None, TOKEN, "unknown account (`auth_mw.rs`)"),
	// 6. Liveness and membership
	row("CU-49", "suspended_acct", "GET /api/auth/me", None, TOKEN, "suspension bumps `token_epoch`, so the old token is superseded (§token). The oracle says SUSPENDED (Rev no-`ep`)"),
	row("CU-50", "susp_live_tok", "GET /api/auth/me", None, SUSPENDED, "a current-epoch token still meets the status check (`auth_mw.rs`)"),
	row("CU-51", "removed_a", "GET /api/auth/me", None, ALLOW, "the account is live; only the membership is gone"),
	row("CU-52", "removed_a", "GET /api/org", None, FORBIDDEN, "membership re-read from the DB, giving no acting org (§1.8, Rev liveness)"),
	row("CU-53", "removed_a", "GET /api/invoices", None, FORBIDDEN, "same rule as CU-52"),
	row("CU-54", "suspended_org_member", "GET /api/auth/me", None, ALLOW, "the account is live"),
	row("CU-55", "suspended_org_member", "GET /api/org", None, FORBIDDEN, "a suspended org gives no acting org (Rev liveness)"),
	row("CU-56", "suspended_org_member", SWITCH, None, SUSPENDED, "\"a SUSPENDED org: E-AUTH-SUSPENDED\" (§switch-org)").body(B::Switch(S)),
	row("CU-57", "invited_a", SWITCH, None, NOTFOUND, "an un-accepted invite is not a reaching membership (§switch-org)").body(B::Switch(A)),
	row("CU-58", "invited_a", "GET /api/org", None, ALLOW, "login lands on its own PERSONAL org (RC-05)"),
	row("CU-59", "member_a", SWITCH, None, NOTFOUND, "\"never 403\" (§switch-org)").body(B::Switch(OB)),
	row("CU-60", "member_a", SWITCH, None, ALLOW, "a membership on an ancestor reaches the child (§switch-org)").body(B::Switch(A1)),
	// 7. Consent
	row("CU-61", "no_consent", "GET /api/auth/me", None, ALLOW, "consent-exempt (§consent)"),
	row("CU-62", "no_consent", "POST /api/auth/step-up", None, ALLOW, "consent-exempt"),
	row("CU-63", "no_consent", "GET /api/consents", None, ALLOW, "consent-exempt"),
	row("CU-64", "fresh(no_consent)", "POST /api/consents", None, ALLOW, "consent-exempt (this is how consent is given)"),
	row("CU-65", "no_consent", "GET /api/account/export", None, ALLOW, "consent-exempt (GDPR)"),
	row("CU-66", "fresh(no_consent)", "POST /api/account/delete", None, ALLOW, "consent-exempt (GDPR)"),
	row("CU-67", "no_consent", "GET /api/org", None, CONSENT, "gated"),
	row("CU-68", "no_consent", "GET /api/orgs", None, CONSENT, "gated"),
	row("CU-69", "no_consent", "POST /api/auth/password", None, CONSENT, "gated (and denied before the handler runs, so the shared subject is safe to use)"),
	row("CU-70", "no_consent", "GET /api/invoices", None, CONSENT, "gated scoped bundle"),
	row("CU-71", "no_consent", "GET /api/documents/{uid}", canon(Document, A), ALLOW, "documents are not consent-gated (D-7d; ruled 2026-10-06)"),
	row("CU-72", "no_consent", "GET /api/plans/offers", None, ALLOW, "public"),
	// 8. API keys
	row("CU-73", "key_a_all", "GET /api/auth/me", None, SCOPE, "`/api/auth/*` is unscoped (§api-keys)"),
	row("CU-74", "key_a_all", "GET /api/invoices", None, ALLOW, "`invoice:read`; keys skip the consent rung (D-7a: the server answers TOKEN)"),
	row("CU-75", "key_a_read", "GET /api/invoices", None, ALLOW, "`invoice:read` (D-7a)"),
	row("CU-76", "key_a_read", "POST /api/billing-parties", None, SCOPE, "`invoice:write` is missing"),
	row("CU-77", "key_a_none", "GET /api/invoices", None, SCOPE, "no scopes"),
	row("CU-78", "key_revoked", "GET /api/invoices", None, KEY_REVOKED, "revoked (§errCodes)"),
	row("CU-79", "key_revoked", "GET /api/auth/me", None, KEY_REVOKED, "liveness precedes scope (D-2 order)"),
	row("CU-80", "key_a_all", "GET /api/invoices/{uid}", canon(DraftInvoice, OB), NOTFOUND, "cross-org"),
	row("CU-81", "key_operator", "GET /api/admin/subscriptions", None, SCOPE, "an unscoped operator route"),
	row("CU-82", "key_operator", "POST /api/admin/payments", None, SCOPE, "the scope check precedes step-up on an unscoped bundle"),
	row("CU-83", "key_a_all", "POST /api/api-keys", None, SCOPE, "a key cannot mint a key (unscoped)"),
	// 9. List visibility
	row("CU-84", "member_a1", "GET /api/invoices", new(DraftInvoice, A1), ALLOW, "workspace filter: A1's own invoices (§invoices)").listed(true),
	row("CU-85", "member_a1", "GET /api/invoices", canon(DraftInvoice, A), ALLOW, "A's invoices are not A1's workspace").listed(false),
	row("CU-86", "member_a", "GET /api/invoices", new(DraftInvoice, A1), ALLOW, "`org_id` filter, not subtree, not issuer (§invoices)").listed(false),
	row("CU-87", "admin_a_on_a1", "GET /api/invoices", new(DraftInvoice, A1), ALLOW, "acting org A1").listed(true),
	row("CU-88", "admin_a_on_a1", "GET /api/invoices", canon(DraftInvoice, A), ALLOW, "acting org A1").listed(false),
	row("CU-89", "operator", "GET /api/invoices", canon(DraftInvoice, OB), ALLOW, "operator acts on A; the org-member list is filtered by org (§invoices)").listed(false),
	row("CU-90", "member_a", "GET /api/invoices/{uid}/payments", Some(O::Paid), ALLOW, "found through the allocation link row (§payments). The level layer records no presence for this route").listed(true),
	// 10. Routes skipped by the level layers: path params without an `ObjKind`
	row("CU-91", "anon", QR_STATUS, Some(O::Qr), ALLOW, "public"),
	row("CU-92", "anon", QR_STATUS, Some(O::QrUnknown), NOTFOUND, "an unknown session (`qr.rs`)"),
	row("CU-93", "member_a", QR_DETAILS, Some(O::Qr), ALLOW, "authenticated"),
	row("CU-94", "anon", QR_DETAILS, Some(O::Qr), TOKEN, "authenticated"),
	row("CU-95", "key_a_all", QR_DETAILS, Some(O::Qr), SCOPE, "`/api/auth/*` is unscoped"),
	row("CU-96", "member_a", QR_DETAILS, Some(O::QrUnknown), NOTFOUND, "an unknown session"),
	row("CU-97", "member_a", QR_RESPOND, Some(O::Qr), ALLOW, "authenticated"),
	row("CU-98", "anon", QR_RESPOND, Some(O::Qr), TOKEN, "authenticated"),
	row("CU-99", "key_a_all", QR_RESPOND, Some(O::Qr), SCOPE, "unscoped"),
	row("CU-100", "no_consent", QR_RESPOND, Some(O::Qr), ALLOW, "listed consent-exempt in the route table"),
	row("CU-101", "member_a", WA_PATCH, cred("member_a"), ALLOW, "the caller's own credential"),
	row("CU-102", "member_a1", WA_PATCH, cred("member_a"), NOTFOUND, "another account's credential (cross-account rule)"),
	row("CU-103", "anon", WA_PATCH, cred("member_a"), TOKEN, "authenticated"),
	row("CU-104", "key_a_all", WA_PATCH, cred("admin_a"), SCOPE, "unscoped"),
	row("CU-105", "owner_a", WA_DELETE, cred("owner_a"), ALLOW, "own credential, fresh step-up"),
	row("CU-106", "owner_a", WA_DELETE, cred("member_a"), NOTFOUND, "another account's credential"),
	row("CU-107", "owner_a_stale", WA_DELETE, cred("owner_a"), STEPUP, "stale"),
	row("CU-108", "no_consent", WA_DELETE, cred("no_consent"), CONSENT, "gated"),
	row("CU-109", "key_a_all", WA_DELETE, cred("admin_a"), SCOPE, "unscoped"),
	// 11. `self_mut` cells skipped by the level layers. A denied row runs on the roster subject;
	// an `Allow` row would mutate the account, so it runs on `fresh(X)`.
	row("CU-110", "fresh(impersonation)", "POST /api/consents", None, FORBIDDEN, "an impersonator may not do self-service writes for the target (policy: `Ctx::impersonated` doc)").body(B::Consent),
	row("CU-111", "fresh(impersonation)", "POST /api/auth/password", None, FORBIDDEN, "an impersonator may not do self-service writes for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-112", "fresh(impersonation)", "DELETE /api/consents/{kind}", canon(Legal, A), FORBIDDEN, "an impersonator may not do self-service writes for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-113", "impersonation", "POST /api/account/delete", None, IMPOSSIBLE, "step-up (§9.4)"),
	row("CU-114", "impersonation", "DELETE /api/orgs/{uid}", canon(Org, A), FORBIDDEN, "MEMBER of A, not OWNER; level precedes step-up"),
	row("CU-115", "impersonation", "POST /api/org/transfer-ownership", None, FORBIDDEN, "same rule as CU-114"),
	row("CU-116", "impersonation", "POST /api/auth/totp", None, IMPOSSIBLE, "\"can never arm a second factor\" (§rev 11)"),
	row("CU-117", "impersonation", "DELETE /api/auth/totp", None, IMPOSSIBLE, "step-up"),
	row("CU-118", "impersonation", "POST /api/auth/totp/verify", None, IMPOSSIBLE, "step-up"),
	row("CU-119", "impersonation", "POST /api/auth/wa/register/challenge", None, IMPOSSIBLE, "step-up"),
	row("CU-120", "impersonation", "POST /api/auth/wa/register", None, IMPOSSIBLE, "step-up"),
	row("CU-121", "impersonation", WA_DELETE, cred("member_a"), IMPOSSIBLE, "step-up"),
	// removed_a and suspended_org_member: live account, fresh `auth_at`, no acting org and no
	// role anywhere. Ids in pairs (removed_a, suspended_org_member).
	row("CU-122", "fresh(removed_a)", "POST /api/consents", None, ALLOW, "account-level, needs no org"),
	row("CU-123", "fresh(suspended_org_member)", "POST /api/consents", None, ALLOW, "account-level, needs no org"),
	row("CU-124", "fresh(removed_a)", "POST /api/auth/password", None, ALLOW, "account-level"),
	row("CU-125", "fresh(suspended_org_member)", "POST /api/auth/password", None, ALLOW, "account-level"),
	row("CU-126", "fresh(removed_a)", "DELETE /api/consents/{kind}", canon(Legal, A), ALLOW, "account-level"),
	row("CU-127", "fresh(suspended_org_member)", "DELETE /api/consents/{kind}", canon(Legal, A), ALLOW, "account-level"),
	row("CU-128", "fresh(removed_a)", "POST /api/account/delete", None, ALLOW, "GDPR self-service survives losing the org"),
	row("CU-129", "fresh(suspended_org_member)", "POST /api/account/delete", None, ALLOW, "GDPR self-service survives losing the org"),
	row("CU-130", "removed_a", "DELETE /api/orgs/{uid}", new(Org, A), NOTFOUND, "no live membership on the named org (D-2 OrgOwner)"),
	row("CU-131", "suspended_org_member", "DELETE /api/orgs/{uid}", new(Org, S), NOTFOUND, "no live membership on the named org (D-2 OrgOwner)"),
	row("CU-132", "removed_a", "POST /api/org/transfer-ownership", None, NOTFOUND, "the body names A; `owner_of` finds no live membership there (RC-07)"),
	row("CU-133", "suspended_org_member", "POST /api/org/transfer-ownership", None, NOTFOUND, "the body names A; `owner_of` finds no live membership there (RC-07)"),
	row("CU-134", "fresh(removed_a)", "POST /api/auth/totp", None, ALLOW, "account-level, fresh step-up"),
	row("CU-135", "fresh(suspended_org_member)", "POST /api/auth/totp", None, ALLOW, "account-level, fresh step-up"),
	row("CU-136", "fresh(removed_a)", "DELETE /api/auth/totp", None, ALLOW, "account-level (no TOTP enrolled yields a non-authz 4xx)"),
	row("CU-137", "fresh(suspended_org_member)", "DELETE /api/auth/totp", None, ALLOW, "account-level (no TOTP enrolled yields a non-authz 4xx)"),
	row("CU-138", "fresh(removed_a)", "POST /api/auth/totp/verify", None, ALLOW, "account-level (a wrong code yields a non-authz 4xx)"),
	row("CU-139", "fresh(suspended_org_member)", "POST /api/auth/totp/verify", None, ALLOW, "account-level (a wrong code yields a non-authz 4xx)"),
	row("CU-140", "fresh(removed_a)", "POST /api/auth/wa/register/challenge", None, ALLOW, "account-level"),
	row("CU-141", "fresh(suspended_org_member)", "POST /api/auth/wa/register/challenge", None, ALLOW, "account-level"),
	row("CU-142", "fresh(removed_a)", "POST /api/auth/wa/register", None, ALLOW, "account-level (a bogus attestation yields a non-authz 4xx)"),
	row("CU-143", "fresh(suspended_org_member)", "POST /api/auth/wa/register", None, ALLOW, "account-level (a bogus attestation yields a non-authz 4xx)"),
	row("CU-144", "fresh(removed_a)", WA_DELETE, cred(OWN), ALLOW, "account-level"),
	row("CU-145", "fresh(suspended_org_member)", WA_DELETE, cred(OWN), ALLOW, "account-level"),
	// Self-service writes and token mints refuse an impersonator before any lookup.
	row("CU-146", "fresh(impersonation)", "POST /api/auth/step-up", None, FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-147", "fresh(impersonation)", SWITCH, None, FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)").body(B::Switch(A)),
	row("CU-148", "fresh(impersonation)", "POST /api/orgs", None, FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-149", "fresh(impersonation)", INVITE_ACCEPT, new(Invite, A), FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-150", "fresh(impersonation)", KEY_PATCH, new(ApiKey, A), FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-151", "fresh(impersonation)", KEY_DELETE, new(ApiKey, A), FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-152", "fresh(impersonation)", WA_PATCH, cred(OWN), FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	row("CU-153", "fresh(impersonation)", QR_RESPOND, Some(O::Qr), FORBIDDEN, "an impersonator may not do self-service writes or token mints for the target (policy: `Ctx::impersonated` doc)"),
	// The dead-member pairs for the same routes, as the oracle derives them.
	row("CU-154", "removed_a", "POST /api/auth/step-up", None, ALLOW, "account-level, needs no org"),
	row("CU-155", "suspended_org_member", "POST /api/auth/step-up", None, ALLOW, "account-level, needs no org"),
	row("CU-156", "removed_a", SWITCH, None, NOTFOUND, "a removed membership is not a reaching membership (§switch-org)").body(B::Switch(A)),
	row("CU-157", "fresh(removed_a)", "POST /api/orgs", None, ALLOW, "account-level: any live account may found an org"),
	row("CU-158", "fresh(suspended_org_member)", "POST /api/orgs", None, ALLOW, "account-level: any live account may found an org"),
	row("CU-159", "fresh(removed_a)", INVITE_ACCEPT, new(Invite, A), ALLOW, "a bearer invite is accepted by whoever holds the code"),
	row("CU-160", "fresh(suspended_org_member)", INVITE_ACCEPT, new(Invite, A), ALLOW, "a bearer invite is accepted by whoever holds the code"),
	row("CU-161", "removed_a", KEY_PATCH, new(ApiKey, A), FORBIDDEN, "no acting org (Rev liveness)"),
	row("CU-162", "suspended_org_member", KEY_PATCH, new(ApiKey, A), FORBIDDEN, "no acting org (Rev liveness)"),
	row("CU-163", "removed_a", KEY_DELETE, new(ApiKey, A), FORBIDDEN, "no acting org (Rev liveness)"),
	row("CU-164", "suspended_org_member", KEY_DELETE, new(ApiKey, A), FORBIDDEN, "no acting org (Rev liveness)"),
	row("CU-165", "fresh(removed_a)", WA_PATCH, cred(OWN), ALLOW, "account-level"),
	row("CU-166", "fresh(suspended_org_member)", WA_PATCH, cred(OWN), ALLOW, "account-level"),
	row("CU-167", "removed_a", QR_RESPOND, Some(O::Qr), ALLOW, "account-level (a wrong match code yields a non-authz 4xx)"),
	row("CU-168", "suspended_org_member", QR_RESPOND, Some(O::Qr), ALLOW, "account-level (a wrong match code yields a non-authz 4xx)"),
	row("CU-169", "key_unconsented", "GET /api/invoices", None, ALLOW, "a key skips the consent gate even when its owner owes consent (consent::gate)"),
	row("CU-170", "fresh(impersonation)", SETTING_PUT, None, FORBIDDEN, "an impersonator may not do self-service writes for the target, whatever the key (Auth::set_account_setting)"),
	row("CU-171", "fresh(removed_a)", SETTING_PUT, None, ALLOW, "account-level, needs no org"),
	row("CU-172", "fresh(suspended_org_member)", SETTING_PUT, None, ALLOW, "account-level, needs no org"),
	row("CU-173", "fresh(impersonation)", ACCOUNT_PATCH, None, FORBIDDEN, "an impersonator may not change the target's handle, even with an empty patch (Auth::update_account)"),
	row("CU-174", "fresh(removed_a)", ACCOUNT_PATCH, None, ALLOW, "account-level, needs no org"),
	row("CU-175", "fresh(suspended_org_member)", ACCOUNT_PATCH, None, ALLOW, "account-level, needs no org"),
	row("CU-176", "key_a_read", "GET /api/refs", Some(O::DownloadLink), ALLOW, "the code is a credential for the PDF route: `refs` scope must not read what `invoice` scope guards (Refs::list)").listed(false),
	row("CU-177", "admin_a", "POST /api/refs/{code}/reactivate", Some(O::DownloadLink), Outcome::Deny("E-CORE-REF-TYPE"), "a revoked download link was leaked or erased: `refs` scope must not revive it (Refs::reactivate)"),
	row("CU-178", "anon", PUBLIC_PDF, Some(O::InvoiceLink(LinkState::Live)), ALLOW, "the code is the credential (Invoices::download_by_link)"),
	row("CU-179", "anon", PUBLIC_PDF, Some(O::InvoiceLink(LinkState::Revoked)), NOTFOUND, "a revoked link serves nothing"),
	row("CU-180", "anon", PUBLIC_PDF, Some(O::InvoiceLink(LinkState::Expired)), NOTFOUND, "past `invoice.download_ttl_days`"),
	row("CU-181", "anon", PUBLIC_PDF, Some(O::InvoiceLink(LinkState::Suspended)), NOTFOUND, "a suspended org's links stop with it (`link.org_status`)"),
	row("CU-182", "impersonation", "POST /api/invoices/{uid}/nav/retry", new(IssuedInvoice, A), FORBIDDEN, "only the target's role applies, and it is MEMBER; level precedes step-up"),
	row("CU-183", "key_operator", "GET /api/admin/nav-submissions", None, SCOPE, "an unscoped operator route"),
	row("CU-184", "key_operator", "POST /api/admin/nav-submissions/{uid}/submit", new(IssuedInvoice, A), SCOPE, "the scope check precedes step-up on an unscoped bundle"),
	row("CU-185", "impersonation", "GET /api/admin/nav-submissions", None, FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-186", "impersonation", "POST /api/admin/nav-submissions/{uid}/submit", new(IssuedInvoice, A), FORBIDDEN, "level precedes step-up (D-2)"),
	row("CU-187", "operator", "GET /api/admin/nav-submissions/{uid}/archives", canon(Filing, OB), ALLOW, "operator acts on A; the queue spans every seller, so its actions must too"),
	row("CU-188", "operator", "POST /api/admin/nav-submissions/{uid}/resolve", new(Filing, OB), ALLOW, "operator acts on A; the queue spans every seller, so its actions must too"),
	row("CU-189", "operator", "POST /api/admin/nav-submissions/{uid}/resolve", new(IssuedInvoice, A), NOTFOUND, "no filing to resolve (design §12, `NONE`)"),
	row("CU-190", "impersonation", "POST /api/invoices/{uid}/nav/confirm-ours", new(IssuedInvoice, A), FORBIDDEN, "only the target's role applies, and it is MEMBER; level precedes step-up"),
	row("CU-191", "impersonation", "POST /api/invoices/{uid}/nav/acknowledge", new(IssuedInvoice, A), FORBIDDEN, "only the target's role applies, and it is MEMBER; level precedes step-up"),
	row("CU-192", "impersonation", "GET /api/admin/invoices", None, FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-193", "key_operator", "GET /api/admin/invoices", None, SCOPE, "an unscoped operator route"),
	row("CU-194", "impersonation", "GET /api/admin/invoices/{uid}", new(IssuedInvoice, A), FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-195", "key_operator", "GET /api/admin/invoices/{uid}", new(IssuedInvoice, A), SCOPE, "an unscoped operator route"),
	row("CU-196", "impersonation", "GET /api/admin/invoices/{uid}/pdf", new(IssuedInvoice, A), FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-197", "key_operator", "GET /api/admin/invoices/{uid}/pdf", new(IssuedInvoice, A), SCOPE, "an unscoped operator route"),
	row("CU-198", "impersonation", "POST /api/admin/invoices/{uid}/refresh", new(IssuedInvoice, A), FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-199", "key_operator", "POST /api/admin/invoices/{uid}/refresh", new(IssuedInvoice, A), SCOPE, "an unscoped operator route"),
	row("CU-200", "impersonation", "GET /api/admin/payments", None, FORBIDDEN, "operator routes re-read the target's root membership (§1.8)"),
	row("CU-201", "key_operator", "GET /api/admin/payments", None, SCOPE, "an unscoped operator route"),
	row("CU-202", "impersonation", "POST /api/admin/payments", None, FORBIDDEN, "level precedes step-up (D-2)"),
	// OAuth account routes: `{provider}`/`{uid}` take them out of the level layers. No provider is
	// registered, so connect past its gates is `E-AUTH-OAUTH-PROVIDER`, which reads as Allow.
	row("CU-203", "owner_a", OAUTH_CONNECT, None, ALLOW, "own account, fresh step-up"),
	row("CU-204", "owner_a_stale", OAUTH_CONNECT, None, STEPUP, "stale"),
	row("CU-205", "no_consent", OAUTH_CONNECT, None, CONSENT, "gated"),
	row("CU-206", "key_a_all", OAUTH_CONNECT, None, SCOPE, "unscoped"),
	row("CU-207", "anon", OAUTH_CONNECT, None, TOKEN, "authenticated"),
	row("CU-208", "impersonation", OAUTH_CONNECT, None, IMPOSSIBLE, "step-up"),
	row("CU-209", "fresh(removed_a)", OAUTH_CONNECT, None, ALLOW, "account-level"),
	row("CU-210", "fresh(suspended_org_member)", OAUTH_CONNECT, None, ALLOW, "account-level"),
	row("CU-211", "owner_a", OAUTH_UNLINK, ident("owner_a"), ALLOW, "own identity, fresh step-up; the password remains"),
	row("CU-212", "owner_a", OAUTH_UNLINK, ident("member_a"), NOTFOUND, "another account's identity (cross-account rule)"),
	row("CU-213", "owner_a_stale", OAUTH_UNLINK, ident("owner_a"), STEPUP, "stale"),
	row("CU-214", "no_consent", OAUTH_UNLINK, ident("no_consent"), CONSENT, "gated"),
	row("CU-215", "key_a_all", OAUTH_UNLINK, ident("admin_a"), SCOPE, "unscoped"),
	row("CU-216", "impersonation", OAUTH_UNLINK, ident("member_a"), IMPOSSIBLE, "step-up"),
	row("CU-217", "fresh(removed_a)", OAUTH_UNLINK, ident(OWN), ALLOW, "account-level"),
	row("CU-218", "fresh(suspended_org_member)", OAUTH_UNLINK, ident(OWN), ALLOW, "account-level"),
	// Rune route policy (`fixture::SCRIPT`): an allowed and a denied subject per method.
	row("CU-219", "anon", "GET /api/app/policy/none", None, ALLOW, ".public()"),
	row("CU-220", "owner_a", "GET /api/app/policy/none", None, ALLOW, ".public() ignores a session"),
	row("CU-221", "anon", "GET /api/app/policy/optional", None, ALLOW, "optional, no session"),
	row("CU-222", "owner_a", "GET /api/app/policy/optional", None, ALLOW, "optional, with a session"),
	row("CU-223", "no_consent", "GET /api/app/policy/optional", None, ALLOW, "optional is not consent-gated: the token is dropped, see the actor check"),
	row("CU-224", "anon", "GET /api/app/policy/required", None, TOKEN, "required"),
	row("CU-225", "member_a", "GET /api/app/policy/required", None, ALLOW, "required"),
	row("CU-226", "no_consent", "GET /api/app/policy/required", None, CONSENT, "required is consent-gated"),
	row("CU-227", "key_a_all", "GET /api/app/policy/required", None, SCOPE, "no .scope fails keys closed"),
	row("CU-228", "admin_a", "GET /api/app/policy/org-admin", None, ALLOW, ".role(org:admin)"),
	row("CU-229", "member_a", "GET /api/app/policy/org-admin", None, FORBIDDEN, "below the rank"),
	row("CU-230", "member_role_holder", "GET /api/app/policy/member-role", None, ALLOW, ".member_role"),
	row("CU-231", "member_a", "GET /api/app/policy/member-role", None, FORBIDDEN, "no member role"),
	row("CU-232", "account_role_holder", "GET /api/app/policy/member-role", None, FORBIDDEN, "an account role is not a member role"),
	row("CU-233", "account_role_holder", "GET /api/app/policy/account-role", None, ALLOW, ".account_role"),
	row("CU-234", "member_a", "GET /api/app/policy/account-role", None, FORBIDDEN, "no account role"),
	row("CU-235", "member_role_holder", "GET /api/app/policy/account-role", None, FORBIDDEN, "a member role is not an account role"),
	row("CU-236", "operator", "GET /api/app/policy/operator", None, ALLOW, ".operator()"),
	row("CU-237", "owner_a", "GET /api/app/policy/operator", None, FORBIDDEN, "not on root"),
	row("CU-238", "owner_a", "POST /api/app/policy/step-up", None, ALLOW, ".step_up(), fresh"),
	row("CU-239", "owner_a_stale", "POST /api/app/policy/step-up", None, STEPUP, "stale"),
	row("CU-240", "impersonation", "POST /api/app/policy/step-up", None, IMPOSSIBLE, "step-up"),
	row("CU-241", "key_a1_all", "POST /api/invoices", None, NOTFOUND, "a key minted on A1 reaches no ancestor, so not the seller it inherits from A (§api-keys)"),
	row("CU-242", "key_a1_all", "POST /api/invoices/{uid}/issue", new(DraftInvoice, A1), NOTFOUND, "same rule as CU-241"),
	row("CU-243", "owner_b", "POST /api/payments/manual", new(IssuedInvoice, A), NOTFOUND, "the body's invoiceUid is another org's: lookup is org-scoped (§payments)"),
	// A root-org ADMIN grant mints an operator: operator plus step-up (`guard_root_grant`).
	row("CU-244", "root_operator", "POST /api/org/members", None, ALLOW, "an operator with a fresh auth_at grants root ADMIN").body(B::AdminInvite),
	row("CU-245", "root_operator_stale", "POST /api/org/members", None, STEPUP, "a root ADMIN grant is a step-up action").body(B::AdminInvite),
	row("CU-246", "root_operator_imp", "POST /api/org/members", None, IMPOSSIBLE, "an impersonation token has no auth_at to refresh").body(B::AdminInvite),
	row("CU-247", "root_operator", "PATCH /api/org/members/{accountUid}", Some(O::RootAdmin), ALLOW, "re-roling a root ADMIN, fresh"),
	row("CU-248", "root_operator_stale", "PATCH /api/org/members/{accountUid}", Some(O::RootAdmin), STEPUP, "re-roling a root ADMIN is a step-up action"),
	row("CU-249", "root_operator_imp", "PATCH /api/org/members/{accountUid}", Some(O::RootAdmin), IMPOSSIBLE, "no auth_at to refresh"),
	row("CU-250", "root_operator", "DELETE /api/org/members/{accountUid}", Some(O::RootAdmin), ALLOW, "removing a root ADMIN, fresh"),
	row("CU-251", "root_operator_stale", "DELETE /api/org/members/{accountUid}", Some(O::RootAdmin), STEPUP, "removing a root ADMIN is a step-up action"),
	row("CU-252", "root_operator_imp", "DELETE /api/org/members/{accountUid}", Some(O::RootAdmin), IMPOSSIBLE, "no auth_at to refresh"),
	row("CU-253", "root_operator", "DELETE /api/org/members", Some(O::RootAdmin), ALLOW, "removing a root ADMIN by email, fresh").body(B::TargetEmail),
	row("CU-254", "root_operator_stale", "DELETE /api/org/members", Some(O::RootAdmin), STEPUP, "removing a root ADMIN by email is a step-up action").body(B::TargetEmail),
	row("CU-255", "root_operator_imp", "DELETE /api/org/members", Some(O::RootAdmin), IMPOSSIBLE, "no auth_at to refresh").body(B::TargetEmail),
	row("CU-256", "root_operator_stale", "POST /api/org/members", None, STEPUP, "a root MEMBER reads every org: any root grant is step-up"),
	row("CU-257", "tutor_a", SWITCH, None, NOTFOUND, "a non-inheriting rank stops at A: A1 is not reached").body(B::Switch(A1)),
	row("CU-258", "tutor_a", "POST /api/orgs/{uid}/members", new(Org, A), NOTFOUND, "the named org is A's child, which a non-inheriting ADMIN does not reach"),
	row("CU-259", "tutor_a", "GET /api/org/members", None, ALLOW, "the non-inheriting rank holds on A itself"),
	row("CU-260", "tutor_a", "PATCH /api/org/members/{accountUid}", new(ObjKind::Member, A), ALLOW, "re-roling on A is allowed; the grant cannot inherit (`Auth::grant_inherits`)"),
	row("CU-261", "root_operator_stale", "DELETE /api/org/members/{accountUid}", Some(O::RootMember), STEPUP, "removing even a root MEMBER is a step-up action"),
	row("CU-262", "root_operator_stale", "DELETE /api/org/members", Some(O::RootMember), STEPUP, "removing even a root MEMBER by email is a step-up action").body(B::TargetEmail),
	row("CU-263", "tutor_a", "POST /api/orgs", None, FORBIDDEN, "a new org hangs under active A and inherits its admins: a non-inheriting ADMIN may not found it"),
	row("CU-264", "tutor_a", "PATCH /api/org/members/{accountUid}", Some(O::AdminA), FORBIDDEN, "an inheriting ADMIN reaches A1, which a non-inheriting ADMIN cannot see (`Auth::guard_reach`)"),
	row("CU-265", "tutor_a", "DELETE /api/org/members/{accountUid}", Some(O::AdminA), FORBIDDEN, "removing an inheriting ADMIN strips reach the caller lacks"),
	row("CU-266", "tutor_a", "DELETE /api/org/members", Some(O::AdminA), FORBIDDEN, "removing an inheriting ADMIN by email strips reach the caller lacks").body(B::TargetEmail),
	row("CU-267", "tutor_a", "DELETE /api/org/members/{accountUid}", new(ObjKind::Member, A), ALLOW, "a plain member of A stays manageable"),
	// CU-244..246 through the named-org route, which runs the same `guard_root_grant`.
	row("CU-268", "root_operator", "POST /api/orgs/{uid}/members", Some(O::RootOrg), ALLOW, "an operator with a fresh auth_at grants root ADMIN").body(B::AdminInvite),
	row("CU-269", "root_operator_stale", "POST /api/orgs/{uid}/members", Some(O::RootOrg), STEPUP, "a root ADMIN grant is a step-up action").body(B::AdminInvite),
	row("CU-270", "root_operator_imp", "POST /api/orgs/{uid}/members", Some(O::RootOrg), IMPOSSIBLE, "an impersonation token has no auth_at to refresh").body(B::AdminInvite),
];

/// What a row's object resolved to.
struct Target {
	name: String,
	/// Substituted into the path's parameter.
	key: String,
	/// What the listing is searched for (the payment, for [`O::Paid`]).
	look_for: String,
	obj: Option<crate::objects::Obj>,
	qr_secret: Option<String>,
	email: Option<String>,
}

fn unique() -> u32 {
	static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
	N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A1 has no default billing party, and an A1 draft bills `Party::OrgDefault`.
async fn a1_party(fx: &Fixture) {
	static DONE: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
	DONE.get_or_init(async || {
		let patch = PartyPatch {
			kind: Some(PartyKind::Company),
			name: Some("A1 Vevo Kft.".into()),
			country: Some("HU".into()),
			tax_number: Patch::Value("11111111242".into()),
			postcode: Patch::Value("1052".into()),
			city: Patch::Value("Budapest".into()),
			street: Patch::Value("Deak ter 3.".into()),
			email: Patch::Value("a1@matrix.invalid".into()),
			is_default: Some(true),
			..Default::default()
		};
		fx.store.create_party(fx.orgs.a1.id, &patch).await.unwrap();
	})
	.await;
}

fn plain(name: String, key: String) -> Target {
	Target { name, look_for: key.clone(), key, obj: None, qr_secret: None, email: None }
}

async fn target(fx: &'static Fixture, o: O, caller: &Subject) -> Target {
	let caller = caller.clone();
	on_rt(async move {
		let from = |obj: crate::objects::Obj| Target {
			name: obj.name.clone(),
			key: obj.key.clone(),
			look_for: obj.key.clone(),
			obj: Some(obj),
			qr_secret: None,
			email: None,
		};
		match o {
			O::Canon(k, t) => from(fx.obj(k, t).clone()),
			O::New(k, t) => {
				if t == A1 {
					a1_party(fx).await;
				}
				from(make(fx, k, t).await)
			}
			O::Child => {
				let n = unique();
				let mail = format!("child-owner-{n}@matrix.invalid");
				let stranger = account(&fx.store, &fx.pwd_hash, &mail).await;
				let name = format!("child-{n}");
				let org =
					fx.store.create_org(OrgKind::Shared, fx.orgs.a.id, &name, stranger.id, None);
				plain("child:Org".into(), org.await.unwrap().uid.into_string())
			}
			O::Cred(who) => {
				let owner = if who == OWN { caller } else { fx.subject(who).clone() };
				let acct = account_of(fx, &owner).await;
				let id = format!("matrix-cred-{}", unique());
				let new = NewWebauthnCredential {
					account_id: acct.id,
					credential_id: id.clone(),
					credential: "{}".into(),
					name: "matrix".into(),
					created_at: Timestamp::now(),
				};
				fx.store.put_webauthn_credential(&new, 100).await.unwrap().unwrap();
				plain(format!("cred({})", owner.name), id)
			}
			O::Ident(who) => {
				let owner = if who == OWN { caller } else { fx.subject(who).clone() };
				let acct = account_of(fx, &owner).await;
				let new = NewOauthIdentity {
					account_id: acct.id,
					provider: "matrix".into(),
					subject: format!("matrix-ident-{}", unique()),
					email: None,
					email_verified: false,
					created_at: Timestamp::now(),
				};
				let row = fx.store.oauth_identity_insert(&new).await.unwrap();
				plain(format!("ident({})", owner.name), row.uid.into_string())
			}
			O::Paid => {
				let inv = make(fx, IssuedInvoice, A).await;
				let id: i64 = sqlx::query_scalar("SELECT id FROM invoices WHERE uid = ?")
					.bind(&inv.key)
					.fetch_one(fx.store.read_pool())
					.await
					.unwrap();
				let pay = fx
					.store
					.create_payment(&NewPayment {
						org_id: inv.org_id,
						kind: "manual".into(),
						provider: Some("stub".into()),
						provider_ref: Some(format!("matrix-paid-{}", unique())),
						request_id: None,
						status: PaymentState::Pending,
						amount: Money(100_000),
						currency: CurrencyCode::huf(),
						ext_ref: None,
						note: None,
						created_by: None,
						invoice_id: Some(id),
					})
					.await
					.unwrap();
				Target { look_for: pay.uid.into_string(), ..from(inv) }
			}
			O::DownloadLink => {
				let code = format!("matrix-link-{}", unique());
				let uid = RefId::generate();
				let new = NewRef {
					uid: uid.clone(),
					code: code.clone(),
					ref_type: "invoice_download".into(),
					org_id: fx.orgs.a.id,
					created_by: None,
					target: None,
					email: None,
					params: json!({}),
					uses_left: None,
					expires_at: None,
				};
				fx.store.ref_insert(&new).await.unwrap();
				Target { look_for: code, ..plain("download link".into(), uid.into_string()) }
			}
			O::InvoiceLink(state) => {
				let inv = make(fx, IssuedInvoice, A).await;
				let uid = InvoiceId::parse(&inv.key).unwrap();
				let invoice = fx.store.invoice_by_uid(None, &uid).await.unwrap().unwrap();
				let sha256 = "ab".repeat(32);
				let file = blob_path(&fx.app.config.data_dir, &sha256).unwrap();
				std::fs::create_dir_all(file.parent().unwrap()).unwrap();
				std::fs::write(&file, b"%PDF-1.7").unwrap();
				let blob = mintworks_core::ids::BlobId::generate();
				let row = mintworks_core::store::Blob {
					id: 0,
					uid: blob.clone(),
					org_id: Some(invoice.org_id),
					owner_ref: None,
					sha256: sha256.clone(),
					mime: "application/pdf".into(),
					size: 8,
					name: None,
					created_by: None,
					created_at: Timestamp(0),
					unref_at: None,
				};
				mintworks_core::store::CoreStore::blob_insert(&*fx.store, &row, i64::MAX)
					.await
					.unwrap()
					.unwrap();
				let doc = InvoiceDocument {
					invoice_id: invoice.id,
					kind: "PDF".into(),
					blob,
					sha256: String::new(),
					bytes: 0,
					template_version: "matrix".into(),
					rendered_at: Timestamp::now(),
				};
				assert!(fx.store.put_invoice_document(&doc, invoice.version).await.unwrap());
				let mut org_id = fx.orgs.a.id;
				if matches!(state, LinkState::Suspended) {
					org_id = fx.orgs.s.id;
					sqlx::query("UPDATE invoices SET org_id = ? WHERE id = ?")
						.bind(org_id)
						.bind(invoice.id)
						.execute(fx.store.write_pool())
						.await
						.unwrap();
				}
				let (code, ref_uid) = (format!("matrix-pdf-{}", unique()), RefId::generate());
				let new = NewRef {
					uid: ref_uid.clone(),
					code: code.clone(),
					ref_type: "invoice_download".into(),
					org_id,
					created_by: None,
					target: Some(inv.key.clone()),
					email: None,
					params: json!({ "sha256": sha256 }),
					uses_left: None,
					expires_at: matches!(state, LinkState::Expired).then_some(Timestamp(1)),
				};
				fx.store.ref_insert(&new).await.unwrap();
				if matches!(state, LinkState::Revoked) {
					let revoked = fx.store.ref_set_status(org_id, &ref_uid, RefStatus::Revoked);
					assert!(revoked.await.unwrap());
				}
				plain("invoice link".into(), code)
			}
			O::Qr => {
				let r = call(&fx.router, req(Method::POST, "/api/auth/qr/init", None, None)).await;
				let b = r.body.unwrap_or_else(|| panic!("qr/init answered {}", r.status));
				let key = b["sessionId"].as_str().unwrap().to_owned();
				let secret = b["secret"].as_str().unwrap().to_owned();
				Target { qr_secret: Some(secret), ..plain("qr".into(), key) }
			}
			O::QrUnknown => plain("qr?".into(), "0".repeat(32)),
			O::RootOrg => plain("root".into(), fx.orgs.root.uid.clone()),
			O::RootAdmin | O::RootMember | O::AdminA => {
				let role = if matches!(o, O::RootMember) { Role::Member } else { Role::Admin };
				let (org, tag) = match o {
					O::AdminA => (fx.orgs.a.id, "a"),
					_ => (fx.orgs.root.id, "root"),
				};
				let mail =
					format!("{tag}-{}-{}@matrix.invalid", role.as_str().to_lowercase(), unique());
				let acct = account(&fx.store, &fx.pwd_hash, &mail).await;
				fx.store.put_membership(org, acct.id, role).await.unwrap();
				fx.store.accept_membership(org, acct.id, Timestamp::now()).await.unwrap();
				let name = format!("{tag} {}", role.as_str());
				Target { email: Some(mail), ..plain(name, acct.uid.into_string()) }
			}
		}
	})
	.await
}

fn fill(path: &str, key: Option<&str>) -> String {
	path.split('/')
		.map(|seg| match key {
			_ if seg == "{lineNo}" => "1",
			_ if seg == "{key}" && path.starts_with(super::levels::SETTINGS) => {
				super::levels::SETTING_KEY
			}
			Some(k) if seg.starts_with('{') => k,
			_ => seg,
		})
		.collect::<Vec<_>>()
		.join("/")
}

/// Every `self_mut` cell the level layer skips must be a curated row, or nothing tests it.
pub async fn self_mut_is_curated() {
	let fx = fixture().await;
	let mut missing = Vec::new();
	for r in routes().iter().filter(|r| r.self_mut) {
		let route = format!("{} {}", r.method, r.path);
		for s in fx.subjects.iter().filter(|s| matches!(caller(r, s), Caller::Skip)) {
			let fresh = format!("fresh({})", s.name);
			let hit = ROWS
				.iter()
				.any(|row| row.route == route && (row.subject == s.name || row.subject == fresh));
			if !hit {
				missing.push(format!("{route} × {}", s.name));
			}
		}
	}
	assert!(missing.is_empty(), "self_mut cells with no curated row:\n  {}", missing.join("\n  "));
}

/// Every row, serially: most of them mutate, and each builds its own subject and object.
pub async fn curated() {
	let fx = fixture().await;
	let specs = routes();
	let mut report = Report::new("curated", ROWS.len());
	for row in ROWS {
		let (method, path) = row.route.split_once(' ').unwrap();
		let method = Method::from_bytes(method.as_bytes()).unwrap();
		let spec = specs
			.iter()
			.find(|r| r.method == method && r.path == path)
			.unwrap_or_else(|| panic!("{}: {} is not in routes()", row.id, row.route));
		let s = match fx.subjects.iter().find(|s| s.name == row.subject) {
			Some(s) => s.clone(),
			None => special(fx, row.subject).await,
		};
		let t = match row.object {
			Some(o) => Some(target(fx, o, &s).await),
			None => None,
		};
		let body = match row.body {
			B::Table => (spec.body)(t.as_ref().and_then(|t| t.obj.as_ref()).unwrap_or(&fx.objs[0])),
			B::Switch(to) => Some(json!({ "orgUid": fx.orgs.of(to).uid })),
			B::RefreshWithAccess => Some(json!({ "refreshToken": fx.subject("member_a").bearer })),
			B::Consent => Some(json!({ "kind": "TOS", "version": "x" })),
			B::AdminInvite => Some(json!({ "email": "m@matrix.invalid", "role": "ADMIN" })),
			B::TargetEmail => Some(json!({ "email": t.as_ref().and_then(|t| t.email.clone()) })),
		};
		let uri = fill(path, t.as_ref().map(|t| t.key.as_str()));
		let bearer = s.bearer.as_deref();
		let mut rq = req(method, &uri, bearer, body);
		if let Some(secret) = t.as_ref().and_then(|t| t.qr_secret.as_deref()) {
			rq.headers_mut().insert("x-qr-secret", HeaderValue::from_str(secret).unwrap());
		}
		let resp = call(&fx.router, rq).await;
		let obj = t.as_ref().map(|t| t.name.as_str());
		let seen = match (&t, row.listed) {
			(Some(t), Some(_)) if resp.status.is_success() => {
				match listed(fx, &uri, bearer, &resp, &t.look_for).await {
					Ok(b) => Some(b),
					Err(e) => {
						report.error(row.route, &e, row.subject, obj);
						continue;
					}
				}
			}
			_ => None,
		};
		let exp = Expect { outcome: row.expect, rule: row.id, listed: row.listed };
		report.check(row.route, row.subject, obj, &exp, &resp, seen);
	}
	report.finish();
	// `.auth("optional")` hands the handler the session when one is present, and a consent-owing
	// session is no session; a key is exempt from consent.
	for (who, actor) in [
		("anon", "public"),
		("owner_a", "user"),
		("no_consent", "public"),
		("key_a_all", "key"),
	] {
		let bearer = fx.subject(who).bearer.as_deref();
		let r = call(&fx.router, req(Method::GET, "/api/app/policy/optional", bearer, None)).await;
		assert_eq!(r.body.unwrap_or_default()["actor"], actor, "{who} on an optional route");
	}
}

// vim: ts=4
