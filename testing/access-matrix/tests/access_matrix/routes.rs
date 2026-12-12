// SPDX-License-Identifier: MPL-2.0
//! Who may call what: one row per mounted method×path of every framework route bundle.
//!
//! **This table is the truth**: a new or changed route, level, scope or step-up edits a row here
//! in the same change. Where the intended policy and the code disagree, the row follows the
//! policy and the oracle reports the mismatch.

use axum::http::Method;
use serde_json::{Value, json};

use crate::fixture::fixture_now;
use crate::objects::{Obj, ObjKind, OrgTag};

/// `api-surface.md` §1.8; step-up is the separate `stepup` modifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
	Public,
	Authenticated,
	OrgMember,
	/// ADMIN/OWNER on the acting org (the token's `org` claim).
	OrgAdmin,
	/// ADMIN/OWNER on the org owning the seller the acting org files under.
	SellerAdmin,
	/// OWNER of the org the route names.
	OrgOwner,
	/// ADMIN/OWNER on the root org.
	Operator,
	/// A declared `app.member_role` on the caller's direct membership in the acting org.
	MemberRole,
	/// A declared `app.account_role` on the caller's account.
	AccountRole,
	/// Gated by a deployment secret, not by a subject; the fixture leaves it unset so every
	/// subject sees 404.
	Secret,
}

pub struct RouteSpec {
	pub method: Method,
	pub path: &'static str,
	pub level: Level,
	pub stepup: bool,
	/// The bundle's `ScopePrefix`; `None` fails every API key closed.
	pub scope: Option<&'static str>,
	pub consent_gated: bool,
	/// The kind whose `Obj::key` fills the path's parameter.
	pub object: Option<ObjKind>,
	/// The kind a listing returns.
	pub lists: Option<ObjKind>,
	/// Mutates the caller itself: run it as a disposable clone.
	pub self_mut: bool,
	pub body: fn(&Obj) -> Option<Value>,
}

// The signature is `RouteSpec::body`'s fn-pointer type.
#[allow(clippy::unnecessary_wraps)]
fn no_body(_: &Obj) -> Option<Value> {
	None
}

#[allow(clippy::unnecessary_wraps)]
fn empty_obj(_: &Obj) -> Option<Value> {
	Some(json!({}))
}

impl RouteSpec {
	fn stepup(mut self) -> Self {
		self.stepup = true;
		self
	}
	fn scope(mut self, s: &'static str) -> Self {
		self.scope = Some(s);
		self
	}
	fn gated(mut self) -> Self {
		self.consent_gated = true;
		self
	}
	fn obj(mut self, k: ObjKind) -> Self {
		self.object = Some(k);
		self
	}
	fn lists(mut self, k: ObjKind) -> Self {
		self.lists = Some(k);
		self
	}
	fn self_mut(mut self) -> Self {
		self.self_mut = true;
		self
	}
	fn body(mut self, f: fn(&Obj) -> Option<Value>) -> Self {
		self.body = f;
		self
	}
}

// Bodies that get past `Json<T>` extraction: a 400 rejection precedes the handler's authz.
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn mint_body(_: &Obj) -> Option<Value> {
	Some(json!({ "name": "matrix", "scopes": ["invoice:read"] }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn rename_body(_: &Obj) -> Option<Value> {
	Some(json!({ "name": "renamed" }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn nav_creds_body(_: &Obj) -> Option<Value> {
	Some(json!({ "login": "l", "techPassword": "p", "signKey": "s", "exchangeKey": "e" }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn nav_ack_body(_: &Obj) -> Option<Value> {
	Some(json!({ "note": "seen" }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn pay_body(_: &Obj) -> Option<Value> {
	Some(json!({ "provider": "stub", "returnUrl": "https://app.invalid/back" }))
}
// `allocate_to` scopes the invoice to the payment's org, so the invoice must come from it.
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn allocation_body(o: &Obj) -> Option<Value> {
	let inv = &fixture_now().obj(ObjKind::IssuedInvoice, o.org).key;
	Some(json!({ "invoiceUid": inv, "amount": { "amount": "1", "currency": "HUF" } }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn manual_payment_body(_: &Obj) -> Option<Value> {
	let fx = fixture_now();
	Some(json!({
		"orgUid": fx.orgs.a.uid,
		"kind": "BANK_TRANSFER",
		"amount": { "amount": "1", "currency": "HUF" },
		"receivedAt": "2026-01-01T00:00:00Z",
	}))
}

/// Names A with A's own OWNER as the target, so an allowed call is a no-op 4xx, not a transfer.
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn transfer_body(_: &Obj) -> Option<Value> {
	let fx = fixture_now();
	Some(json!({ "orgUid": fx.orgs.a.uid, "accountUid": fx.subject("owner_a").account_uid }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn wa_register_body(_: &Obj) -> Option<Value> {
	let response = json!({ "attestationObject": "AA", "clientDataJSON": "AA" });
	let registration =
		json!({ "id": "AA", "rawId": "AA", "type": "public-key", "response": response });
	Some(json!({ "blob": "x", "registration": registration }))
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn service_body(_: &Obj) -> Option<Value> {
	let price = json!({ "amount": "100.00", "currency": "HUF" });
	Some(
		json!({ "code": "X1", "name": "Thing", "unit": "db", "unitPrice": price, "vatCode": "STD27" }),
	)
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn line_body(_: &Obj) -> Option<Value> {
	let price = json!({ "amount": "1", "currency": "HUF" });
	Some(
		json!({ "qty": "1", "description": "x", "unit": "db", "unitPrice": price, "vatCode": "STD27" }),
	)
}
#[allow(clippy::unnecessary_wraps)] // `RouteSpec::body`'s fn-pointer type
fn quote_body(_: &Obj) -> Option<Value> {
	Some(json!({ "offer": fixture_now().obj(ObjKind::Offer, OrgTag::A).key }))
}

fn r(method: Method, path: &'static str, level: Level) -> RouteSpec {
	// Placeholder bodies; the policy layers fill the ones a route needs to get past validation.
	let body = if method == Method::GET || method == Method::DELETE { no_body } else { empty_obj };
	RouteSpec {
		method,
		path,
		level,
		stepup: false,
		scope: None,
		consent_gated: false,
		object: None,
		lists: None,
		self_mut: false,
		body,
	}
}

pub fn routes() -> Vec<RouteSpec> {
	use Level::*;
	use Method as M;
	use ObjKind as K;
	#[allow(unused_mut)]
	let mut v = vec![
		// core health (`into_service`)
		r(M::GET, "/healthz", Public),
		r(M::GET, "/readyz", Public),
		r(M::GET, "/metrics", Secret),
		// auth::public
		r(M::POST, "/api/auth/logout", Public),
		r(M::GET, "/api/pow/challenge", Public),
		r(M::POST, "/api/auth/register", Public),
		r(M::POST, "/api/auth/activate", Public),
		r(M::POST, "/api/auth/tokens/check", Public),
		r(M::POST, "/api/auth/resend-activation", Public),
		r(M::POST, "/api/auth/login", Public),
		r(M::POST, "/api/auth/login/totp", Public),
		r(M::GET, "/api/auth/wa/login/challenge", Public),
		r(M::POST, "/api/auth/wa/login", Public),
		// `levels::skipped` (no object), so drift-only: every outcome is a bodiless 302.
		r(M::GET, "/api/auth/oauth/{provider}/start", Public),
		r(M::GET, "/api/auth/oauth/{provider}/callback", Public),
		r(M::POST, "/api/auth/qr/init", Public),
		r(M::GET, "/api/auth/qr/{sessionId}/status", Public),
		r(M::POST, "/api/auth/refresh", Public),
		r(M::GET, "/api/auth/registration", Public),
		r(M::POST, "/api/auth/password/reset-request", Public),
		r(M::POST, "/api/auth/password/reset", Public),
		r(M::GET, "/api/legal/{kind}", Public).obj(K::Legal),
		// auth::authenticated, consent-exempt
		r(M::GET, "/api/auth/me", Authenticated),
		r(M::POST, "/api/auth/step-up", Authenticated).self_mut(),
		r(M::GET, "/api/consents", Authenticated),
		r(M::POST, "/api/consents", Authenticated).self_mut(),
		r(M::GET, "/api/account/export", Authenticated).stepup(),
		r(M::POST, "/api/account/delete", Authenticated)
			.body(|_| Some(json!({ "confirmEmail": "x@matrix.invalid" })))
			.stepup()
			.self_mut(),
		r(M::DELETE, "/api/orgs/{uid}", OrgOwner).stepup().obj(K::Org).self_mut(),
		r(M::POST, "/api/org/transfer-ownership", OrgOwner)
			.body(transfer_body)
			.stepup()
			.self_mut(),
		r(M::GET, "/api/api-keys", OrgMember).lists(K::ApiKey),
		r(M::GET, "/api/api-keys/scopes", OrgMember),
		r(M::PATCH, "/api/api-keys/{uid}", OrgMember)
			.obj(K::ApiKey)
			.body(rename_body)
			.self_mut(),
		r(M::DELETE, "/api/api-keys/{uid}", OrgMember).obj(K::ApiKey).self_mut(),
		r(M::GET, "/api/auth/wa/credentials", Authenticated),
		r(M::GET, "/api/account/oauth", Authenticated),
		r(M::PATCH, "/api/auth/wa/credentials/{credentialId}", Authenticated)
			.body(rename_body)
			.self_mut(),
		r(M::GET, "/api/auth/qr/{sessionId}/details", Authenticated),
		r(M::POST, "/api/auth/qr/{sessionId}/respond", Authenticated)
			.body(|_| Some(json!({ "approved": false, "matchCode": "00" })))
			.self_mut(),
		// auth::authenticated, consent-gated
		r(M::POST, "/api/auth/password", Authenticated)
			.body(|_| {
				Some(json!({ "currentPassword": "wrong", "newPassword": "Another-Long-Passw0rd!" }))
			})
			.gated()
			.self_mut(),
		r(M::POST, "/api/auth/totp", Authenticated).stepup().gated().self_mut(),
		r(M::DELETE, "/api/auth/totp", Authenticated).stepup().gated().self_mut(),
		r(M::POST, "/api/auth/totp/verify", Authenticated)
			.body(|_| Some(json!({ "code": "000000" })))
			.stepup()
			.gated()
			.self_mut(),
		r(M::POST, "/api/auth/switch-org", Authenticated).gated().self_mut(),
		// The fixture declares no `app.*` account key, so `{key}` answers `E-CORE-SETTING`.
		r(M::GET, "/api/account/settings/{key}", Authenticated).gated(),
		r(M::PUT, "/api/account/settings/{key}", Authenticated).gated().self_mut(),
		r(M::PATCH, "/api/account", Authenticated).gated().self_mut(),
		r(M::GET, "/api/orgs", Authenticated).gated().lists(K::Org),
		r(M::POST, "/api/orgs", Authenticated)
			.body(|_| Some(json!({ "name": "matrix-org" })))
			.gated()
			.self_mut(),
		r(M::GET, "/api/org", OrgMember).gated(),
		r(M::PATCH, "/api/org", OrgAdmin).gated(),
		r(M::GET, "/api/org/members", OrgAdmin).gated().lists(K::Member),
		r(M::POST, "/api/org/members", OrgAdmin)
			.body(|_| Some(json!({ "email": "m@matrix.invalid", "role": "MEMBER" })))
			.gated(),
		r(M::DELETE, "/api/org/members", OrgAdmin)
			.body(|_| Some(json!({ "email": "m@matrix.invalid" })))
			.gated(),
		// ADMIN on the named org, not the acting one (`Auth::admin_on`): the oracle special-cases it.
		r(M::POST, "/api/orgs/{uid}/members", OrgAdmin)
			.body(|_| Some(json!({ "email": "m@matrix.invalid", "role": "MEMBER" })))
			.gated()
			.obj(K::Org),
		r(M::GET, "/api/org/invites", OrgAdmin).gated().lists(K::Invite),
		r(M::POST, "/api/org/invites/{code}/accept", Authenticated)
			.gated()
			.obj(K::Invite)
			.self_mut(),
		// "per `auth.invite_by`": the default is encoded; the oracle owns the setting.
		r(M::POST, "/api/auth/signup-refs", OrgAdmin).gated(),
		r(M::PATCH, "/api/org/members/{accountUid}", OrgAdmin)
			.body(|_| Some(json!({ "role": "MEMBER" })))
			.gated()
			.obj(K::Member),
		r(M::DELETE, "/api/org/members/{accountUid}", OrgAdmin).gated().obj(K::Member),
		r(M::DELETE, "/api/consents/{kind}", Authenticated)
			.gated()
			.obj(K::Legal)
			.self_mut(),
		r(M::POST, "/api/api-keys", OrgMember).stepup().gated().body(mint_body),
		r(M::POST, "/api/auth/wa/register/challenge", Authenticated)
			.stepup()
			.gated()
			.self_mut(),
		r(M::POST, "/api/auth/wa/register", Authenticated)
			.body(wa_register_body)
			.stepup()
			.gated()
			.self_mut(),
		r(M::DELETE, "/api/auth/wa/credentials/{credentialId}", Authenticated)
			.stepup()
			.gated()
			.self_mut(),
		// `levels::skipped` (no object): curated rows carry every cell.
		r(M::POST, "/api/account/oauth/{provider}/connect", Authenticated)
			.stepup()
			.gated()
			.self_mut(),
		r(M::DELETE, "/api/account/oauth/{uid}", Authenticated)
			.stepup()
			.gated()
			.self_mut(),
		// auth::operator (not consent-gated)
		r(M::POST, "/api/admin/accounts/{uid}/status", Operator)
			.body(|_| Some(json!({ "status": "SUSPENDED" })))
			.stepup()
			.obj(K::Account),
		r(M::POST, "/api/admin/accounts/{uid}/revoke", Operator)
			.stepup()
			.obj(K::Account),
		r(M::GET, "/api/admin/settings", Operator),
		// `{key}` is a setting name, filled by `levels::path` and `curated::fill`.
		r(M::GET, "/api/admin/settings/{key}", Operator),
		r(M::PUT, "/api/admin/settings/{key}", Operator)
			.body(|_| Some(json!({ "value": 7 })))
			.stepup(),
		// invoice::org_read
		r(M::GET, "/api/currencies", Authenticated).scope("invoice").gated(),
		r(M::GET, "/api/seller", OrgMember).scope("invoice").gated(),
		r(M::GET, "/api/services", OrgMember).scope("invoice").gated().lists(K::Service),
		r(M::GET, "/api/services/{uid}", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::Service),
		r(M::GET, "/api/billing-parties", OrgMember)
			.scope("invoice")
			.gated()
			.lists(K::Party),
		r(M::GET, "/api/billing-parties/{uid}", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::Party),
		r(M::GET, "/api/invoices", OrgMember)
			.scope("invoice")
			.gated()
			.lists(K::DraftInvoice),
		r(M::GET, "/api/invoices/{uid}", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::GET, "/api/invoices/{uid}/pdf", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		// invoice::operator (unscoped)
		r(M::GET, "/api/admin/invoices", Operator).gated().lists(K::DraftInvoice),
		r(M::GET, "/api/admin/invoices/{uid}", Operator).gated().obj(K::DraftInvoice),
		r(M::GET, "/api/admin/invoices/{uid}/pdf", Operator)
			.gated()
			.obj(K::IssuedInvoice),
		r(M::GET, "/api/invoices/{uid}/plan", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::POST, "/api/invoices/preview", SellerAdmin)
			.body(|o| Some(json!({ "uid": o.key })))
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::GET, "/api/seller/series", OrgMember).scope("invoice").gated(),
		r(M::GET, "/api/seller/currencies", OrgMember).scope("invoice").gated(),
		r(M::GET, "/api/invoices/tax-limits", OrgMember).scope("invoice").gated(),
		// invoice::org_parties
		r(M::POST, "/api/billing-parties", OrgMember)
			.body(|_| Some(json!({ "kind": "C", "name": "Acme Kft", "country": "HU" })))
			.scope("invoice")
			.gated(),
		r(M::PATCH, "/api/billing-parties/{uid}", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::Party),
		r(M::DELETE, "/api/billing-parties/{uid}", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::Party),
		// Admin on the acting org; empty `rows` keeps the mutate probe a no-op.
		r(M::POST, "/api/billing-parties/bulk", OrgAdmin)
			.body(|_| Some(json!({ "rows": [] })))
			.scope("invoice")
			.gated(),
		// A path id with no object: `levels::skipped`, so drift-only. Any member; 204 when invalid.
		r(M::GET, "/api/invoices/lookup/vies/{euVatId}", OrgMember)
			.scope("invoice")
			.gated(),
		// invoice::org_invoices
		r(M::POST, "/api/invoices", SellerAdmin).scope("invoice").gated(),
		r(M::PATCH, "/api/invoices/{uid}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::DELETE, "/api/invoices/{uid}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::POST, "/api/invoices/{uid}/lines", SellerAdmin)
			.body(line_body)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::PATCH, "/api/invoices/{uid}/lines/{lineNo}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::DELETE, "/api/invoices/{uid}/lines/{lineNo}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		r(M::POST, "/api/invoices/{uid}/issue", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::DraftInvoice),
		// invoice::org_services
		r(M::POST, "/api/services", SellerAdmin)
			.body(service_body)
			.scope("invoice")
			.gated(),
		r(M::POST, "/api/services/bulk", OrgAdmin)
			.body(|_| Some(json!({ "rows": [] })))
			.scope("invoice")
			.gated(),
		r(M::PATCH, "/api/services/{uid}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::Service),
		r(M::DELETE, "/api/services/{uid}", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::Service),
		// invoice::org_mail
		r(M::POST, "/api/invoices/{uid}/send", SellerAdmin)
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		r(M::PUT, "/api/invoices/{uid}/mail-optout", SellerAdmin)
			.body(|_| Some(json!({ "on": true })))
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		r(M::GET, "/api/invoices/{uid}/mails", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		// The seller's intro: read through the seller's org, written by its admin.
		r(M::GET, "/api/invoices/mail/intro", OrgMember).scope("invoice").gated(),
		r(M::PUT, "/api/invoices/mail/intro", SellerAdmin)
			.body(|_| {
				Some(json!({
					"invoice": { "hu": "", "en": "" },
					"storno": { "hu": "", "en": "" },
				}))
			})
			.scope("invoice")
			.gated(),
		// invoice::org_manage. The fixture's issued invoice is live and unfiled, so storno and
		// correct answer 409 `E-INV-STORNO-BLOCKED` past authz (Allow) and never mutate it.
		r(M::POST, "/api/invoices/{uid}/storno", SellerAdmin)
			.stepup()
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/invoices/{uid}/correct", SellerAdmin)
			.body(|_| Some(json!({ "reason": "x" })))
			.stepup()
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		// billing::org_manage. A future `paidOn` is 400 past authz (Allow) and leaves the shared
		// invoice unpaid; no step-up.
		r(M::POST, "/api/payments/manual", SellerAdmin)
			.body(|o| Some(json!({ "invoiceUid": o.key, "paidOn": "2999-01-01" })))
			.scope("billing")
			.gated()
			.obj(K::IssuedInvoice),
		r(M::GET, "/api/invoices/{uid}/timeline", OrgMember)
			.scope("invoice")
			.gated()
			.obj(K::IssuedInvoice),
		r(M::GET, "/api/invoices/counts", OrgMember).scope("invoice").gated(),
		// invoice::org_seller (unscoped)
		r(M::POST, "/api/seller", OrgAdmin).gated(),
		r(M::PUT, "/api/seller", SellerAdmin).gated(),
		// The doc's "owner of the seller's own org": OrgOwner, named by the seller rather than the path.
		r(M::PUT, "/api/seller/closed", OrgOwner)
			.body(|_| Some(json!({ "closed": false })))
			.stepup()
			.gated(),
		r(M::PUT, "/api/seller/payment-days", SellerAdmin).gated(),
		r(M::PUT, "/api/seller/currencies/{code}", SellerAdmin)
			.body(|_| Some(json!({ "convert": true })))
			.gated(),
		r(M::POST, "/api/seller/series", SellerAdmin)
			.body(|_| Some(json!({ "code": "M" })))
			.gated(),
		r(M::PATCH, "/api/seller/series/{code}", SellerAdmin).gated(),
		r(M::DELETE, "/api/seller/series/{code}", SellerAdmin).gated(),
		// Admin on the acting org before the body is read: an admin's JSON body is 400 (Allow).
		r(M::POST, "/api/seller/logo", OrgAdmin).gated(),
		r(M::GET, "/api/seller/logo/{uid}", OrgMember).gated().obj(K::SellerLogo),
		// nav::org_credentials (unscoped)
		r(M::GET, "/api/nav/credentials", SellerAdmin).gated(),
		// nav::lookup, scoped `invoice` like VIES: Admin on the seller's org; `levels::skipped`
		// (no object), so drift-only.
		r(M::GET, "/api/invoices/lookup/taxpayer/{taxNo}", SellerAdmin)
			.scope("invoice")
			.gated(),
		// No stored credentials in the fixture: the admin gets past the gate to 409.
		r(M::POST, "/api/nav/credentials/test", SellerAdmin).stepup().gated(),
		// invoice::public — the ref code is the credential, so no subject gets past a bad
		// one (`levels::path` sends the invoice's uid, which is no code): 404 for all.
		r(M::GET, "/api/public/invoices/{code}/pdf", Secret)
			.scope("invoice")
			.obj(K::IssuedInvoice),
		r(M::PUT, "/api/nav/credentials", SellerAdmin)
			.stepup()
			.gated()
			.body(nav_creds_body),
		// Owner of the seller's own org, like `PUT /api/seller/closed`.
		r(M::PUT, "/api/nav/live", OrgOwner).stepup().gated(),
		r(M::POST, "/api/invoices/{uid}/nav/retry", SellerAdmin)
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/invoices/{uid}/nav/confirm-ours", SellerAdmin)
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/invoices/{uid}/nav/acknowledge", SellerAdmin)
			.stepup()
			.gated()
			.obj(K::IssuedInvoice)
			.body(nav_ack_body),
		// nav::operator (unscoped)
		r(M::GET, "/api/admin/nav-submissions", Operator).gated(),
		r(M::GET, "/api/admin/nav-submissions/{uid}/archives", Operator)
			.gated()
			.obj(K::Filing),
		r(M::POST, "/api/admin/nav-submissions/{uid}/submit", Operator)
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/admin/nav-submissions/{uid}/cancel", Operator)
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/admin/nav-submissions/{uid}/resolve", Operator)
			.body(|_| Some(json!({ "note": "matrix" })))
			.stepup()
			.gated()
			.obj(K::Filing),
		// Unfiled, so past the gates these answer 409, which `classify` reads as Allow.
		r(M::POST, "/api/admin/nav-submissions/{uid}/attach", Operator)
			.body(|_| Some(json!({ "transactionId": "MATRIX" })))
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/admin/nav-submissions/{uid}/confirm-not-filed", Operator)
			.body(|_| Some(json!({ "note": "matrix" })))
			.stepup()
			.gated()
			.obj(K::IssuedInvoice),
		r(M::POST, "/api/admin/nav-sellers/{uid}/release-hold", Operator)
			.stepup()
			.gated()
			.obj(K::Seller),
		// billing::public / org / operator (unscoped)
		r(M::POST, "/api/webhook/{provider}", Public).scope("billing").obj(K::Provider),
		r(M::POST, "/api/invoices/{uid}/pay", OrgMember)
			.scope("billing")
			.gated()
			.obj(K::IssuedInvoice)
			.body(pay_body),
		r(M::GET, "/api/invoices/{uid}/payments", OrgMember)
			.scope("billing")
			.gated()
			.obj(K::IssuedInvoice)
			.lists(K::Payment),
		r(M::GET, "/api/payments", OrgMember).scope("billing").gated().lists(K::Payment),
		r(M::GET, "/api/payments/{uid}", OrgMember)
			.scope("billing")
			.gated()
			.obj(K::Payment),
		r(M::GET, "/api/payment-providers", Authenticated).scope("billing").gated(),
		r(M::GET, "/api/admin/payments", Operator).gated().lists(K::Payment),
		r(M::POST, "/api/admin/invoices/{uid}/refresh", Operator)
			.gated()
			.obj(K::DraftInvoice),
		r(M::POST, "/api/admin/payments", Operator)
			.stepup()
			.gated()
			.body(manual_payment_body),
		r(M::POST, "/api/admin/payments/{uid}/allocations", Operator)
			.stepup()
			.gated()
			.obj(K::Payment)
			.body(allocation_body),
		r(M::POST, "/api/admin/payments/{uid}/refund", Operator)
			.stepup()
			.gated()
			.obj(K::Payment),
		// pdf::routes (not consent-gated)
		r(M::GET, "/api/documents/{uid}", OrgMember).scope("pdf").obj(K::Document),
		r(M::GET, "/api/documents/{uid}/pdf", OrgMember).scope("pdf").obj(K::Document),
		// core::refs
		r(M::GET, "/api/refs/{code}", Public).obj(K::Ref),
		r(M::POST, "/api/refs", OrgAdmin)
			.body(|_| Some(json!({ "type": "promo" })))
			.scope("refs")
			.gated(),
		r(M::GET, "/api/refs", OrgAdmin).scope("refs").gated().lists(K::Ref),
		// The segment is `{code}` only because axum allows one name per segment; these take the uid.
		r(M::DELETE, "/api/refs/{code}", OrgAdmin).scope("refs").gated().obj(K::RefUid),
		r(M::POST, "/api/refs/{code}/reactivate", OrgAdmin)
			.scope("refs")
			.gated()
			.obj(K::RefUid),
		// entitle::routes
		r(M::GET, "/api/entitlements", OrgMember).scope("entitlements").gated(),
		r(M::GET, "/api/admin/orgs/{uid}/grants", Operator).gated().obj(K::Org),
		r(M::POST, "/api/admin/orgs/{uid}/grants", Operator)
			.body(|_| Some(json!({ "key": "x", "amount": 1 })))
			.gated()
			.obj(K::Org),
		// plans::routes
		r(M::GET, "/api/plans/offers", Public).lists(K::Offer),
		r(M::POST, "/api/plans/quote", OrgAdmin).body(quote_body).scope("plans").gated(),
		r(M::POST, "/api/plans/checkout", OrgAdmin)
			.body(|_| Some(json!({ "quoteToken": "x", "payMethod": "CARD" })))
			.scope("plans")
			.gated(),
		r(M::GET, "/api/plans/subscriptions", OrgMember)
			.scope("plans")
			.gated()
			.lists(K::Subscription),
		r(M::POST, "/api/plans/subscriptions/{uid}/cancel", OrgAdmin)
			.scope("plans")
			.gated()
			.obj(K::Subscription),
		r(M::POST, "/api/plans/subscriptions/{uid}/resume", OrgAdmin)
			.scope("plans")
			.gated()
			.obj(K::Subscription),
		r(M::POST, "/api/plans/subscriptions/{uid}/activate", OrgAdmin)
			.scope("plans")
			.gated()
			.obj(K::Subscription),
		r(M::POST, "/api/plans/subscriptions/{uid}/cancel-change", OrgAdmin)
			.scope("plans")
			.gated()
			.obj(K::Subscription),
		r(M::GET, "/api/admin/subscriptions", Operator).gated().lists(K::Subscription),
		// Step-up only with `immediate`; the default body carries none.
		r(M::POST, "/api/admin/subscriptions/{uid}/cancel", Operator)
			.body(|_| Some(json!({ "immediate": false })))
			.gated()
			.obj(K::Subscription),
		r(M::POST, "/api/admin/offers/{code}/reprice", Operator)
			.body(|_| Some(json!({ "currency": "HUF", "amount": "1000.00" })))
			.stepup()
			.gated()
			.obj(K::Offer),
		// The Rune route-policy methods, one route each (`fixture::SCRIPT`). Unscoped: no `.scope`.
		r(M::GET, "/api/app/policy/none", Public),
		// Optional is Public to the oracle: an unusable credential is treated as absent.
		r(M::GET, "/api/app/policy/optional", Public),
		r(M::GET, "/api/app/policy/required", Authenticated).gated(),
		r(M::GET, "/api/app/policy/org-admin", OrgAdmin).gated(),
		r(M::GET, "/api/app/policy/member-role", MemberRole).gated(),
		r(M::GET, "/api/app/policy/account-role", AccountRole).gated(),
		r(M::GET, "/api/app/policy/operator", Operator).gated(),
		r(M::POST, "/api/app/policy/step-up", Authenticated).stepup().gated(),
	];
	#[cfg(feature = "ai")]
	v.extend([
		r(M::GET, "/api/agent/runs/{uid}/events", OrgMember)
			.scope("agent")
			.gated()
			.obj(K::Run),
		r(M::POST, "/api/agent/runs/{uid}/cancel", OrgMember)
			.scope("agent")
			.gated()
			.obj(K::Run),
	]);
	v
}

// vim: ts=4
