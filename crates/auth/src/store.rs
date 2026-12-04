// SPDX-License-Identifier: MPL-2.0
//! The persistence contract for `mintworks-auth`, and the row types it moves.
//!
//! Implemented for `SqliteStore` in `adapters/store-sqlite/src/auth.rs`. Public
//! identifiers (`AccountId`, `OrgId`, `ApiKeyId`) are the `uid` columns; the `i64`
//! arguments below are internal primary keys and never appear in a URL.

use async_trait::async_trait;
use mintworks_core::prelude::*;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- enums

/// `accounts.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AccountStatus {
	Pending,
	Active,
	Suspended,
	Anonymized,
}

/// `orgs.kind` — exactly one `Root` row exists (the platform); a `Personal` org is created
/// with its account; a `Shared` one is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum OrgKind {
	Root,
	Personal,
	Shared,
}

/// `orgs.status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum OrgStatus {
	Active,
	Suspended,
}

/// The org tree's depth cap, in rows of an ancestor walk (the anchor included): a recursive CTE
/// over a `parent_id` cycle would spin. Every adapter's walk stops here, so an org deeper than
/// this reaches no `ROOT` and nobody's role; `create_org_in` refuses to build one.
pub const MAX_ORG_DEPTH: i64 = 16;

/// `memberships.role`. Defined in `mintworks-core` because [`mintworks_core::store::CoreStore`]
/// returns it from the per-request ancestor walk, and re-exported here so
/// `mintworks_auth::store::Role` keeps resolving.
pub use mintworks_core::store::Role;

/// `legal_docs.kind` and `consents.kind`: the framework's four, or a name the application
/// declared with `app.consent` (`App`). On the wire and in the column it is the bare tag.
///
/// Parsing never fails: an unknown tag is `App`, and whether that name is declared is
/// [`crate::consent::known`]'s question, asked by the service where input enters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LegalKind {
	Tos,
	Privacy,
	EInvoice,
	WithdrawalWaiver,
	App(String),
}

impl LegalKind {
	/// The database and wire spelling.
	pub fn as_str(&self) -> &str {
		match self {
			Self::Tos => "TOS",
			Self::Privacy => "PRIVACY",
			Self::EInvoice => "EINVOICE",
			Self::WithdrawalWaiver => "WITHDRAWAL_WAIVER",
			Self::App(name) => name,
		}
	}
}

impl std::str::FromStr for LegalKind {
	type Err = Error;

	fn from_str(s: &str) -> ClResult<Self> {
		Ok(match s {
			"TOS" => Self::Tos,
			"PRIVACY" => Self::Privacy,
			"EINVOICE" => Self::EInvoice,
			"WITHDRAWAL_WAIVER" => Self::WithdrawalWaiver,
			other => Self::App(other.to_owned()),
		})
	}
}

impl Serialize for LegalKind {
	fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		s.serialize_str(self.as_str())
	}
}

impl<'de> Deserialize<'de> for LegalKind {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
	}
}

mintworks_core::str_enum!(AccountStatus {
	Pending => "PENDING",
	Active => "ACTIVE",
	Suspended => "SUSPENDED",
	Anonymized => "ANONYMIZED",
});
mintworks_core::str_enum!(OrgKind { Root => "ROOT", Personal => "PERSONAL", Shared => "SHARED" });
mintworks_core::str_enum!(OrgStatus { Active => "ACTIVE", Suspended => "SUSPENDED" });

// ---------------------------------------------------------------- rows

/// One row of `accounts`.
#[derive(Clone, Debug)]
pub struct Account {
	pub id: i64,
	pub uid: AccountId,
	pub email: String,
	/// argon2id; `None` for an invited account that has not set a password yet.
	pub pwd_hash: Option<String>,
	pub name: Option<String>,
	pub locale: String,
	pub status: AccountStatus,
	pub token_epoch: i64,
	/// An `ADMIN`-or-`OWNER` membership on the root org, derived by the adapter's join:
	/// `accounts.is_operator` is gone. The wire field it feeds is still `isOperator`.
	pub is_root_admin: bool,
	pub failed_logins: i64,
	pub locked_until: Option<Timestamp>,
	pub activated_at: Option<Timestamp>,
	pub last_login_at: Option<Timestamp>,
	pub anonymized_at: Option<Timestamp>,
	pub created_at: Timestamp,
	/// Public by definition: [`AuthStore::handles`] serves it for any uid. Case-insensitively
	/// unique, stored lowercased.
	pub handle: Option<String>,
}

/// Registration input. The personal org is created in the same transaction.
#[derive(Clone, Debug)]
pub struct NewAccount {
	/// Lowercased and trimmed by the caller before it gets here.
	pub email: String,
	pub pwd_hash: Option<String>,
	pub name: Option<String>,
	pub locale: String,
	/// Name of the personal org created alongside the account.
	pub org_name: String,
}

/// One row of `orgs`.
#[derive(Clone, Debug)]
pub struct Org {
	pub id: i64,
	pub uid: OrgId,
	pub kind: OrgKind,
	pub name: String,
	/// `None` on the root org, which the migration creates before any account exists.
	pub owner_account_id: Option<i64>,
	/// `None` falls back to the `currency.base` setting.
	pub billing_currency: Option<CurrencyCode>,
	pub status: OrgStatus,
	pub created_at: Timestamp,
	/// Optional public handle, unique case-insensitively; see
	/// `mintworks_core::refs::validate_slug`.
	pub slug: Option<String>,
}

/// An org as seen from one account's membership in it — the login response body.
#[derive(Clone, Debug)]
pub struct AccountOrg {
	pub uid: OrgId,
	pub kind: OrgKind,
	pub name: String,
	pub status: OrgStatus,
	pub role: Role,
	/// `NULL` while an invitation is outstanding. [`crate::token::pick_org`] skips those:
	/// an invite nobody accepted must not become the invitee's default org.
	pub accepted_at: Option<Timestamp>,
	/// The direct membership's `app.member_role` name; never inherited.
	pub app_role: Option<String>,
}

/// A membership as seen from the org's side — the member list.
#[derive(Clone, Debug)]
pub struct Member {
	pub account_uid: AccountId,
	pub email: String,
	/// `accounts.name`, which may itself be unset.
	pub name: Option<String>,
	pub role: Role,
	pub app_role: Option<String>,
	/// The member's `accounts.status`.
	pub status: AccountStatus,
	pub created_at: Timestamp,
}

/// One org an account reaches: a direct accepted membership, or a descendant of an org it
/// administers — [`AuthStore::my_orgs`].
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgFact {
	pub uid: OrgId,
	pub kind: OrgKind,
	pub name: String,
	pub parent_uid: Option<OrgId>,
	/// The **effective** rank: the highest held on this org or on any ancestor on the walk.
	pub rank: Role,
	/// The direct membership's app role; never inherited, so `None` on a reached-only org.
	pub app_role: Option<String>,
}

/// `E-AUTH-TOO-MANY`: a membership-fact read that would pass its cap. An error rather than a
/// truncated list, so a caller never acts on a partial set.
pub fn too_many(what: &str, cap: i64) -> Error {
	Error::coded(
		mintworks_core::error::StatusCode::UNPROCESSABLE_ENTITY,
		"E-AUTH-TOO-MANY",
		format!("{what} would return more than {cap} rows"),
	)
}

/// `E-AUTH-HANDLE-TAKEN`: another account holds that handle in some case spelling.
pub fn handle_taken() -> Error {
	Error::coded(
		mintworks_core::error::StatusCode::CONFLICT,
		"E-AUTH-HANDLE-TAKEN",
		"that handle is already taken",
	)
}

/// One `api_keys` row, as [`mintworks_core::store::ApiKey`] defines it. Re-exported here so the
/// module that owns the key's lifecycle still names its row type.
pub use mintworks_core::store::{ApiKey, NewApiKey};

/// One row of `totp_credentials`. The secret is AES-256-GCM under `HKDF(MASTER_KEY, 'totp')`;
/// the store moves the ciphertext and never sees the key.
#[derive(Clone, Debug)]
pub struct TotpCredential {
	pub account_id: i64,
	pub secret_nonce: Vec<u8>,
	pub secret_enc: Vec<u8>,
	pub digits: i64,
	pub period: i64,
	/// JSON array of argon2id hashes; a used code is removed from the array.
	pub recovery_hashes: String,
	/// Replay guard: the last accepted time step.
	pub last_used_step: Option<i64>,
	/// `None` while enrolment is begun but not yet verified.
	pub confirmed_at: Option<Timestamp>,
	pub created_at: Timestamp,
}

/// Enrolment input; replaces any unconfirmed credential for the account.
#[derive(Clone, Debug)]
pub struct NewTotpCredential {
	pub account_id: i64,
	pub secret_nonce: Vec<u8>,
	pub secret_enc: Vec<u8>,
	pub digits: i64,
	pub period: i64,
	pub recovery_hashes: String,
}

/// One row of `webauthn_credentials`. `credential_id` is base64url and is the only lookup path;
/// `credential` is the serialized `webauthn-rs` `Passkey`, so the counter and the UV and backup
/// flags live inside it and no column can drift out of sync with the library that reads them.
#[derive(Clone, Debug)]
pub struct WebauthnCredential {
	pub id: i64,
	pub account_id: i64,
	pub credential_id: String,
	pub credential: String,
	pub name: String,
	pub created_at: Timestamp,
	pub last_used_at: Option<Timestamp>,
}

/// Enrolment input. `name` is already defaulted from the `User-Agent` by the caller — five rows
/// reading "Passkey" is a list nobody can revoke from.
#[derive(Clone, Debug)]
pub struct NewWebauthnCredential {
	pub account_id: i64,
	pub credential_id: String,
	pub credential: String,
	pub name: String,
	pub created_at: Timestamp,
}

/// One row of `oauth_identities`: an external login (`provider`, `subject`) bound to an account.
/// `(provider, subject)` is unique, so one external identity never resolves to two accounts.
#[derive(Clone, Debug)]
pub struct OauthIdentity {
	pub id: i64,
	pub uid: crate::ids::OauthIdentityId,
	pub account_id: i64,
	/// The registered provider's name, the `{p}` path segment.
	pub provider: String,
	/// The provider's stable user id, stringified.
	pub subject: String,
	/// As the provider reported it when the identity was linked; informational only.
	pub email: Option<String>,
	pub email_verified: bool,
	pub created_at: Timestamp,
	pub last_login_at: Option<Timestamp>,
}

/// Link input; the adapter generates the `uid`.
#[derive(Clone, Debug)]
pub struct NewOauthIdentity {
	pub account_id: i64,
	pub provider: String,
	pub subject: String,
	pub email: Option<String>,
	pub email_verified: bool,
	pub created_at: Timestamp,
}

/// `E-AUTH-OAUTH-LINKED`: the external identity is already bound to an account.
pub fn oauth_linked() -> Error {
	Error::coded(
		mintworks_core::error::StatusCode::CONFLICT,
		"E-AUTH-OAUTH-LINKED",
		"that external identity is already linked to an account",
	)
}

/// One version of one consentable text, in one locale.
#[derive(Clone, Debug)]
pub struct LegalDoc {
	pub id: i64,
	pub kind: LegalKind,
	pub locale: String,
	pub version: String,
	pub title: String,
	/// Markdown, verbatim as presented.
	pub body: String,
	/// Hex SHA-256 of `body`.
	pub sha256: String,
	pub effective_from: Timestamp,
}

/// A legal document to publish. `sha256` is computed by the caller over `body`.
#[derive(Clone, Debug)]
pub struct NewLegalDoc {
	pub kind: LegalKind,
	pub locale: String,
	pub version: String,
	pub title: String,
	pub body: String,
	pub sha256: String,
	pub effective_from: Timestamp,
}

/// One row of `consents`. Evidence for a legal claim: not erased by a GDPR request.
#[derive(Clone, Debug)]
pub struct Consent {
	pub id: i64,
	pub kind: LegalKind,
	/// `None` for account-level consent.
	pub org_uid: Option<OrgId>,
	pub doc_version: String,
	pub doc_sha256: String,
	pub granted: bool,
	pub at: Timestamp,
	pub withdrawn_at: Option<Timestamp>,
}

/// An acceptance to record. `doc_version` and `doc_sha256` are copied, not referenced, so
/// they survive a purge of `legal_docs`.
#[derive(Clone, Debug)]
pub struct NewConsent {
	pub account_id: i64,
	/// `None` for account-level consent.
	pub org_id: Option<i64>,
	pub kind: LegalKind,
	pub legal_doc_id: Option<i64>,
	pub doc_version: String,
	pub doc_sha256: String,
	pub granted: bool,
	pub ip: Option<String>,
	pub user_agent: Option<String>,
}

/// The uid of `acc`'s personal org. `None` once the account or its personal org is gone —
/// erase is retried from the top.
pub async fn personal_org(
	store: &dyn AuthStore,
	acc: &mintworks_core::ids::AccountId,
) -> ClResult<Option<String>> {
	let Some(account) = store.account_by_uid(acc).await? else {
		return Ok(None);
	};
	let orgs = store.orgs_for_account(account.id).await?;
	Ok(orgs
		.into_iter()
		.find(|o| o.kind == OrgKind::Personal)
		.map(|o| o.uid.to_string()))
}

// ---------------------------------------------------------------- trait

/// Everything `mintworks-auth` needs from a database.
///
/// Errors are `mintworks-core`'s: a unique-constraint violation surfaces as [`Error::Conflict`],
/// anything else as `Error::Internal`. Methods that "consume" a row report whether they matched,
/// so a caller can distinguish a spent token from an unknown one without a second query.
#[async_trait]
pub trait AuthStore: Send + Sync + 'static {
	// -- accounts

	/// Creates the account, its personal org, the owning membership **and `consents`**
	/// in one transaction. [`Error::Conflict`] if the email is taken.
	///
	/// The consents belong in here rather than in a follow-up call: registration is one
	/// service-level operation, and an account committed without its ToS/privacy rows is blocked by
	/// `consent::gate` on every gated route with no way back. Each entry's `account_id` is ignored
	/// — the caller cannot know it yet — and filled from the inserted row. Pass an empty slice for
	/// an account that consents to nothing yet, such as an invitee.
	async fn create_account(
		&self,
		new: &NewAccount,
		consents: &[NewConsent],
	) -> ClResult<(Account, Org)>;

	async fn account_by_email(&self, email: &str) -> ClResult<Option<Account>>;

	async fn account_by_uid(&self, uid: &AccountId) -> ClResult<Option<Account>>;

	/// The accounts among `uids`, in no particular order; unknown uids are dropped.
	async fn accounts_by_uid(&self, uids: &[AccountId]) -> ClResult<Vec<Account>>;

	async fn account_by_id(&self, id: i64) -> ClResult<Option<Account>>;

	/// Set (`Some`, already validated) or clear (`None`) `accounts.handle`;
	/// [`handle_taken`] when another account holds it in any case spelling.
	async fn set_handle(&self, account_id: i64, handle: Option<&str>) -> ClResult<()>;

	/// Overwrite `accounts.name` and/or `accounts.locale` (`None` leaves a column as it is);
	/// the values are already validated.
	async fn set_profile(
		&self,
		account_id: i64,
		name: Option<&str>,
		locale: Option<&str>,
	) -> ClResult<()>;

	/// The handles among `uids`, in no particular order; unknown uids and accounts without a
	/// handle are dropped.
	async fn handles(&self, uids: &[AccountId]) -> ClResult<Vec<(AccountId, String)>>;

	/// The uid of the ref `id` registered with (`accounts.pending_ref_id`), if any.
	async fn pending_ref(&self, id: i64) -> ClResult<Option<mintworks_core::ids::RefId>>;

	/// Sets `accounts.pending_ref_id` on a `PENDING` account whose ref is still unset; `false`
	/// otherwise. First ref wins: a stranger re-registering the address must not swap it.
	async fn set_pending_ref(&self, id: i64, ref_id: i64) -> ClResult<bool>;

	/// `PENDING` -> `ACTIVE`, stamping `activated_at` and, when `pwd_hash` is `Some`,
	/// setting the password in the same statement — an invited account has none until it
	/// activates, and a half-landed activation would leave an account that can never log
	/// in. `false` if the account was not pending, which is how a replayed activation is
	/// detected.
	async fn activate_account(
		&self,
		id: i64,
		pwd_hash: Option<&str>,
		at: Timestamp,
	) -> ClResult<bool>;

	/// Sets the password hash and bumps `token_epoch`, invalidating live tokens.
	///
	/// Compare-and-swap on `token_epoch`: the write lands only if the account is still at
	/// `expected_epoch` — the value the caller verified its reset token against — and reports
	/// whether it won. Unconditional, two concurrent redemptions of the same mailed token
	/// both read the account first and both succeeded, so the token was not single-use.
	async fn set_password(&self, id: i64, expected_epoch: i64, pwd_hash: &str) -> ClResult<bool>;

	/// Sets the account's status.
	///
	/// **`ANONYMIZED` is terminal.** An anonymized account accepts no other status; an attempt
	/// to move one back is `E-AUTH-ANONYMIZED`/409, and any other missing account is silently
	/// nothing to do, as this method's `ClResult<()>` has always reported it. GDPR erasure has
	/// to be irreversible, and `anonymize_account` leaves `email = 'anonymized+…@invalid'` with
	/// `pwd_hash = NULL` — a row `auth_mw::account_for_token` would accept again the moment it
	/// were ACTIVE.
	///
	/// This doc is the contract, not the schema: a business rule the application enforces does
	/// not belong in a trigger too, and a trigger defends against an accident, never an
	/// adversary. Mirrors
	/// [`crate::store::AuthStore::activate_account`]'s `PENDING` precondition and
	/// `InvoiceStore::mark_paid`/`mark_stornoed`, which name their legal predecessor the same
	/// way. `Auth::erase_account` refuses a second erasure before it gets here.
	///
	/// Moving an account to `SUSPENDED` also bumps `token_epoch`, **in the same transaction**:
	/// a suspension that did not revoke is the failure this method exists to prevent. Any
	/// other status leaves the epoch alone.
	async fn set_account_status(&self, id: i64, status: AccountStatus) -> ClResult<()>;

	/// `token_epoch += 1`: the revocation lever. Auth is stateless JWT with no session table
	/// and no denylist, so this is the only way to invalidate an issued token — and it signs
	/// every device out, not one. Silently nothing to do for a missing account, as
	/// [`AuthStore::set_account_status`] is.
	async fn bump_token_epoch(&self, id: i64) -> ClResult<()>;

	/// Counts one failed attempt. One `UPDATE`, no policy.
	///
	/// No lockout policy in SQL: per-account brute force is `ratelimit`'s `login.email` scope,
	/// and this counter is a signal, not a gate.
	///
	/// **The write is as load-bearing as the count.** `mintworks_auth::login::record_failure` calls
	/// this with `NO_ACCOUNT` on the unknown-address branch precisely so that branch costs the
	/// same writer round trip as the real one; without it the route is an account-existence
	/// oracle. An implementation must not skip the statement when `id` matches no row.
	async fn record_login_failure(&self, id: i64) -> ClResult<()>;

	/// Clears `failed_logins` and `locked_until`, stamps `last_login_at`.
	async fn record_login_success(&self, id: i64, at: Timestamp) -> ClResult<()>;

	// -- orgs

	/// Creates an org, its `billing_currency` and its owner membership in one transaction.
	///
	/// The currency is a parameter rather than a follow-up `update_org`: as two statements,
	/// a failure between them committed an org carrying the wrong currency while the caller
	/// saw a 500. `None` means the `currency.base` setting.
	/// `parent_id` is where the new org hangs in the tree — the creator's current org, or the
	/// root. Always `Some`: a created org may not be parentless. The root itself is the one row
	/// with `kind = 'ROOT'`.
	async fn create_org(
		&self,
		kind: OrgKind,
		parent_id: i64,
		name: &str,
		owner_account_id: i64,
		billing_currency: Option<&CurrencyCode>,
	) -> ClResult<Org> {
		self.create_org_as(kind, parent_id, name, owner_account_id, billing_currency, None)
			.await
	}

	/// [`AuthStore::create_org`] with the owner membership's `app_role` set in the same
	/// transaction, so the creator's label never lags the org. The `OWNER` row always inherits.
	#[allow(clippy::too_many_arguments)]
	async fn create_org_as(
		&self,
		kind: OrgKind,
		parent_id: i64,
		name: &str,
		owner_account_id: i64,
		billing_currency: Option<&CurrencyCode>,
		app_role: Option<&str>,
	) -> ClResult<Org>;

	async fn org_by_uid(&self, uid: &OrgId) -> ClResult<Option<Org>>;

	async fn org_by_id(&self, id: i64) -> ClResult<Option<Org>>;

	/// Uids of every `Active` org except root, ascending by id. Every `Personal` org is among
	/// them, so the list grows with accounts, not with shared orgs. Uids only: callers needing
	/// more read `org_by_uid`.
	/// Unbounded; add a cursor argument when a deployment outgrows one page.
	async fn active_org_uids(&self) -> ClResult<Vec<OrgId>>;

	async fn update_org(
		&self,
		id: i64,
		name: Option<&str>,
		billing_currency: Patch<CurrencyCode>,
		status: Option<OrgStatus>,
	) -> ClResult<()>;

	/// Set (`Some`, already validated) or clear (`None`) `orgs.slug`. `E-CORE-SLUG-TAKEN` when
	/// another org holds it in any case spelling.
	async fn set_org_slug(&self, id: i64, slug: Option<&str>) -> ClResult<()>;

	/// The org holding `slug` (already validated) in any case spelling, whatever its kind/status.
	async fn org_by_slug(&self, slug: &str) -> ClResult<Option<Org>>;

	/// Hand `org_id` from `from` to `to`: demote `from` to `ADMIN`, promote `to` to `OWNER`,
	/// and move `orgs.owner_account_id`. One transaction, because two of the three alone
	/// leaves an organisation nobody can administer.
	///
	/// `false` — not an error — when `to` has no **accepted** membership on the org, or when
	/// `from` is not its current owner. The predicate is re-run inside the write transaction the
	/// way [`Self::anonymize_account`] re-runs its own: the service's check reads the reader pool.
	async fn transfer_org_ownership(&self, org_id: i64, from: i64, to: i64) -> ClResult<bool>;

	/// Delete an organisation. `memberships`, `api_keys` and `billing_parties` cascade.
	///
	/// `false` when any *other* accepted membership remains, or when the org still owns rows
	/// that must be retained — which is the adapter's call, because it owns the DDL: `invoices`
	/// under the eight-year Hungarian retention obligation, org-scoped `consents`, and every
	/// other `REFERENCES orgs(id)` with no cascade — `sellers`, `services`, `payments` and child
	/// `orgs`. All are plain FKs, so the refusal is deliberate rather than an FK error.
	///
	/// Neither the root org nor a personal one is deletable here, whatever its memberships:
	/// the delete carries `kind NOT IN ('PERSONAL','ROOT')`.
	async fn delete_org(&self, org_id: i64) -> ClResult<bool>;

	/// Every org the account is a member of, with its role there.
	async fn orgs_for_account(&self, account_id: i64) -> ClResult<Vec<AccountOrg>>;

	/// The **organisation** orgs the account owns — `owner_account_id = account_id AND
	/// kind != 'PERSONAL'`. Erasure is refused while this is non-empty: `anonymize_account` scrubs
	/// only the personal org, so an org would keep pointing at the erased row, and
	/// `remove_member` refuses to remove an `OWNER` while `set_member_role` refuses to
	/// assign one — the organisation would be permanently un-administrable.
	async fn owned_shared_orgs(&self, account_id: i64) -> ClResult<Vec<Org>>;

	/// Whether `code` is an enabled currency. `currencies` belongs to `mintworks-invoice`; a
	/// deployment without that crate has no table and every code passes.
	async fn currency_enabled(&self, code: &CurrencyCode) -> ClResult<bool>;

	// -- memberships

	/// The privileged re-check: role read from the database, never from the token.
	///
	/// Unfiltered by `accepted_at`: member-management writes must see a row left unaccepted
	/// between `put_membership` and `accept_membership` to repair or remove it; authorization
	/// uses [`AuthStore::accepted_membership_role`].
	async fn membership_role(&self, org_id: i64, account_id: i64) -> ClResult<Option<Role>>;

	/// [`AuthStore::membership_role`] restricted to an accepted membership — what an
	/// authorization check must ask, so a pending invitee cannot act inside the org.
	async fn accepted_membership_role(
		&self,
		org_id: i64,
		account_id: i64,
	) -> ClResult<Option<Role>>;

	/// Marks a membership accepted: activation through an `org_invite` ref and
	/// `Auth::accept_invite`, after [`AuthStore::put_membership`]. Idempotent. Unaccepted rows
	/// are legacy only — schema 26 turned them into refs.
	async fn accept_membership(&self, org_id: i64, account_id: i64, at: Timestamp) -> ClResult<()>;

	/// `false` if the row exists and is the `OWNER`'s: the precondition lives in the statement
	/// because the service's own check reads the reader pool, where a concurrent
	/// `transfer_org_ownership` is invisible. Inserting a new `OWNER` row is unaffected.
	/// An inserted row always inherits and no cap applies: a grant of reach goes through `Auth`.
	async fn put_membership(&self, org_id: i64, account_id: i64, role: Role) -> ClResult<bool>;

	/// An invite's redemption in one upsert: a new row is inserted accepted at `at`; an existing
	/// one takes `role`, takes `app_role` and `inherits` only when each is `Some`, and keeps an
	/// earlier `accepted_at`. A new row with `inherits: None` inherits. `false` when the row is
	/// the `OWNER`'s, as [`AuthStore::put_membership`].
	async fn join_membership(
		&self,
		org_id: i64,
		account_id: i64,
		role: Role,
		app_role: Option<Option<&str>>,
		inherits: Option<bool>,
		at: Timestamp,
	) -> ClResult<bool>;

	/// Sets `app_role`, `role` and `inherits` together on an existing membership, in one
	/// `UPDATE`. `false` if there is no such row, or it is the `OWNER`'s — the same in-statement
	/// precondition [`AuthStore::put_membership`] carries. `put_membership` leaves `app_role`
	/// alone. `inherits` is whether `role` reaches descendant orgs; a plain rank passes `true`.
	async fn set_app_role(
		&self,
		org_id: i64,
		account_id: i64,
		app_role: Option<&str>,
		role: Role,
		inherits: bool,
	) -> ClResult<bool>;

	/// `false` if there was no such membership, or it is the `OWNER`'s — the statement carries
	/// that precondition for the same reason [`AuthStore::put_membership`] does.
	/// Deliberately does **not** touch
	/// `token_epoch`: that is account-wide, and removing one membership must not sign the
	/// account out of every other org it belongs to. `auth_mw`'s org join requires a
	/// live membership row, so the deleted row is what ends this org's access.
	async fn remove_membership(&self, org_id: i64, account_id: i64) -> ClResult<bool>;

	/// The membership row's own `created_at`. Read back rather than assumed: the route used to
	/// report `Timestamp::now()` for a membership that may be years old.
	async fn membership_created_at(
		&self,
		org_id: i64,
		account_id: i64,
	) -> ClResult<Option<Timestamp>>;

	/// The accepted memberships of `org_id`, capped at `limit`: an org admin grows this table.
	async fn members(&self, org_id: i64, limit: i64) -> ClResult<Vec<Member>>;

	/// Every accepted direct membership of `account_id`, plus every descendant of an org where
	/// it holds an inheriting `ADMIN` or above, in one recursive query. A membership counts only
	/// on an org whose ancestor walk reaches `ROOT` through `ACTIVE` orgs, as `org_role`'s does.
	/// `ROOT` is never expanded; the walk down carries only `ACTIVE` orgs and stops at
	/// `MAX_ORG_DEPTH`, the ancestor walk's cycle guard. More than `cap` orgs is [`too_many`],
	/// never a truncated list.
	async fn my_orgs(&self, account_id: i64, cap: i64) -> ClResult<Vec<OrgFact>>;

	/// How many parent steps lie above `org_id`, whatever their status, counted over at most
	/// [`MAX_ORG_DEPTH`] rows: `0` for a parentless or unknown org.
	async fn org_depth(&self, org_id: i64) -> ClResult<i64>;

	/// The distinct accepted members of every org `account_id` administers effectively — its
	/// direct `ADMIN`/`OWNER` orgs (not `ROOT`, live as in [`AuthStore::my_orgs`]) and, when that
	/// membership `inherits`, their descendants — filtered by the member's direct `app_role` and
	/// its direct rank at least `min_rank`. Past `cap`: [`too_many`].
	async fn member_uids(
		&self,
		account_id: i64,
		app_role: Option<&str>,
		min_rank: Option<Role>,
		cap: i64,
	) -> ClResult<Vec<AccountId>>;

	// -- account roles

	/// Grants (`on`) or revokes an account-level app role. `true` only when a row changed: a
	/// grant of a held role, a revoke of an absent one or an unknown account is `false`. The
	/// name is not checked here — `app.account_role` declaration is the service's rule.
	async fn set_account_role(
		&self,
		account_id: &AccountId,
		role: &str,
		on: bool,
		granted_by: Option<&AccountId>,
		at: Timestamp,
	) -> ClResult<bool>;

	/// The account's role names, sorted; empty for an unknown account.
	async fn account_roles(&self, account_id: &AccountId) -> ClResult<Vec<String>>;

	/// Every account holding `role`, sorted by uid. Past `cap`: [`too_many`].
	async fn accounts_with_role(&self, role: &str, cap: i64) -> ClResult<Vec<AccountId>>;

	// -- api keys

	/// Inserts a key, refusing once `org_id` already holds `max_live` live (unrevoked, unexpired)
	/// keys. `None` means the cap was reached. The count and the insert share one statement, so two
	/// concurrent mints cannot both pass a check-then-insert.
	async fn create_api_key(&self, new: &NewApiKey, max_live: i64) -> ClResult<Option<ApiKey>>;

	async fn api_keys_for_org(&self, org_id: i64) -> ClResult<Vec<ApiKey>>;

	/// Renames a key. `false` if it does not exist or belongs to another org — the same
	/// collapse, for the same reason, as [`Self::revoke_api_key`].
	async fn rename_api_key(&self, org_id: i64, uid: &ApiKeyId, name: &str) -> ClResult<bool>;

	/// `false` if the key does not exist, belongs to another org, or was already revoked.
	///
	/// `org_id` is part of the signature because a `key_<ULID>` arrives from a request
	/// body: without it any org could revoke any other org's key. Collapsing the
	/// foreign-org case into the same `false` is also what keeps it an `E-CORE-NOTFOUND`
	/// rather than a 403.
	async fn revoke_api_key(&self, org_id: i64, uid: &ApiKeyId, at: Timestamp) -> ClResult<bool>;

	// -- webauthn credentials (passkeys)

	/// Inserts a freshly registered credential. `Error::Conflict` on a `credential_id` that is
	/// already registered — the uniqueness is what stops one authenticator's key from resolving to
	/// two accounts during a usernameless login. `None` once the account already holds `max`
	/// credentials: the count and the insert share one statement, so concurrent registrations
	/// cannot both pass a check-then-insert.
	async fn put_webauthn_credential(
		&self,
		new: &NewWebauthnCredential,
		max: i64,
	) -> ClResult<Option<WebauthnCredential>>;

	/// The usernameless-login lookup, run before any account is known: an assertion names the
	/// credential it used and nothing else.
	async fn webauthn_by_credential_id(
		&self,
		credential_id: &str,
	) -> ClResult<Option<WebauthnCredential>>;

	async fn webauthn_for_account(&self, account_id: i64) -> ClResult<Vec<WebauthnCredential>>;

	/// `false` when the credential is absent or another account's — the same collapse, for the
	/// same reason, as [`Self::rename_api_key`].
	async fn rename_webauthn(
		&self,
		account_id: i64,
		credential_id: &str,
		name: &str,
	) -> ClResult<bool>;

	async fn delete_webauthn(&self, account_id: i64, credential_id: &str) -> ClResult<bool>;

	/// Rewrites the stored `Passkey` **and** stamps `last_used_at`, in one statement: the counter
	/// inside the serialized credential and the timestamp describe the same assertion, so writing
	/// them apart left a credential counting an assertion it never recorded.
	async fn touch_webauthn(
		&self,
		credential_id: &str,
		credential: &str,
		at: Timestamp,
	) -> ClResult<()>;

	// -- oauth identities

	/// The login lookup, run before any account is known.
	async fn oauth_identity_by_subject(
		&self,
		provider: &str,
		subject: &str,
	) -> ClResult<Option<OauthIdentity>>;

	/// [`oauth_linked`] when `(provider, subject)` is already bound — to this account or another.
	async fn oauth_identity_insert(&self, new: &NewOauthIdentity) -> ClResult<OauthIdentity>;

	/// Oldest first.
	async fn oauth_identities(&self, account_id: i64) -> ClResult<Vec<OauthIdentity>>;

	/// `false` when the identity is absent, another account's — the same collapse as
	/// [`Self::delete_webauthn`] — or the account's last sign-in method (no password, passkey
	/// or other identity). The last-method check and the delete must be atomic.
	async fn oauth_identity_delete(
		&self,
		account_id: i64,
		uid: &crate::ids::OauthIdentityId,
	) -> ClResult<bool>;

	/// Stamps `last_login_at`.
	async fn oauth_identity_touch(&self, id: i64, at: Timestamp) -> ClResult<()>;

	// -- totp

	/// Upsert: a re-enrolment replaces the stored credential and its recovery codes. `false`
	/// when a **confirmed** credential is already there and nothing was written.
	///
	/// Consume-style, like [`Self::confirm_totp`] and [`Self::advance_totp_step`]: the
	/// precondition `confirmed_at IS NULL` travels with the write rather than being read
	/// first, so a `confirm_totp` racing an enrolment cannot be silently wiped — which left
	/// 2FA off and the user holding recovery codes that matched nothing.
	async fn put_totp(&self, new: &NewTotpCredential) -> ClResult<bool>;

	async fn totp_by_account(&self, account_id: i64) -> ClResult<Option<TotpCredential>>;

	/// Stamps `confirmed_at` **and** writes the recovery-code array, completing enrolment.
	///
	/// One statement, deliberately. Arming the factor and storing its recovery codes used to
	/// be two writes with N argon2 hashes between them: a failure in the gap left
	/// `confirmed_at` set with an empty `recovery_hashes` and the plaintext codes never
	/// returned, and `enrol` refuses an already-confirmed credential — an unrecoverable
	/// lockout with no route out.
	/// Carries its own precondition: the `UPDATE` matches only while `confirmed_at IS NULL`,
	/// and `false` means it did not — the factor was already armed, by an earlier request or
	/// by one racing this one. A separate read could not say that: two `POST
	/// /api/auth/totp/verify` with codes from adjacent skew steps both passed
	/// `advance_totp_step` and both returned a recovery-code set, and the user kept the first
	/// while the database stored the second.
	async fn confirm_totp(&self, account_id: i64, at: Timestamp, hashes: &str) -> ClResult<bool>;

	/// Records the accepted time step. `false` if `step` is not greater than the stored
	/// one, which is the replay rejection.
	async fn advance_totp_step(&self, account_id: i64, step: i64) -> ClResult<bool>;

	/// Compare-and-swap on the recovery-code array: writes `hashes` only if the stored
	/// value is still `expected`, and reports whether it won. A read-modify-write would
	/// let two requests presenting the same code both succeed, and two requests
	/// presenting different codes clobber each other back into a spent code.
	async fn swap_totp_recovery(
		&self,
		account_id: i64,
		expected: &str,
		hashes: &str,
	) -> ClResult<bool>;

	/// `false` if there was no credential.
	async fn delete_totp(&self, account_id: i64) -> ClResult<bool>;

	// -- legal docs and consent

	async fn insert_legal_doc(&self, new: &NewLegalDoc) -> ClResult<i64>;

	/// The newest version of `kind` in `locale` whose `effective_from` has passed, falling back
	/// to `en`, else the newest of any locale — a kind published anywhere has to gate, or an
	/// account whose locale lacks a translation sails past the consent wall having accepted
	/// nothing. `en` first so a translation's republish does not move the fallback.
	async fn current_legal_doc(
		&self,
		kind: LegalKind,
		locale: &str,
		now: Timestamp,
	) -> ClResult<Option<LegalDoc>>;

	async fn record_consent(&self, new: &NewConsent, at: Timestamp) -> ClResult<i64>;

	/// The most recent consent of that kind **in that scope**, withdrawn or not. `org_id`
	/// is `None` for an account-level consent and matches NULL, so the two scopes are
	/// separate rows rather than one.
	///
	/// The scope is part of the key because `consents.org_id` is populated
	/// (`Auth::record_consent` validates an `orgUid` against an accepted membership) and
	/// was then never read: the latest row *per kind* across all orgs was the only one
	/// `GET /api/consents` and `DELETE /api/consents/{kind}` could reach, so a grant for
	/// org A became invisible and unwithdrawable the moment one was made for org B.
	async fn latest_consent(
		&self,
		account_id: i64,
		kind: LegalKind,
		org_id: Option<i64>,
	) -> ClResult<Option<Consent>>;

	/// The most recent consent per `(kind, org_id)` for the account — one row per scope,
	/// not one per kind. Feeds `GET /api/consents`; see [`Self::latest_consent`].
	async fn list_consents(&self, account_id: i64) -> ClResult<Vec<Consent>>;

	/// `false` if the consent does not exist or was already withdrawn.
	async fn withdraw_consent(&self, id: i64, at: Timestamp) -> ClResult<bool>;

	// -- gdpr

	/// The rows named by `sections`, one JSON array each, in the same order —
	/// [`crate::gdpr::EXPORT`] names them and [`crate::gdpr::document`] assembles the
	/// `GET /api/account/export` document from the result.
	///
	/// All of them must come from **one snapshot**: a write landing mid-export tears the
	/// document, and this is evidence in a subject access request. A section whose table the
	/// deployment does not have comes back as `[]`.
	async fn export_account(
		&self,
		account_id: i64,
		sections: &[ExportSection],
	) -> ClResult<Vec<serde_json::Value>>;

	/// Erasure by the closed column allowlist in `plan` ([`crate::gdpr::ERASURE`]), in one
	/// transaction. It must touch no column `plan` does not name, beyond the `accounts`
	/// mechanics [`ErasurePlan`] documents.
	///
	/// Returns `false`, having written nothing, when the account still owns an organisation
	/// org at commit time ([`AuthStore::owned_shared_orgs`]). The service pre-checks that on
	/// the reader for the message; this is the guarantee, because a `POST /api/orgs` landing
	/// between the two anonymized the owner of a live organisation.
	async fn anonymize_account(
		&self,
		account_id: i64,
		at: Timestamp,
		plan: &ErasurePlan,
	) -> ClResult<bool>;
}

// -- gdpr allowlist

/// How an export section reaches the subject's rows. These are the three relationships this
/// schema actually has, not a query language — widen it only when a new table can be reached
/// by none of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportScope {
	/// `accounts` itself: the row with this id.
	Account,
	/// An `account_id` column holding the account's id.
	AccountId,
	/// Every org the account is a member of, organisation included — which organisations a
	/// person belongs to *is* their personal data. An owner holds an `OWNER` membership row
	/// (`create_org` writes it in the same transaction), so this covers ownership too.
	MemberOrg,
	/// A `org_id` under the account's **personal** org only. An organisation this
	/// account merely owns holds other people's rows, which a subject access request may
	/// not hand over.
	PersonalOrg,
	/// An `invoice_id` of an invoice under the account's personal org.
	PersonalOrgInvoice,
}

/// One section of the export document: its JSON key, the table it reads, how that table is
/// scoped to the subject, and the closed column allowlist. Empty `columns` exports `[]`.
///
/// `id` is never exported; an INTEGER `*_id` column is exported as the referenced row's
/// public `uid` under a `…Uid` key, or dropped when that table has none. `at` and `*_at` are
/// rendered ISO-8601 UTC, and every key is camelCase.
#[derive(Debug, Clone, Copy)]
pub struct ExportSection {
	pub key: &'static str,
	pub table: &'static str,
	pub scope: ExportScope,
	pub columns: &'static [&'static str],
	/// Columns whose stored integer is scaled, and how. A column here must also be in
	/// `columns`; anything absent exports verbatim.
	pub scaled: &'static [(&'static str, Scale)],
	/// Columns rendered NULL unless the row satisfies the predicate. The predicate is a
	/// `&'static` SQL fragment over the section's own table, never a request value.
	pub mask: &'static [(&'static str, &'static str)],
}

/// How a stored integer is rendered in the export. Everything not listed exports verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
	/// [`Money`] minor units, rendered `{"amount": "…", "currency": "…"}` with the row's own
	/// `currency` value, or a bare decimal string when the row carries none.
	Money,
	/// [`Money`] minor units that are statutory HUF regardless of the invoice's currency.
	MoneyHuf,
	/// [`Qty`], scaled 1e6.
	Qty,
}

/// A column an erasure clears, and the literal it is set to. `None` is SQL NULL.
pub type ErasedCol = (&'static str, Option<&'static str>);

/// The addresses of an erased person's own parties that the email-job blanking may touch.
/// `own` and `other_parties` are raw `billing_parties.emails` JSON; a malformed row is skipped,
/// because it must not abort the erasure.
pub fn erasable_party_emails(
	own: &[String],
	other_parties: &[String],
	accounts: Vec<String>,
) -> Vec<String> {
	let parsed = |rows: &[String]| -> Vec<String> {
		rows.iter()
			.flat_map(|raw| serde_json::from_str::<Vec<String>>(raw).unwrap_or_default())
			.collect()
	};
	// Party addresses are unverified, so one held elsewhere may be a stranger's.
	// An address held nowhere else but mailed by a script is still blanked; the full fix is an org
	// on the email job.
	let held: std::collections::HashSet<String> = parsed(other_parties)
		.into_iter()
		.chain(accounts)
		.map(|address| address.to_ascii_lowercase())
		.collect();
	let mut emails = parsed(own);
	emails.retain(|address| !held.contains(&address.to_ascii_lowercase()));
	emails
}

/// The closed column allowlist an erasure may touch. Defined once, in [`crate::gdpr::ERASURE`].
///
/// Three things are the store's own mechanics rather than allowlist entries, because they
/// are not a choice about what counts as personal data: `accounts.email` is replaced by a
/// placeholder that keeps the UNIQUE index satisfied, `status`/`anonymized_at`/`token_epoch`
/// record the erasure and kill every live token, and every `api_keys` row the account holds is
/// revoked — scoped by `account_id`, whatever org the key is scoped to, because a key
/// belongs to the person and a member's organisation-scoped keys outlived their own erasure
/// under a personal-org scope. A `refs.email` equal to the old address takes the placeholder.
#[derive(Debug, Clone, Copy)]
pub struct ErasurePlan {
	/// `accounts` columns cleared, for the erased row.
	pub accounts: &'static [ErasedCol],
	/// `orgs` columns cleared, `kind = 'PERSONAL'` and owned by the account.
	pub orgs: &'static [ErasedCol],
	/// `billing_parties` columns cleared, `kind = 'P'` under the personal org.
	pub billing_parties: &'static [ErasedCol],
	/// `invoice_emails` columns cleared, for the mail of invoices billed to those parties.
	pub invoice_emails: &'static [ErasedCol],
	/// `agent_runs` columns cleared, for the account's runs. The run row itself is kept; its
	/// `agent_run_events` are deleted with it, before `account_id` is cleared. Empty: neither.
	pub agent_runs: &'static [ErasedCol],
	/// Tables whose rows keyed by `account_id` are deleted outright.
	pub delete_by_account: &'static [&'static str],
	/// (table, column) pairs holding an account **uid** that are set NULL where they name the
	/// erased account.
	pub null_uid_refs: &'static [(&'static str, &'static str)],
	/// `jobs.kind`s whose payload is blanked when it is addressed to the erased address.
	pub blank_job_kinds: &'static [&'static str],
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_address_held_elsewhere_is_not_erasable() {
		let own = [r#"["Shared@e.st","mine@e.st","Account@e.st"]"#.to_owned(), "{bad".to_owned()];
		let others = [r#"["shared@E.ST"]"#.to_owned(), "not json".to_owned()];
		let emails = erasable_party_emails(&own, &others, vec!["ACCOUNT@e.st".to_owned()]);
		assert_eq!(emails, ["mine@e.st"]);
	}
}

// vim: ts=4
