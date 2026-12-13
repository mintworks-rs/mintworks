// SPDX-License-Identifier: MPL-2.0
//! `Auth` — the service handle a consumer application creates accounts, orgs and sessions
//! through.
//!
//! It exists because the **Rust service API is the framework's interface** and the routes are
//! opt-in adapters over it: a consumer registers an account or invites a member from its own
//! code, or from a job, without constructing an axum request.
//!
//! Every method takes `&Ctx` first and derives its permission from `ctx.actor`, never from
//! which middleware the request passed.
//!
//! ## Where the line runs
//!
//! The handle owns **validation, authorization, transaction boundaries and audit**. The
//! route bundle owns **transport**: parsing the body, minting cookies, and
//! rendering a [`LoginOutcome`] as either a `200` body or the `401` second-factor challenge.
//!
//! **Rate limiting is not here.** It is three middleware tiers plus the per-route
//! `route_layer` exceptions in [`crate::routes`] (`mintworks_core::ratelimit`), so a consumer
//! calling these methods from its own Rust is not throttled — it already holds the database.
//!
//! One thing that looks like a gate does live on the handle rather than in the handler,
//! because it is a decision and not parsing:
//!
//! * **Proof of work.** [`Auth::register`] and [`Auth::login`] take an optional
//!   [`pow::Proof`] and decide themselves whether one is required — on `login` that decision
//!   reads the IP-keyed [`mintworks_core::ratelimit::AUTH_FAILED`] bucket the auth middleware
//!   charges on a 401. It escalates, it never denies, which is why it is not a limit.
//!   A proof is demanded only of a caller that came off a socket
//!   (`ctx.ip.is_some()`), on the same reasoning
//!   [`mintworks_core::auth_mw::require_stepup`] uses to exempt `Actor::System` (never
//!   `Actor::Public`, which is what an unauthenticated route carries): the application's
//!   own code already holds the database, and admission control against it buys nothing.
//!
//! ## The whole HTTP surface goes through here
//!
//! Every route in [`crate::routes`] is a body-and-a-call over one method on this handle, so a
//! consumer can switch orgs, change a member's role, enrol TOTP or a passkey, mint an API key,
//! or change a password from Rust.
//!
//! One consequence of taking the org from `ctx.org_id` rather than the token's `org`
//! claim: `auth_mw::verify` resolves that field through the accepted-membership join, so a
//! caller whose membership is gone arrives with no org instead of one this handle then
//! refuses. `active_membership` still answers `E-AUTH-ORG` for the race between the two
//! reads; a token minted before the removal simply carries no org into the next call.

use std::sync::Arc;

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use mintworks_core::app::App;
use mintworks_core::auth_mw::{
	require_framework, require_member_role_on, require_operator, require_role,
};
use mintworks_core::ctx::{Actor, Ctx};
use mintworks_core::hooks::{emit, run};
use mintworks_core::prelude::*;
use mintworks_core::refs::{CreateRef, Ref, Refs};
use mintworks_core::settings::{
	Scope, SettingType, SettingValue, raw_value, read_scoped, write_scoped,
};
use mintworks_email::SendEmail;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::account::{AccountDetail, AccountDetailOrg, AccountPatch, HandleBody};
use crate::consent::ConsentBody;
use crate::ids::OauthIdentityId;
use crate::org::{
	AccountRoles, InviteCodeOpts, MemberBody, MemberRoles, OrgDetail, OrgPatch, OrgPeer,
	OrgSummary, SwitchResponse,
};
use crate::stepup::StepUpResponse;
use crate::store::{
	Account, AccountStatus, ApiKey, AuthStore, LegalDoc, LegalKind, NewAccount, NewApiKey,
	NewConsent, NewLegalDoc, NewOauthIdentity, NewWebauthnCredential, Org, OrgFact, OrgKind,
	OrgStatus, Role, WebauthnCredential,
};
use crate::token::Tokens;
use crate::token_check::{TokenCheck, TokenPurpose};
use crate::webauthn::{self, PasskeyView};
use crate::{
	activate, apikey, consent, gdpr, login, oauth, pow, qr, register, reset, routes, token, totp,
};
use webauthn_rs::prelude::PublicKeyCredential;

/// What [`Auth::invite_account_role`] did: granted the role to an existing account, or mailed
/// a `role_invite` to an unregistered address.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InviteOutcome {
	Granted,
	Invited,
}

/// What [`Auth::org_by_slug`] reveals: no more than a public landing page would.
#[derive(Debug, serde::Serialize)]
pub struct OrgPublic {
	pub uid: OrgId,
	pub name: String,
	pub slug: String,
}

/// What [`Auth::register`] takes. `user_agent` is transport evidence copied onto the consent rows
/// beside `ctx.ip`; both are stored because a consent record has to be defensible years later.
///
/// **No password field.** It is chosen at activation — see the `register` module doc.
#[derive(Clone, Debug, Default)]
pub struct Registration {
	pub email: String,
	pub name: Option<String>,
	pub locale: Option<String>,
	pub consents: Vec<register::ConsentInput>,
	pub user_agent: Option<String>,
	/// Required of a caller that came off a socket; see the module doc.
	pub pow: Option<pow::Proof>,
	/// A ref code, resolved here and redeemed at activation. An unknown one is dropped silently.
	pub ref_code: Option<String>,
}

/// What [`Auth::login`] takes.
#[derive(Clone, Debug)]
pub struct Credentials {
	pub email: String,
	pub password: String,
	/// Required once the caller's address has spent `settings['auth.pow_after_failures']`
	/// tokens from the `auth.failed` bucket — which escalates rather than denying, so an
	/// attacker cannot lock an account out by parking on it.
	pub pow: Option<pow::Proof>,
}

/// Which second factor a caller presented. Private: the choice is the service's, and both
/// public entry points take the two as separate `Option<&str>` arguments.
enum Factor<'a> {
	Totp(&'a str),
	Recovery(&'a str),
}

/// The two ways a correct password ends.
#[derive(Debug)]
pub enum LoginOutcome {
	/// Signed in. The route bundle renders this with [`token::respond`].
	Signed(Box<Tokens>),
	/// The account has a confirmed second factor, rendered as a `401 E-AUTH-TOTP-REQUIRED`.
	///
	/// The ticket is present on the login path, where `POST /api/auth/login/totp` spends it,
	/// and `None` on the reset path, where the caller re-submits the mailed reset token with
	/// `code` or `recoveryCode` — no ticket is redeemable there.
	TotpRequired { totp_token: Option<String> },
}

/// What [`Auth::record_consent`] takes.
#[derive(Clone, Debug)]
pub struct ConsentGrant {
	pub kind: LegalKind,
	/// Must be the version currently in force: an account cannot consent to superseded text.
	pub version: String,
	/// The `sha256` of the [`consent::LegalBody`] actually presented. **Required**, and
	/// checked against the row being recorded: one version can exist in several locales, so
	/// the version alone let a `hu` account that read the English text store the Hungarian
	/// row's hash — evidence about wording the user never saw, which is exactly what the
	/// version check exists to prevent. `Option` only so that omitting it answers
	/// `E-CORE-VALIDATION`; see [`Auth::record_consent`].
	pub doc_sha256: Option<String>,
	/// The org the consent is given on behalf of, if any. The caller must be an accepted
	/// member of it.
	pub org_uid: Option<String>,
	pub user_agent: Option<String>,
}

/// What [`Auth::erase_account`] answers with. Erasure is anonymization — see [`crate::gdpr`].
#[derive(Clone, Debug)]
pub struct Erasure {
	pub status: AccountStatus,
	pub anonymized_at: Timestamp,
	pub retained_until: String,
	pub retained_because: String,
}

/// The locale an account starts in when the caller names none — an invitee has no
/// per-org locale column to read, and changes it on first login — and the one a public
/// legal-document reader gets.
// A constant, not a setting. Give it a `SETTINGS` key when a deployment needs a
// different default.
pub(crate) const DEFAULT_LOCALE: &str = "en";

/// Bound for an account or org name, matching `mintworks-invoice`'s `MAX_PARTY_NAME` reasoning:
/// text that is displayed everywhere needs a ceiling somewhere.
pub(crate) const MAX_NAME_CHARS: usize = 200;

/// The member-listing ceiling. `AuthStore::members` had no `LIMIT` at all, and an org admin
/// grows the table by inviting; a cursor belongs here only once a real org needs a second
/// page.
pub const MAX_MEMBERS: i64 = 500;

/// [`Auth::my_orgs`]'s ceiling; past it the call is `E-AUTH-TOO-MANY`, never truncated.
pub const MAX_MY_ORGS: i64 = 1000;

/// [`Auth::member_uids`]'s ceiling: a school of [`MAX_MEMBERS`]-sized classes, ten deep.
pub const MAX_MEMBER_UIDS: i64 = 5000;

/// [`Auth::accounts_with_role`]'s ceiling; past it the call is `E-AUTH-TOO-MANY`.
pub const MAX_ROLE_HOLDERS: i64 = 5000;

/// [`Auth::handles`]'s ceiling on the uids asked for; past it the call is `E-AUTH-TOO-MANY`.
pub const MAX_HANDLES: usize = 500;

/// Required, trimmed, and bounded in **characters** — a Hungarian name is multi-byte, and
/// `len()` would refuse a legal one.
///
/// Without one, axum's 2 MB body limit is the only ceiling: an org admin could `PATCH
/// /api/org` a 2 MB name that every member's login, `GET /api/auth/me` and `GET /api/orgs`
/// then carries — one caller amplifying onto everyone else's responses.
pub(crate) fn bounded(what: &str, s: &str, max: usize) -> ClResult<()> {
	// Here rather than per call site: `{{name}}` renders through `no_escape` in the `.txt.hbs`
	// templates, so a `\n` in any name-like field injects lines into a text/plain mail.
	if s.chars().any(char::is_control) {
		return Err(Error::validation(format!("{what} contains a control character")));
	}
	match s.trim().chars().count() {
		0 => Err(Error::validation(format!("{what} is required"))),
		n if n > max => Err(Error::validation(format!("{what} is too long"))),
		_ => Ok(()),
	}
}

/// As [`bounded`], but a document body legitimately contains line breaks. Tab, CR and LF stay
/// legal; every other control character does not — `body` reaches no `no_escape` template, but
/// the C0 range has no business in stored evidence text.
pub(crate) fn bounded_multiline(what: &str, s: &str, max: usize) -> ClResult<()> {
	if s.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) {
		return Err(Error::validation(format!("{what} contains a control character")));
	}
	match s.trim().chars().count() {
		0 => Err(Error::validation(format!("{what} is required"))),
		n if n > max => Err(Error::validation(format!("{what} is too long"))),
		_ => Ok(()),
	}
}

/// The `GET /api/org` shape, shared by the read and the patch.
fn org_detail(org: &Org, role: Role) -> OrgDetail {
	OrgDetail {
		uid: org.uid.as_str().to_owned(),
		kind: org.kind,
		name: org.name.clone(),
		status: org.status,
		billing_currency: org.billing_currency.clone(),
		slug: org.slug.clone(),
		role,
		created_at: org.created_at,
	}
}

/// The one `E-AUTH-FORBIDDEN` for "this caller has no business with this org". Deliberately
/// the same prose whether the membership is missing or the org is another one's: the answer
/// must not say which.
pub(crate) fn forbidden() -> Error {
	Error::coded(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN", "no access to this org")
}

/// A root-org membership always inherits, whoever grants it: `guard_root_grant` already demands
/// an operator, and `org_role`/`is_root_admin` must read the row the same way.
pub(crate) async fn root_inherits(app: &App, org_id: i64) -> ClResult<bool> {
	Ok(org_id == app.store.root_org_id().await?)
}

/// A role name no `app.member_role` (or, for an account role, `app.account_role`) declared.
fn unknown_app_role() -> Error {
	Error::coded(StatusCode::BAD_REQUEST, "E-AUTH-APP-ROLE", "unknown app role")
}

/// `OWNER` moves only through [`Auth::transfer_ownership`], never through an app role.
fn owner_app_role() -> Error {
	Error::coded(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN", "the owner's role cannot be changed")
}

/// The caller's account, once `key` is an `app.*` key of `Scope::Account` (and, for a `write`,
/// declared `user_writable`). An unknown or framework key is `E-CORE-SETTING`, never
/// `E-CORE-NOTFOUND`: there is nothing to hide about a key name.
fn own_setting(app: &App, ctx: &Ctx, key: &str, write: bool) -> ClResult<(SettingType, i64)> {
	let def = app.settings.registry().definition(key)?;
	if !key.starts_with("app.") || def.scope != Scope::Account {
		return Err(Error::Setting(format!("'{key}' is not an account setting")));
	}
	if write && !def.user_writable {
		return Err(Error::coded(
			StatusCode::FORBIDDEN,
			"E-AUTH-FORBIDDEN",
			"this setting is not user-writable",
		));
	}
	let account = ctx.actor.account_id().ok_or_else(|| {
		Error::coded(StatusCode::FORBIDDEN, "E-AUTH-FORBIDDEN", "no account to read for")
	})?;
	Ok((def.ty, account))
}

/// First statement of every self-service write an operator must not make for the account it
/// impersonates — before any lookup, so no validation answer leaks ahead of the refusal.
fn refuse_impersonation(ctx: &Ctx) -> ClResult<()> {
	if ctx.impersonated {
		return Err(Error::coded(
			StatusCode::FORBIDDEN,
			"E-AUTH-FORBIDDEN",
			"not while impersonating",
		));
	}
	Ok(())
}

/// Concurrent [`Auth::export_account`] dumps. Two, leaving three of the adapter's five reader
/// connections for everything else.
///
/// ponytail: a process-wide constant assuming that five. If the reader count ever becomes
/// configurable, size this from it — or move the permit into the adapter, which knows it.
static EXPORTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// [`Auth::account_views`] answers at most this many uids per call.
pub const MAX_ACCOUNT_VIEWS: usize = 500;

/// [`Auth::me_view`]'s answer.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeView {
	pub uid: AccountId,
	pub email: String,
	pub lang: String,
	pub display_name: Option<String>,
	pub handle: Option<String>,
	pub app_roles: Vec<String>,
	pub created_at: i64,
}

/// What [`Auth::identity_by_uid`] / [`Auth::identity_by_id`] answer.
#[derive(Debug, Clone)]
pub struct AccountIdentity {
	pub id: i64,
	pub uid: AccountId,
	pub email: String,
	pub locale: String,
}

impl AccountIdentity {
	fn of(a: Account) -> Self {
		Self { id: a.id, uid: a.uid, email: a.email, locale: a.locale }
	}
}

/// One row of [`Auth::account_views`]; `email` only for a caller entitled to it.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
	pub uid: AccountId,
	pub display_name: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub email: Option<String>,
}

#[derive(Clone)]
pub struct Auth {
	app: App,
	store: Arc<dyn AuthStore>,
}

impl Auth {
	/// `E-CORE-INTERNAL` when the application registered no `Arc<dyn AuthStore>`.
	pub fn from_app(app: &App) -> ClResult<Self> {
		Ok(Self { app: app.clone(), store: routes::store(app)? })
	}

	fn store(&self) -> Arc<dyn AuthStore> {
		Arc::clone(&self.store)
	}

	/// The account this call acts as. `Actor::System` has none, which is why every method
	/// below that speaks for a person refuses it rather than guessing.
	async fn actor_account(&self, ctx: &Ctx) -> ClResult<Account> {
		let id = ctx.actor.account_id().ok_or_else(|| {
			Error::coded(
				StatusCode::UNAUTHORIZED,
				"E-AUTH-TOKEN",
				"this call has to be made as a signed-in account",
			)
		})?;
		// Deliberately no `login::ensure_usable`: a consumer creating an org from Rust acts
		// for a still-`PENDING` account. A method that must not serve one says so itself.
		self.store().account_by_id(id).await?.ok_or_else(forbidden)
	}

	/// `ctx.org_id` resolved to the row, plus the caller's re-read role in it.
	///
	/// The role comes from `memberships`, never from the token's `rol` claim, and the org has to
	/// be `ACTIVE`: [`Auth::switch_org`] refuses to enter a suspended org, and without this a
	/// caller already inside one keeps every route.
	async fn active_of(&self, ctx: &Ctx) -> ClResult<(Account, Org, Role)> {
		let account = self.actor_account(ctx).await?;
		let org = self.active_org(ctx).await?;
		// The *effective* role — a membership on this org or on any ancestor of it — which is
		// why this is not `accepted_membership_role`, which sees only a direct row.
		let role = self.app.store.org_role(account.id, org.id).await?.ok_or(Error::NotFound)?;
		Ok((account, org, role))
	}

	/// `ctx.org_id` resolved to the row, which has to be `ACTIVE` — [`Auth::active_of`] without
	/// the caller, which is all an `Actor::System` ctx (`sys::in_org`) has.
	async fn active_org(&self, ctx: &Ctx) -> ClResult<Org> {
		// The *subject* is the org, so one the caller cannot see reads as absent, never as
		// forbidden. Lacking the role in an org is the different case.
		let org = self.store().org_by_id(ctx.org()?).await?.ok_or(Error::NotFound)?;
		if org.status != OrgStatus::Active {
			return Err(Error::coded(
				StatusCode::FORBIDDEN,
				"E-AUTH-SUSPENDED",
				"this org is suspended",
			));
		}
		Ok(org)
	}

	/// The `org-admin` level: [`Auth::active_of`] and `memberships.role IN ('OWNER','ADMIN')`,
	/// read from the database on every call. That is the second of the two mitigations standing
	/// in for the session table this design does not have.
	///
	/// The role is the **effective** one, so a membership inherited from an ancestor passes;
	/// [`Auth::owner_of`] deliberately does not inherit.
	async fn admin_of(&self, ctx: &Ctx) -> ClResult<(Account, Org, Role)> {
		let out = self.active_of(ctx).await?;
		if out.2 < Role::Admin {
			return Err(forbidden());
		}
		Ok(out)
	}

	/// The explicit-org counterpart of [`Auth::admin_of`]: `org_uid` resolved, with the caller's
	/// **effective** `ADMIN` on it. An org the caller is no member of reads as absent, never as
	/// forbidden; lacking the rank is `E-AUTH-FORBIDDEN`.
	pub(crate) async fn admin_on(&self, ctx: &Ctx, org_uid: &OrgId) -> ClResult<Org> {
		self.member_on(ctx, org_uid, Role::Admin).await
	}

	/// [`Auth::admin_on`] at any rank: `E-CORE-NOTFOUND` for an unknown org, the role error for
	/// a non-member or a lesser rank, and `E-AUTH-SUSPENDED` only after the membership check, so
	/// a stranger cannot tell a suspended org from any other. `org_role` counts no membership on
	/// a suspended org, so only a `System` ctx, which skips that check, sees `E-AUTH-SUSPENDED`.
	pub async fn member_on(&self, ctx: &Ctx, org_uid: &OrgId, min: Role) -> ClResult<Org> {
		let org = self.store().org_by_uid(org_uid).await?.ok_or(Error::NotFound)?;
		require_member_role_on(&self.app, ctx, org.id, min).await?;
		if org.status != OrgStatus::Active {
			return Err(Error::coded(
				StatusCode::FORBIDDEN,
				"E-AUTH-SUSPENDED",
				"this org is suspended",
			));
		}
		Ok(org)
	}

	/// The caller's *active* org, with the **effective** role — a membership on this org or on
	/// any ancestor of it.
	///
	/// Not `token::pick_org`, which picks a *default* — the sole active organisation, else
	/// the personal org. A step-up would then hand someone working in organisation B a
	/// token scoped to their personal org, and the destructive operation step-up was
	/// gating would run against the wrong org.
	///
	/// A `ctx.org_id` the account is no longer a member of fails rather than falling back:
	/// silently substituting another org is the same hole from the other side. Reachable
	/// only as a race — `auth_mw::verify` resolves `org_id` through the same accepted
	/// membership — which is exactly why it is an error and not a silent `None`.
	async fn active_membership(&self, ctx: &Ctx) -> ClResult<Option<(OrgId, Role)>> {
		let Some(id) = ctx.org_id else {
			return Ok(None);
		};
		let org = self.store().org_by_id(id).await?.ok_or_else(forbidden)?;
		// The effective role, not a direct membership row's: a direct `MEMBER` who inherits
		// `OWNER` would otherwise report `MEMBER` here while `GET /api/org` says `OWNER`. A
		// direct-but-unaccepted row cannot occur — `ctx.org_id` is only ever an accepted org.
		let account_id = ctx.actor.account_id().ok_or_else(forbidden)?;
		let role = self.app.store.org_role(account_id, org.id).await?.ok_or_else(|| {
			Error::coded(
				StatusCode::FORBIDDEN,
				"E-AUTH-ORG",
				"no longer a member of the active org",
			)
		})?;
		Ok(Some((org.uid, role)))
	}

	/// A proof of work, demanded only of a caller that came off a socket. See the module doc.
	async fn require_pow(
		&self,
		ctx: &Ctx,
		scope: &str,
		proof: Option<&pow::Proof>,
	) -> ClResult<()> {
		if ctx.ip.is_none() {
			return Ok(());
		}
		let proof = proof.ok_or_else(|| Error::Pow("proof of work required".into()))?;
		pow::verify(&self.app, scope, proof).await
	}

	/// How many auth failures the caller's address has accrued, as `auth_mw` counts them on
	/// every 401 it or a public handler answers. Read, never spent: this handle charges no
	/// bucket at all.
	///
	/// A call with no `ctx.ip` never came off a socket, so there is no bucket and the gate
	/// does not fire — the same fail-open `ratelimit::default_mw` takes, for the same reason.
	fn auth_failures(&self, ctx: &Ctx) -> i64 {
		match ctx.ip {
			Some(ip) => {
				let key = mintworks_core::ratelimit::bucket_key(ip);
				self.app.limits.consumed(mintworks_core::ratelimit::AUTH_FAILED, &key)
			}
			None => 0,
		}
	}

	// ------------------------------------------------------------ accounts

	/// Create an account, its personal org and the owning membership in one transaction,
	/// record the consents, and queue the activation mail.
	///
	/// **No password.** The account is created with `pwd_hash = NULL` and the password is set
	/// at activation — see the `register` module doc for why, and for the timing property that
	/// change gives up.
	///
	/// **Answers the same way whether or not the address is already registered.** Both paths queue
	/// an activation mail for a still-`PENDING` account, and nothing about the return value
	/// distinguishes them — which is why it returns `()` and not the new uid.
	///
	/// # Errors
	/// `403 E-AUTH-CLOSED` under `auth.registration = closed`, `403 E-AUTH-INVITE-REQUIRED`
	/// under `invite`, when no ref is given or the given one is unknown, spent or of a type the
	/// mode does not admit. An addressed ref does not restrict the registering email, except a
	/// usable `role_invite`: `403 E-AUTH-INVITE-EMAIL` for any other address, as it carries a privilege.
	pub async fn register(&self, ctx: &Ctx, req: &Registration) -> ClResult<()> {
		let mode = Self::registration_mode(&self.app).await?;
		// First, before the proof of work: with signups closed there is nothing to spend that
		// work on. A refusal here says nothing about a code, because none was given.
		let ref_code = req.ref_code.as_deref().map(str::trim).filter(|c| !c.is_empty());
		if ref_code.is_none()
			&& let Some(e) = activate::refusal(&mode)
		{
			return Err(e);
		}
		self.require_pow(ctx, "register", req.pow.as_ref()).await?;

		let email = req.email.trim().to_lowercase();
		register::validate(&email)?;
		// Registration is the one body that sets both `accounts.name` and `orgs.name`.
		if let Some(name) = &req.name {
			bounded("name", name, MAX_NAME_CHARS)?;
		}
		let locale = req.locale.clone().unwrap_or_else(|| DEFAULT_LOCALE.to_owned());
		// The locale is interpolated into an email-template path
		// (`mintworks_email::template::load`) and `Path::join` resolves `..`. `accounts.locale` has
		// no CHECK, so this is the gate.
		if !register::is_locale(&locale) {
			return Err(Error::validation("unsupported locale"));
		}
		let store = self.store();

		// Consent is checked before the account exists, so a client holding a superseded
		// document version cannot register at all.
		let docs =
			register::check_consents(&self.app, store.as_ref(), &req.consents, &locale).await?;

		let new = NewAccount {
			org_name: req.name.clone().unwrap_or_else(|| register::local_part(&email)),
			email: email.clone(),
			// Set at activation, by whoever proves they read the mail. Every `PENDING`
			// account has a NULL hash, self-registered and invited alike.
			pwd_hash: None,
			name: req.name.clone(),
			locale,
		};

		// Built before the insert and written *inside* its transaction, so the account and
		// its consents commit or fail together. `account_id` is filled in by the store.
		let consents = new_consents(ctx, &docs, req.user_agent.as_deref());

		// Open mode drops an unknown code silently; the others refuse it here, before any
		// account exists, so a bogus code never leaves a PENDING account behind.
		let pending_ref = register::registration_ref(&self.app, &mode, ref_code, &email).await?;
		match store.create_account(&new, &consents).await {
			Ok((account, _personal_org)) => {
				if let Some(ref_id) = pending_ref {
					store.set_pending_ref(account.id, ref_id).await?;
				}
				// `as_user` because a public route's `Ctx` is `System` and `export_account`
				// selects on `account_id`. Ignored on failure: `register` must answer the
				// same way whether or not the address is already registered.
				mintworks_core::audit::log(
					&self.app.store,
					&ctx.clone().as_user(account.id),
					"account",
					Some(account.uid.as_str()),
					"REGISTERED",
					None,
				)
				.await;
				// Outside the transaction: holding the one writer connection for an email
				// stalls every other write. Non-fatal — a 500 would hide a created account.
				if let Err(e) = register::send_activation(&self.app, &account).await {
					tracing::error!(
						error = %e,
						account = account.uid.as_str(),
						"could not queue the activation mail; the account needs a resend"
					);
				}
			}
			Err(Error::Conflict(_)) => {
				// Timing parity only: the same UPDATE, matching no row (`-1`); never write here.
				if let Some(ref_id) = pending_ref {
					store.set_pending_ref(-1, ref_id).await?;
				}
				// Swallowed like the branch above, and for the reason that branch names: the
				// two must fail identically, or the status code answers the question this
				// route refuses to. The address is deliberately not logged.
				if let Err(e) =
					register::already_registered(&self.app, store.as_ref(), &email).await
				{
					tracing::error!(error = %e, "could not queue the already-registered notice");
				}
			}
			Err(e) => return Err(e),
		}
		Ok(())
	}

	/// Whether a signed token would open, without spending it. Every failure to open is
	/// `401 E-AUTH-TOKEN`. `activate` also judges the pending ref as activation would
	/// (`403 E-AUTH-INVITE-REQUIRED`, `410 E-AUTH-INVITE-EXPIRED`); `reset` applies the reset's
	/// status gate and says whether a TOTP code will be asked for — the reset route tells the
	/// token holder that anyway.
	pub async fn check_token(
		&self,
		_ctx: &Ctx,
		purpose: TokenPurpose,
		token: &str,
	) -> ClResult<TokenCheck> {
		let store = self.store();
		match purpose {
			TokenPurpose::Activate => {
				let account = activate::open(&self.app, store.as_ref(), token).await?;
				let (open, pending) =
					activate::pending_admitted(&self.app, store.as_ref(), &account).await?;
				if !open {
					match pending {
						None => return Err(activate::invite_required()),
						Some(r) if !r.is_redeemable(Timestamp::now()) => {
							return Err(activate::invite_expired());
						}
						Some(_) => {}
					}
				}
				Ok(TokenCheck::default())
			}
			TokenPurpose::Reset => {
				let account = reset::open(&self.app, store.as_ref(), token).await?;
				login::ensure_usable(&account)?;
				let totp = login::has_confirmed_totp(store.as_ref(), &account).await?;
				Ok(TokenCheck { totp_required: Some(totp) })
			}
		}
	}

	/// Spend an activation token: `PENDING` -> `ACTIVE`, `activated_at` stamped, welcome mail
	/// queued, and a fresh token pair so the user lands signed in.
	///
	/// The ref registered with is judged and redeemed here (`activate::redeem`); emits
	/// `AccountActivated` and, for an `org_invite`, `MembershipAccepted`.
	pub async fn activate(
		&self,
		ctx: &Ctx,
		token: &str,
		password: Option<String>,
	) -> ClResult<Tokens> {
		let done = activate::redeem(&self.app, token, password).await?;
		self.announce_activated(ctx, &done).await;
		self.issue_tokens(&done.account).await
	}

	/// The `ACTIVATED` audit row and the `AccountActivated` / `MembershipAccepted` events for an
	/// [`activate::activate_pending`] that succeeded.
	async fn announce_activated(&self, ctx: &Ctx, done: &activate::Activated) {
		let account = &done.account;
		// The same gap `login_totp` had: activation establishes an identity and mints a
		// session, so it belongs in the subject's own history — `export_account`'s `auditLog`
		// dump selects on `account_id`, and a public route's `Ctx` is `System`.
		mintworks_core::audit::log(
			&self.app.store,
			&ctx.clone().as_user(account.id),
			"account",
			Some(account.uid.as_str()),
			"ACTIVATED",
			None,
		)
		.await;
		emit(
			&self.app,
			crate::events::AccountActivated {
				account: account.uid.clone(),
				org: done.personal.clone(),
				ref_uid: done.ref_uid.clone(),
			},
		);
		if let Some(org) = done.joined.clone() {
			emit(
				&self.app,
				crate::events::MembershipAccepted { org, account: account.uid.clone() },
			);
		}
	}

	/// `auth.registration`.
	pub(crate) async fn registration_mode(app: &App) -> ClResult<String> {
		app.settings.text("auth.registration").await
	}

	/// The `auth.registration` mode (`open` | `invite` | `closed`). Public: a signup page reads it
	/// signed out to know whether to offer its form without a ref.
	pub async fn registration_mode_for(&self, _ctx: &Ctx) -> ClResult<String> {
		Self::registration_mode(&self.app).await
	}

	/// Verify a password and, unless a confirmed second factor intervenes, mint a session.
	///
	/// One bucket is charged here: `login.email`, the per-account half, **after** the
	/// proof-of-work gate. `login.ip` is charged by the route layer before the body is even
	/// parsed, and the `auth.failed` bucket the proof-of-work gate reads is charged by
	/// `auth_mw::optional_auth` on the 401 this method's failures become.
	pub async fn login(&self, ctx: &Ctx, req: &Credentials) -> ClResult<LoginOutcome> {
		let email = req.email.trim().to_lowercase();

		// **The PoW decision must not read per-account state**: off `accounts.failed_logins` it
		// was an enumeration oracle, and reading it at all restores one. The signal is the
		// caller's own address — `auth_mw::optional_auth` charges `AUTH_FAILED` on every 401.
		let mut pow_done = false;
		if self.auth_failures(ctx) >= self.app.settings.int("auth.pow_after_failures").await? {
			// `Error::Pow` is 400, the registered status for `E-CORE-POW`; the hand-rolled 403
			// here was the only place that code answered anything else.
			self.require_pow(ctx, "login", req.pow.as_ref()).await?;
			pow_done = true;
		}

		// **Counts but never denies**: a bucket keyed on a caller-supplied address is a lockout
		// dial the moment it can answer 429, so exhaustion escalates to proof-of-work instead.
		// After the gate, not before — charging first drained a victim's budget for free.
		if self.app.limits.check(&self.app.settings, "login.email", &email).await.is_err()
			&& !pow_done
		{
			self.require_pow(ctx, "login", req.pow.as_ref()).await?;
		}

		let store = self.store();
		let account = store.account_by_email(&email).await?;

		let Some(account) = account else {
			// Spend the same argon2id pass **and the same writer round-trip** as the real path;
			// the hash alone did not equalize them. `NO_ACCOUNT` matches no row.
			register::hash_password(req.password.clone()).await?;
			login::record_failure(store.as_ref(), login::NO_ACCOUNT).await?;
			return Err(login::bad_credentials());
		};

		if !login::verify_password(account.pwd_hash.clone(), req.password.clone()).await? {
			login::record_failure(store.as_ref(), account.id).await?;
			return Err(login::bad_credentials());
		}

		// After the verify and **paying the same side effect**: answering early confirmed a
		// correct password to an unauthenticated guesser. Only `SUSPENDED` reaches here —
		// `PENDING`/`ANONYMIZED` have `pwd_hash = NULL`.
		if login::ensure_usable(&account).is_err() {
			login::record_failure(store.as_ref(), account.id).await?;
			return Err(login::bad_credentials());
		}

		self.finish_login(ctx, &account, "password").await
	}

	/// The end of every login once a first factor is verified: a confirmed TOTP hands out a
	/// ticket, never a token pair; otherwise the session is minted and audited as `LOGIN`
	/// with `{"via": via}` (`"password"`, or the OAuth provider's name).
	///
	/// Private for the reason [`Self::issue_tokens`] is `pub(crate)`: it verifies nothing.
	async fn finish_login(
		&self,
		ctx: &Ctx,
		account: &Account,
		via: &str,
	) -> ClResult<LoginOutcome> {
		let store = self.store();
		if let Some(totp_token) = login::totp_ticket(&self.app, store.as_ref(), account).await? {
			return Ok(LoginOutcome::TotpRequired { totp_token: Some(totp_token) });
		}

		store.record_login_success(account.id, Timestamp::now()).await?;

		// Successes only: `accounts.failed_logins` already counts failures, and auditing those
		// would swamp the table with what a credential-stuffing run generates. `as_user` because
		// a public route's `Ctx` is `System`, whose `account_id()` is NULL.
		mintworks_core::audit::log(
			&self.app.store,
			&ctx.clone().as_user(account.id),
			"account",
			Some(account.uid.as_str()),
			"LOGIN",
			Some(json!({ "via": via })),
		)
		.await;
		Ok(LoginOutcome::Signed(Box::new(self.issue_tokens(account).await?)))
	}

	/// Begins an OAuth flow: the provider's authorize URL and the state `Set-Cookie` value.
	/// `next` is reduced to a same-origin path, a `ref` over 128 bytes is dropped, and so is an
	/// unsupported locale. `signup` is what a new account is created with (consents, locale, ref).
	pub async fn oauth_start(
		&self,
		ctx: &Ctx,
		provider: &str,
		signup: oauth::Signup,
		next: Option<String>,
		mode: oauth::Mode,
	) -> ClResult<(String, String)> {
		oauth::oauth_start(&self.app, ctx, provider, signup, next, mode).await
	}

	/// Completes a flow from its callback's `code`/`state` and the state cookie: the identity
	/// and what the cookie carried.
	pub async fn oauth_exchange(
		&self,
		ctx: &Ctx,
		provider: &str,
		code: &str,
		state: &str,
		cookie: &str,
	) -> ClResult<(oauth::ExternalIdentity, oauth::Carried)> {
		oauth::oauth_exchange(&self.app, ctx, provider, code, state, cookie).await
	}

	/// The caller's linked OAuth identities, oldest first.
	pub async fn oauth_identities(&self, ctx: &Ctx) -> ClResult<Vec<oauth::IdentityView>> {
		oauth::oauth_identities(&self.app, ctx).await
	}

	/// Starts a link-mode flow for the caller (step-up first): the authorize URL and the state
	/// `Set-Cookie`.
	///
	/// # Errors
	/// The step-up refusals, then `404 E-AUTH-OAUTH-PROVIDER`.
	pub async fn oauth_connect(
		&self,
		ctx: &Ctx,
		provider: &str,
		next: Option<String>,
	) -> ClResult<(String, String)> {
		oauth::oauth_connect(&self.app, ctx, provider, next).await
	}

	/// Unlinks one of the caller's identities unless it is the account's last way to sign in.
	/// Another account's uid is `E-CORE-NOTFOUND`.
	pub async fn oauth_unlink(&self, ctx: &Ctx, uid: &OauthIdentityId) -> ClResult<()> {
		oauth::oauth_unlink(&self.app, ctx, uid).await
	}

	/// Sign in with an identity an OAuth provider vouched for ([`Auth::oauth_exchange`]).
	///
	/// A known identity signs its account in. Otherwise a verified email links the identity to
	/// the account holding that address (refused for a provider without `auto_link`), or
	/// registers a new one under `auth.registration` with the carried ref, consents and locale —
	/// no password and no activation mail, because the provider verified the address; without
	/// every required consent no account is made. A `PENDING` account is activated on the way
	/// through, exactly as a token activation would — but an unknown identity adopts one only
	/// when it has no password or passkey. TOTP still applies.
	///
	/// `pub(crate)`: a caller holding an `ExternalIdentity` it built itself would mint a session
	/// for any email.
	///
	/// # Errors
	/// `403 E-AUTH-OAUTH-UNVERIFIED` for an unknown identity without a verified email,
	/// `409 E-AUTH-OAUTH-LINK-REQUIRED` for one whose provider may not auto-link an existing
	/// account, `409 E-AUTH-OAUTH-LINKED`, `403 E-AUTH-CONSENT-REQUIRED` for a new account without
	/// the required consents, the `auth.registration` refusals, and `ensure_usable`'s.
	pub(crate) async fn oauth_login(
		&self,
		ctx: &Ctx,
		ident: oauth::ExternalIdentity,
		carried: oauth::Carried,
	) -> ClResult<LoginOutcome> {
		if let oauth::Mode::Link(_) = carried.mode {
			return Err(Error::internal("oauth: link mode is not supported"));
		}
		let store = self.store();
		let provider = oauth::find(&self.app, &ident.provider);
		let (account, identity_id) = if let Some(found) =
			store.oauth_identity_by_subject(&ident.provider, &ident.subject).await?
		{
			let account = store.account_by_id(found.account_id).await?.ok_or(Error::NotFound)?;
			(account, found.id)
		} else {
			// Never auto-link or register on an address the provider did not verify.
			let email = match &ident.email {
				Some(e) if ident.email_verified => e.to_lowercase(),
				_ => return Err(oauth::unverified()),
			};
			let auto_link = provider.is_none_or(|p| p.auto_link);
			let account = match store.account_by_email(&email).await? {
				Some(_) if !auto_link => return Err(oauth::link_required()),
				// Before the insert, so a suspended account gains no identity.
				Some(a) if a.status != AccountStatus::Pending => {
					login::ensure_usable(&a)?;
					a
				}
				Some(a) => {
					// A password or passkey on a PENDING account was set by whoever registered the
					// address, not proven by this provider: adopting it would hand them the account.
					if a.pwd_hash.is_some() || !store.webauthn_for_account(a.id).await?.is_empty() {
						login::ensure_usable(&a)?;
					}
					a
				}
				None => self.oauth_register(ctx, &email, &carried, &ident).await?,
			};
			let linked = store
				.oauth_identity_insert(&NewOauthIdentity {
					account_id: account.id,
					provider: ident.provider.clone(),
					subject: ident.subject.clone(),
					email: ident.email.clone(),
					email_verified: ident.email_verified,
					created_at: Timestamp::now(),
				})
				.await?;
			(account, linked.id)
		};
		// Also for a known identity: one linked to a `PENDING` account whose activation was
		// refused last time retries the activation instead of answering `E-AUTH-PENDING`.
		let account = if account.status == AccountStatus::Pending {
			let done = activate::activate_pending(&self.app, store.as_ref(), account, None).await?;
			self.announce_activated(ctx, &done).await;
			done.account
		} else {
			login::ensure_usable(&account)?;
			account
		};
		store.oauth_identity_touch(identity_id, Timestamp::now()).await?;
		self.finish_login(ctx, &account, &ident.provider).await
	}

	/// A new `PENDING` account for a verified OAuth email, holding the admitted ref and the
	/// carried consents, in the carried locale.
	async fn oauth_register(
		&self,
		ctx: &Ctx,
		email: &str,
		carried: &oauth::Carried,
		ident: &oauth::ExternalIdentity,
	) -> ClResult<Account> {
		register::validate(email)?;
		let mode = Self::registration_mode(&self.app).await?;
		let locale = carried.locale.clone().unwrap_or_else(|| DEFAULT_LOCALE.to_owned());
		let store = self.store();
		// Before anything is written, as in `register`: no account, ref or audit row without them.
		let docs =
			register::check_consents(&self.app, store.as_ref(), &carried.consents, &locale).await?;
		let ref_code = carried.ref_code.as_deref();
		let pending_ref = register::registration_ref(&self.app, &mode, ref_code, email).await?;
		let new = NewAccount {
			email: email.to_owned(),
			pwd_hash: None,
			name: None,
			locale,
			org_name: register::local_part(email),
		};
		let consents = new_consents(ctx, &docs, None);
		let (account, _personal_org) = store.create_account(&new, &consents).await?;
		if let Some(ref_id) = pending_ref {
			store.set_pending_ref(account.id, ref_id).await?;
		}
		mintworks_core::audit::log(
			&self.app.store,
			&ctx.clone().as_user(account.id),
			"account",
			Some(account.uid.as_str()),
			"REGISTERED",
			Some(json!({ "via": ident.provider })),
		)
		.await;
		Ok(account)
	}

	/// A fresh access/refresh pair with `auth_at = now`, plus the login body.
	///
	/// `pub(crate)` and `Ctx`-free on purpose: it mints a session with immediate step-up
	/// authority over `DELETE /api/auth/totp` and `POST /api/account/delete` and verifies
	/// nothing, so **the caller must already have verified a credential** — `activate` and
	/// `login` have. It is not an authorized service method, and a consumer minting a session
	/// from an identity it established its own way wants one of those, with its own audit row.
	pub(crate) async fn issue_tokens(&self, account: &Account) -> ClResult<Tokens> {
		token::issue(&self.app, account, Some(Timestamp::now().0)).await
	}

	// ------------------------------------------------------------ account views

	/// The acting account as a script sees it: identity, profile and app roles. The `acc_` uid is
	/// the app's identity key, never the internal id, which a core-DB restore can renumber.
	///
	/// # Errors
	/// `E-AUTH-TOKEN` for an actor with no account (`System`).
	pub async fn me_view(&self, ctx: &Ctx) -> ClResult<MeView> {
		let a = self.actor_account(ctx).await?;
		let app_roles = self.store().account_roles(&a.uid).await?;
		Ok(MeView {
			uid: a.uid,
			email: a.email,
			lang: a.locale,
			display_name: a.name,
			handle: a.handle,
			app_roles,
			created_at: a.created_at.0,
		})
	}

	/// The given accounts' public view. Unknown uids and, outside `Operator`/`System`, accounts
	/// with no accepted membership in `ctx.org_id` are dropped alike; `email` is filled only for
	/// `Operator`, `System` and an org Admin/Owner, as [`Self::members`] is admin-only.
	///
	/// # Errors
	/// `E-CORE-VALIDATION` past [`MAX_ACCOUNT_VIEWS`] uids; no org on a member ctx.
	pub async fn account_views(&self, ctx: &Ctx, uids: &[AccountId]) -> ClResult<Vec<AccountView>> {
		if uids.len() > MAX_ACCOUNT_VIEWS {
			return Err(Error::validation(format!(
				"at most {MAX_ACCOUNT_VIEWS} accounts per call"
			)));
		}
		let store = self.store();
		let mut rows = store.accounts_by_uid(uids).await?;
		let mut show_email = true;
		if !matches!(ctx.actor, Actor::Operator { .. } | Actor::System { .. }) || ctx.is_escalated()
		{
			let org = ctx.org()?;
			show_email = match ctx.actor.account_id() {
				Some(me) => matches!(
					store.accepted_membership_role(org, me).await?,
					Some(Role::Admin | Role::Owner)
				),
				None => false,
			};
			// One lookup per row, at most MAX_ACCOUNT_VIEWS; batch it in the store if it shows up.
			let mut kept = Vec::with_capacity(rows.len());
			for a in rows {
				if store.accepted_membership_role(org, a.id).await?.is_some() {
					kept.push(a);
				}
			}
			rows = kept;
		}
		Ok(rows
			.into_iter()
			.map(|a| AccountView {
				uid: a.uid,
				display_name: a.name,
				email: show_email.then_some(a.email),
			})
			.collect())
	}

	/// The uids of the active orgs, minus the root org, for a job that works for each
	/// org. Framework only (`require_framework`), so a request cannot enumerate orgs.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` for any other actor.
	pub async fn active_org_uids(&self, ctx: &Ctx) -> ClResult<Vec<OrgId>> {
		require_framework(ctx)?;
		self.store().active_org_uids().await
	}

	/// Runs `f` once per org with a fresh `Ctx::system(source)` moved into it: every
	/// [`Self::active_org_uids`] org, or the uids in `only` (an unknown or suspended one skipped).
	/// An org's error is collected with its uid and never stops the loop. Framework only.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` for any other actor; a store read failing.
	pub async fn each_org<F, Fut>(
		&self,
		ctx: &Ctx,
		source: &'static str,
		only: Option<Vec<OrgId>>,
		mut f: F,
	) -> ClResult<Vec<(OrgId, Error)>>
	where
		F: FnMut(Ctx) -> Fut,
		Fut: std::future::Future<Output = ClResult<()>>,
	{
		let uids = match only {
			Some(uids) => {
				require_framework(ctx)?;
				uids
			}
			None => self.active_org_uids(ctx).await?,
		};
		let mut failed = Vec::new();
		for uid in uids {
			let Some(org) = self.store().org_by_uid(&uid).await? else { continue };
			if org.status != OrgStatus::Active {
				continue;
			}
			if let Err(e) = f(Ctx::system(source).with_org(org.id)).await {
				failed.push((uid, e));
			}
		}
		Ok(failed)
	}

	/// The account behind an `acc_` uid; `None` for an unknown one. No authorization: for a
	/// trusted caller translating ids or addressing a mail (the address is used, not returned).
	///
	/// # Errors
	/// Propagates the store read.
	pub async fn identity_by_uid(
		&self,
		_ctx: &Ctx,
		uid: &AccountId,
	) -> ClResult<Option<AccountIdentity>> {
		Ok(self.store().account_by_uid(uid).await?.map(AccountIdentity::of))
	}

	/// [`Self::identity_by_uid`] by internal id, for a crate keyed by it (the spend ledger, refs).
	///
	/// # Errors
	/// Propagates the store read.
	pub async fn identity_by_id(&self, _ctx: &Ctx, id: i64) -> ClResult<Option<AccountIdentity>> {
		Ok(self.store().account_by_id(id).await?.map(AccountIdentity::of))
	}

	/// The internal id behind an `org_` uid; `None` for an unknown one. No authorization, as
	/// [`Self::identity_by_uid`].
	///
	/// # Errors
	/// Propagates the store read.
	pub async fn org_id_of(&self, _ctx: &Ctx, uid: &OrgId) -> ClResult<Option<i64>> {
		Ok(self.store().org_by_uid(uid).await?.map(|o| o.id))
	}

	/// A live activation token for the account registered under `email` — a test harness's
	/// stand-in for reading the activation mail. Framework only: the token signs the account in.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` for any other actor; `E-CORE-NOTFOUND` for an unknown address.
	pub async fn activation_token_for(&self, ctx: &Ctx, email: &str) -> ClResult<String> {
		require_framework(ctx)?;
		let account = self.store().account_by_email(email).await?.ok_or(Error::NotFound)?;
		activate::mint(&self.app, &account).await
	}

	// ------------------------------------------------------------ orgs

	/// Every org the account belongs to, with its role in each.
	pub async fn list_orgs(&self, ctx: &Ctx) -> ClResult<Vec<OrgSummary>> {
		let account = self.actor_account(ctx).await?;
		Ok(self
			.store()
			.orgs_for_account(account.id)
			.await?
			.into_iter()
			.map(|t| OrgSummary {
				uid: t.uid.into_string(),
				kind: t.kind,
				name: t.name,
				status: t.status,
				role: t.role,
				app_role: t.app_role,
			})
			.collect())
	}

	/// The caller's membership facts: direct accepted memberships plus every org below one it
	/// administers, with the effective rank — `AuthStore::my_orgs`, capped at [`MAX_MY_ORGS`].
	pub async fn my_orgs(&self, ctx: &Ctx) -> ClResult<Vec<OrgFact>> {
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let mut facts = store.my_orgs(account.id, MAX_MY_ORGS).await?;
		// A key reaches exactly the org it was minted for, as `auth_mw::member_role_on`.
		if matches!(ctx.actor, Actor::Key { .. }) {
			let bound = ctx.org_id.ok_or(Error::NotFound)?;
			let org = store.org_by_id(bound).await?.ok_or(Error::NotFound)?;
			facts.retain(|f| f.uid == org.uid);
		}
		Ok(facts)
	}

	/// The members of every org the caller administers effectively, `ROOT` aside —
	/// `AuthStore::member_uids`, capped at [`MAX_MEMBER_UIDS`].
	pub async fn member_uids(
		&self,
		ctx: &Ctx,
		app_role: Option<&str>,
		min_rank: Option<Role>,
	) -> ClResult<Vec<AccountId>> {
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		if matches!(ctx.actor, Actor::Key { .. }) {
			let bound = ctx.org_id.ok_or(Error::NotFound)?;
			require_member_role_on(&self.app, ctx, bound, Role::Admin).await?;
			let mut uids =
				store.member_uids(account.id, app_role, min_rank, MAX_MEMBER_UIDS).await?;
			let members: std::collections::HashSet<AccountId> = store
				.members(bound, MAX_MEMBERS)
				.await?
				.into_iter()
				.map(|m| m.account_uid)
				.collect();
			uids.retain(|u| members.contains(u));
			return Ok(uids);
		}
		store.member_uids(account.id, app_role, min_rank, MAX_MEMBER_UIDS).await
	}

	/// Enter `org_uid` and mint a new pair scoped to it. `auth_at` and `ses` are carried over,
	/// so switching can neither extend a session past `auth.session_max_seconds` nor
	/// manufacture step-up.
	pub async fn switch_org(&self, ctx: &Ctx, org_uid: &str) -> ClResult<SwitchResponse> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let uid = OrgId::parse(org_uid)?;

		// Eligibility is the *effective* role — a membership on the org or on any ancestor of
		// it — read from the database, not from the list the client last saw. `NotFound`, not
		// `forbidden`: this route takes an arbitrary `org_` uid in its body, so a 403 would
		// confirm another org's row exists.
		let resolved = self.app.store.org_membership_role(account.id, uid.as_str()).await?;
		if resolved.is_none() {
			// The ancestor walk anchors on `status = 'ACTIVE'`, so a suspended org misses it
			// whatever the caller holds. Re-ask without that filter, or a member of a suspended
			// org gets `E-CORE-NOTFOUND` where they used to get `E-AUTH-SUSPENDED`.
			let full = store.org_by_uid(&uid).await?.ok_or(Error::NotFound)?;
			if full.status != OrgStatus::Active {
				if store.accepted_membership_role(full.id, account.id).await?.is_some() {
					return Err(Error::coded(
						StatusCode::FORBIDDEN,
						"E-AUTH-SUSPENDED",
						"this org is suspended",
					));
				}
				return Err(Error::NotFound);
			}
		}
		let Some((org_id, role)) = resolved else {
			return Err(Error::NotFound);
		};
		let full = store.org_by_id(org_id).await?.ok_or(Error::NotFound)?;

		let (access, refresh) = token::mint_pair(
			&self.app,
			&account,
			Some((&full.uid, role)),
			ctx.auth_at,
			ctx.ses,
			None,
		)
		.await?;
		// Names which org a later privileged row was performed in.
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"org",
			Some(full.uid.as_str()),
			"ORG_SWITCHED",
			None,
		)
		.await;
		Ok(SwitchResponse {
			access_token: access,
			refresh_token: refresh,
			expires_in: token::ACCESS_TTL_SECONDS,
		})
	}

	/// The active org in full, with the caller's role in it.
	/// `Actor::System` has no membership and outranks every member, so it reads as `OWNER`.
	pub async fn org(&self, ctx: &Ctx) -> ClResult<OrgDetail> {
		if matches!(ctx.actor, Actor::System { .. }) {
			return Ok(org_detail(&self.active_org(ctx).await?, Role::Owner));
		}
		let (_account, org, role) = self.active_of(ctx).await?;
		Ok(org_detail(&org, role))
	}

	/// The `ACTIVE` `SHARED` org holding `slug`, for any caller including an anonymous one.
	/// Personal, root, suspended and invalid slugs are all `None`, never an error.
	/// Anonymous: a public route exposing it should carry a tight tier (`.tier(..)`, like
	/// `refs.preview`'s 30/min/ip); otherwise only `ratelimit.default` bounds slug enumeration.
	pub async fn org_by_slug(&self, _ctx: &Ctx, slug: &str) -> ClResult<Option<OrgPublic>> {
		let Ok(slug) = mintworks_core::refs::validate_slug(slug) else {
			return Ok(None);
		};
		let org = self.store().org_by_slug(&slug).await?;
		Ok(org
			.filter(|o| o.status == OrgStatus::Active && o.kind == OrgKind::Shared)
			.map(|o| OrgPublic { uid: o.uid, name: o.name, slug }))
	}

	/// Rename the active org or change its billing currency — org-admin.
	/// `billing_currency: Patch::Null` clears the column, which is how an org falls back to
	/// `settings['currency.base']`. `status` is operator-only and deliberately not patchable.
	pub async fn update_org(&self, ctx: &Ctx, patch: &OrgPatch) -> ClResult<OrgDetail> {
		let (_account, org, role) = self.admin_of(ctx).await?;
		let store = self.store();

		let name = match patch.name.as_deref().map(str::trim) {
			Some("") => return Err(Error::validation("an org needs a name")),
			Some(n) => {
				bounded("name", n, MAX_NAME_CHARS)?;
				Some(n)
			}
			other => other,
		};
		if let Patch::Value(code) = &patch.billing_currency
			&& !store.currency_enabled(code).await?
		{
			return Err(Error::coded(
				StatusCode::BAD_REQUEST,
				"E-INV-CURRENCY-DISABLED",
				"that billing currency is not enabled",
			));
		}
		// First, so a taken slug leaves the rest of the patch unapplied too.
		match &patch.slug {
			Patch::Value(raw) => {
				let slug = mintworks_core::refs::validate_slug(raw)?;
				store.set_org_slug(org.id, Some(&slug)).await?;
			}
			Patch::Null => store.set_org_slug(org.id, None).await?,
			Patch::Undefined => {}
		}
		store.update_org(org.id, name, patch.billing_currency.clone(), None).await?;

		let org = store.org_by_id(org.id).await?.ok_or_else(forbidden)?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"org",
			Some(org.uid.as_str()),
			"ORG_UPDATED",
			None,
		)
		.await;
		Ok(org_detail(&org, role))
	}

	/// The active org's members — org-admin, or `Actor::System` on `ctx.org_id`.
	pub async fn members(&self, ctx: &Ctx) -> ClResult<Vec<MemberBody>> {
		self.members_in(ctx, None).await
	}

	/// `org`'s members, with the caller's effective `ADMIN` on it ([`Auth::admin_on`]); `None`
	/// is the active org, as [`Auth::members`].
	pub async fn members_in(&self, ctx: &Ctx, org: Option<&OrgId>) -> ClResult<Vec<MemberBody>> {
		let org_id = match org {
			Some(uid) => self.admin_on(ctx, uid).await?.id,
			None if matches!(ctx.actor, Actor::System { .. }) => self.active_org(ctx).await?.id,
			None => self.admin_of(ctx).await?.1.id,
		};
		Ok(self
			.store()
			.members(org_id, MAX_MEMBERS)
			.await?
			.into_iter()
			.map(|m| MemberBody {
				account_uid: Some(m.account_uid.into_string()),
				email: Some(m.email),
				name: m.name,
				role: m.role,
				app_role: m.app_role,
				status: Some(m.status),
				accepted: true,
				created_at: m.created_at,
			})
			.collect())
	}

	/// `org`'s members holding `app_role`, for a caller who is a member of it at any rank: a
	/// non-member reads `E-CORE-NOTFOUND`. `System` passes that check, an escalated one only on
	/// its own org (`Ctx::is_escalated`).
	pub async fn org_peers(
		&self,
		ctx: &Ctx,
		org: &OrgId,
		app_role: &str,
	) -> ClResult<Vec<OrgPeer>> {
		let org_id = self.member_on(ctx, org, Role::Member).await?.id;
		Ok(self
			.store()
			.members(org_id, MAX_MEMBERS)
			.await?
			.into_iter()
			.filter(|m| m.app_role.as_deref() == Some(app_role))
			.map(|m| OrgPeer { account_uid: m.account_uid.into_string(), name: m.name })
			.collect())
	}

	/// The caller's `OWNER` role on `org_uid`, read fresh from `memberships` — never from
	/// the token, and never from which router the request came through.
	///
	/// **Direct**, unlike [`Auth::admin_of`], which reads the effective role: the two routes
	/// this guards — transfer and delete — are irreversible, and inheriting would let a root
	/// `OWNER` move or delete any org in the deployment.
	///
	/// An org the caller has no membership on, including one that does not exist, is
	/// `E-CORE-NOTFOUND`: `403` would confirm another actor's organisation. A member who is
	/// simply not the owner gets the ordinary `E-AUTH-FORBIDDEN`, as `admin_of` gives.
	async fn owner_of(&self, ctx: &Ctx, org_uid: &str) -> ClResult<(Account, Org)> {
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let org = store.org_by_uid(&OrgId::parse(org_uid)?).await?.ok_or(Error::NotFound)?;
		let role = store
			.accepted_membership_role(org.id, account.id)
			.await?
			.ok_or(Error::NotFound)?;
		if role != Role::Owner {
			return Err(forbidden());
		}
		Ok((account, org))
	}

	/// [`Auth::delete_org`]'s target: a framework `Actor::System` reaches any org, its owner
	/// looked up; anyone else must own it ([`Auth::owner_of`]).
	async fn deletable_org(&self, ctx: &Ctx, org_uid: &str) -> ClResult<(Option<Account>, Org)> {
		if !matches!(ctx.actor, Actor::System { .. }) {
			let (caller, org) = self.owner_of(ctx, org_uid).await?;
			return Ok((Some(caller), org));
		}
		require_framework(ctx)?;
		let store = self.store();
		let org = store.org_by_uid(&OrgId::parse(org_uid)?).await?.ok_or(Error::NotFound)?;
		let owner = match org.owner_account_id {
			Some(id) => store.account_by_id(id).await?,
			None => None,
		};
		Ok((owner, org))
	}

	/// Hand an organisation to another of its members — **owner-only**, and step-up, because it
	/// gives away every org-admin power the caller holds.
	///
	/// The caller stays on as `ADMIN`. The new owner must already be a member who has accepted
	/// their invitation: promoting a pending one would hand the organisation to somebody who has
	/// not agreed to have it.
	///
	/// Together with [`Auth::delete_org`] this is what makes `erase_account` reachable for an
	/// account that ever created an organisation — the error there names both.
	pub async fn transfer_ownership(
		&self,
		ctx: &Ctx,
		org_uid: &str,
		account_uid: &str,
	) -> ClResult<()> {
		let (caller, org) = self.owner_of(ctx, org_uid).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let store = self.store();
		// Same rule as `set_member_role`: the subject is an account uid, so one that does not
		// exist and one outside this org answer identically.
		let target = store
			.account_by_uid(&AccountId::parse(account_uid)?)
			.await?
			.ok_or(Error::NotFound)?;
		if target.id == caller.id {
			return Err(Error::conflict("this account already owns the organisation"));
		}
		if !store.transfer_org_ownership(org.id, caller.id, target.id).await? {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-AUTH-TRANSFER-TARGET",
				"the new owner has to be a member who has accepted their invitation",
			));
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			// The successor goes in `entity_id`, not `detail`: `detail` is exported verbatim
			// and another account's uid is not the subject's data. `entity_id` is dropped from
			// the export but kept in the database, so the successor stays auditable.
			"membership",
			Some(target.uid.as_str()),
			"ORG_OWNER_CHANGED",
			Some(json!({ "org": org.uid.as_str() })),
		)
		.await;
		Ok(())
	}

	/// Delete an organisation — **owner-only**, and step-up: it is irreversible.
	///
	/// Refused while any other member has accepted, or while the org still holds records the
	/// store must retain — invoices carry an eight-year statutory obligation, so an organisation
	/// that ever issued one is transferred rather than deleted.
	///
	/// The personal org is not deletable here: it goes with the account, through
	/// [`Auth::erase_account`]. Neither is the root org, which belongs to the deployment.
	///
	/// An `Actor::System` that is not escalated (an operator or import job) acts for the owner:
	/// no membership and no step-up, the same store refusals. An escalated one is refused.
	pub async fn delete_org(&self, ctx: &Ctx, org_uid: &str) -> ClResult<()> {
		let (owner, org) = self.deletable_org(ctx, org_uid).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		if org.kind == OrgKind::Personal {
			return Err(Error::conflict(
				"the personal org goes with the account; use POST /api/account/delete",
			));
		}
		// Its `owner_account_id` is `NULL`, so the store's member count cannot refuse it and the
		// `NOT IN ('PERSONAL','ROOT')` delete guard is the last word. A stated conflict, not
		// `E-AUTH-ORG-NOT-EMPTY`.
		if org.kind == OrgKind::Root {
			return Err(Error::conflict("the platform root org cannot be deleted"));
		}
		if !self.store().delete_org(org.id).await? {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-AUTH-ORG-NOT-EMPTY",
				"the organisation still has members or records that have to be retained; \
				 remove the members, or transfer ownership instead",
			));
		}
		if let Err(e) = run::<crate::hooks::OrgDeleted>(&self.app, ctx, &org.uid).await {
			tracing::error!(org = org.uid.as_str(), "org_deleted: {e}");
		}
		let owner_uid = owner.map(|o| o.uid);
		let detail = owner_uid.as_ref().map(|u| json!({ "owner": u.as_str() }));
		// The store refuses while any other member has accepted, so the owner's was the one.
		if let Some(account) = owner_uid {
			emit(&self.app, crate::events::MembershipRemoved { org: org.uid.clone(), account });
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"org",
			Some(org.uid.as_str()),
			"ORG_DELETED",
			detail,
		)
		.await;
		Ok(())
	}

	/// Change a member's role — org-admin. `OWNER` is neither assignable nor removable
	/// here; [`Auth::transfer_ownership`] is the one route that moves it.
	pub async fn set_member_role(
		&self,
		ctx: &Ctx,
		account_uid: &str,
		role: Role,
	) -> ClResult<MemberBody> {
		let (_caller, org, _role) = self.admin_of(ctx).await?;
		if role == Role::Owner {
			return Err(Error::conflict("OWNER cannot be assigned through this route"));
		}
		let store = self.store();
		// The *subject* is an account uid, so absent and in-another-org answer identically as
		// `E-CORE-NOTFOUND`; a `403` would confirm the account.
		let target = store
			.account_by_uid(&AccountId::parse(account_uid)?)
			.await?
			.ok_or(Error::NotFound)?;
		let current = store.membership_role(org.id, target.id).await?.ok_or(Error::NotFound)?;
		if current == Role::Owner {
			return Err(Error::conflict("the owner's role cannot be changed"));
		}
		// A membership nobody has accepted discloses nothing about the invitee: otherwise
		// re-roling an invitation is an oracle.
		let accepted = store.accepted_membership_role(org.id, target.id).await?.is_some();
		self.guard_root_grant(ctx, org.id).await?;
		self.guard_reach(ctx, org.id, target.id).await?;

		// Clears `app_role` too: a label mapped to the old rank would outlive the demotion.
		let inherits = self.grant_inherits(ctx, org.id, role, true).await?;
		if !store.set_app_role(org.id, target.id, None, role, inherits).await? {
			return Err(Error::conflict("the owner's role cannot be changed"));
		}
		// Read back, not `Timestamp::now()`: the route used to report now for a membership
		// that may be years old.
		let created_at =
			store.membership_created_at(org.id, target.id).await?.ok_or(Error::NotFound)?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"membership",
			Some(target.uid.as_str()),
			"MEMBER_ROLE_CHANGED",
			Some(json!({ "org": org.uid.as_str(), "role": role.as_str() })),
		)
		.await;
		Ok(MemberBody {
			account_uid: accepted.then_some(target.uid).map(AccountId::into_string),
			email: accepted.then_some(target.email),
			name: accepted.then_some(target.name).flatten(),
			role,
			app_role: None,
			status: accepted.then_some(target.status),
			accepted,
			created_at,
		})
	}

	/// Give a member, or pending invitee, of `org` — which need not be the active org — the
	/// declared app role `app_role` and the rank it maps to; effective `ADMIN` on `org` required.
	/// Setting an app role always sets its rank, so it can demote. Neither the `OWNER`'s membership nor a name
	/// mapping to `OWNER` is settable here (`E-AUTH-FORBIDDEN`); an undeclared name is
	/// `E-AUTH-APP-ROLE`. The membership must be direct. The rank reaches `org`'s descendants only
	/// when the name was declared `#{inherit: true}`; the name itself is never inherited.
	pub async fn set_member_app_role(
		&self,
		ctx: &Ctx,
		org: &OrgId,
		account: &AccountId,
		app_role: &str,
	) -> ClResult<()> {
		let org = self.admin_on(ctx, org).await?;
		let declared = MemberRoles::get(&self.app, app_role).ok_or_else(unknown_app_role)?;
		let rank = declared.rank;
		if rank == Role::Owner {
			return Err(owner_app_role());
		}
		let store = self.store();
		let target = store.account_by_uid(account).await?.ok_or(Error::NotFound)?;
		match store.membership_role(org.id, target.id).await? {
			None => return Err(Error::NotFound),
			Some(Role::Owner) => return Err(owner_app_role()),
			Some(_) => {}
		}
		self.guard_root_grant(ctx, org.id).await?;
		self.guard_reach(ctx, org.id, target.id).await?;
		let inherits = self.grant_inherits(ctx, org.id, rank, declared.inherit).await?;
		if !store.set_app_role(org.id, target.id, Some(app_role), rank, inherits).await? {
			return Err(owner_app_role());
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"membership",
			Some(target.uid.as_str()),
			"MEMBER_APP_ROLE_CHANGED",
			Some(json!({ "org": org.uid.as_str(), "appRole": app_role, "role": rank.as_str() })),
		)
		.await;
		Ok(())
	}

	/// Remove a member — org-admin. Removing the `OWNER` is a conflict.
	///
	/// The removed member's access token stays valid until it expires, but every privileged
	/// route re-reads `memberships` and every ordinary read is scoped by `org_id`, so the
	/// window is bounded to reads they could already perform.
	pub async fn remove_member(&self, ctx: &Ctx, account_uid: &str) -> ClResult<()> {
		let (_caller, org, _role) = self.admin_of(ctx).await?;
		let store = self.store();
		// Same rule as `set_member_role`: an account outside this org is not found, not
		// forbidden.
		let target = store
			.account_by_uid(&AccountId::parse(account_uid)?)
			.await?
			.ok_or(Error::NotFound)?;
		let current = store.membership_role(org.id, target.id).await?.ok_or(Error::NotFound)?;
		if current == Role::Owner {
			return Err(Error::conflict("the owner's membership cannot be removed"));
		}
		self.guard_root_grant(ctx, org.id).await?;
		self.guard_reach(ctx, org.id, target.id).await?;

		if !store.remove_membership(org.id, target.id).await? {
			return Err(Error::conflict("the owner's membership cannot be removed"));
		}
		self.member_removed(ctx, &org, &target).await;
		Ok(())
	}

	/// Remove a membership by address — org-admin; the mirror of [`Auth::add_member`] for a
	/// caller holding the email, not the uid. A pending invitation is an `org_invite` ref,
	/// revoked through `DELETE /api/refs/{uid}`.
	///
	/// Answers `Ok(())` whether or not a membership existed, for `add_member`'s reason: any
	/// org admin may post any address, so a distinguishable answer is an existence oracle.
	/// Removing the `OWNER` is still `E-CORE-CONFLICT`.
	pub async fn remove_member_by_email(&self, ctx: &Ctx, email: &str) -> ClResult<()> {
		let (_caller, org, _role) = self.admin_of(ctx).await?;
		// Before the lookup: on root, a step-up refusal only for members was an existence oracle.
		self.guard_root_grant(ctx, org.id).await?;
		let email = email.trim().to_lowercase();
		register::validate(&email)?;
		let store = self.store();
		let Some(target) = store.account_by_email(&email).await? else {
			return Ok(());
		};
		match store.membership_role(org.id, target.id).await? {
			Some(Role::Owner) => {
				return Err(Error::conflict("the owner's membership cannot be removed"));
			}
			None => return Ok(()),
			Some(_) => {}
		}
		self.guard_reach(ctx, org.id, target.id).await?;
		// `false` is not an error here: it means the row vanished concurrently, which is the
		// outcome the caller asked for.
		if !store.remove_membership(org.id, target.id).await? {
			return Ok(());
		}
		self.member_removed(ctx, &org, &target).await;
		Ok(())
	}

	/// Removes every non-personal membership of an erased account; `MembershipRemoved` per
	/// accepted one, so a subscriber (entitle's seat release) needs no erase hook of its own.
	async fn drop_memberships(&self, ctx: &Ctx, account: &Account) -> ClResult<()> {
		let store = self.store();
		for m in store.orgs_for_account(account.id).await? {
			if m.kind == OrgKind::Personal {
				continue;
			}
			let Some(org) = store.org_by_uid(&m.uid).await? else { continue };
			if store.remove_membership(org.id, account.id).await? && m.accepted_at.is_some() {
				self.member_removed(ctx, &org, account).await;
			}
		}
		Ok(())
	}

	async fn member_removed(&self, ctx: &Ctx, org: &Org, target: &Account) {
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"membership",
			Some(target.uid.as_str()),
			"MEMBER_REMOVED",
			Some(json!({ "org": org.uid.as_str() })),
		)
		.await;
		emit(
			&self.app,
			crate::events::MembershipRemoved { org: org.uid.clone(), account: target.uid.clone() },
		);
	}

	/// Create an organisation with the caller as its `OWNER`, under the active org — see
	/// [`Auth::create_org_in`] with `parent: None`.
	pub async fn create_org(
		&self,
		ctx: &Ctx,
		name: &str,
		billing_currency: Option<&CurrencyCode>,
	) -> ClResult<Org> {
		self.create_org_in(ctx, name, billing_currency, None, None).await
	}

	/// Create an organisation with the caller as its `OWNER`. `parent: Some` needs effective
	/// `ADMIN` on a non-`PERSONAL` parent; `None` hangs it under a `SHARED`/`ROOT` active org the
	/// caller administers, else under the root. `app_role` labels the creator's membership (any
	/// declared name, `E-AUTH-APP-ROLE` otherwise); the rank stays `OWNER`, inherited by the new
	/// org's descendants whatever the name's `inherit`. `E-AUTH-ORG-LIMIT` at
	/// `auth.max_orgs_per_account` organisations owned.
	pub async fn create_org_in(
		&self,
		ctx: &Ctx,
		name: &str,
		billing_currency: Option<&CurrencyCode>,
		parent: Option<&OrgId>,
		app_role: Option<&str>,
	) -> ClResult<Org> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let name = name.trim();
		if name.is_empty() {
			return Err(Error::validation("an org needs a name"));
		}
		bounded("name", name, MAX_NAME_CHARS)?;
		let store = self.store();
		// Count-then-insert with no lock, so concurrent creates can overshoot by a few;
		// fine for an abuse limit, a per-account lock if it ever has to be exact.
		let max = self.app.settings.int("auth.max_orgs_per_account").await?;
		let owned = store.owned_shared_orgs(account.id).await?.len();
		if i64::try_from(owned).unwrap_or(i64::MAX) >= max {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-AUTH-ORG-LIMIT",
				format!("at most {max} organisations per account"),
			));
		}
		// Before `create_org`, which commits the org row *and* its OWNER membership:
		// checking after left a `400` beside an org with no route to delete it.
		if let Some(code) = billing_currency
			&& !store.currency_enabled(code).await?
		{
			return Err(Error::coded(
				StatusCode::BAD_REQUEST,
				"E-INV-CURRENCY-DISABLED",
				"that currency is not enabled",
			));
		}
		// A `PERSONAL` org is one person's scope: parenting a shared org under it hands its owner a
		// permanent inherited OWNER that `transfer_ownership` cannot take back. Only a `SHARED` or
		// `ROOT` org is a parent, and only for a caller who already administers it.
		let parent_id = match (parent, ctx.org_id) {
			(Some(uid), _) => {
				let p = self.admin_on(ctx, uid).await?;
				// A child inherits the parent's admins, so a non-inheriting admin would gain reach.
				if !self.grant_inherits(ctx, p.id, Role::Admin, true).await? {
					return Err(forbidden());
				}
				if p.kind == OrgKind::Personal {
					return Err(Error::conflict("a personal org cannot be a parent"));
				}
				p.id
			}
			(None, Some(id)) => {
				let active = store.org_by_id(id).await?.ok_or(Error::NotFound)?;
				match active.kind {
					OrgKind::Personal => self.app.store.root_org_id().await?,
					OrgKind::Root | OrgKind::Shared => {
						mintworks_core::auth_mw::require_role_on(&self.app, ctx, id, Role::Admin)
							.await?;
						if !self.grant_inherits(ctx, id, Role::Admin, true).await? {
							return Err(forbidden());
						}
						id
					}
				}
			}
			(None, None) => self.app.store.root_org_id().await?,
		};
		if store.org_depth(parent_id).await? + 1 >= crate::store::MAX_ORG_DEPTH {
			return Err(Error::conflict("the org tree is at its depth limit"));
		}
		// The creator's OWNER always inherits, whatever the label: no route can relabel an OWNER.
		if let Some(n) = app_role {
			MemberRoles::get(&self.app, n).ok_or_else(unknown_app_role)?;
		}
		let org = store
			.create_org_as(OrgKind::Shared, parent_id, name, account.id, billing_currency, app_role)
			.await?;

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"org",
			Some(org.uid.as_str()),
			"ORG_CREATED",
			Some(json!({ "name": org.name })),
		)
		.await;
		Ok(org)
	}

	/// Invite `email` into `ctx.org()` at `role`: mints an `org_invite` ref (`uses_left = 1`,
	/// `auth.invite_ttl_days`) and mails its code. **No account is read or created**, so the
	/// answer and its cost are the same whether or not the address is registered. A new
	/// address registers with the code; a registered one calls [`Auth::accept_invite`].
	pub async fn add_member(&self, ctx: &Ctx, email: &str, role: Role) -> ClResult<()> {
		// The `invite` bucket (30/h/ip) in [`crate::routes`] is spent *before* this authorization
		// check, so a non-admin hammering the route still burns it — which is why it is not the
		// 3/h/ip `register` bucket self-service registration uses.
		let (admin, org, _role) = self.admin_of(ctx).await?;
		self.invite_member(ctx, &admin, &org, email, role).await
	}

	/// [`Auth::add_member`] into the named org rather than the active one: effective `ADMIN` on
	/// `org_uid` ([`Auth::admin_on`]). `POST /api/orgs/{uid}/members`.
	pub async fn add_member_on(
		&self,
		ctx: &Ctx,
		org_uid: &OrgId,
		email: &str,
		role: Role,
	) -> ClResult<()> {
		let org = self.admin_on(ctx, org_uid).await?;
		let admin = self.actor_account(ctx).await?;
		self.invite_member(ctx, &admin, &org, email, role).await
	}

	async fn invite_member(
		&self,
		ctx: &Ctx,
		admin: &Account,
		org: &Org,
		email: &str,
		role: Role,
	) -> ClResult<()> {
		// A personal org has exactly one membership, and `export_account`/`anonymize_account`
		// scope by `kind = 'P'` on that basis: a second member would land in the owner's GDPR
		// export and erasure. `set_member_role`/`remove_member` close the same invariant.
		if org.kind == OrgKind::Personal {
			return Err(Error::conflict("a personal org cannot have other members"));
		}
		if role == Role::Owner {
			return Err(Error::conflict("OWNER cannot be assigned through this route"));
		}
		self.guard_root_grant(ctx, org.id).await?;
		let email = email.trim().to_lowercase();
		// The same validation `register` runs, not a `contains('@')` of its own: `accounts.email`
		// has no CHECK, so a header-injecting address stored fine and only failed at
		// `Mailbox::parse` inside the `SEND_EMAIL` job, long after the admin saw its `204`.
		register::validate(&email)?;
		let ttl = self.app.settings.int("auth.invite_ttl_days").await?;
		let params =
			self.invite_params(ctx, org.id, role, json!({ "role": role.as_str() })).await?;
		let req = CreateRef {
			ref_type: "org_invite".to_owned(),
			target: Some(org.uid.to_string()),
			email: Some(email.clone()),
			params: Some(params),
			uses_left: Some(1),
			expires_at: Some(Timestamp(Timestamp::now().0 + ttl * 86_400)),
			..CreateRef::default()
		};
		// `mint` files the ref on `ctx.org()`: the named org, not necessarily the active one.
		let r = self.mint_gated(&ctx.clone().with_org(org.id), &req).await?;
		let mail = SendEmail {
			to: email,
			template: "org_invite".to_owned(),
			// The inviter's: the invitee has no stated preference yet.
			lang: admin.locale.clone(),
			vars: json!({
				"inviter": register::display_name(admin),
				"org_name": org.name,
				"link": self.link(&format!("/invite/{}", r.code)),
			}),
			..Default::default()
		};
		let detail = json!({ "org": org.uid.as_str(), "role": role.as_str() });
		self.send_invite(ctx, &r, mail, "MEMBER_INVITED", detail).await;
		Ok(())
	}

	/// `{base_url}{path}`, the link shape every auth mail uses.
	fn link(&self, path: &str) -> String {
		crate::oauth::absolute(&self.app, path)
	}

	/// Queues an invitation mail for `r` and audits `action` on the ref. The mail failure is
	/// logged, not propagated: the ref is minted either way and can be seen and revoked.
	async fn send_invite(&self, ctx: &Ctx, r: &Ref, mail: SendEmail, action: &str, detail: Value) {
		let sent = match mintworks_email::Email::from_app(&self.app) {
			Ok(email) => email.send(ctx, &mail).await,
			Err(e) => Err(e),
		};
		if let Err(e) = sent {
			tracing::error!(error = %e, r#ref = r.uid.as_str(), "could not queue the invitation mail");
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"ref",
			Some(r.uid.as_str()),
			action,
			Some(detail),
		)
		.await;
	}

	/// `POST /api/org/invites/{code}/accept`: an existing account redeems an `org_invite`
	/// addressed to it and becomes an accepted member. `E-AUTH-INVITE-EMAIL` (403) for someone
	/// else's invitation, `E-AUTH-INVITE-EXPIRED` (410) for a spent one.
	pub async fn accept_invite(&self, ctx: &Ctx, code: &str) -> ClResult<OrgId> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let refs = Refs::from_app(&self.app)?;
		let r = refs
			.by_code(code.trim())
			.await?
			.filter(|r| r.ref_type == "org_invite")
			.ok_or(Error::NotFound)?;
		if r.email.as_deref().is_some_and(|e| e != account.email) {
			return Err(activate::invite_email());
		}
		// Before the redeem, so the owner's refused join does not spend the invite.
		if store.membership_role(r.org_id, account.id).await? == Some(Role::Owner) {
			return Err(Error::conflict("the owner's role cannot be changed"));
		}
		let (personal_id, _) = activate::personal_org(store.as_ref(), account.id).await?;
		// A repeat use comes back as `(first, false)`: only a fresh use admits.
		if !matches!(refs.redeem(ctx, r.id, account.id, personal_id).await?, Some((_, true))) {
			return Err(Error::coded(
				StatusCode::GONE,
				"E-AUTH-INVITE-EXPIRED",
				"this invitation has expired",
			));
		}
		let org = activate::join(&self.app, store.as_ref(), &r, &account)
			.await?
			.ok_or(Error::NotFound)?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"membership",
			Some(org.as_str()),
			"MEMBER_ACCEPTED",
			Some(json!({ "ref": r.uid.as_str() })),
		)
		.await;
		emit(
			&self.app,
			crate::events::MembershipAccepted { org: org.clone(), account: account.uid },
		);
		Ok(org)
	}

	/// The active org's `org_invite` refs — org-admin. Revoked through `DELETE /api/refs/{uid}`.
	pub async fn invites(&self, ctx: &Ctx) -> ClResult<Vec<Ref>> {
		Refs::from_app(&self.app)?.list(ctx, Some("org_invite")).await
	}

	/// A class code into `org`: an email-less `org_invite`, redeemed at signup or through
	/// [`Auth::accept_invite`] by any number of accounts up to `opts.uses_left`. Effective
	/// `ADMIN` on `org`; never above `ADMIN`. An `ADMIN` code needs a `uses_left` and must not
	/// waive the expiry (`expires_at: Null`), so no permanent admin key circulates.
	pub async fn create_invite_code(
		&self,
		ctx: &Ctx,
		org: &OrgId,
		opts: &InviteCodeOpts,
	) -> ClResult<Ref> {
		let org = self.admin_on(ctx, org).await?;
		// The same personal-org invariant `add_member` keeps.
		if org.kind == OrgKind::Personal {
			return Err(Error::conflict("a personal org cannot have other members"));
		}
		let rank = match opts.app_role.as_deref() {
			Some(n) => Some(MemberRoles::rank(&self.app, n).ok_or_else(unknown_app_role)?),
			None => None,
		};
		if opts.role.zip(rank).is_some_and(|(a, b)| a != b) {
			return Err(Error::validation("role and appRole name different ranks"));
		}
		let role = opts.role.max(rank).unwrap_or(Role::Member);
		if role == Role::Owner {
			return Err(Error::conflict("OWNER cannot be assigned through an invite"));
		}
		self.guard_root_grant(ctx, org.id).await?;
		let now = Timestamp::now().0;
		let ttl = self.app.settings.int("auth.invite_ttl_days").await? * 86_400;
		let expires_at = match opts.expires_at {
			Patch::Undefined => Some(Timestamp(now + ttl)),
			Patch::Null => None,
			Patch::Value(t) => Some(t),
		};
		// An ADMIN code is a standing grant of admin: bounded in uses and to the invite TTL.
		if role == Role::Admin
			&& (opts.uses_left.is_none() || expires_at.is_none_or(|t| t.0 > now + ttl))
		{
			return Err(Error::validation(
				"an ADMIN invite code needs usesLeft and an expiry within auth.invite_ttl_days",
			));
		}
		// The minter's standing at mint authorised the code, so the cap is fixed here.
		let params = json!({ "role": role.as_str(), "appRole": opts.app_role });
		let params = self.invite_params(ctx, org.id, role, params).await?;
		let req = CreateRef {
			ref_type: "org_invite".to_owned(),
			target: Some(org.uid.to_string()),
			params: Some(params),
			uses_left: opts.uses_left,
			expires_at,
			..CreateRef::default()
		};
		// `mint` reads `ctx.org()`; `mint_gated` refuses an OWNER-mapped `appRole`.
		let r = self.mint_gated(&ctx.clone().with_org(org.id), &req).await?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"ref",
			Some(r.uid.as_str()),
			"INVITE_CODE_CREATED",
			Some(
				json!({ "org": org.uid.as_str(), "role": role.as_str(), "appRole": opts.app_role }),
			),
		)
		.await;
		Ok(r)
	}

	/// `org`'s class codes — its email-less `org_invite` refs, revoked ones included. Effective
	/// `ADMIN` on `org`.
	pub async fn invite_codes(&self, ctx: &Ctx, org: &OrgId) -> ClResult<Vec<Ref>> {
		let org = self.admin_on(ctx, org).await?;
		let refs = Refs::from_app(&self.app)?.of_org(org.id, Some("org_invite")).await?;
		Ok(refs.into_iter().filter(|r| r.email.is_none()).collect())
	}

	/// `POST /api/auth/signup-refs`: a `signup` ref in `ctx.org()`, for whoever
	/// `auth.invite_by` names (operator, org admin, or any member).
	pub async fn create_signup_ref(&self, ctx: &Ctx, req: &CreateRef) -> ClResult<Ref> {
		match self.app.settings.text("auth.invite_by").await?.as_str() {
			"operator" => require_operator(&self.app, ctx).await?,
			"member" => require_role(&self.app, ctx, Role::Member).await?,
			_ => require_role(&self.app, ctx, Role::Admin).await?,
		}
		// Everyone owns a personal org: under `invite`, minting there would admit anyone's friends.
		if Self::registration_mode(&self.app).await? == "invite"
			&& !self.app.settings.flag("auth.invite_personal").await?
			&& self
				.store()
				.org_by_id(ctx.org()?)
				.await?
				.is_some_and(|o| o.kind == OrgKind::Personal)
		{
			return Err(Error::coded(
				StatusCode::FORBIDDEN,
				"E-AUTH-FORBIDDEN",
				"insufficient role",
			));
		}
		let req = CreateRef { ref_type: "signup".to_owned(), ..req.clone() };
		self.mint_gated(ctx, &req).await
	}

	/// [`Refs::mint`] between the two [`InviteGate`](crate::InviteGate) calls. The caller has
	/// authorized.
	///
	/// An `org_invite`'s `params.appRole` is checked here, so every invite path refuses an
	/// undeclared name (`E-AUTH-APP-ROLE`) or one mapping to `OWNER`.
	async fn mint_gated(&self, ctx: &Ctx, req: &CreateRef) -> ClResult<Ref> {
		let app_role = req.params.as_ref().and_then(|p| p.get("appRole")).filter(|v| !v.is_null());
		if let Some(name) = app_role.filter(|_| req.ref_type == "org_invite") {
			match name.as_str().and_then(|n| MemberRoles::rank(&self.app, n)) {
				None => return Err(unknown_app_role()),
				Some(Role::Owner) => return Err(owner_app_role()),
				Some(_) => {}
			}
		}
		let gate = crate::invite_gate::of(&self.app);
		gate.may_invite(&self.app, ctx, &req.ref_type).await?;
		let r = Refs::from_app(&self.app)?.mint(ctx, req).await?;
		if let Err(e) = gate.invited(&self.app, ctx, &r.uid).await {
			tracing::error!(error = %e, r#ref = r.uid.as_str(), "InviteGate::invited failed");
		}
		Ok(r)
	}

	// ------------------------------------------------------------ session

	/// Finish a login that stopped at the second factor: the ticket plus either a TOTP code
	/// or a recovery code.
	///
	/// `login.totp.account` is charged here, keyed on the account: the ticket already binds the
	/// request to one, so rotating source addresses cannot sidestep it — where the route
	/// layer's `login.totp` keys on an address masked to /64, and one routed /48 yields 65 536
	/// of those buckets against a six-digit code good for the ticket's whole 300 s.
	///
	/// Its own scope, not the password half's `login.email`: sharing that caller-supplied-key
	/// bucket let an attacker draining it at the password stage lock a 2FA user out here. This
	/// one is only reachable with a valid ticket, so unlike `login.email` it can hard-deny.
	pub async fn login_totp(
		&self,
		ctx: &Ctx,
		ticket: &str,
		code: Option<&str>,
		recovery_code: Option<&str>,
	) -> ClResult<Tokens> {
		let store = self.store();
		let account =
			login::open_ticket(&self.app, store.as_ref(), ticket, login::TICKET_PURPOSE).await?;
		self.app
			.limits
			.check(
				&self.app.settings,
				"login.totp.account",
				&mintworks_core::ratelimit::account_key(account.id),
			)
			.await?;

		let outcome = match (code, recovery_code) {
			(Some(code), _) => totp::check_code(&self.app, store.as_ref(), &account, code).await,
			(None, Some(recovery)) => {
				totp::spend_recovery(store.as_ref(), &account, recovery).await
			}
			(None, None) => Err(totp::bad_code()),
		};
		if let Err(e) = outcome {
			login::record_failure(store.as_ref(), account.id).await?;
			return Err(e);
		}

		store.record_login_success(account.id, Timestamp::now()).await?;
		// This path wrote nothing, so the accounts with the *strongest* authentication had no
		// login history at all. A distinct action keeps the two paths separable in the log;
		// `as_user` for the same reason as the password path.
		mintworks_core::audit::log(
			&self.app.store,
			&ctx.clone().as_user(account.id),
			"account",
			Some(account.uid.as_str()),
			"LOGIN_TOTP",
			None,
		)
		.await;
		token::issue(&self.app, &account, Some(Timestamp::now().0)).await
	}

	/// Spend a refresh token for a fresh pair. Sliding: a new pair every time, `auth_at`
	/// carried over unchanged so refreshing can never manufacture step-up.
	///
	/// The org is carried over too, for the reason `step_up` states below. It comes
	/// off the spent token's own `org` claim rather than `ctx` — this route is reached with an
	/// expired access token, so there is no `ctx.org_id` to read — and `issue_in`
	/// re-resolves it against a live membership, so a revoked one drops the caller to no
	/// org instead of silently switching them to the default.
	pub async fn refresh(&self, _ctx: &Ctx, refresh_token: &str) -> ClResult<Tokens> {
		let claims = login::open_refresh(&self.app, refresh_token).await?;
		let store = self.store();
		let account = login::account_from_claims(store.as_ref(), &claims).await?;
		token::issue_in(
			&self.app,
			&account,
			claims.auth_at,
			// `auth_at` stands in for a token minted before `ses` existed.
			claims.ses.or(claims.auth_at),
			claims.org.as_deref(),
			claims.imp.as_deref(),
		)
		.await
	}

	/// Re-present a credential for a new pair with `auth_at = now`. This moves `auth_at` only;
	/// the `auth.session_max_seconds` cap runs from `ses`, which is carried over.
	///
	/// The active org is carried through unchanged, never re-picked: stepping up would
	/// otherwise hand someone working in organisation B a token scoped to their personal
	/// org, and the destructive operation step-up was gating would run against the wrong
	/// one.
	pub async fn step_up(
		&self,
		ctx: &Ctx,
		password: Option<String>,
		code: Option<&str>,
		passkey: Option<webauthn::StepUpProof>,
	) -> ClResult<StepUpResponse> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();

		// The `step_up` budget rides on the route layer in [`crate::routes`], keyed on the
		// account — this route is authenticated, so unlike `login` the key is readable from a
		// layer and no second charge is needed here.
		let outcome = match (password, passkey) {
			// **Every factor `login` would demand, not just the first presented.** Ignoring the
			// code when a password was there granted strictly more than `login` on identical
			// credentials. `bad_credentials` either way, so this is no second-factor oracle.
			(Some(password), None) => {
				login::verify_all_factors(&self.app, store.as_ref(), &account, password, code).await
			}
			// A passkey assertion is a whole factor of its own and must belong to the calling
			// account, so it stands in for both members rather than adding to them.
			(None, Some(proof)) => self.step_up_passkey(&account, proof).await,
			// A password *and* an assertion, a code with neither, or neither: one factor fewer than
			// `login` demands, folded into the same answer. None of these counts as a failed
			// attempt — nothing was checked — though the bucket token is spent.
			_ => return Err(login::bad_credentials()),
		};
		// Both outcomes, unlike `login`, which audits successes only: this mints `auth_at = now`
		// and so authorizes the destructive routes. One account's budget, not login volume.
		if let Err(e) = outcome {
			login::record_failure(store.as_ref(), account.id).await?;
			mintworks_core::audit::detached(
				&self.app.store,
				ctx,
				"account",
				Some(account.uid.as_str()),
				"STEP_UP_FAILED",
				None,
			)
			.await;
			return Err(e);
		}

		let active = self.active_membership(ctx).await?;
		let (access, refresh) = token::mint_pair(
			&self.app,
			&account,
			active.as_ref().map(|(uid, role)| (uid, *role)),
			Some(Timestamp::now().0),
			ctx.ses,
			None,
		)
		.await?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"STEP_UP",
			None,
		)
		.await;
		Ok(StepUpResponse {
			access_token: access,
			refresh_token: refresh,
			expires_in: token::ACCESS_TTL_SECONDS,
		})
	}

	/// Who the caller is, what orgs they belong to, and what consents are outstanding —
	/// the login body minus the tokens.
	pub async fn me(&self, ctx: &Ctx) -> ClResult<token::LoginBody> {
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let orgs = store.orgs_for_account(account.id).await?;
		// `ctx.org_id`, not `token::pick_org`'s default: after `switch_org` the
		// caller is working in a different org, and `/me` reporting the default would name
		// one they are not in.
		let org = match self.active_membership(ctx).await? {
			Some((_, role)) => {
				let full = store.org_by_id(ctx.org()?).await?.ok_or_else(forbidden)?;
				Some(token::OrgBody {
					uid: full.uid.into_string(),
					name: full.name,
					kind: full.kind,
					role,
					billing_currency: full.billing_currency,
				})
			}
			None => None,
		};
		Ok(token::LoginBody {
			access_token: None,
			refresh_token: None,
			expires_in: None,
			account: token::account_body(&account, store.account_roles(&account.uid).await?),
			org,
			orgs: token::summaries(orgs),
			consents_required: token::consents_required(&self.app, store.as_ref(), &account)
				.await?,
		})
	}

	/// The caller's own account fields: handle, display name, locale. Refused while
	/// impersonating, even for an empty patch.
	///
	/// # Errors
	/// `E-CORE-SLUG-INVALID` for a malformed or reserved handle, `E-AUTH-HANDLE-TAKEN` for one
	/// another account holds in any case spelling, `E-CORE-VALIDATION` for a bad name or locale.
	pub async fn update_account(
		&self,
		ctx: &Ctx,
		patch: &AccountPatch,
	) -> ClResult<token::AccountBody> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let handle = match &patch.handle {
			Patch::Value(raw) => Some(Some(crate::account::validate_handle(raw)?)),
			Patch::Null => Some(None),
			Patch::Undefined => None,
		};
		let name = patch.name.as_deref().map(crate::account::validate_name).transpose()?;
		if let Some(locale) = &patch.locale
			&& !register::is_locale(locale)
		{
			return Err(Error::validation("unsupported locale"));
		}
		let store = self.store();
		if let Some(handle) = handle {
			store.set_handle(account.id, handle.as_deref()).await?;
			self.audit_handle(ctx, &account.uid).await;
		}
		if name.is_some() || patch.locale.is_some() {
			store.set_profile(account.id, name.as_deref(), patch.locale.as_deref()).await?;
			mintworks_core::audit::log(
				&self.app.store,
				ctx,
				"account",
				Some(account.uid.as_str()),
				"ACCOUNT_PROFILE_CHANGED",
				None,
			)
			.await;
		}
		let account = store.account_by_id(account.id).await?.ok_or_else(forbidden)?;
		Ok(token::account_body(&account, store.account_roles(&account.uid).await?))
	}

	/// Set or clear another account's handle — operator only, for moderation. An unknown uid
	/// is `E-CORE-NOTFOUND`.
	pub async fn set_handle(
		&self,
		ctx: &Ctx,
		account: &AccountId,
		handle: Option<&str>,
	) -> ClResult<()> {
		require_operator(&self.app, ctx).await?;
		let handle = handle.map(crate::account::validate_handle).transpose()?;
		let store = self.store();
		let target = store.account_by_uid(account).await?.ok_or(Error::NotFound)?;
		store.set_handle(target.id, handle.as_deref()).await?;
		self.audit_handle(ctx, &target.uid).await;
		Ok(())
	}

	/// Grant (`on`) or revoke an `app.account_role` — operator or System only, refused while
	/// impersonating. Idempotent: a grant of a held role or a revoke of an absent one writes
	/// nothing and audits nothing.
	///
	/// # Errors
	/// `E-AUTH-APP-ROLE` for an undeclared name, `E-CORE-NOTFOUND` for an unknown account.
	pub async fn set_account_role(
		&self,
		ctx: &Ctx,
		account: &AccountId,
		role: &str,
		on: bool,
	) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		require_operator(&self.app, ctx).await?;
		if !AccountRoles::declared(&self.app, role) {
			return Err(unknown_app_role());
		}
		let store = self.store();
		let target = store.account_by_uid(account).await?.ok_or(Error::NotFound)?;
		let granted_by = match ctx.actor.account_id() {
			Some(id) => store.account_by_id(id).await?.map(|a| a.uid),
			None => None,
		};
		if !store
			.set_account_role(account, role, on, granted_by.as_ref(), Timestamp::now())
			.await?
		{
			return Ok(());
		}
		let action = if on { "ACCOUNT_ROLE_GRANTED" } else { "ACCOUNT_ROLE_REVOKED" };
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(target.uid.as_str()),
			action,
			Some(json!({ "role": role })),
		)
		.await;
		Ok(())
	}

	/// Invite `email` to the declared account role `role` — operator or System only, refused
	/// while impersonating. A registered address (not anonymized; `PENDING` and `SUSPENDED`
	/// included) is granted the role at once (`granted`, no mail); it is usable only once the
	/// address owner activates. Otherwise a single-use, email-bound `role_invite` is minted on the
	/// ROOT org (`auth.invite_ttl_days`) and mailed as `{base}/register?ref={code}` (`invited`);
	/// activating an account registered with it grants the role while the minter is still an
	/// operator.
	///
	/// # Errors
	/// `E-AUTH-APP-ROLE` for an undeclared name, `E-CORE-VALIDATION` for a malformed address.
	pub async fn invite_account_role(
		&self,
		ctx: &Ctx,
		email: &str,
		role: &str,
	) -> ClResult<InviteOutcome> {
		refuse_impersonation(ctx)?;
		require_operator(&self.app, ctx).await?;
		if !AccountRoles::declared(&self.app, role) {
			return Err(unknown_app_role());
		}
		let email = email.trim().to_lowercase();
		register::validate(&email)?;
		let store = self.store();
		let existing = store.account_by_email(&email).await?;
		if let Some(target) = existing.filter(|a| a.status != AccountStatus::Anonymized) {
			self.set_account_role(ctx, &target.uid, role, true).await?;
			return Ok(InviteOutcome::Granted);
		}
		let root = self.app.store.root_org_id().await?;
		let ttl = self.app.settings.int("auth.invite_ttl_days").await?;
		let req = CreateRef {
			ref_type: "role_invite".to_owned(),
			email: Some(email.clone()),
			params: Some(json!({ "accountRole": role })),
			uses_left: Some(1),
			expires_at: Some(Timestamp(Timestamp::now().0 + ttl * 86_400)),
			..CreateRef::default()
		};
		// Not `mint_gated`: an operator's grant is not an invite quota's business.
		let r = Refs::from_app(&self.app)?.mint(&ctx.clone().with_org(root), &req).await?;
		let inviter = match ctx.actor.account_id() {
			Some(id) => store.account_by_id(id).await?,
			None => None,
		};
		let mail = SendEmail {
			to: email,
			template: "role_invite".to_owned(),
			lang: inviter.as_ref().map_or_else(|| DEFAULT_LOCALE.to_owned(), |a| a.locale.clone()),
			vars: json!({
				"inviter": inviter.as_ref().map(register::display_name),
				"role": role,
				"link": self.link(&format!("/register?ref={}", r.code)),
			}),
			..Default::default()
		};
		self.send_invite(ctx, &r, mail, "ROLE_INVITED", json!({ "role": role })).await;
		Ok(InviteOutcome::Invited)
	}

	/// The account roles `account` holds, sorted; `None` reads the caller's own, so `System`
	/// must name one. Another account's roles need an operator or System.
	pub async fn account_roles(
		&self,
		ctx: &Ctx,
		account: Option<&AccountId>,
	) -> ClResult<Vec<String>> {
		let store = self.store();
		let Some(uid) = account else {
			return store.account_roles(&self.actor_account(ctx).await?.uid).await;
		};
		let target = store.account_by_uid(uid).await?;
		// Own-ness first, so a non-operator learns nothing about whether another uid exists.
		let own = matches!((&target, ctx.actor.account_id()), (Some(t), Some(a)) if t.id == a);
		if !own {
			require_operator(&self.app, ctx).await?;
		}
		let target = target.ok_or(Error::NotFound)?;
		store.account_roles(&target.uid).await
	}

	/// Every account holding the declared account role `role`, sorted by uid — operator or
	/// System only.
	///
	/// # Errors
	/// `E-AUTH-APP-ROLE` for an undeclared name; `E-AUTH-TOO-MANY` past [`MAX_ROLE_HOLDERS`].
	pub async fn accounts_with_role(&self, ctx: &Ctx, role: &str) -> ClResult<Vec<AccountId>> {
		require_operator(&self.app, ctx).await?;
		if !AccountRoles::declared(&self.app, role) {
			return Err(unknown_app_role());
		}
		self.store().accounts_with_role(role, MAX_ROLE_HOLDERS).await
	}

	/// One account by exact (normalised) email or uid, for an operator console — operator or
	/// System only, checked before the lookup. No prefix match and no listing: this must not
	/// become a browsable directory. `None` for an unknown account or a malformed uid.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` for any other actor; `E-CORE-VALIDATION` unless exactly one of
	/// `email`/`uid` is given.
	pub async fn account_lookup(
		&self,
		ctx: &Ctx,
		email: Option<&str>,
		uid: Option<&str>,
	) -> ClResult<Option<AccountDetail>> {
		require_operator(&self.app, ctx).await?;
		let store = self.store();
		let account = match (email, uid) {
			(Some(e), None) => {
				bounded("email", e, 254)?;
				store.account_by_email(&e.trim().to_lowercase()).await?
			}
			(None, Some(u)) => match AccountId::parse(u) {
				Ok(id) => store.account_by_uid(&id).await?,
				Err(_) => return Ok(None),
			},
			_ => return Err(Error::validation("give exactly one of email, uid")),
		};
		let Some(a) = account else { return Ok(None) };
		let roles = store.account_roles(&a.uid).await?;
		let orgs = store
			.orgs_for_account(a.id)
			.await?
			.into_iter()
			.map(|o| AccountDetailOrg {
				uid: o.uid,
				name: o.name,
				kind: o.kind,
				role: o.role,
				app_role: o.app_role,
				accepted: o.accepted_at.is_some(),
			})
			.collect();
		Ok(Some(AccountDetail {
			uid: a.uid,
			email: a.email,
			display_name: a.name,
			handle: a.handle,
			status: a.status,
			activated_at: a.activated_at.map(|t| t.0),
			created_at: a.created_at.0,
			roles,
			orgs,
		}))
	}

	/// The handles of `uids`, for any caller and any account: a handle is public by
	/// definition. Unknown uids and accounts without one are left out.
	///
	/// # Errors
	/// `E-AUTH-TOO-MANY` past [`MAX_HANDLES`] uids.
	pub async fn handles(&self, _ctx: &Ctx, uids: &[AccountId]) -> ClResult<Vec<HandleBody>> {
		if uids.len() > MAX_HANDLES {
			return Err(crate::store::too_many(
				"handles",
				i64::try_from(MAX_HANDLES).unwrap_or(i64::MAX),
			));
		}
		Ok(self
			.store()
			.handles(uids)
			.await?
			.into_iter()
			.map(|(uid, handle)| HandleBody { uid, handle })
			.collect())
	}

	/// The caller's resolved value of an `app.*` `Scope::Account` key: its own row, else the
	/// global chain.
	///
	/// # Errors
	/// `E-CORE-SETTING` for a key that is not an account setting.
	pub async fn account_setting(&self, ctx: &Ctx, key: &str) -> ClResult<SettingValue> {
		let (_, account) = own_setting(&self.app, ctx, key, false)?;
		read_scoped(&self.app, ctx, key, None, Some(account)).await
	}

	/// Writes (or, for `None`, deletes) the caller's row of `key`, which the application must
	/// have declared `user_writable`.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` while impersonating or for a key not declared user-writable;
	/// `E-CORE-SETTING` for a key that is not an account setting or a value that does not parse.
	pub async fn set_account_setting(
		&self,
		ctx: &Ctx,
		key: &str,
		value: Option<&Value>,
	) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let (ty, account) = own_setting(&self.app, ctx, key, true)?;
		let raw = value.map(|v| raw_value(ty, v)).transpose()?;
		write_scoped(&self.app, ctx, key, raw.as_deref(), None, Some(account)).await
	}

	async fn audit_handle(&self, ctx: &Ctx, uid: &AccountId) {
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(uid.as_str()),
			"ACCOUNT_HANDLE_CHANGED",
			None,
		)
		.await;
	}

	// ------------------------------------------------------------ passwords

	/// Mail a password-reset link, if the address belongs to a usable account, or the
	/// activation link if it belongs to a `PENDING` one. Answers the same way whatever the
	/// address, so it cannot be used to find out which are registered.
	pub async fn request_password_reset(
		&self,
		ctx: &Ctx,
		email: &str,
		proof: Option<&pow::Proof>,
	) -> ClResult<()> {
		// The proof of work comes first: everything below — the account lookup and the mail, or
		// the compensating writer round-trip — is work an unauthenticated caller naming any
		// address would otherwise get for free.
		self.require_pow(ctx, "password-reset", proof).await?;
		let email = email.trim().to_lowercase();
		// The `password_reset` bucket is charged by the route layer, keyed on IP rather than the
		// submitted address — which is why it may deny outright: no attacker can park on a
		// victim's address and close their way out.
		let store = self.store();
		let account = store.account_by_email(&email).await?;
		if let Some(account) = &account
			&& account.status == AccountStatus::Pending
		{
			// A never-activated (e.g. imported) account gets its activation mail instead, the
			// same `resend_activation` hit branch; errors swallowed for the reason below.
			if let Err(e) = register::send_activation(&self.app, account).await {
				tracing::error!(
					error = %e,
					account = account.uid.as_str(),
					"could not queue the activation mail"
				);
			}
		} else if let Some(account) = &account
			// A suspended or anonymized account gets no mail, and no different answer.
			&& login::ensure_usable(account).is_ok()
		{
			// Swallowed, as `register` does: a `?` here makes a jobs-insert failure a 5xx on a
			// registered address and `204` on an unknown one, which answers what this route
			// refuses to. The address is deliberately not logged.
			if let Err(e) = reset::send_link(&self.app, account).await {
				tracing::error!(
					error = %e,
					account = account.uid.as_str(),
					"could not queue the password-reset mail"
				);
			}
		} else {
			// The same writer round-trip the hit branch pays, on the same single connection, or
			// the two branches are distinguishable by latency — `NO_ACCOUNT` is 0, so the
			// UPDATE matches no row. The unusable-account branch lands here for the same reason.
			login::record_failure(store.as_ref(), login::NO_ACCOUNT).await?;
		}
		Ok(())
	}

	/// Spend a mailed reset token. Bumps `token_epoch`, signing out every live token, then
	/// signs the caller straight in — unless a confirmed second factor intervenes.
	pub async fn reset_password(
		&self,
		ctx: &Ctx,
		token: &str,
		code: Option<&str>,
		recovery_code: Option<&str>,
		new_password: String,
	) -> ClResult<LoginOutcome> {
		let store = self.store();
		let account = reset::open(&self.app, store.as_ref(), token).await?;
		login::ensure_usable(&account)?;
		register::validate_password(&new_password)?;

		// **Before the write, not after.** A mailed token is one factor; on a confirmed-TOTP
		// account the password must not change until the second is in hand, or a mailbox
		// compromise bumps `token_epoch` and locks the real owner out with no route back.
		if login::has_confirmed_totp(store.as_ref(), &account).await? {
			// A printed recovery code stands in for the authenticator, as in `login_totp`:
			// without it, losing the device *and* the password left no path at all. Terminal
			// once all 8 are spent — regenerating codes is a separate, step-up'd route.
			let second_factor = match (code, recovery_code) {
				(Some(code), _) => Factor::Totp(code),
				(None, Some(recovery)) => Factor::Recovery(recovery),
				(None, None) => {
					// No ticket: the caller re-submits the *mailed* token plus `code` or
					// `recoveryCode`, so there is nothing here for them to redeem.
					return Ok(LoginOutcome::TotpRequired { totp_token: None });
				}
			};
			// The mailed token rations nothing — the same 2-hour link re-opens for every guess,
			// so unbounded 6-digit tries would defeat this factor. Counts, never locks out: a
			// lockout here once refused the correct new password. Its own scope, because
			// sharing `login.totp.account` let a password-holder block the victim's reset.
			self.app
				.limits
				.check(
					&self.app.settings,
					"reset.totp.account",
					&mintworks_core::ratelimit::account_key(account.id),
				)
				.await?;
			let checked = match second_factor {
				Factor::Totp(code) => {
					totp::check_code(&self.app, store.as_ref(), &account, code).await
				}
				Factor::Recovery(recovery) => {
					totp::spend_recovery(store.as_ref(), &account, recovery).await
				}
			};
			if let Err(e) = checked {
				login::record_failure(store.as_ref(), account.id).await?;
				return Err(e);
			}
		}

		let hash = register::hash_password(new_password).await?;
		// Conditional on the epoch `reset::open` verified against, which is what makes the mailed
		// token single-use: both redemptions of a concurrent pair get past `open` on the same
		// snapshot. The loser sees the same "no longer valid" as any spent token.
		if !store.set_password(account.id, account.token_epoch, &hash).await? {
			return Err(activate::bad_token());
		}
		// `set_password` moves `pwd_hash` and `token_epoch` only, so clearing `failed_logins` and
		// stamping `last_login_at` is what makes this the sign-in it is.
		store.record_login_success(account.id, Timestamp::now()).await?;

		// The stored epoch just moved, so the row read above would mint a token that fails
		// verification. Re-read rather than patching the copy.
		let fresh = store.account_by_id(account.id).await?.ok_or_else(activate::bad_token)?;

		// `as_user` because a public route's `Ctx` is `System`, and an audit row with a NULL
		// `account_id` drops out of the subject's own GDPR export.
		mintworks_core::audit::log(
			&self.app.store,
			&ctx.clone().as_user(fresh.id),
			"account",
			Some(fresh.uid.as_str()),
			"PASSWORD_RESET",
			None,
		)
		.await;

		// The ticket on the other branch is deliberately **not** single-use: consuming it needs
		// a `token_epoch` bump or the session table this design does not have. The replay
		// protection that matters is the code's — `advance_totp_step` is monotonic.
		Ok(LoginOutcome::Signed(Box::new(
			token::issue(&self.app, &fresh, Some(Timestamp::now().0)).await?,
		)))
	}

	/// Change the password, presenting the current one — which *is* the step-up, so this
	/// needs no separate one.
	pub async fn change_password(
		&self,
		ctx: &Ctx,
		current: String,
		code: Option<&str>,
		new_password: String,
	) -> ClResult<Tokens> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		// The same gate `step_up` applies: this mints `auth_at = now`, and verifying the password
		// alone granted what `step_up` refuses. One shared function keeps the two from drifting.
		if let Err(e) =
			login::verify_all_factors(&self.app, store.as_ref(), &account, current, code).await
		{
			login::record_failure(store.as_ref(), account.id).await?;
			return Err(e);
		}
		register::validate_password(&new_password)?;

		let hash = register::hash_password(new_password).await?;
		// The account was read at the top of this method and the epoch has not moved since;
		// a concurrent change losing the CAS is the same "your credential just moved under
		// you" as a stale session, so it re-authenticates.
		if !store.set_password(account.id, account.token_epoch, &hash).await? {
			return Err(activate::bad_token());
		}
		let fresh = store.account_by_id(account.id).await?.ok_or_else(activate::bad_token)?;

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(fresh.uid.as_str()),
			"PASSWORD_CHANGED",
			None,
		)
		.await;
		// `issue`, not `issue_in`: `set_password` bumps `token_epoch` and invalidates every token
		// held, so this is a new session, not a continuation. `reset_password` matches.
		token::issue(&self.app, &fresh, Some(Timestamp::now().0)).await
	}

	/// Re-send the activation mail, if the address belongs to a `PENDING` account. Answers
	/// the same way whatever the address, so it cannot be used to enumerate accounts.
	pub async fn resend_activation(
		&self,
		ctx: &Ctx,
		email: &str,
		proof: Option<&pow::Proof>,
	) -> ClResult<()> {
		// Shares the `register` bucket with self-service registration, in [`crate::routes`]:
		// both are the same 3/h/ip budget for creating an account.
		self.require_pow(ctx, "resend-activation", proof).await?;

		let email = email.trim().to_lowercase();
		let store = self.store();
		if let Some(account) = store.account_by_email(&email).await?
			&& account.status == AccountStatus::Pending
		{
			// Swallowed for the same reason the branches below and in `register` are: a 5xx on
			// the hit branch alone is the enumeration answer. The address is not logged.
			if let Err(e) = register::send_activation(&self.app, &account).await {
				tracing::error!(
					error = %e,
					account = account.uid.as_str(),
					"could not queue the activation mail"
				);
			}
		} else {
			// Same reason as `request_password_reset`: the miss branch has to pay for the same
			// writer round-trip, or the latency answers what the response body will not.
			login::record_failure(store.as_ref(), login::NO_ACCOUNT).await?;
		}
		Ok(())
	}

	// ------------------------------------------------------------ second factor

	/// Begin TOTP enrolment. An unconfirmed credential is replaced; a confirmed one has to be
	/// deleted first.
	///
	/// Step-up, like [`Auth::remove_totp`]: an attacker holding a 15-minute stolen access
	/// token on an account with no TOTP could otherwise enrol their own authenticator, and
	/// every future login by the owner — who still knows the password — would be gated on the
	/// attacker's device. A transient token becoming a persistent lockout is the worse half.
	pub async fn enrol_totp(&self, ctx: &Ctx) -> ClResult<totp::Enrolment> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		totp::begin_enrolment(&self.app, self.store().as_ref(), &account).await
	}

	/// Confirm enrolment and hand out the recovery codes, which are shown once and stored
	/// only as argon2id hashes. Step-up, for the reason [`Auth::enrol_totp`] gives:
	/// confirming is the half that actually arms the factor.
	pub async fn confirm_totp(&self, ctx: &Ctx, code: &str) -> ClResult<totp::RecoveryCodes> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		let codes = totp::confirm(&self.app, self.store().as_ref(), &account, code).await?;

		// Never the secret or the codes themselves — only that the factor now exists.
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"TOTP_ENROLLED",
			None,
		)
		.await;
		Ok(codes)
	}

	/// Remove the second factor — step-up required, because this is the exact move an
	/// attacker holding a stolen access token would make.
	pub async fn remove_totp(&self, ctx: &Ctx) -> ClResult<()> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		self.store().delete_totp(account.id).await?;

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"TOTP_REMOVED",
			None,
		)
		.await;
		Ok(())
	}

	// ------------------------------------------------------------ revocation

	/// Move an account's `status`. Operator-only, step-up.
	///
	/// `SUSPENDED` also bumps `token_epoch`, inside
	/// [`crate::store::AuthStore::set_account_status`]: `auth_mw` re-reads the epoch on
	/// privileged paths, but an ordinary read carries on until `exp` otherwise, and suspending
	/// an account is exactly the moment that window is not acceptable. Without this method nothing outside
	/// the tests could ever *reach* `SUSPENDED`, while `login` and `auth_mw` branched on it
	/// throughout. `ANONYMIZED` is refused here: it is erasure's outcome, not a status move.
	pub async fn set_account_status(
		&self,
		ctx: &Ctx,
		account_uid: &str,
		status: AccountStatus,
	) -> ClResult<()> {
		// Read before the transition guards, not after: the `PENDING -> ACTIVE` check below
		// needs the current status, and this is also what answers `E-CORE-NOTFOUND` for an
		// account the caller may not see, before any of them say anything about it.
		let target = self.operator_target(ctx, account_uid).await?;
		// Reachable here, this lever flipped the flag alone — irreversibly, with every personal
		// field intact, no owned-organisation guard and no GDPR receipt. `erase_account` owns it.
		if status == AccountStatus::Anonymized {
			return Err(Error::validation(
				"ANONYMIZED is set by account erasure, not by this route",
			));
		}
		// `activate` refuses a token for an account that already has a `pwd_hash` and `login`
		// refuses a non-ACTIVE one, so `ACTIVE -> PENDING` stranded the account with no route
		// back but another operator call.
		if status == AccountStatus::Pending {
			return Err(Error::validation("PENDING is set by registration, not by this route"));
		}
		// Keyed on `activated_at`, not `target.status == PENDING`: that tested one hop, and
		// `PENDING -> SUSPENDED -> ACTIVE` walked around it into a verified address with a NULL
		// `pwd_hash` and a dead activation token.
		if status == AccountStatus::Active && target.activated_at.is_none() {
			return Err(Error::validation(
				"a PENDING account is activated by its mail link, not by this route",
			));
		}
		// Keyed on `activated_at`, like the guard above: from SUSPENDED, PENDING and ACTIVE are
		// both refused and `activate::payload` signs the status, so the mailed link is dead too —
		// a never-activated account suspended here had no route back but SQL.
		if status == AccountStatus::Suspended && target.activated_at.is_none() {
			return Err(Error::validation(
				"a PENDING account cannot be suspended; it has no route back",
			));
		}
		let store = self.store();
		store.set_account_status(target.id, status).await?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(target.uid.as_str()),
			"STATUS",
			Some(json!({ "status": status.as_str() })),
		)
		.await;
		Ok(())
	}

	/// Invalidate every access and refresh token an account holds, leaving it usable: the
	/// password still works and the next login mints a token at the new epoch. Operator-only,
	/// step-up.
	pub async fn revoke_tokens(&self, ctx: &Ctx, account_uid: &str) -> ClResult<()> {
		let target = self.operator_target(ctx, account_uid).await?;
		self.store().bump_token_epoch(target.id).await?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(target.uid.as_str()),
			"REVOKE",
			None,
		)
		.await;
		Ok(())
	}

	/// Whether a grant by `ctx` on `org_id` at `rank` may reach descendants: only when the granter
	/// reaches them at `rank` or above, so a non-inheriting admin cannot hand out reach it lacks.
	/// An unescalated `Operator`/`System` is uncapped; an escalated one answers for `on_behalf_of`.
	async fn grant_inherits(
		&self,
		ctx: &Ctx,
		org_id: i64,
		rank: Role,
		inherit: bool,
	) -> ClResult<bool> {
		if root_inherits(&self.app, org_id).await? {
			return Ok(true);
		}
		if !inherit {
			return Ok(false);
		}
		let granter = match ctx.actor {
			Actor::Operator { .. } | Actor::System { .. } if !ctx.is_escalated() => {
				return Ok(true);
			}
			Actor::System { .. } => match ctx.on_behalf_of {
				Some(id) => id,
				None => return Ok(false),
			},
			// A key is bound to its own org (`auth_mw::member_role_on`), never its descendants.
			Actor::Key { .. } => return Ok(false),
			_ => match ctx.actor.account_id() {
				Some(id) => id,
				None => return Ok(false),
			},
		};
		Ok(self.app.store.org_reach_role(granter, org_id).await? >= Some(rank))
	}

	/// An `org_invite`'s `params`, with `inherits: false` when the minter may not pass reach.
	async fn invite_params(
		&self,
		ctx: &Ctx,
		org_id: i64,
		role: Role,
		mut params: Value,
	) -> ClResult<Value> {
		if !self.grant_inherits(ctx, org_id, role, true).await? {
			params["inherits"] = json!(false);
		}
		Ok(params)
	}

	/// Changing or removing a holder who reaches descendants as ADMIN+ needs that reach yourself:
	/// otherwise a non-inheriting admin strips rights over orgs it cannot see.
	async fn guard_reach(&self, ctx: &Ctx, org_id: i64, target_id: i64) -> ClResult<()> {
		match self.app.store.org_reach_role(target_id, org_id).await? {
			Some(r) if r >= Role::Admin && !self.grant_inherits(ctx, org_id, r, true).await? => {
				Err(forbidden())
			}
			_ => Ok(()),
		}
	}

	/// Every root-org membership change — a grant, since even `MEMBER` reads every org, and any
	/// removal — needs a real operator with step-up: an escalated ctx fails `require_operator`,
	/// a key or impersonation token `require_stepup`.
	async fn guard_root_grant(&self, ctx: &Ctx, org_id: i64) -> ClResult<()> {
		if org_id != self.app.store.root_org_id().await? {
			return Ok(());
		}
		require_operator(&self.app, ctx).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await
	}

	/// The shared gate of the two methods above: operator, step-up, then the subject. An
	/// unknown uid is `E-CORE-NOTFOUND`, never `403` — the same rule `set_member_role` follows.
	async fn operator_target(&self, ctx: &Ctx, account_uid: &str) -> ClResult<Account> {
		mintworks_core::auth_mw::require_operator(&self.app, ctx).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		self.store()
			.account_by_uid(&AccountId::parse(account_uid)?)
			.await?
			.ok_or(Error::NotFound)
	}

	// ------------------------------------------------------------ consent and GDPR

	/// Publish a legal document version. Operator-only **and step-up**: a new version makes
	/// `consents_required` non-empty for every account at once, so it gates the whole product
	/// behind the consent screen — not something a stolen access token gets to do.
	/// (`Actor::System` is exempt from step-up, so a consumer seeding the first TOS from its
	/// own boot code is unaffected.) This is the text every account's consent is evidence
	/// against.
	///
	/// **The framework does not seed one.** `register` refuses every account until a current
	/// `TOS` and `PRIVACY` exist (`register::check_consents`), so a fresh deployment must call
	/// this before anybody can sign up — what to publish, in which locales, and from when is
	/// the consumer application's decision, not the framework's, which is why this is a handle
	/// method with no route behind it.
	///
	/// `sha256` is computed here, over `body`, so a caller cannot record a hash that does not
	/// match the text it publishes. Re-publishing an existing `(kind, locale, version)` is a
	/// `409` — a shipped version is evidence and is never rewritten in place; supersede it
	/// with a new `version`.
	pub async fn publish_legal_document(
		&self,
		ctx: &Ctx,
		new: consent::PublishLegalDoc,
	) -> ClResult<consent::LegalDocSummary> {
		mintworks_core::auth_mw::require_operator(&self.app, ctx).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;

		// The locale is interpolated into an email-template path elsewhere and `legal_docs`
		// has no CHECK on it, so it goes through the same gate `register` uses.
		if !register::is_locale(&new.locale) {
			return Err(Error::validation("unsupported locale"));
		}
		bounded("version", &new.version, 40)?;
		bounded("title", &new.title, 200)?;
		bounded_multiline("body", &new.body, 1_000_000)?;
		if !consent::known(&self.app, &new.kind) {
			return Err(consent::unknown_kind());
		}

		let sha256 = hex::encode(Sha256::digest(new.body.as_bytes()));
		let store = self.store();
		store
			.insert_legal_doc(&NewLegalDoc {
				kind: new.kind.clone(),
				locale: new.locale.clone(),
				version: new.version.clone(),
				title: new.title,
				body: new.body,
				sha256: sha256.clone(),
				effective_from: new.effective_from,
			})
			.await?;
		crate::token::invalidate_legal_docs();

		// `legal_docs` has no `uid` column, so the identifying triple goes in `detail`.
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"legal_doc",
			None,
			"LEGAL_DOC_PUBLISHED",
			Some(serde_json::json!({
				"kind": new.kind,
				"locale": new.locale,
				"version": new.version,
			})),
		)
		.await;

		Ok(consent::LegalDocSummary {
			kind: new.kind,
			locale: new.locale,
			version: new.version,
			sha256,
			effective_from: new.effective_from,
		})
	}

	/// The version of a legal document currently in force: the highest whose `effective_from`
	/// has passed. Public — no `ctx.actor` is required.
	pub async fn legal_document(
		&self,
		ctx: &Ctx,
		kind: LegalKind,
		locale: Option<&str>,
	) -> ClResult<consent::LegalBody> {
		// A signed-in caller gets their **own** locale; only an anonymous one may choose.
		// `record_consent` anchors evidence on `account.locale` and versions collide across
		// locales, so `?locale=en` on a `hu` account recorded the wrong row's hash as evidence.
		let store = self.store();
		let account_locale = match ctx.actor.account_id() {
			Some(id) => store.account_by_id(id).await?.map(|a| a.locale),
			None => None,
		};
		let locale = account_locale.as_deref().or(locale).unwrap_or(DEFAULT_LOCALE);
		let doc = store
			.current_legal_doc(kind, locale, Timestamp::now())
			.await?
			// `Error::NotFound`, not a hand-rolled `E-CORE-NOT-FOUND`: `mintworks-core` owns the
			// `E-CORE-*` namespace and the registry carries no such spelling.
			.ok_or(Error::NotFound)?;
		Ok(consent::LegalBody {
			kind: doc.kind,
			locale: doc.locale,
			version: doc.version,
			title: doc.title,
			body: doc.body,
			sha256: doc.sha256,
			effective_from: doc.effective_from,
		})
	}

	/// The latest consent row per `(kind, org)` for the calling account — one row per
	/// scope, not one per kind. A grant carrying an `orgUid` used to be shadowed by any
	/// later grant of the same kind in another org, which made it invisible here and
	/// unreachable from `withdraw_consent`. See `AuthStore::latest_consent`.
	pub async fn list_consents(&self, ctx: &Ctx) -> ClResult<Vec<ConsentBody>> {
		let account = self.actor_account(ctx).await?;
		Ok(self
			.store()
			.list_consents(account.id)
			.await?
			.into_iter()
			.map(|c| ConsentBody {
				kind: c.kind,
				doc_version: c.doc_version,
				doc_sha256: c.doc_sha256,
				granted: c.granted,
				at: c.at,
				withdrawn_at: c.withdrawn_at,
				org_uid: c.org_uid.map(OrgId::into_string),
			})
			.collect())
	}

	/// Stamp `withdrawn_at`. The row itself stays: it is evidence, and §8.2 keeps `consents`
	/// out of every erasure path.
	pub async fn withdraw_consent(&self, ctx: &Ctx, kind: LegalKind) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		if !consent::withdrawable(&self.app, &kind) {
			return Err(Error::conflict(
				"that document cannot be withdrawn while the account is active — delete the \
				 account instead",
			));
		}
		// The caller's current scope first, then the account-wide row. Without the org in the
		// lookup, withdrawing in B left A's grant in force with no way to reach it; without the
		// fallback, a caller inside any org could no longer withdraw an account-wide one.
		let scoped = match ctx.org_id {
			Some(t) => store.latest_consent(account.id, kind.clone(), Some(t)).await?,
			None => None,
		};
		let consent = match scoped {
			Some(c) => c,
			None => store
				.latest_consent(account.id, kind.clone(), None)
				.await?
				.ok_or_else(|| Error::conflict("that document was never accepted"))?,
		};
		if !store.withdraw_consent(consent.id, Timestamp::now()).await? {
			return Err(Error::conflict("that consent was already withdrawn"));
		}

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"consent",
			Some(account.uid.as_str()),
			"CONSENT_WITHDRAWN",
			Some(json!({ "kind": kind })),
		)
		.await;
		Ok(())
	}

	/// Record an acceptance of the wording **currently in force**. A `version` that is not the
	/// one in force is a conflict: the row would otherwise be evidence about text nobody saw.
	pub async fn record_consent(&self, ctx: &Ctx, req: &ConsentGrant) -> ClResult<ConsentBody> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let store = self.store();
		let now = Timestamp::now();

		if !consent::known(&self.app, &req.kind) {
			return Err(consent::unknown_kind());
		}
		let doc = store
			.current_legal_doc(req.kind.clone(), &account.locale, now)
			.await?
			.ok_or_else(|| Error::validation("no version of that document is in force"))?;
		if doc.version != req.version {
			return Err(Error::conflict("that version of the document is no longer in force"));
		}
		// Mandatory: the only thing tying the stored row to the wording actually read. Versions
		// collide across locales, so the version check alone passed on wrong-language text.
		// `Option` on the wire so a missing field is `E-CORE-VALIDATION`, not a 400 with no code.
		let Some(presented) = &req.doc_sha256 else {
			return Err(Error::validation("docSha256 is required"));
		};
		if presented != &doc.sha256 {
			return Err(Error::conflict(format!(
				"the document presented ({presented}) is not the {} text in force ({})",
				account.locale, doc.sha256
			)));
		}

		// `consents_required` reads `latest_consent(account, kind, None)`, so an org-scoped
		// `TOS` satisfied nothing and left every gated route `403` while `GET /api/consents`
		// reported it recorded. Read from `required_kinds` so a required app kind cannot slip past.
		if req.org_uid.is_some() && consent::required_kinds(&self.app).contains(&req.kind) {
			return Err(Error::coded(
				StatusCode::BAD_REQUEST,
				"E-AUTH-CONSENT-SCOPE",
				"a required document is account-wide and cannot be recorded against an org",
			));
		}

		let org_id = match &req.org_uid {
			Some(uid) => {
				// Both branches are `E-CORE-NOTFOUND`: a `400` for an unknown uid beside a
				// `403` for a real one let any user enumerate valid `org_` uids.
				let org = store.org_by_uid(&OrgId::parse(uid)?).await?.ok_or(Error::NotFound)?;
				store
					.accepted_membership_role(org.id, account.id)
					.await?
					.ok_or(Error::NotFound)?;
				Some(org.id)
			}
			None => None,
		};

		store
			.record_consent(
				&NewConsent {
					account_id: account.id,
					org_id,
					kind: req.kind.clone(),
					legal_doc_id: Some(doc.id),
					doc_version: doc.version.clone(),
					doc_sha256: doc.sha256.clone(),
					granted: true,
					ip: ctx.ip.map(|ip| ip.to_string()),
					user_agent: req.user_agent.clone(),
				},
				now,
			)
			.await?;

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"consent",
			Some(account.uid.as_str()),
			"CONSENT_GRANTED",
			Some(json!({ "kind": req.kind, "version": doc.version })),
		)
		.await;
		Ok(ConsentBody {
			kind: doc.kind,
			doc_version: doc.version,
			doc_sha256: doc.sha256,
			granted: true,
			at: now,
			withdrawn_at: None,
			org_uid: req.org_uid.clone(),
		})
	}

	/// Every row concerning the caller, as one JSON document, plus the account uid the
	/// download is named after.
	///
	/// **Step-up and rate limited** — the `account_export` budget rides on the route layer in
	/// [`crate::routes`]. It is a whole-database read that was reachable with nothing but a stolen
	/// 15-minute access token. Scoped to the caller's *personal* org: an organisation the
	/// account merely owns holds other members' rows, which are not this data subject's to receive.
	///
	/// [`crate::gdpr::EXPORT`] names every section, its scope and its columns; the store
	/// returns one row array per section and knows nothing about the document.
	pub async fn export_account(&self, ctx: &Ctx) -> ClResult<(AccountId, Value)> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		// `export_account` holds one reader transaction for the whole dump and the pool has
		// five, while the rate limit is per *account* — five concurrent exporters starved every
		// other authenticated request into `E-CORE-UNAVAILABLE`.
		let rows = {
			let _permit = EXPORTS
				.acquire()
				.await
				.map_err(|e| Error::internal(format!("export semaphore closed: {e}")))?;
			self.store().export_account(account.id, gdpr::EXPORT).await?
		};
		let Value::Object(doc) = gdpr::document(rows)? else {
			return Err(Error::internal("export document is not an object"));
		};
		let input = crate::hooks::ExportInput::new(account.uid.clone(), doc);
		run::<crate::hooks::AccountExport>(&self.app, ctx, &input).await?;
		let doc = input.into_document()?;

		// `AUDIT_EXPORT`, the action `001_core.sql` names in its `audit_logs.action` comment:
		// dumping every invoice, payment and consent row for an account has to leave a trace.
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"AUDIT_EXPORT",
			None,
		)
		.await;
		Ok((account.uid, doc))
	}

	/// Anonymize the caller's account. **Step-up**, and irreversible: the account can never
	/// authenticate again.
	///
	/// `confirm_email` must match the account's own address — a deliberate, typed
	/// confirmation rather than a boolean flag. What is erased is the closed column allowlist
	/// [`crate::gdpr::ERASURE`], which is also where an invoice row's absence from it is
	/// explained.
	///
	/// # Errors
	/// `409 E-AUTH-OWNER-ERASURE` while the account owns any organisation. The
	/// message names their uids; ownership must be transferred or the organisation deleted
	/// first. See [`crate::store::AuthStore::owned_shared_orgs`].
	pub async fn erase_account(&self, ctx: &Ctx, confirm_email: &str) -> ClResult<Erasure> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;

		if !confirm_email.trim().eq_ignore_ascii_case(&account.email) {
			return Err(Error::validation("confirmEmail must match the account's own address"));
		}
		self.anonymize(ctx, account).await
	}

	/// Anonymize any account as the deployment — an operator or import job. Only an `Actor::System`
	/// that is not escalated (`require_framework`); no step-up or typed email, since the caller is
	/// not the account holder. It reaches every account, operators and root-org members included.
	/// Otherwise exactly [`Auth::erase_account`]: the same owned-org refusal, hooks, audit and
	/// membership removal.
	pub async fn erase_account_system(&self, ctx: &Ctx, acc: &AccountId) -> ClResult<Erasure> {
		require_framework(ctx)?;
		let account = self.store().account_by_uid(acc).await?.ok_or(Error::NotFound)?;
		self.anonymize(ctx, account).await
	}

	/// The tail [`Auth::erase_account`] and [`Auth::erase_account_system`] share, once the
	/// caller has been allowed to erase `account`.
	async fn anonymize(&self, ctx: &Ctx, account: Account) -> ClResult<Erasure> {
		// Erasure is one-way; [`crate::store::AuthStore::set_account_status`]'s doc is the other
		// half. No longer enforced in the database — `trg_account_no_unerase` is gone.
		if account.status == AccountStatus::Anonymized {
			return Err(Error::conflict("this account has already been anonymized"));
		}

		let store = self.store();
		// Refused rather than allowed to orphan the organisation: `anonymize_account` scrubs the
		// personal org only, so an org this account owns would keep pointing at the erased row.
		// `transfer_ownership` and `delete_org` are the two ways out, and the message names them.
		let owned = store.owned_shared_orgs(account.id).await?;
		if !owned.is_empty() {
			let uids = owned.iter().map(|t| t.uid.as_str()).collect::<Vec<_>>().join(", ");
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-AUTH-OWNER-ERASURE",
				format!(
					"this account owns {uids}; POST /api/org/transfer-ownership or \
					 DELETE /api/orgs/{{uid}} before erasing the account"
				),
			));
		}

		// Before anonymising, never after: a failed hook then leaves a retryable account rather
		// than app-DB personal data behind an already-erased one. Hooks are idempotent.
		run::<crate::hooks::AccountErase>(&self.app, ctx, &account.uid).await?;

		let now = Timestamp::now();
		// The pre-check above is the message; this is the guarantee. It re-runs the same
		// predicate inside the write transaction, which the reader-pool check cannot.
		if !store.anonymize_account(account.id, now, &gdpr::ERASURE).await? {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-AUTH-OWNER-ERASURE",
				"this account acquired an organisation while it was being erased",
			));
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"ACCOUNT_ANONYMIZED",
			None,
		)
		.await;
		// After anonymising: a refused erasure must keep its memberships. A failure here is
		// logged, since the account is already erased and a retry is refused as a conflict.
		if let Err(e) = self.drop_memberships(ctx, &account).await {
			tracing::error!(account = account.uid.as_str(), "erasure membership removal: {e}");
		}

		Ok(Erasure {
			status: AccountStatus::Anonymized,
			anonymized_at: now,
			retained_until: gdpr::retained_until(now)?,
			// ponytail: the true floor is 8 years from the last invoice's *issue* year, which
			// lives in `mintworks-invoice` and this crate cannot reach. Erasure year is a safe
			// over-estimate; narrow it when a retention hook exists.
			retained_because: format!(
				"invoice retention (Számv. tv. 169. §), {} years from the end of the year of \
				 erasure — at or after the last invoice's issue year, so never below the \
				 statutory floor",
				gdpr::RETENTION_YEARS
			),
		})
	}

	// -- api keys

	/// Mints a key. Step-up required: a credential that outlives the session must not be
	/// creatable from a session that cannot re-prove itself.
	pub async fn create_api_key(
		&self,
		ctx: &Ctx,
		name: &str,
		scopes: &[String],
		expires_at: Option<Timestamp>,
	) -> ClResult<apikey::MintedKey> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		// `active_of`, not `admin_of`: any member may hold a key. The containment is the scope
		// set — a key carries no role of its own, and `auth_mw` re-reads the membership on every
		// request, so a key can never exceed the reach of the account that minted it.
		let (account, org, _) = self.active_of(ctx).await?;
		bounded("name", name, MAX_NAME_CHARS)?;
		let scopes = self.checked_scopes(scopes)?;
		let store = self.store();

		let max = self.app.settings.int("auth.api_keys_max").await?;

		let days = self.app.settings.int("auth.api_key_max_days").await?;
		let now = Timestamp::now();
		let ceiling = Timestamp(now.0 + days * 86_400);
		let expires_at = match expires_at {
			Some(at) if at.0 > ceiling.0 => {
				return Err(Error::validation(format!(
					"expiresAt is at most {days} days from now"
				)));
			}
			Some(at) if at.0 <= now.0 => {
				return Err(Error::validation("expiresAt is in the past"));
			}
			Some(at) => Some(at),
			None => Some(ceiling),
		};

		// Prefix and secret are independent: the prefix is public and is the lookup handle, so
		// deriving it from the secret would hand a prefix reader 48 of the 256 bits the digest
		// comparison rests on.
		let mut secret = [0u8; 32];
		let mut tag = [0u8; 6];
		mintworks_core::crypto::fill_random(&mut secret);
		mintworks_core::crypto::fill_random(&mut tag);
		let prefix = B64.encode(tag);
		let key = format!("sk_{prefix}_{}", B64.encode(secret));

		let Some(row) = store
			.create_api_key(
				&NewApiKey {
					org_id: org.id,
					account_id: account.id,
					name: name.trim().to_owned(),
					prefix,
					key_hash: hex::encode(Sha256::digest(key.as_bytes())),
					scopes: serde_json::to_string(&scopes)
						.map_err(|e| Error::internal(e.to_string()))?,
					expires_at,
				},
				max,
			)
			.await?
		else {
			return Err(Error::conflict(format!("at most {max} live API keys per org")));
		};

		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"api_key",
			Some(row.uid.as_str()),
			"API_KEY_CREATED",
			Some(json!({ "scopes": scopes, "expiresAt": expires_at.map(|t| t.0) })),
		)
		.await;

		Ok(apikey::MintedKey {
			uid: row.uid.as_str().to_owned(),
			name: row.name,
			prefix: row.prefix,
			key,
			scopes,
			created_at: row.created_at,
			expires_at: row.expires_at,
		})
	}

	/// The org's live keys, newest last. Revoked rows stay in the table — they are the trail — but
	/// never appear here. Org-wide **for an admin**; a plain member sees only their own, because a
	/// key list is a revocation surface.
	pub async fn list_api_keys(&self, ctx: &Ctx) -> ClResult<Vec<apikey::ApiKeyView>> {
		let (account, org, role) = self.active_of(ctx).await?;
		Ok(self
			.store()
			.api_keys_for_org(org.id)
			.await?
			.into_iter()
			.filter(|k| role >= Role::Admin || k.account_id == account.id)
			// An expired key is already in the export and the audit log, so it goes the way of a
			// revoked one: these are the org's live keys.
			.filter(|k| {
				k.revoked_at.is_none() && k.expires_at.is_none_or(|e| e.0 > Timestamp::now().0)
			})
			.map(|k| apikey::ApiKeyView {
				uid: k.uid.as_str().to_owned(),
				name: k.name,
				prefix: k.prefix,
				scopes: serde_json::from_str(&k.scopes).unwrap_or_default(),
				last_used_at: k.last_used_at,
				expires_at: k.expires_at,
				created_at: k.created_at,
			})
			.collect())
	}

	/// The key `uid` names, once the caller is allowed to act on it. Its holder always may; anyone
	/// else needs `ADMIN` on the org, because a key is an org credential but revoking one is not
	/// every member's to do. A key of another org is `E-CORE-NOTFOUND`, never a 403.
	async fn own_or_admin_key(&self, ctx: &Ctx, uid: &ApiKeyId) -> ClResult<ApiKey> {
		let (account, org, role) = self.active_of(ctx).await?;
		let key = self
			.store()
			.api_keys_for_org(org.id)
			.await?
			.into_iter()
			.find(|k| k.uid.as_str() == uid.as_str())
			.ok_or(Error::NotFound)?;
		if key.account_id != account.id && role < Role::Admin {
			return Err(Error::NotFound);
		}
		Ok(key)
	}

	/// What a mint may ask for: the prefixes the deployment registered through `.scope(…)`.
	/// Prefixes only — the verb follows the request method at the route.
	pub async fn api_key_scopes(&self, ctx: &Ctx) -> ClResult<Vec<String>> {
		self.active_of(ctx).await?;
		Ok(self.app.route_scopes.iter().map(|p| (*p).to_owned()).collect())
	}

	/// Renames a key. No step-up: it grants nothing. A key the caller is not allowed to touch is an
	/// `E-CORE-NOTFOUND`, never a 403, which would say the key exists.
	pub async fn rename_api_key(&self, ctx: &Ctx, uid: &str, name: &str) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let (_, org, _) = self.active_of(ctx).await?;
		bounded("name", name, MAX_NAME_CHARS)?;
		let uid = ApiKeyId::parse(uid).map_err(|_| Error::NotFound)?;
		self.own_or_admin_key(ctx, &uid).await?;
		if !self.store().rename_api_key(org.id, &uid, name.trim()).await? {
			return Err(Error::NotFound);
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"api_key",
			Some(uid.as_str()),
			"API_KEY_RENAMED",
			None,
		)
		.await;
		Ok(())
	}

	/// Revokes a key. **No** step-up: revocation is the emergency action, and gating it
	/// behind a re-auth keeps a leaked key live for the length of that re-auth.
	pub async fn revoke_api_key(&self, ctx: &Ctx, uid: &str) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let (_, org, _) = self.active_of(ctx).await?;
		let uid = ApiKeyId::parse(uid).map_err(|_| Error::NotFound)?;
		self.own_or_admin_key(ctx, &uid).await?;
		if !self.store().revoke_api_key(org.id, &uid, Timestamp::now()).await? {
			return Err(Error::NotFound);
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"api_key",
			Some(uid.as_str()),
			"API_KEY_REVOKED",
			None,
		)
		.await;
		Ok(())
	}

	/// One `<prefix>:<read|write>` per entry, each a prefix the deployment registered. An unknown
	/// prefix is refused rather than stored: a typo would otherwise mint a key dead on arrival.
	fn checked_scopes(&self, scopes: &[String]) -> ClResult<Vec<String>> {
		let mut out: Vec<String> = Vec::new();
		for scope in scopes {
			let (prefix, verb) = scope.split_once(':').ok_or_else(|| {
				Error::validation(format!("scope {scope:?} is not <prefix>:<verb>"))
			})?;
			if !matches!(verb, "read" | "write") {
				return Err(Error::validation(format!(
					"scope {scope:?} must end in :read or :write"
				)));
			}
			if !self.app.route_scopes.contains(prefix) {
				return Err(Error::validation(format!("no route prefix {prefix:?} is registered")));
			}
			if !out.iter().any(|seen| seen == scope) {
				out.push(scope.clone());
			}
		}
		if out.is_empty() {
			return Err(Error::validation("at least one scope is required"));
		}
		Ok(out)
	}

	// -- passkeys

	/// The options for enrolling a passkey, plus the blob carrying their challenge state. Step-up
	/// required, for the reason minting a key needs it: a passkey is a first factor.
	pub async fn begin_passkey_registration(&self, ctx: &Ctx) -> ClResult<(Value, String)> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		let existing = self.store().webauthn_for_account(account.id).await?;
		let max = self.app.settings.int("auth.webauthn_max").await?;
		if i64::try_from(existing.len()).unwrap_or(i64::MAX) >= max {
			return Err(Error::conflict(format!("at most {max} passkeys per account")));
		}
		let display = account.name.as_deref().unwrap_or(&account.email).to_owned();
		webauthn::registration_challenge(
			&self.app,
			account.uid.as_str(),
			&account.email,
			&display,
			webauthn::exclude_ids(&existing)?,
		)
		.await
	}

	/// Stores the credential a finished registration produced. The name defaults from the
	/// `User-Agent`: a user who has not used the credential yet has nothing to call it, and five
	/// rows called "Passkey" is a list nobody can act on.
	pub async fn finish_passkey_registration(
		&self,
		ctx: &Ctx,
		body: webauthn::RegisterBody,
		user_agent: Option<&str>,
	) -> ClResult<PasskeyView> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		let passkey =
			webauthn::finish_registration(&self.app, &body.blob, &body.registration).await?;
		let name = match body.name.as_deref().map(str::trim) {
			Some(given) if !given.is_empty() => given.to_owned(),
			_ => webauthn::name_from_user_agent(user_agent),
		};
		bounded("name", &name, MAX_NAME_CHARS)?;
		let new = NewWebauthnCredential {
			account_id: account.id,
			credential_id: webauthn::credential_id_str(passkey.cred_id()),
			credential: serde_json::to_string(&passkey)
				.map_err(|e| Error::internal(e.to_string()))?,
			name,
			created_at: Timestamp::now(),
		};
		// Re-read at the insert, not only at the challenge: the two ends of one registration are
		// separate requests, so the challenge-time check is an early refusal and this is the cap.
		let max = self.app.settings.int("auth.webauthn_max").await?;
		let Some(row) = self.store().put_webauthn_credential(&new, max).await? else {
			return Err(Error::conflict(format!("at most {max} passkeys per account")));
		};
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"passkey",
			Some(&new.credential_id),
			"PASSKEY_REGISTERED",
			None,
		)
		.await;
		Ok(passkey_view(&row))
	}

	/// The management list. `lastUsedAt` is what tells a user which of five credentials is the one
	/// they actually reach for.
	pub async fn list_passkeys(&self, ctx: &Ctx) -> ClResult<Vec<PasskeyView>> {
		let account = self.actor_account(ctx).await?;
		Ok(self
			.store()
			.webauthn_for_account(account.id)
			.await?
			.iter()
			.map(passkey_view)
			.collect())
	}

	/// Renames a credential. No step-up: it grants nothing. Another account's credential id is an
	/// `E-CORE-NOTFOUND`, never a 403, which would confirm it exists.
	pub async fn rename_passkey(&self, ctx: &Ctx, credential_id: &str, name: &str) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		bounded("name", name, MAX_NAME_CHARS)?;
		if !self.store().rename_webauthn(account.id, credential_id, name.trim()).await? {
			return Err(Error::NotFound);
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"passkey",
			Some(credential_id),
			"PASSKEY_RENAMED",
			None,
		)
		.await;
		Ok(())
	}

	/// Removes a credential. Step-up required, unlike revoking an API key: a key is a machine
	/// credential whose leak is an emergency, while removing a passkey is the user taking away one
	/// of their own ways back in.
	pub async fn remove_passkey(&self, ctx: &Ctx, credential_id: &str) -> ClResult<()> {
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let account = self.actor_account(ctx).await?;
		if !self.store().delete_webauthn(account.id, credential_id).await? {
			return Err(Error::NotFound);
		}
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"passkey",
			Some(credential_id),
			"PASSKEY_REMOVED",
			None,
		)
		.await;
		Ok(())
	}

	/// `GET /api/auth/wa/login/challenge` — public, so `ctx` is `Actor::Public` and names nobody.
	/// Usernameless by design: answering "which credentials does this address have" before
	/// authenticating anyone is the enumeration surface the whole flow is built to avoid.
	pub async fn begin_passkey_login(&self, _ctx: &Ctx) -> ClResult<(Value, String)> {
		webauthn::login_challenge(&self.app).await
	}

	/// Completes a usernameless login. A passkey is a complete first factor, so this mints
	/// `auth_at = now` with no TOTP step behind it: the user verification the authenticator
	/// asserted *is* the second factor, and `verify_assertion` proves it server-side first.
	pub async fn passkey_login(&self, ctx: &Ctx, body: webauthn::LoginBody) -> ClResult<Tokens> {
		let (account, credential_id, credential) =
			self.verify_assertion(&body.assertion, &body.blob, None).await?;
		self.store()
			.touch_webauthn(&credential_id, &credential, Timestamp::now())
			.await?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			"PASSKEY_LOGIN",
			Some(json!({ "credentialId": credential_id })),
		)
		.await;
		token::issue(&self.app, &account, Some(Timestamp::now().0)).await
	}

	/// The passkey half of `step_up`. Nothing is minted here: the caller's own assertion has proved
	/// the account, and `step_up` mints the token.
	async fn step_up_passkey(
		&self,
		account: &Account,
		proof: webauthn::StepUpProof,
	) -> ClResult<()> {
		let (_, credential_id, credential) =
			self.verify_assertion(&proof.assertion, &proof.blob, Some(account.id)).await?;
		self.store()
			.touch_webauthn(&credential_id, &credential, Timestamp::now())
			.await?;
		Ok(())
	}

	/// Resolves an assertion to its account and verifies it, without a `Ctx`: the credential names
	/// the account, and `expect` — the calling account on the step-up path — is checked against it.
	/// Returns the account, the credential id, and the credential re-serialized for write-back.
	async fn verify_assertion(
		&self,
		assertion: &PublicKeyCredential,
		blob: &str,
		expect: Option<i64>,
	) -> ClResult<(Account, String, String)> {
		// The challenge is opened — and its `jti` spent — before the credential is resolved, so an
		// assertion naming an unknown credential id cannot leave its blob replayable.
		let state = webauthn::open(&self.app, blob).await?;
		let store = self.store();
		let credential_id = assertion.id.clone();
		let row = store
			.webauthn_by_credential_id(&credential_id)
			.await?
			.ok_or_else(assertion_refused)?;
		let account = store
			.account_by_id(row.account_id)
			.await?
			.filter(|a| a.status == AccountStatus::Active)
			.ok_or_else(assertion_refused)?;
		// An assertion for one account is not a step-up for another, and both refusals answer
		// alike so a stolen token cannot probe which credential ids exist.
		if expect.is_some_and(|id| id != account.id) {
			return Err(assertion_refused());
		}
		let passkey = webauthn::passkey(&row.credential)?;
		let credential = webauthn::finish_login(&self.app, state, assertion, &passkey).await?;
		Ok((account, credential_id, credential))
	}

	// -- qr login

	/// Start a QR login for an anonymous desktop. No `Ctx` use beyond the address the approving
	/// phone will be shown, and nothing about the caller is stored against an account: there is no
	/// account yet, and pre-binding one is the enumeration surface the flow avoids.
	pub fn qr_init(&self, ctx: &Ctx, user_agent: Option<&str>) -> ClResult<qr::InitResponse> {
		qr::init(ctx, user_agent)
	}

	/// Long-poll one QR login. Deliberately `Ctx`-free: the `x-qr-secret` the initiating browser
	/// holds is the whole credential, and that browser is anonymous until its session is approved,
	/// so there is no actor to derive a permission from.
	pub async fn qr_status(
		&self,
		session_id: &str,
		secret: &str,
		wait: Option<u64>,
	) -> ClResult<qr::Status> {
		qr::status(session_id, secret, wait.unwrap_or(qr::POLL_DEFAULT_SECONDS)).await
	}

	/// What the approving phone sees. Opens with `actor_account` so a caller with a public `Ctx`
	/// cannot read a stranger's device details — the bundle's `require_auth` is not the check.
	pub async fn qr_details(&self, ctx: &Ctx, session_id: &str) -> ClResult<qr::QrDetails> {
		self.actor_account(ctx).await?;
		qr::details(session_id)
	}

	/// Record the answer, minting for the **approving** account. `auth_at: None`, so a session born
	/// from a QR cannot reach a step-up route until the desktop re-proves itself: a QR photographed
	/// off a café screen cannot mint an API key or change a password.
	pub async fn qr_respond(
		&self,
		ctx: &Ctx,
		session_id: &str,
		approved: bool,
		match_code: &str,
	) -> ClResult<()> {
		refuse_impersonation(ctx)?;
		let account = self.actor_account(ctx).await?;
		let tokens = if approved {
			Some(Box::new(token::issue(&self.app, &account, None).await?))
		} else {
			None
		};
		// Resolve before auditing: a `409 E-AUTH-QR-STATE` writes nothing, so the trail holds
		// only the answers that were accepted.
		qr::resolve(session_id, tokens, match_code)?;
		mintworks_core::audit::log(
			&self.app.store,
			ctx,
			"account",
			Some(account.uid.as_str()),
			if approved { "QR_LOGIN_APPROVED" } else { "QR_LOGIN_DENIED" },
			None,
		)
		.await;
		Ok(())
	}
}

/// The management-list shape. `credential` is absent on purpose: it is the whole serialized
/// public key, and the caller already knows which credential it asked about.
/// The registration consent rows for `docs`, given by the person (no org). `account_id` is
/// filled in by the store, inside the account's own transaction.
fn new_consents(ctx: &Ctx, docs: &[LegalDoc], user_agent: Option<&str>) -> Vec<NewConsent> {
	docs.iter()
		.map(|doc| NewConsent {
			account_id: 0,
			org_id: None,
			kind: doc.kind.clone(),
			legal_doc_id: Some(doc.id),
			doc_version: doc.version.clone(),
			doc_sha256: doc.sha256.clone(),
			granted: true,
			ip: ctx.ip.map(|ip| ip.to_string()),
			user_agent: user_agent.map(str::to_owned),
		})
		.collect()
}

fn passkey_view(row: &WebauthnCredential) -> PasskeyView {
	PasskeyView {
		credential_id: row.credential_id.clone(),
		name: row.name.clone(),
		created_at: row.created_at,
		last_used_at: row.last_used_at,
	}
}

/// One message for every way an assertion can fail past the lookup — unknown credential id,
/// suspended account, another account's credential — so none of them is distinguishable.
fn assertion_refused() -> Error {
	Error::coded(StatusCode::UNAUTHORIZED, "E-AUTH-WEBAUTHN", "the passkey assertion was refused")
}

#[cfg(test)]
mod tests {
	use super::{MAX_NAME_CHARS, bounded, bounded_multiline};

	/// A `display_name` reaches `{{name}}`, which the `.txt.hbs` templates render through
	/// `register_escape_fn(handlebars::no_escape)`, so a newline injects lines into the mail.
	#[test]
	fn a_name_carrying_a_control_character_is_refused() {
		bounded("name", "Kis Béla\nBcc: attacker@example.com", MAX_NAME_CHARS).unwrap_err();
		bounded("name", "Kis\u{7}Béla", MAX_NAME_CHARS).unwrap_err();
		// Multi-byte is exactly what the character count exists for.
		bounded("name", "Árvíztűrő Tükörfúrógép", MAX_NAME_CHARS).unwrap();
	}

	/// Every realistic ToS body is multi-line, and `bounded` refused all of them — which
	/// `register::check_consents` turned into "a fresh deployment accepts no registration".
	#[test]
	fn a_legal_document_body_may_span_lines_but_not_carry_other_controls() {
		bounded_multiline("body", "1. §\r\n\tA feltételek.\n\n2. §\n", 1_000_000).unwrap();
		bounded_multiline("body", "A felt\u{7}ételek.", 1_000_000).unwrap_err();
		bounded_multiline("body", "\n \t", 1_000_000).unwrap_err();
	}
}

// vim: ts=4
