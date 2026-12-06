// SPDX-License-Identifier: MPL-2.0
//! Accounts, orgs, memberships, API keys, passkeys, TOTP credentials and consent records.
//!
//! Authentication is pure stateless JWT: there is no session table, no token denylist and
//! no activation- or reset-token table. Activation and reset tokens are HMAC-signed and
//! single-use because their signature covers the state the action changes
//! (`accounts.status`, `accounts.pwd_hash`); a live token pair is revoked by bumping
//! `accounts.token_epoch`, or globally by rotating the `auth.jwt_key` secret.

#![forbid(unsafe_code)]

// The crate's interface is [`Auth`], the route bundles and the store trait; the private
// modules below are handlers over one `Auth` method each, so nothing outside names them. The
// `pub mod`s are named by adapters, the conformance suite, `mintworks-script` or sibling crates
// by module path (`routes::store`, `store::*` rows, `gdpr::camel`, `consent::*`, `hooks`/`events`).
mod account;
pub(crate) mod activate;
mod admin_settings;
pub(crate) mod apikey;
mod bootstrap;
pub mod consent;
pub mod events;
pub mod gdpr;
pub mod hooks;
pub mod ids;
mod invite_gate;
pub mod job;
pub(crate) mod login;
mod oauth;
mod org;
pub mod pow;
pub(crate) mod qr;
pub mod register;
pub(crate) mod reset;
pub mod routes;
pub(crate) mod sealed;
pub mod service_api;
pub(crate) mod stepup;
pub mod store;
pub(crate) mod token;
mod token_check;
pub(crate) mod totp;
pub(crate) mod webauthn;

pub use account::AccountPatch;
/// For harnesses that register without a mailbox (`mintworks test`'s `test::signup`).
pub use activate::mint as activation_token;
pub use apikey::{ApiKeyView, MintedKey};
pub use bootstrap::bootstrap_operator;
pub use consent::{ConsentBody, PublishLegalDoc};
pub use invite_gate::{AllowAll, InviteGate};
pub use job::{LinkMail, render};
pub use oauth::{
	Carried, ExternalIdentity, IdentityView, Mode as OauthMode, OauthProvider, OauthProviders,
	ProviderKind, STATE_COOKIE as OAUTH_STATE_COOKIE, Verified,
};
pub use org::{
	AccountRoles, InviteCodeOpts, MemberBody, MemberRole, MemberRoles, OrgDetail, OrgPatch,
	OrgSummary, SwitchResponse,
};
pub use pow::{Challenge, Proof};
// `LoginBody`/`Status` would collide with `token::LoginBody` and read as something else at the
// crate root, so the two that clash are named for what they authenticate.
pub use qr::{InitResponse, QrDetails, Status as QrStatus};
pub use routes::{authenticated, consent_gated_router, public};
pub use service_api::{Auth, ConsentGrant, Credentials, Erasure, LoginOutcome, Registration};
pub use stepup::StepUpResponse;
pub use store::{AuthStore, LegalKind, OrgKind, Role};
pub use token::{AccountBody, LoginBody, LoginOrg, OrgBody, Tokens};
pub use token_check::{TokenCheck, TokenPurpose};
pub use totp::{Enrolment, RecoveryCodes};
pub use webauthn::{
	LoginBody as PasskeyLogin, PasskeyView, RegisterBody as PasskeyRegistration, StepUpProof,
};

use mintworks_core::refs::RefPurpose;
use mintworks_core::settings::SettingDef;

/// Registers [`SETTINGS`], [`SECRETS`], [`REF_PURPOSES`] and the auth jobs; declares [`events`]
/// and [`hooks`], so a Rune subscriber validates with no Rust one, and the [`ids`] prefixes.
/// The `Arc<dyn AuthStore>`/`Arc<dyn RefStore>` extensions and [`bootstrap_operator`] stay the
/// application's.
pub fn install(builder: mintworks_core::AppBuilder, _cfg: ()) -> mintworks_core::AppBuilder {
	// Unscoped deliberately: fail-closed for an `Actor::Key`, which keeps a leaked API key out
	// of the routes that mint other keys.
	builder
		.bundle("auth.public", |_| routes::public().into())
		.bundle("auth.authenticated", |_| routes::authenticated().into())
		.bundle("auth.operator", |_| routes::operator().into())
		.settings(SETTINGS)
		.secrets(SECRETS)
		.ref_purposes(REF_PURPOSES)
		.jobs(job::register)
		.id_prefix(ids::OauthIdentityId::PREFIX, "mintworks-auth")
		.event::<events::AccountActivated>()
		.event::<events::MembershipAccepted>()
		.event::<events::MembershipRemoved>()
		.hook_point::<hooks::AccountExport>()
		.hook_point::<hooks::AccountErase>()
		.hook_point::<hooks::OrgDeleted>()
}

/// The purposes this crate spends refs for, registered with
/// `AppBuilder::ref_purposes(mintworks_auth::REF_PURPOSES)`; `register` answers
/// `GET /api/refs/{code}?purpose=register` as `POST /api/auth/register` would judge the code.
pub static REF_PURPOSES: &[RefPurpose] =
	&[RefPurpose { name: "register", judge: activate::judge_register }];

/// This crate's declared settings, registered with
/// `AppBuilder::settings(mintworks_auth::SETTINGS)`.
pub static SETTINGS: &[SettingDef] = &[
	// How long a session may be renewed for, from its `auth_at`. With no session table and no
	// denylist, without this a captured refresh token renewed itself indefinitely. An hour is
	// the floor because below the refresh TTL it is a logout.
	SettingDef::int(
		"auth.session_max_seconds",
		"2592000",
		"Seconds a session may be renewed for, from its auth_at.",
	)
	.range(3_600, 31_536_000),
	// Bounded at 20: `RateLimiter::consumed` reads the `AUTH_FAILED` bucket, which
	// `mintworks_core::ratelimit` fixes at `20/5min/ip`. A higher threshold is unreachable and
	// silently disables the gate.
	SettingDef::int(
		"auth.pow_after_failures",
		"3",
		"Failed logins from an address before proof-of-work is demanded.",
	)
	.range(0, 20),
	// Bounded because `totp::confirm` argon2id-hashes each one in a loop while holding a
	// `HASH_SLOTS` permit: an unbounded count hung `POST /api/auth/totp/verify` and starved
	// every other password hash in the process with it.
	SettingDef::int("auth.recovery_codes", "8", "Recovery codes minted when TOTP is enrolled.")
		.range(1, 64),
	// Who may register: anyone, only with an admitting ref, or only an org invitee. Login,
	// activation and reset stay up in every mode. Replaces `auth.registration_open` (schema 26
	// maps its row).
	SettingDef::choice(
		"auth.registration",
		&["open", "invite", "closed"],
		"open",
		"Who may register: open, invite (an admitting ref), closed (org invitations only).",
	),
	SettingDef::choice(
		"auth.invite_by",
		&["operator", "admin", "member"],
		"admin",
		"Who may mint a signup ref.",
	),
	SettingDef::flag(
		"auth.invite_personal",
		"false",
		"Under auth.registration=invite, a personal org may mint signup refs (referral-only signup).",
	),
	SettingDef::int("auth.invite_ttl_days", "14", "Days an org invitation stays redeemable.")
		.range(1, 365),
	SettingDef::int("auth.max_orgs_per_account", "20", "Organisations one account may own.")
		.range(1, 10_000),
	SettingDef::int("pow.difficulty.", "18", "Proof-of-work leading zero bits, per scope.")
		.range(1, 32)
		.family(),
	SettingDef::int(
		"jobs.max_attempts.AUTH_LINK_EMAIL",
		"14",
		"Attempts before an activation or reset link mail is lost.",
	)
	.range(0, 1_000),
	// The two caps the mint path enforces. Unbounded, a key outlives the employment it was
	// minted for, and an org's key list becomes a page nobody can read.
	SettingDef::int("auth.api_keys_max", "20", "Live API keys one org may hold at once.")
		.range(1, 10_000),
	SettingDef::int(
		"auth.api_key_max_days",
		"365",
		"Furthest `expiresAt` a new API key may carry, in days from now.",
	)
	.range(1, 3_650),
	// The relying party. Blank means "derive from `BASE_URL`": a deployment that serves the
	// SPA from one origin configures nothing, and one that splits the SPA onto another
	// writes three rows rather than rebuilding.
	SettingDef::text(
		"auth.webauthn.rp_id",
		"",
		"WebAuthn relying-party id (registrable host); blank takes BASE_URL's.",
	),
	SettingDef::text(
		"auth.webauthn.origin",
		"",
		"WebAuthn origin as scheme://host[:port]; blank takes BASE_URL.",
	),
	SettingDef::text(
		"auth.webauthn.rp_name",
		"",
		"WebAuthn relying-party display name; blank takes the rp_id.",
	),
	// A passkey is a first factor, so this cap keeps the management list readable rather than
	// bounding an attack — the same reasoning as `auth.api_keys_max`.
	SettingDef::int("auth.webauthn_max", "10", "Passkeys one account may hold at once.")
		.range(1, 1_000),
];

/// Declared so the unprefixed environment namespace cannot collide with a setting's variable.
/// `auth.jwt_key` belongs to `mintworks-core`, which is what verifies the token.
pub static SECRETS: &[&str] =
	&["auth.token_key", "pow.hmac_key", "auth.webauthn_key", "auth.oauth_state_key"];

// vim: ts=4
