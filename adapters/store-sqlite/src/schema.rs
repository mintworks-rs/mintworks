// SPDX-License-Identifier: MPL-2.0
//! The framework's current schema, as one `CREATE` pass for a fresh database.
//!
//! This is what the tables look like *now*, not a replay of how they got here — the upgrade
//! path for a database carrying an earlier version lives in [`crate::migrations`]. Editing the
//! DDL below without adding the matching upgrade block there silently gives fresh installs a
//! shape no existing database will ever reach.
//!
//! No trigger appears anywhere in it; [`crate::migrate`]'s module doc has the reason.

use sqlx::SqliteConnection;

use mintworks_core::error::{ClResult, Error};
use mintworks_core::prelude::{OrgId, Timestamp};

use crate::migrate::{Fut, Module};
use crate::util::DbExt;

/// Bump this for every change to [`create`], and add the matching block in
/// [`crate::migrations::upgrade`] — or, for a change the `create` pass has no DDL for, a one-time
/// data migration there. No block below [`OLDEST_UPGRADABLE`] survives.
pub const VERSION: i64 = 67;

/// The oldest version this build upgrades from. Every database in the wild is v12 or newer, so
/// the blocks below it are deleted, not kept as history. Raise this and delete the blocks below
/// it when the oldest live database moves.
pub const OLDEST_UPGRADABLE: i64 = 12;

/// The framework's row in `schema_version`.
pub const MODULE_NAME: &str = "mintworks";

/// The framework's row name before the 0.5 rename; the runner renames it to [`MODULE_NAME`].
/// Delete once no database stamped `'saas'` remains.
pub const LEGACY_MODULE_NAME: &str = "saas";

/// Everything `mintworks-core`, `mintworks-auth`, `mintworks-invoice`, `mintworks-nav`,
/// `mintworks-billing`, `mintworks-entitle` and `mintworks-plans` persist. Pass it to
/// `SqliteStore::migrate`, alone or beside the consumer's own modules.
pub const FRAMEWORK: Module = Module { name: MODULE_NAME, version: VERSION, apply };

fn apply(conn: &mut SqliteConnection, from: i64) -> Fut<'_> {
	Box::pin(async move {
		if from == 0 {
			create(conn).await
		} else if from < OLDEST_UPGRADABLE {
			// Same shape as the runner's newer-version refusal, in the other direction: no block
			// can take this database forward, and stamping it would lie about the shape.
			Err(Error::internal(format!(
				"database module '{MODULE_NAME}' is at version {from}, this build upgrades from \
				 {OLDEST_UPGRADABLE}"
			)))
		} else {
			crate::migrations::upgrade(conn, from).await
		}
	})
}

/// `mintworks-auth`'s tables and `mintworks-invoice`'s reference each other
/// (`orgs.billing_currency` → `currencies(code)`, `invoices.org_id` → `orgs(id)`), so no
/// order satisfies both. The runner holds foreign keys off across the whole transaction and runs
/// `PRAGMA foreign_key_check` before the commit, which is what makes the cycle legal.
async fn create(conn: &mut SqliteConnection) -> ClResult<()> {
	sqlx::raw_sql(CORE).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(AUTH).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(REFS).execute(&mut *conn).await.db()?;
	seed_root_org(&mut *conn).await?;
	sqlx::raw_sql(INVOICE).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(SELLER_VERSIONS).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(NAV).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(BILLING).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(SPEND).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(AGENT).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(SEARCH).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(BLOBS).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(CACHE).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(DOCUMENTS).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(ENTITLE).execute(&mut *conn).await.db()?;
	sqlx::raw_sql(PLANS).execute(&mut *conn).await.db()?;
	Ok(())
}

/// The root org: the one row with `kind = 'ROOT'`, and where operator authority lives. A fresh
/// install and an upgrade both go through here, so the two agree on the uid it gets.
pub(crate) async fn seed_root_org(conn: &mut SqliteConnection) -> ClResult<()> {
	// `WHERE NOT EXISTS`, not `ON CONFLICT DO NOTHING`: re-entering `create` on a database that
	// already has a root must be a no-op, and the latter would also swallow a uid collision.
	sqlx::query(
		"INSERT INTO orgs (uid, kind, name, created_at)
		   SELECT ?, 'ROOT', 'Platform', ?
		    WHERE NOT EXISTS (SELECT 1 FROM orgs WHERE kind = 'ROOT')",
	)
	.bind(OrgId::generate().into_string())
	.bind(Timestamp::now().0)
	.execute(&mut *conn)
	.await
	.db()?;
	Ok(())
}

/// mintworks-core: the framework's own tables.
const CORE: &str = r#"
CREATE TABLE vars (
	name		TEXT NOT NULL PRIMARY KEY,
	value		TEXT
) WITHOUT ROWID;

CREATE TABLE settings (
	org_id		INTEGER NOT NULL DEFAULT 0,	-- orgs.id; 0 = no org; no FK (config-design.md §Scope)
	account_id	INTEGER NOT NULL DEFAULT 0,	-- accounts.id; 0 = no account; no FK
	key		TEXT NOT NULL,
	value		TEXT NOT NULL,			-- the registry owns the type
	updated_at	INTEGER NOT NULL,
	updated_by	INTEGER,			-- accounts.id; no FK, survives anonymization
	PRIMARY KEY (org_id, account_id, key)
) WITHOUT ROWID;

CREATE TABLE secrets (
	org_id		INTEGER NOT NULL DEFAULT 0,	-- orgs.id; 0 = global level; no FK (config-design.md §Scope)
	key		TEXT NOT NULL,
	nonce		BLOB NOT NULL,			-- 12 bytes, fresh per write
	ciphertext	BLOB NOT NULL,
	updated_at	INTEGER NOT NULL,
	updated_by	INTEGER,			-- accounts.id; no FK
	PRIMARY KEY (org_id, key)
) WITHOUT ROWID;

-- There is deliberately no `max_attempts` column: the runner takes its ceiling from the
-- `jobs.max_attempts.<KIND>` settings family, so a per-row `DEFAULT 8` contradicted the number
-- an operator actually changes.
CREATE TABLE jobs (
	id		INTEGER NOT NULL PRIMARY KEY,
	kind		TEXT NOT NULL,
	payload		TEXT NOT NULL DEFAULT '{}',	-- JSON
	dedup_key	TEXT UNIQUE,			-- NULL = no dedup; NULLs are distinct in SQLite
	status		TEXT NOT NULL DEFAULT 'PENDING'
			CHECK (status IN ('PENDING','RUNNING','DONE','FAILED')),
	run_at		INTEGER NOT NULL,
	attempts	INTEGER NOT NULL DEFAULT 0,
	last_error	TEXT,				-- the human message
	created_at	INTEGER NOT NULL,
	done_at		INTEGER,
	-- `last_error` is the human message and nothing more: "should this job be retried" used
	-- to be re-derived at each call site and never recorded. `mintworks_core::Error::retry()`
	-- answers that from the error itself, and `Runner::fail`/`Runner::terminate` write the
	-- stable errCode (`Error::parts()`) that classified it beside the message. Nullable,
	-- because the one live path that writes NULL is `tick`'s "no handler registered for this
	-- kind", where no `Error` stands behind the failure at all.
	err_code	TEXT,
	-- When the claim happened. `job_reclaim` had no age predicate, so a second process starting
	-- during a rolling deploy flipped a live sibling's `RUNNING` rows back to `PENDING` and both
	-- processes ran the same handler.
	claimed_at	INTEGER,
	result		TEXT,				-- a handler's output, read back by dedup_key
	-- The enqueuer's confinement (`JobOrigin`); non-NULL `confined_org_id` is the confined flag.
	-- Nullable, no FK.
	confined_org_id	INTEGER,
	on_behalf_of	INTEGER,				-- the account a confined job acts for
	via_key_id	INTEGER				-- the API key that queued it, re-checked at run time
);

-- `(run_at, id)`, not `(run_at)`: the latter cannot serve `ORDER BY run_at, id`, so the planner
-- took `idx_job_status` and sorted the whole PENDING backlog on the single writer connection
-- once per claim.
CREATE INDEX idx_job_claim  ON jobs(run_at, id) WHERE status = 'PENDING';
CREATE INDEX idx_job_status ON jobs(status, created_at);

-- `mintworks_invoice::store::issued_without_document` correlates
-- `j.payload = '{"invoiceId":' || i.id || '}'` as a subquery over the whole `jobs` table, once
-- per issued invoice with no document row. Retention (`CoreStore::job_sweep`, driven by the daily `SWEEP_JOBS`
-- tick) bounds the table; this bounds the correlation.
CREATE INDEX idx_job_kind_payload ON jobs (kind, payload);

-- Append-only record of every mutation, written by `crate::audit::log`. No FK to
-- accounts or orgs: the log outlives both.
CREATE TABLE audit_logs (
	id		INTEGER NOT NULL PRIMARY KEY,
	at		INTEGER NOT NULL,
	account_id	INTEGER,			-- no FK: the log outlives the account
	org_id		INTEGER,			-- no FK: same reason
	ip		TEXT,
	entity		TEXT NOT NULL,			-- 'invoice', 'payment', 'secret', …
	entity_id	TEXT,				-- the uid, or the natural key
	action		TEXT NOT NULL,			-- 'ISSUE', 'STORNO', 'REFUND', 'AUDIT_EXPORT', …
	detail		TEXT,				-- JSON
	request_id	TEXT				-- ties to the structured log line
);

CREATE INDEX idx_audit_log_at      ON audit_logs(at DESC);
CREATE INDEX idx_audit_log_entity  ON audit_logs(entity, entity_id, at DESC);
CREATE INDEX idx_audit_log_account ON audit_logs(account_id, at DESC);

-- Append-only is a property of the trait's shape, not of a trigger: `CoreStore::audit_log` is
-- the only method there is. Two `RAISE(ABORT)` triggers used to guard these rows and were
-- dropped — they defended against an actor who could `DROP TRIGGER` first, and against a Rust
-- caller that does not exist. See `migrate.rs`'s module doc for the general rule.
"#;

/// mintworks-core `refs` — redeemable codes and their attribution rows.
const REFS: &str = r"
CREATE TABLE refs (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'ref_<ULID>'
	code		TEXT NOT NULL UNIQUE COLLATE NOCASE,	-- integrity: random or a chosen slug
	type		TEXT NOT NULL,			-- open: 'signup', 'org_invite', an app's own
	org_id		INTEGER NOT NULL REFERENCES orgs(id),	-- the owner
	created_by	INTEGER,			-- accounts.id; no FK, outlives the account
	target		TEXT,
	email		TEXT,				-- lowercased; NULL = anyone
	params		TEXT NOT NULL DEFAULT '{}',	-- JSON object
	uses_left	INTEGER CHECK (uses_left >= 0),	-- NULL = unlimited
	expires_at	INTEGER,
	status		TEXT NOT NULL DEFAULT 'ACTIVE' CHECK (status IN ('ACTIVE','REVOKED')),
	created_at	INTEGER NOT NULL
);

CREATE INDEX idx_ref_org ON refs(org_id, type);

CREATE TABLE ref_uses (
	id		INTEGER NOT NULL PRIMARY KEY,
	ref_id		INTEGER NOT NULL REFERENCES refs(id),
	account_id	INTEGER NOT NULL,
	org_id		INTEGER NOT NULL,
	at		INTEGER NOT NULL,
	invoice_uid	TEXT,				-- the draft holding the use; no FK: deleted under it
	held		INTEGER NOT NULL DEFAULT 0,	-- 1 until paid; held with its invoice gone = unused
	UNIQUE (ref_id, account_id)			-- integrity: one use per account
);
";

/// mintworks-auth — accounts, orgs, memberships, api keys, TOTP, legal docs, consents.
const AUTH: &str = r#"
CREATE TABLE accounts (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'acc_<ULID>'
	email		TEXT NOT NULL UNIQUE,		-- stored lowercased+trimmed; [GDPR]
	pwd_hash	TEXT,				-- argon2id; NULL = invited, no password yet
	name		TEXT,				-- [GDPR]
	locale		TEXT NOT NULL DEFAULT 'hu',
	status		TEXT NOT NULL DEFAULT 'PENDING'
			CHECK (status IN ('PENDING','ACTIVE','SUSPENDED','ANONYMIZED')),
	token_epoch	INTEGER NOT NULL DEFAULT 0,	-- bump to invalidate this account's live JWTs
	failed_logins	INTEGER NOT NULL DEFAULT 0,
	locked_until	INTEGER,			-- lockout ladder
	activated_at	INTEGER,
	last_login_at	INTEGER,
	anonymized_at	INTEGER,
	created_at	INTEGER NOT NULL,
	pending_ref_id	INTEGER REFERENCES refs(id),	-- the ref registered with; redeemed at activation
	handle		TEXT				-- optional public handle, stored lowercased
);

CREATE INDEX idx_account_status ON accounts(status);

-- integrity: a handle names one account, case-insensitively.
CREATE UNIQUE INDEX idx_account_handle ON accounts(handle COLLATE NOCASE) WHERE handle IS NOT NULL;

-- The scope tree. Exactly one row has `kind = 'ROOT'`, and it is also the only parentless row:
-- the platform root, where operator authority lives — an operator is an account holding ADMIN or
-- OWNER there, which is why `accounts` carries no `is_operator` column. Effective role inherits
-- down from ancestors.
CREATE TABLE orgs (
	-- AUTOINCREMENT: FK-less agent_runs/spend_ledger rows outlive an org; a reused id adopts them
	id			INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
	uid			TEXT NOT NULL UNIQUE,	-- 'org_<ULID>'
	parent_id		INTEGER REFERENCES orgs(id),	-- NULL only for the root
	kind			TEXT NOT NULL CHECK (kind IN ('ROOT','PERSONAL','SHARED')),
	name			TEXT NOT NULL,
	-- NULL for the root: it is seeded before any account exists, and has no single owner.
	owner_account_id	INTEGER REFERENCES accounts(id),
	billing_currency	TEXT REFERENCES currencies(code),	-- NULL = setting `currency.base`
	status			TEXT NOT NULL DEFAULT 'ACTIVE'
				CHECK (status IN ('ACTIVE','SUSPENDED')),
	created_at		INTEGER NOT NULL,
	slug			TEXT COLLATE NOCASE	-- optional public handle; refs::validate_slug
);

-- integrity: a slug names one org. NULL is the common case.
CREATE UNIQUE INDEX idx_org_slug ON orgs(slug) WHERE slug IS NOT NULL;

-- exactly one personal org per account; shared orgs are unconstrained
CREATE UNIQUE INDEX idx_org_personal
	ON orgs(owner_account_id) WHERE kind = 'PERSONAL';

-- integrity, not performance: the root is found by `kind = 'ROOT'`, and this index is what
-- makes that lookup single-row. A parentless org of another kind is permitted.
CREATE UNIQUE INDEX idx_org_root   ON orgs(kind) WHERE kind = 'ROOT';
CREATE INDEX        idx_org_parent ON orgs(parent_id);

CREATE TABLE memberships (
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
	role		TEXT NOT NULL CHECK (role IN ('OWNER','ADMIN','MEMBER')),
	-- NULL only on legacy rows: invitations are `org_invite` refs since schema 26, and
	-- `token::pick_org` still skips an unaccepted row.
	accepted_at	INTEGER,
	-- An `app.member_role` name; direct only, never inherited. `role` stays the rank.
	app_role	TEXT,
	-- Whether `role` reaches descendant orgs. 0 only for a non-inheriting app role.
	inherits	INTEGER NOT NULL DEFAULT 1,
	created_at	INTEGER NOT NULL,
	PRIMARY KEY (org_id, account_id)
) WITHOUT ROWID;

CREATE INDEX idx_membership_account ON memberships(account_id);

CREATE TABLE account_roles (
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
	role		TEXT NOT NULL,				-- an `app.account_role` name; no rank
	granted_by	TEXT,					-- the granting account's uid; NULL = System
	created_at	INTEGER NOT NULL,
	PRIMARY KEY (account_id, role)
) WITHOUT ROWID;

CREATE INDEX idx_account_roles_role ON account_roles(role);

CREATE TABLE api_keys (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'key_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	account_id	INTEGER NOT NULL REFERENCES accounts(id),
	name		TEXT NOT NULL,
	prefix		TEXT NOT NULL UNIQUE,		-- first 8 chars of the key: the lookup handle
	key_hash	TEXT NOT NULL,			-- SHA-256 hex: 256 bits of server-made entropy, so no stretching
	scopes		TEXT NOT NULL DEFAULT '[]',	-- JSON array of route scopes
	last_used_at	INTEGER,
	expires_at	INTEGER,
	revoked_at	INTEGER,
	created_at	INTEGER NOT NULL
);

CREATE INDEX idx_api_key_org ON api_keys(org_id);

CREATE TABLE totp_credentials (
	account_id	INTEGER NOT NULL PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
	secret_nonce	BLOB NOT NULL,
	secret_enc	BLOB NOT NULL,			-- AES-256-GCM under HKDF(MASTER_KEY, 'totp')
	digits		INTEGER NOT NULL DEFAULT 6,
	period		INTEGER NOT NULL DEFAULT 30,
	recovery_hashes	TEXT NOT NULL DEFAULT '[]',	-- JSON array of argon2id hashes; consumed by removal
	last_used_step	INTEGER,			-- replay guard: the last accepted time step
	confirmed_at	INTEGER,			-- NULL = enrolment begun, not yet verified
	created_at	INTEGER NOT NULL
) WITHOUT ROWID;

-- Account-scoped, unlike `api_keys`: a passkey is the person's, not an organisation's.
-- `credential` is the serialized `webauthn-rs` `Passkey`, so the signature counter and the UV
-- flags travel inside it and no column can drift out of sync with the library.
CREATE TABLE webauthn_credentials (
	id		INTEGER NOT NULL PRIMARY KEY,
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
	credential_id	TEXT NOT NULL UNIQUE,		-- base64url; the lookup handle
	credential	TEXT NOT NULL,
	name		TEXT NOT NULL,			-- "Chrome on macOS", user-editable
	created_at	INTEGER NOT NULL,
	last_used_at	INTEGER
);

CREATE INDEX idx_webauthn_account ON webauthn_credentials(account_id);

-- Account-scoped external logins. `(provider, subject)` is unique so one external identity
-- never resolves to two accounts.
CREATE TABLE oauth_identities (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'oid_<ULID>'
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
	provider	TEXT NOT NULL,			-- the app-registered provider name
	subject		TEXT NOT NULL,			-- the provider's user id
	email		TEXT,				-- as reported at link time
	email_verified	INTEGER NOT NULL DEFAULT 0 CHECK (email_verified IN (0,1)),
	created_at	INTEGER NOT NULL,
	last_login_at	INTEGER,
	UNIQUE (provider, subject)
);

CREATE INDEX idx_oauth_identities_account ON oauth_identities(account_id);

CREATE TABLE legal_docs (
	id		INTEGER NOT NULL PRIMARY KEY,
	kind		TEXT NOT NULL,			-- framework kind or an app.consent name
	locale		TEXT NOT NULL,			-- 'hu', 'en'
	version		TEXT NOT NULL,			-- '2026-09-01'
	title		TEXT NOT NULL,
	body		TEXT NOT NULL,			-- Markdown, verbatim as presented
	sha256		TEXT NOT NULL,			-- hex SHA-256 of `body`
	effective_from	INTEGER NOT NULL,
	created_at	INTEGER NOT NULL,
	UNIQUE (kind, locale, version)
);

CREATE TABLE consents (
	id		INTEGER NOT NULL PRIMARY KEY,
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
	org_id		INTEGER REFERENCES orgs(id),	-- NULL for account-level consent
	kind		TEXT NOT NULL,			-- framework kind or an app.consent name
	legal_doc_id	INTEGER REFERENCES legal_docs(id),
	doc_version	TEXT NOT NULL,			-- copied, survives a legal_doc purge
	doc_sha256	TEXT NOT NULL,			-- copied, ditto
	granted		INTEGER NOT NULL DEFAULT 1 CHECK (granted IN (0,1)),
	at		INTEGER NOT NULL,
	ip		TEXT,				-- evidence; retained through anonymization
	user_agent	TEXT,
	withdrawn_at	INTEGER
);

CREATE INDEX idx_consent_account ON consents(account_id, kind, at DESC);
"#;

/// `seller_versions` alone, as its own constant: [`crate::migrations`]'s `from < 2` block
/// execs this same text, so the upgraded and the fresh shape cannot drift.
pub(crate) const SELLER_VERSIONS: &str = r#"
-- The seller's statutory data, versioned. `invoices.seller_ver` freezes the version that was
-- CURRENT at ISSUE, so editing the seller never rewrites an issued invoice — the same rule the
-- `buyer_*` snapshot gives the buyer.
--
-- An edit does not make a version: it rewrites the one DRAFT row. Only `publish` ("élesít")
-- archives the CURRENT row and promotes the draft, so a half-typed address is never captured
-- by an invoice issued mid-edit. A CURRENT or ARCHIVED row is never updated again — the same
-- immutability rule as an ISSUED invoice, and it lives in `mintworks-invoice`, not in a trigger.
-- `seller_ver`, not `id`: this table is the one place where a bare `id` would be genuinely
-- ambiguous — `invoices` ends up carrying both `seller_id` (the identity, for numbering and
-- NAV batching) and `seller_ver` (the frozen version). A deliberate, documented departure from
-- the house `INTEGER PRIMARY KEY id` convention; do not "fix" it back.
CREATE TABLE seller_versions (
	seller_ver		INTEGER NOT NULL PRIMARY KEY,
	seller_id		INTEGER NOT NULL REFERENCES sellers(id),
	status			TEXT NOT NULL DEFAULT 'DRAFT'
				CHECK (status IN ('DRAFT','CURRENT','ARCHIVED')),
	name			TEXT NOT NULL,
	country			TEXT NOT NULL DEFAULT 'HU',	-- ISO-3166-1 alpha-2
	tax_number		TEXT NOT NULL,			-- HU: 11 digits, punctuation stripped
	group_member_tax_no	TEXT,
	eu_vat_id		TEXT,				-- 'HU12345678'
	postcode		TEXT NOT NULL,
	city			TEXT NOT NULL,
	street			TEXT NOT NULL,
	bank_account		TEXT,				-- IBAN, or HU 16/24 digits
	bank_name		TEXT,
	small_business		INTEGER NOT NULL DEFAULT 0 CHECK (small_business IN (0,1)),
	cash_accounting		INTEGER NOT NULL DEFAULT 0 CHECK (cash_accounting IN (0,1)),
	vat_scheme		TEXT NOT NULL DEFAULT 'NORMAL'
				CHECK (vat_scheme IN ('NORMAL','ALANYI_MENTES')),
	-- The income-tax regime, separate from the VAT scheme: KATA + AAM is the common case.
	income_regime		TEXT NOT NULL DEFAULT 'NONE'
				CHECK (income_regime IN ('NONE','KATA','ATALANY')),
	-- Átalányadó költséghányad; NULL = the year's general rate (Szja tv. 53. §).
	expense_ratio_pct	INTEGER
				CHECK (expense_ratio_pct IS NULL OR expense_ratio_pct IN (40,45,50,80,90)),
	regime_since		TEXT,				-- 'YYYY-MM-DD', a mid-year start
	prior_revenue_year	INTEGER,			-- onboarding: revenue before this system, its year
	prior_revenue_huf	INTEGER CHECK (prior_revenue_huf >= 0),	-- and amount, fillér
	email			TEXT,				-- branding: contact address printed on documents
	accent			TEXT,				-- branding: '#rrggbb', validated by mintworks-invoice
	logo_blob		TEXT,				-- branding: a blobs.uid
	created_at		INTEGER NOT NULL,		-- when the draft was opened
	valid_from		INTEGER,			-- when it was published; NULL while DRAFT
	superseded_at		INTEGER,			-- when the next one was published
	-- The two timestamps *are* the audit trail ("which version was in force on 2026-03-14"),
	-- and `status` is the queryable name for the same fact. These two keep them from drifting
	-- apart, which is the only way a redundant column earns its place.
	CHECK ((status = 'DRAFT')    = (valid_from    IS NULL)),
	CHECK ((status = 'ARCHIVED') = (superseded_at IS NOT NULL))
);

-- Both are integrity, not performance: at most one open draft and at most one live version
-- per seller. `adapter-contract.md` material.
CREATE UNIQUE INDEX idx_seller_version_draft
	ON seller_versions(seller_id) WHERE status = 'DRAFT';

CREATE UNIQUE INDEX idx_seller_version_current
	ON seller_versions(seller_id) WHERE status = 'CURRENT';

CREATE INDEX idx_seller_version_history
	ON seller_versions(seller_id, valid_from DESC) WHERE status <> 'DRAFT';
"#;

/// mintworks-invoice — currencies and rates, sellers, parties, services, the numbering series and
/// the invoice itself.
const INVOICE: &str = r#"
-- Enabled currencies and how a base-currency price converts into them.
CREATE TABLE currencies (
	code			TEXT NOT NULL PRIMARY KEY,	-- ISO-4217 alpha-3
	price_round_step	INTEGER NOT NULL DEFAULT 1,	-- minor units; HUF display step = 100
	cash_round_step		INTEGER CHECK (cash_round_step > 0),	-- minor units a cash payment rounds to; NULL = none
	mode			TEXT NOT NULL DEFAULT 'OFFICIAL'
				CHECK (mode IN ('FIXED','OFFICIAL')),
	fixed_rate_e6		INTEGER,			-- base units per 1 of this currency, when mode='FIXED'
	fee_bp			INTEGER NOT NULL DEFAULT 0,	-- conversion markup, basis points
	enabled			INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
	CHECK (mode <> 'FIXED' OR fixed_rate_e6 IS NOT NULL),
	CHECK (fixed_rate_e6 IS NULL OR fixed_rate_e6 > 0),
	-- A 0 makes `round_to_step` a 500 on every catalogue line while `ensure_price_on_step`
	-- waves ad-hoc prices through: the two halves of one rule disagreed.
	CHECK (price_round_step > 0),
	-- A negative markup zeroes the numerator in `currency::price_in`, so a 40 000 HUF item
	-- priced at 0.00 and issued. The 100x ceiling also keeps the i128 product from trapping.
	CHECK (fee_bp >= 0 AND fee_bp <= 1000000)
) WITHOUT ROWID;

-- The default base currency. A deployment with a different currency.base seeds its own.
-- HUF cash rounds to 5 Ft (2008. évi III. tv. 1-2. §).
INSERT OR IGNORE INTO currencies (code, price_round_step, cash_round_step, mode, fixed_rate_e6)
	VALUES ('HUF', 100, 500, 'FIXED', 1000000);
-- EUR and USD at a one-cent step, converted at the published rate (`currency.rate_source`).
-- Disabled: an operator opts in through `currency.enabled`.
INSERT OR IGNORE INTO currencies (code, price_round_step, cash_round_step, mode, fee_bp, enabled)
	VALUES ('EUR', 1, 1, 'OFFICIAL', 0, 0), ('USD', 1, 1, 'OFFICIAL', 0, 0);

-- Daily published rates, one row per (pair, date, source). 'EURHUF' is 1 EUR in HUF.
CREATE TABLE currency_rates (
	pair		TEXT NOT NULL,
	date		TEXT NOT NULL,			-- 'YYYY-MM-DD', the publication date
	source		TEXT NOT NULL CHECK (source IN ('MNB','ECB','BANK','MANUAL')),
	rate_e6		INTEGER NOT NULL CHECK (rate_e6 > 0),
	fetched_at	INTEGER NOT NULL,
	PRIMARY KEY (pair, date, source)
) WITHOUT ROWID;

CREATE INDEX idx_currency_rate_lookup ON currency_rates(pair, source, date DESC);

-- VIES results, cached settings['vies.cache_days']. A stale row is a cache miss, not valid=0.
CREATE TABLE vies_checks (
	eu_vat_id	TEXT NOT NULL PRIMARY KEY,	-- country prefix + number, uppercased
	valid		INTEGER NOT NULL CHECK (valid IN (0,1)),
	name		TEXT,
	address		TEXT,
	request_id	TEXT,				-- VIES consultation number: the proof of the check
	requester	TEXT,				-- the seller EU VAT id that number was issued to
	checked_at	INTEGER NOT NULL
) WITHOUT ROWID;

-- A seller company, owned by an org: the root org owns the deployment's own seller, which is
-- what the deleted `SELLER_ID = 1` constant meant. NAV credentials live in `secrets`, never
-- here, and nav_software_id is deliberately absent: the software identity is a `settings` block.
--
-- Only the **operational** half is here; the statutory supplier data is versioned in
-- `seller_versions`. These three columns are read live on purpose: a filing redriven days
-- later must reach today's endpoint under today's technical user, and a storno must not land
-- in a different series from its original.
--
-- No ON DELETE CASCADE on org_id, unlike billing_parties: the row carries a taxpayer id and
-- the doc_series counter behind issued invoice numbers, so deleting its org must fail loudly.
CREATE TABLE sellers (
	id			INTEGER NOT NULL PRIMARY KEY,
	uid			TEXT NOT NULL UNIQUE,		-- 'sel_<ULID>'
	org_id			INTEGER NOT NULL REFERENCES orgs(id),
	nav_base_url		TEXT NOT NULL,			-- outranks settings['nav.base_url'], then settings['deployment.env']
	nav_login		TEXT,				-- technical user login name
	series_code		TEXT NOT NULL DEFAULT 'A',	-- default series for new invoices
	closed_at		INTEGER,			-- read-only since; NULL = active
	payment_days		INTEGER CHECK (payment_days BETWEEN 0 AND 36500),	-- NULL = settings['invoice.default_payment_days']
	test_mode		INTEGER NOT NULL DEFAULT 0 CHECK (test_mode IN (0,1)),	-- own doc_series kind, never sent to NAV
	created_at		INTEGER NOT NULL
);

CREATE INDEX idx_seller_org ON sellers(org_id);

-- A seller's numbering series. The code is the number prefix; doc_series counts per
-- (seller, kind, code, year). Exactly one row per seller is the default, and
-- sellers.series_code is kept equal to its code by the store.
CREATE TABLE seller_series (
	seller_id	INTEGER NOT NULL REFERENCES sellers(id),
	code		TEXT NOT NULL,			-- 'A'
	logo_blob	TEXT,				-- a blobs.uid: the series' own logo
	is_default	INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0,1)),
	created_at	INTEGER NOT NULL,
	PRIMARY KEY (seller_id, code)
) WITHOUT ROWID;

CREATE UNIQUE INDEX idx_seller_series_default ON seller_series(seller_id) WHERE is_default = 1;

-- The invoice recipient, owned by an org and never globally deduped: two orgs billing
-- the same company hold two rows, and editing one never touches the other. Editing a party
-- never rewrites an issued invoice, which froze its own copy at ISSUE.
CREATE TABLE billing_parties (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'prt_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	kind		TEXT NOT NULL CHECK (kind IN ('P','C')),	-- private person | company
	name		TEXT NOT NULL,			-- [GDPR when kind='P']
	country		TEXT NOT NULL,			-- ISO-3166-1 alpha-2
	tax_number	TEXT,				-- HU: 11 digits (8 core + VAT code + county)
	eu_vat_id	TEXT,				-- country prefix + number, VIES-checkable
	group_tax_no	TEXT,
	postcode	TEXT,				-- [GDPR when kind='P']
	city		TEXT,				-- [GDPR when kind='P']
	street		TEXT,				-- [GDPR when kind='P']
	email		TEXT,				-- [GDPR when kind='P'] always emails[0], NULL when empty
	emails		TEXT NOT NULL DEFAULT '[]',	-- [GDPR when kind='P'] JSON array, <= 10
	currency	TEXT REFERENCES currencies(code),	-- NULL = the org's billing currency
	is_default	INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0,1)),
	payment_days	INTEGER CHECK (payment_days BETWEEN 0 AND 36500),	-- NULL = the seller's
	payment_method	TEXT CHECK (payment_method IN ('TRANSFER','CASH')),	-- NULL = TRANSFER
	doc_lang	TEXT CHECK (doc_lang IN ('hu','en','hu-en')),	-- NULL = from country: HU -> hu, else en
	created_at	INTEGER NOT NULL,
	updated_at	INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_billing_party_tax
	ON billing_parties(org_id, country, tax_number) WHERE tax_number IS NOT NULL;

CREATE UNIQUE INDEX idx_billing_party_default
	ON billing_parties(org_id) WHERE is_default = 1;

-- `list_parties` and `anonymize_account` both filter on `org_id` alone, which neither
-- partial index above can serve, so both full-scanned the table across every org.
-- `is_default DESC, name` is included in that order so `list_parties`' `ORDER BY is_default
-- DESC, name` reads straight off the index rather than through a temp B-tree — the DESC is
-- load-bearing, `(org_id, name)` alone still sorted.
CREATE INDEX idx_billing_party_org
	ON billing_parties(org_id, is_default DESC, name);

-- Priced master data, in the base currency. `vat_code` is only the default: the effective
-- code for a given invoice comes from `taxrule::determine`: the buyer's zone can override it.
CREATE TABLE services (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'svc_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id),
	code		TEXT,				-- stable human handle, e.g. 'PLAN_PRO_M'
	name		TEXT NOT NULL,
	description	TEXT,
	unit		TEXT NOT NULL DEFAULT 'db',	-- NAV unitOfMeasure=OWN + unitOfMeasureOwn
	unit_price	INTEGER,		-- Money, base-currency minor units; NULL = no catalogue price
	vat_code	TEXT NOT NULL
			CHECK (vat_code IN ('STD27','RED18','RED05','AAM','TAM','EUFAD37','HO','ATK')),
	active		INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
	created_at	INTEGER NOT NULL,
	updated_at	INTEGER NOT NULL,
	name_en		TEXT,				-- the line text on an `en` document; NULL = `name`
	product		INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1))	-- NAV lineNatureIndicator PRODUCT
);

-- `code` is unique per org, not globally: two orgs both selling a 'PLAN_PRO_M' is normal.
CREATE UNIQUE INDEX idx_service_code   ON services(org_id, code);
CREATE INDEX        idx_service_active ON services(org_id, active, name);

-- A service's own price in a non-base currency, billed as is (no rate, no fee) in that currency.
CREATE TABLE service_prices (
	service_id	INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
	currency	TEXT NOT NULL REFERENCES currencies(code),
	unit_price	INTEGER NOT NULL,		-- Money, minor units of `currency`
	PRIMARY KEY (service_id, currency)
) WITHOUT ROWID;

-- Opt-in conversion of a base catalogue price into `code`: no row or `convert = 0` refuses an
-- unpriced line (E-INV-NO-PRICE). `fee_bp` NULL = `currencies.fee_bp`.
CREATE TABLE org_currencies (
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	code		TEXT NOT NULL REFERENCES currencies(code),
	convert		INTEGER NOT NULL DEFAULT 0 CHECK (convert IN (0,1)),
	fee_bp		INTEGER CHECK (fee_bp IS NULL OR fee_bp BETWEEN 0 AND 1000000),
	PRIMARY KEY (org_id, code)
) WITHOUT ROWID;

-- The gapless counter, one row per (seller, kind, code, year). `kind` is an open string, not
-- an enum: a later voucher type is a new value and a new row, never a migration. Allocation
-- happens only inside the issue transaction, so a rollback consumes no number.
CREATE TABLE doc_series (
	seller_id	INTEGER NOT NULL REFERENCES sellers(id),
	kind		TEXT NOT NULL,			-- 'INVOICE' | 'INVOICE_TEST' (test mode); 'ORDER', … later
	code		TEXT NOT NULL,			-- 'A'
	year		INTEGER NOT NULL,		-- 2026
	next_no		INTEGER NOT NULL DEFAULT 1,
	format		TEXT NOT NULL DEFAULT '{code}{year}/{no:06}',
	PRIMARY KEY (seller_id, kind, code, year)
) WITHOUT ROWID;

-- The central row: mutable as DRAFT, frozen from ISSUED on. The buyer snapshot makes the
-- invoice self-sufficient, which is why billing_party_id is ON DELETE SET NULL — deleting a
-- customer record must neither be blocked by nor cascade into five years of invoices.
--
-- PENDING is a DRAFT a gateway payment has locked: unnumbered, never filed at NAV, and
-- immutable until the payment settles it (-> ISSUED) or dies (-> DRAFT). Every unnumbered-row
-- CHECK below therefore names both.
CREATE TABLE invoices (
	id			INTEGER NOT NULL PRIMARY KEY,
	uid			TEXT NOT NULL UNIQUE,		-- 'inv_<ULID>'
	request_id		TEXT,				-- consumer idempotency key, per org
	source_ref		TEXT,				-- caller-owned, opaque: what made the draft
	org_id			INTEGER NOT NULL REFERENCES orgs(id),
	seller_id		INTEGER NOT NULL REFERENCES sellers(id),
	-- The seller as frozen at ISSUE — always a CURRENT version at the time, never a DRAFT.
	-- `seller_id` above stays the identity: numbering, NAV batching and the export ranges all
	-- key on it and must not split when the seller is edited.
	seller_ver		INTEGER REFERENCES seller_versions(seller_ver),
	billing_party_id	INTEGER REFERENCES billing_parties(id) ON DELETE SET NULL,
	kind			TEXT NOT NULL DEFAULT 'NORMAL'
				CHECK (kind IN ('NORMAL','STORNO')),
	status			TEXT NOT NULL DEFAULT 'DRAFT'
				CHECK (status IN ('DRAFT','PENDING','ISSUED','PAID','STORNOED')),

	series_code		TEXT,				-- the draft's pick (NULL = default); frozen at ISSUE
	series_year		INTEGER,			-- frozen at ISSUE
	number			TEXT,				-- rendered; NULL while DRAFT
	test_mode		INTEGER NOT NULL DEFAULT 0 CHECK (test_mode IN (0,1)),	-- frozen at ISSUE from sellers
	doc_lang		TEXT CHECK (doc_lang IN ('hu','en','hu-en')),	-- from the party at draft; filled at ISSUE
	issued_at		INTEGER,
	fulfilment_date		TEXT,				-- 'YYYY-MM-DD'; Áfa tv. 55-58. §
	due_date		TEXT,				-- 'YYYY-MM-DD'
	period_start		TEXT,				-- 'YYYY-MM-DD'; settlement period, Áfa tv. 58. §
	period_end		TEXT,				-- 'YYYY-MM-DD'; both or neither
	payment_method		TEXT NOT NULL DEFAULT 'TRANSFER'
				CHECK (payment_method IN ('TRANSFER','CARD','CASH','OTHER')),

	original_invoice_id	INTEGER REFERENCES invoices(id),	-- STORNO -> the cancelled invoice
	modification_index	INTEGER,			-- always NULL in v1; MODIFY-ready
	replaces_invoice_id	INTEGER REFERENCES invoices(id),	-- Javítás: the invoice this one replaces

	currency		TEXT NOT NULL REFERENCES currencies(code),
	rate_e6			INTEGER NOT NULL DEFAULT 1000000,	-- base units per 1 of invoice currency, frozen
							-- (huf_rate_e6 below runs the other way)
	rate_date		TEXT,				-- = fulfilment_date, or the last publication before it
	rate_source		TEXT CHECK (rate_source IN ('MNB','ECB','BANK','MANUAL')),
	huf_rate_e6		INTEGER,			-- invoice currency -> HUF; NULL iff currency='HUF'

	net			INTEGER NOT NULL DEFAULT 0,	-- = SUM(invoice_vat_groups.net)
	vat			INTEGER NOT NULL DEFAULT 0,	-- = SUM(invoice_vat_groups.vat)
	gross			INTEGER NOT NULL DEFAULT 0,	-- = net + vat
	paid_amount		INTEGER NOT NULL DEFAULT 0,	-- = SUM(payment_allocations.amount)
	paid_at			INTEGER,			-- set when paid_amount first reaches gross

	vat_note		TEXT,				-- mandatory legal text, from Verdict::note_key
	notes			TEXT,
	keep_draft		INTEGER NOT NULL DEFAULT 0 CHECK (keep_draft IN (0,1)),	-- DRAFT-only: the TTL sweep skips it
	downloaded_at		INTEGER,			-- first download through the public link
	last_downloaded_at	INTEGER,
	download_count		INTEGER NOT NULL DEFAULT 0,	-- public-link downloads only

	-- The invoice-level discount, apportioned across the lines pro rata by net. Kept here
	-- because the apportioned share lands in `invoice_lines.discount_amount` and is
	-- indistinguishable there from the line's own discount, so re-pricing at ISSUE or on a
	-- line edit could not reconstruct it and silently dropped it. Same spelling as the
	-- `invoice_lines` pair below.
	discount_kind		TEXT CHECK (discount_kind IN ('AMOUNT','PERCENT')),
	discount_value		INTEGER,			-- AMOUNT: minor units; PERCENT: basis points

	-- ---- frozen buyer snapshot: written at ISSUE, never updated, never erased ----
	buyer_kind		TEXT CHECK (buyer_kind IN ('P','C')),
	buyer_name		TEXT,
	buyer_country		TEXT,
	buyer_tax_number	TEXT,
	buyer_eu_vat_id		TEXT,
	buyer_group_tax_no	TEXT,
	buyer_postcode		TEXT,
	buyer_city		TEXT,
	buyer_street		TEXT,
	-- The VIES verdict that justified reverse charge. `vies_checks` is keyed by EU VAT id and
	-- upserted on every refresh, so it cannot serve as the evidence for a five-year-old EUFAD37.
	buyer_vies_request_id	TEXT,				-- VIES consultation number
	buyer_vies_checked_at	INTEGER,

	created_at		INTEGER NOT NULL,
	updated_at		INTEGER NOT NULL,
	-- Monotonic optimistic-concurrency token. `updated_at` is unix seconds, so two edits
	-- inside one second both matched `AND updated_at = ?` and the second silently won.
	version			INTEGER NOT NULL DEFAULT 0,
	-- Issued without sending: neither this invoice nor its storno is mailed automatically.
	mail_optout		INTEGER NOT NULL DEFAULT 0 CHECK (mail_optout IN (0,1)),

	CHECK (status IN ('DRAFT','PENDING') OR number           IS NOT NULL),
	CHECK (status IN ('DRAFT','PENDING') OR issued_at        IS NOT NULL),
	CHECK (status IN ('DRAFT','PENDING') OR fulfilment_date  IS NOT NULL),
	CHECK (status IN ('DRAFT','PENDING') OR buyer_name       IS NOT NULL),
	-- Fresh installs only: `ALTER TABLE` cannot add a CHECK, so an upgraded database from v1
	-- carries this rule in `mintworks-invoice` alone. Deliberate — the alternative was a 12-step
	-- rebuild of the widest table in the schema.
	CHECK (status IN ('DRAFT','PENDING') OR seller_ver      IS NOT NULL),
	CHECK (kind  <> 'STORNO' OR original_invoice_id IS NOT NULL),
	CHECK (currency <> 'HUF' OR huf_rate_e6 IS NULL),
	CHECK (status IN ('DRAFT','PENDING') OR currency = 'HUF' OR huf_rate_e6 IS NOT NULL),
	-- A zero rate multiplies the statutory HUF figures (Áfa tv. 172. §) to 0.00 and freezes
	-- them onto an ISSUED invoice.
	CHECK (rate_e6 > 0),
	CHECK (huf_rate_e6 IS NULL OR huf_rate_e6 > 0),
	-- Per org, not global. A globally unique `request_id` let one org squat another's
	-- natural idempotency keys ("sub-2026-01"), and the loser's create then answered 404
	-- permanently. SQLite treats NULLs as distinct in a unique index, so invoices with no
	-- `request_id` stay unconstrained.
	UNIQUE (org_id, request_id),

	CHECK (paid_amount >= 0),
	CHECK (discount_kind IS NULL OR discount_value IS NOT NULL)
);

CREATE UNIQUE INDEX idx_invoice_number
	ON invoices(seller_id, number) WHERE number IS NOT NULL;

CREATE INDEX idx_invoice_org        ON invoices(org_id, id DESC);
CREATE INDEX idx_invoice_due        ON invoices(due_date) WHERE status = 'ISSUED';
-- `sweep_drafts` deletes *abandoned* drafts, so it keys on `updated_at`: a cart created a
-- month ago and edited this morning is not abandoned. PENDING is in the predicate because the
-- sweep collects it too — a lock whose payment is long dead is an abandoned cart again.
CREATE INDEX idx_invoice_draft_age  ON invoices(updated_at) WHERE status IN ('DRAFT','PENDING');
CREATE INDEX idx_invoice_party      ON invoices(billing_party_id);

-- The audit export's index — `NavStore::export_ids_by_date`'s `BY_DATE`, which filters
-- `seller_id = ? AND number IS NOT NULL AND issued_at >= ? AND issued_at < ?`. Its shape is
-- the query's: `seller_id` leads, `issued_at` ranges, and the partial predicate is the
-- query's own `number IS NOT NULL`, which is the issued test every export selection uses.
-- SQLite uses a partial index only when the query's WHERE terms *imply* its predicate, so a
-- `WHERE status <> 'DRAFT'` version of this was never used at all and a one-month export
-- scanned every invoice ever issued.
CREATE INDEX idx_invoice_issued
	ON invoices(seller_id, issued_at) WHERE number IS NOT NULL;

-- an invoice can be cancelled at most once
CREATE UNIQUE INDEX idx_invoice_storno_once
	ON invoices(original_invoice_id) WHERE kind = 'STORNO';

CREATE INDEX idx_invoice_replaces
	ON invoices(replaces_invoice_id) WHERE replaces_invoice_id IS NOT NULL;

-- Immutability after ISSUE is the application's, not the database's. Four triggers used to
-- enforce it here — a status-transition whitelist, a frozen-column list, a delete guard and
-- the line/group guards below — and each now has a named owner: every `UPDATE invoices` in
-- `src/invoice.rs` carries `AND status = 'DRAFT'` or is one of the four writes an issued
-- invoice still permits, `mark_paid`/`mark_stornoed` are the only transitions the trait can
-- name, and `delete_draft`/`sweep_drafts` both carry the same predicate. The columns an issued
-- invoice may still change are status, paid_amount, paid_at, notes, the download counters,
-- billing_party_id (to NULL, by the FK) and updated_at. See `migrate.rs`'s module doc for why none of it is a trigger.

-- One row per billed item, frozen with its invoice. `vat` and `gross` here are DISPLAY
-- values apportioned back out of the group figure — never a source of truth. Summing them
-- can differ from the group VAT by a few fillér and NAV rejects that.
CREATE TABLE invoice_lines (
	id			INTEGER NOT NULL PRIMARY KEY,
	invoice_id		INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
	line_no			INTEGER NOT NULL,		-- 1-based; NAV lineNumber
	service_id		INTEGER REFERENCES services(id) ON DELETE SET NULL,
	-- The line's own price: a currency change converts it rather than repricing from `services`.
	caller_priced		INTEGER NOT NULL DEFAULT 0 CHECK (caller_priced IN (0,1)),
	description		TEXT NOT NULL,
	unit			TEXT NOT NULL,
	qty			INTEGER NOT NULL,		-- Qty, scaled 1e6
	unit_price		INTEGER NOT NULL,		-- Money, invoice-currency minor units
	discount_kind		TEXT CHECK (discount_kind IN ('AMOUNT','PERCENT')),
	discount_value		INTEGER,			-- AMOUNT: minor units; PERCENT: basis points
	discount_amount		INTEGER NOT NULL DEFAULT 0,	-- resolved; NAV lineDiscountValue
	discount_description	TEXT,
	net			INTEGER NOT NULL,		-- round_half_up(unit_price*qty/1e6) - discount_amount
	vat_code		TEXT NOT NULL
				CHECK (vat_code IN ('STD27','RED18','RED05','AAM','TAM','EUFAD37','HO','ATK')),
	vat_rate_bp		INTEGER NOT NULL,
	vat			INTEGER NOT NULL DEFAULT 0,	-- INFORMATIONAL ONLY
	gross			INTEGER NOT NULL DEFAULT 0,	-- net + vat, informational
	-- The caller's free text on a line, kept apart from `description` so that `draft::resolve`
	-- overwriting a catalogue line's description cannot destroy it.
	note			TEXT,
	product			INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1)),	-- snapshot of the service's flag
	UNIQUE (invoice_id, line_no),
	CHECK (discount_kind IS NULL OR discount_value IS NOT NULL)
	-- No `discount_amount >= 0`: a STORNO line negates every monetary figure, discount
	-- included, and this constraint cannot reach the parent invoice to learn that it is
	-- one — it made discounted invoices impossible to cancel at all. The sign is checked
	-- where the untrusted value enters instead, in `routes::discount_of`.
);

-- The ON DELETE CASCADE from `invoices` therefore only ever fires for drafts, which is what
-- SWEEP_DRAFTS relies on. `insert_lines` and `replace_lines` are private to `src/invoice.rs`
-- and every caller holds a `status = 'DRAFT'` predicate in the same transaction before
-- reaching them; that is the guard, not a trigger.

-- The authoritative per-rate-group figures. Grouped by vat_code, not by rate: AAM and TAM
-- are both 0 bp but must be reported separately to NAV.
CREATE TABLE invoice_vat_groups (
	invoice_id	INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
	vat_code	TEXT NOT NULL
			CHECK (vat_code IN ('STD27','RED18','RED05','AAM','TAM','EUFAD37','HO','ATK')),
	vat_rate_bp	INTEGER NOT NULL,
	net		INTEGER NOT NULL,		-- SUM of the group's line nets
	vat		INTEGER NOT NULL,		-- round_half_up(net * vat_rate_bp / 10000)
	gross		INTEGER NOT NULL,		-- net + vat
	net_huf		INTEGER,
	vat_huf		INTEGER,			-- MANDATORY when currency <> 'HUF'
	gross_huf	INTEGER,
	PRIMARY KEY (invoice_id, vat_code)
) WITHOUT ROWID;

-- `vat_huf` is Áfa tv. 172. §, not a convenience: the passed-on VAT must appear in HUF on a
-- foreign-currency invoice. Nothing here can express that — a `CHECK` cannot reach the parent
-- row to learn the currency — so it is `issue::plan`'s, which resolves `huf_rate_e6` to
-- `Some(_)` for every non-HUF currency before `draft::price` fills `vat_huf` from it;
-- `storno::run` copies the trio instead of computing it and checks it explicitly.
--
-- Freezing them after issue is the caller's gate too: `replace_groups` is private to
-- `src/invoice.rs` and every caller holds `status = 'DRAFT'` in the same transaction.

-- The rendered PDF as immutable evidence: metadata over a blob in the seller's org, held as
-- `invoice:{invoice_id}`. `blob_id` has no ON DELETE: deleting the statutory copy's blob
-- (an erase, a stray delete) fails rather than silently dropping this row.
CREATE TABLE invoice_documents (
	invoice_id		INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
	kind			TEXT NOT NULL DEFAULT 'PDF' CHECK (kind IN ('PDF')),
	blob_id			INTEGER NOT NULL REFERENCES blobs(id),
	template_version	TEXT NOT NULL,		-- the Typst template that produced it
	rendered_at		INTEGER NOT NULL,
	PRIMARY KEY (invoice_id, kind)
) WITHOUT ROWID;

CREATE INDEX idx_invoice_documents_blob ON invoice_documents(blob_id);

-- One row per attempt to mail an issued invoice or storno to its buyer
-- (`mintworks_invoice::mail`). Its own `INVOICE_MAIL` job is queued in the same transaction.
CREATE TABLE invoice_emails (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'iml_<ULID>'
	org_id		INTEGER NOT NULL,
	invoice_id	INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
	kind		TEXT NOT NULL CHECK (kind IN ('INVOICE','STORNO')),
	status		TEXT NOT NULL CHECK (status IN ('QUEUED','SENT','FAILED','NO_EMAIL')),
	recipient	TEXT NOT NULL,			-- the To; '' on NO_EMAIL
	cc		TEXT NOT NULL DEFAULT '[]',	-- JSON array of the Cc addresses, as queued
	reason		TEXT CHECK (reason IN ('DAILY_LIMIT','PDF_TIMEOUT','SEND_FAILED')),
	at		INTEGER NOT NULL,		-- queued
	manual		INTEGER NOT NULL CHECK (manual IN (0,1))
);

CREATE INDEX idx_invoice_emails_invoice ON invoice_emails(org_id, invoice_id);
CREATE INDEX idx_invoice_emails_queued ON invoice_emails(at) WHERE status = 'QUEUED';
CREATE INDEX idx_invoice_emails_at ON invoice_emails(at);
"#;

/// mintworks-nav: `nav_batches`, one row per NAV request, with its archive in `nav_batch_xml`;
/// `nav_submissions`, one row per invoice per batch; and `nav_seller_holds`. Only `NavStore`
/// writes either `state`, and a job's retry lives on the `jobs` row. `index` is spelled `idx`
/// because INDEX is a SQLite keyword.
///
/// `nav_batch_xml` is split out because it is cold and large: inline, the `manageInvoice` envelope
/// left every metadata column of a batch behind an overflow chain.
pub(crate) const NAV: &str = r"
CREATE TABLE nav_batches (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'nvb_<ULID>': the NAV requestId
	seller_id	INTEGER NOT NULL REFERENCES sellers(id),
	op		TEXT NOT NULL CHECK (op IN ('CREATE','STORNO')),
	state		TEXT NOT NULL CHECK (state IN
			('CLAIMED','POSTING','IN_DOUBT','HELD','SENT','CLOSED')),
	transaction_id	TEXT,				-- NAV transactionId
	posted_at	INTEGER,			-- latest write-ahead; NULL = never sent
	error_code	TEXT,				-- request-level fault or marker
	error_msg	TEXT,
	fault_at	INTEGER,			-- when the fault was first seen
	created_at	INTEGER NOT NULL,
	closed_at	INTEGER
);

-- integrity: one transaction binds one batch, which is what stops two batches polling it
CREATE UNIQUE INDEX idx_nav_batch_transaction ON nav_batches(transaction_id)
	WHERE transaction_id IS NOT NULL;

-- the supervisor's page and the per-seller reads, which all skip the closed bulk
CREATE INDEX idx_nav_batch_state ON nav_batches(state, seller_id);

CREATE TABLE nav_batch_xml (
	batch_id	INTEGER NOT NULL PRIMARY KEY
			REFERENCES nav_batches(id) ON DELETE CASCADE,
	request_xml	TEXT,				-- archived for audit, `auth::redact`ed
	response_xml	TEXT				-- archived for audit, `auth::redact`ed
);

CREATE TABLE nav_submissions (
	id		INTEGER NOT NULL PRIMARY KEY,
	invoice_id	INTEGER NOT NULL REFERENCES invoices(id),
	op		TEXT NOT NULL CHECK (op IN ('CREATE','STORNO')),
	batch_id	INTEGER REFERENCES nav_batches(id),	-- NULL = CANCELLED, never in a batch
	idx		INTEGER,			-- wire <index>, written by `begin_post`
	state		TEXT NOT NULL CHECK (state IN
			('ACTIVE','HELD','ACCEPTED','REJECTED','FAILED','CANCELLED')),
	verdict		TEXT CHECK (verdict IN ('DONE','WARN','REJECTED','FAILED')),
	error_code	TEXT,				-- this invoice's own, never a batch fault
	error_msg	TEXT,
	electronic	INTEGER CHECK (electronic IN (0,1)),	-- invoiceAppearance filed
	adopt_checked_at INTEGER,			-- the comparison with NAV finished
	adopt_result	TEXT,				-- what it found: MATCH, DIFFERENT, NOT_FOUND, …
	adopt_detail	TEXT,				-- DIFFERENT: the field diff, as JSON
	created_at	INTEGER NOT NULL,
	done_at		INTEGER,
	-- This row is no longer the invoice's live filing. Never clears what NAV said.
	resolved_at	INTEGER
);

-- One live filing per (invoice_id, op); a resolved row leaves room for a refile. An upsert must
-- name the predicate (`ON CONFLICT(invoice_id, op) WHERE resolved_at IS NULL`) or the index is
-- not matched.
CREATE UNIQUE INDEX idx_nav_submission_live ON nav_submissions(invoice_id, op)
	WHERE resolved_at IS NULL;

-- `UNFILED`'s and `BATCH_CANDIDATES`' `NOT EXISTS` match any row, resolved or not, which the
-- partial index above cannot serve.
CREATE INDEX idx_nav_submission_invoice ON nav_submissions(invoice_id);

CREATE INDEX idx_nav_submission_batch ON nav_submissions(batch_id);

-- `adoptable` and `awaiting_operator`, which would otherwise scan every filing ever made
CREATE INDEX idx_nav_submission_state ON nav_submissions(state);

CREATE TABLE nav_seller_holds (
	seller_id	INTEGER NOT NULL PRIMARY KEY REFERENCES sellers(id) ON DELETE CASCADE,
	code		TEXT NOT NULL,
	message		TEXT NOT NULL,
	held_at		INTEGER NOT NULL
);
";

/// mintworks-billing: money received, and which invoice it settled.
///
/// `kind` deliberately carries no `CHECK`. The framework does not enumerate settlement sources,
/// so a consumer's credit system records a payment of its own kind and allocates it with no
/// schema change and no ledger table of its own.
pub(crate) const BILLING: &str = r"
CREATE TABLE payments (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'pay_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id),
	kind		TEXT NOT NULL,			-- OPEN: 'BARION'|'TRANSFER'|'MANUAL'|'CREDIT'|…
	provider	TEXT,				-- PaymentProvider::id() when gateway-backed
	provider_ref	TEXT,				-- the gateway's payment id
	redirect_url	TEXT,				-- where to send the browser; kept so a retry can resume
	expires_at	INTEGER,			-- when the gateway must have given up; NULL for a manual entry
	request_id	TEXT,				-- our idempotency key, unique per org
	status		TEXT NOT NULL DEFAULT 'PENDING'
			CHECK (status IN ('PENDING','AWAITING_USER','RESERVED','AUTHORIZED',
			                  'SUCCEEDED','PARTIALLY_SUCCEEDED','FAILED','CANCELED',
			                  'EXPIRED','REFUNDED')),
	amount		INTEGER NOT NULL,		-- Money, minor units of `currencies`
	currency	TEXT NOT NULL REFERENCES currencies(code),
	refunded_amount	INTEGER NOT NULL DEFAULT 0,
	received_at	INTEGER,
	ext_ref		TEXT,				-- bank reference / remittance note, for matching
	note		TEXT,
	created_by	INTEGER,			-- accounts.id for MANUAL entries; no FK
	created_at	INTEGER NOT NULL,
	updated_at	INTEGER NOT NULL,
	CHECK (refunded_amount >= 0 AND refunded_amount <= amount)
);

CREATE INDEX idx_payment_org    ON payments(org_id, id DESC);

-- Per org, not global, for the reason `invoices` gives: a globally unique `request_id` let
-- one org squat another's natural idempotency keys. NULLs stay distinct in SQLite.
CREATE UNIQUE INDEX idx_payment_request_id ON payments(org_id, request_id);
CREATE INDEX idx_payment_ext    ON payments(ext_ref) WHERE ext_ref IS NOT NULL;

-- Unique: a replayed or duplicated callback then finds the one row, which `BillingStore`'s
-- guarded transitions refuse to settle a second time.
CREATE UNIQUE INDEX idx_payment_provider_ref
	ON payments(provider, provider_ref) WHERE provider_ref IS NOT NULL;

-- Partial payment, overpayment and one transfer settling two invoices all fall out of this
-- table with no special case. `invoices.paid_amount` is a cache of `SUM(amount)` over it,
-- written in the same transaction as the allocation so aging and dunning do not aggregate on
-- every scan.
CREATE TABLE payment_allocations (
	payment_id	INTEGER NOT NULL REFERENCES payments(id) ON DELETE CASCADE,
	invoice_id	INTEGER NOT NULL REFERENCES invoices(id),
	amount		INTEGER NOT NULL,		-- invoice-currency minor units; negative reverses
	allocated_at	INTEGER NOT NULL,
	allocated_by	INTEGER,			-- accounts.id for manual allocation; no FK
	PRIMARY KEY (payment_id, invoice_id)
) WITHOUT ROWID;

CREATE INDEX idx_payment_allocation_invoice ON payment_allocations(invoice_id);
";

/// `mintworks-spend`'s ledger — one append-only row per paid call (LLM, search, fetch, any API) —
/// and the per-subject budgets it is checked against. Created in every build, `ai` or not.
const SPEND: &str = r"
CREATE TABLE spend_ledger (
	id		INTEGER NOT NULL PRIMARY KEY,
	at		INTEGER NOT NULL,
	ref_uid		TEXT,				-- opaque caller reference, e.g. an agent run uid
	account_id	INTEGER,			-- no FK: the ledger outlives the account
	org_id		INTEGER,			-- no FK: same reason
	subject		TEXT,				-- opaque budget key, e.g. 'project:prj_…'
	step		TEXT NOT NULL,
	kind		TEXT NOT NULL CHECK (kind <> ''),	-- the caller's tag: 'llm', 'search', 'api', …
	provider	TEXT NOT NULL,
	model		TEXT,
	units_in	INTEGER NOT NULL,
	units_out	INTEGER NOT NULL,
	cost_micro_eur	INTEGER NOT NULL,
	retry		INTEGER NOT NULL CHECK (retry IN (0,1))
);

CREATE INDEX idx_spend_ledger_at      ON spend_ledger(at, cost_micro_eur);
CREATE INDEX idx_spend_ledger_subject ON spend_ledger(subject, at) WHERE subject IS NOT NULL;

CREATE TABLE spend_budgets (
	subject			TEXT NOT NULL PRIMARY KEY,
	budget_micro_eur	INTEGER NOT NULL CHECK (budget_micro_eur >= 0),
	updated_at		INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE spend_budget_windows (
	subject			TEXT NOT NULL,
	window_secs		INTEGER,		-- a rolling window; NULL for a calendar one
	calendar		TEXT,			-- 'day' | 'week' | 'month' in spend.calendar_tz
	cap_micro_eur		INTEGER NOT NULL CHECK (cap_micro_eur >= 0),
	updated_at		INTEGER NOT NULL,
	CHECK ((window_secs IS NOT NULL AND window_secs > 0 AND calendar IS NULL)
		OR (window_secs IS NULL AND calendar IS NOT NULL AND calendar IN ('day','week','month')))
);
CREATE UNIQUE INDEX idx_spend_budget_windows_window
	ON spend_budget_windows(subject, COALESCE(window_secs, 0), COALESCE(calendar, ''));
";

/// `mintworks-agent`'s runs and the events each streamed; threads live in the app DB. Created in
/// every build, `ai` or not, as for [`SPEND`].
const AGENT: &str = r"
CREATE TABLE agent_runs (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,
	thread_uid	TEXT NOT NULL,			-- agent_threads.uid, in the app DB
	org_id		INTEGER NOT NULL,		-- no FK: the run record outlives the org, as spend_ledger does
	account_id	INTEGER,			-- no FK; NULL once the account is erased
	role		TEXT NOT NULL,
	spec		TEXT NOT NULL,			-- JSON
	status		TEXT NOT NULL CHECK (status IN
			('queued','running','done','error','cancelled','interrupted')),
	error		TEXT,
	created_at	INTEGER NOT NULL,
	started_at	INTEGER,
	finished_at	INTEGER,
	heartbeat_at	INTEGER			-- the owning pool's lease; the stale sweep reads it
);

-- D2, one live run per thread: integrity, not performance.
CREATE UNIQUE INDEX idx_agent_runs_live ON agent_runs(thread_uid) WHERE status IN ('queued','running');
CREATE INDEX idx_agent_runs_account ON agent_runs(account_id) WHERE account_id IS NOT NULL;

CREATE TABLE agent_run_events (
	run_id		INTEGER NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
	seq		INTEGER NOT NULL,
	kind		TEXT NOT NULL CHECK (kind IN
			('queued','delta','tool_call','tool_result','message','done','error')),
	payload		TEXT NOT NULL,
	at		INTEGER NOT NULL,
	PRIMARY KEY (run_id, seq)
) WITHOUT ROWID;
";

/// `mintworks-search`'s fetched pages, shared across orgs, and its search-result cache. Created in
/// every build, `ai` or not, as for [`SPEND`].
const SEARCH: &str = r"
CREATE TABLE sources (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,
	url		TEXT NOT NULL,
	title		TEXT NOT NULL,
	fetched_at	INTEGER NOT NULL,
	sha256		TEXT NOT NULL,			-- hex, of text
	text		TEXT NOT NULL
);

CREATE INDEX idx_sources_url ON sources(url, fetched_at);

CREATE TABLE search_cache (
	provider	TEXT NOT NULL,
	query		TEXT NOT NULL,
	lang		TEXT NOT NULL,			-- '' when absent, so it takes part in the key
	market		TEXT NOT NULL,			-- same
	results		TEXT NOT NULL,			-- JSON
	fetched_at	INTEGER NOT NULL,
	PRIMARY KEY (provider, query, lang, market)
) WITHOUT ROWID;
";

/// `mintworks-pdf`'s app documents, erasable with their org; the PDF is a blob held under
/// `document:<uid>`, and deleting the blob deletes the document.
const DOCUMENTS: &str = r"
CREATE TABLE documents (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,			-- 'doc_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	template	TEXT NOT NULL,
	job_key		TEXT NOT NULL,			-- the RENDER_DOC dedup_key
	blob_id		INTEGER REFERENCES blobs(id) ON DELETE CASCADE,	-- NULL until rendered
	created_at	INTEGER NOT NULL
);

CREATE INDEX idx_documents_blob ON documents(blob_id);
";

/// `mintworks-core`'s content-addressed uploads and their holders. The file under `blobs/` goes
/// only once no row names its sha, since two uploads of the same bytes share it.
const BLOBS: &str = r"
CREATE TABLE blobs (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,			-- 'blb_<ULID>'
	org_id		INTEGER REFERENCES orgs(id) ON DELETE CASCADE,	-- NULL once adopted by `owner_ref`
	sha256		TEXT NOT NULL,			-- also its location under blobs/
	mime		TEXT NOT NULL,
	size		INTEGER NOT NULL,
	name		TEXT,
	created_by	INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
	created_at	INTEGER NOT NULL,
	unref_at	INTEGER,			-- NULL while a blob_refs row holds it
	owner_ref	TEXT,				-- a holder ref; outside every org
	CHECK ((org_id IS NULL) <> (owner_ref IS NULL))
);

CREATE INDEX idx_blobs_sha ON blobs(sha256);
CREATE INDEX idx_blobs_unref ON blobs(unref_at) WHERE unref_at IS NOT NULL;

CREATE TABLE blob_refs (
	blob_id		INTEGER NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
	ref		TEXT NOT NULL,
	created_at	INTEGER NOT NULL,
	claimed_by	INTEGER REFERENCES accounts(id) ON DELETE SET NULL,	-- gates a non-admin release
	PRIMARY KEY (blob_id, ref)
);

-- `blob_release_holder_except` finds a holder's refs across blobs.
CREATE INDEX idx_blob_refs_ref ON blob_refs(ref);
";

/// `mintworks-core`'s bounded, evictable cache: global entries (`org_id` NULL) and per-org ones,
/// which go with their org. The file under `cache/` is named by its sha and goes only once no
/// entry names it. The upgrade block runs this same text.
pub(crate) const CACHE: &str = r"
CREATE TABLE cache_entries (
	id		INTEGER NOT NULL PRIMARY KEY,
	org_id		INTEGER REFERENCES orgs(id) ON DELETE CASCADE,	-- NULL: deployment-wide
	key		TEXT NOT NULL,
	sha256		TEXT NOT NULL,			-- also its location under cache/
	mime		TEXT NOT NULL,
	size		INTEGER NOT NULL,
	created_at	INTEGER NOT NULL,
	last_used_at	INTEGER NOT NULL,
	expires_at	INTEGER				-- NULL: never expires
);

-- NULL org counts as one value, so a global key is unique too.
CREATE UNIQUE INDEX idx_cache_entries_key ON cache_entries(COALESCE(org_id, 0), key);
CREATE INDEX idx_cache_entries_sha ON cache_entries(sha256);
CREATE INDEX idx_cache_entries_used ON cache_entries(last_used_at);
";

/// `mintworks-entitle`'s grants, the usage ledger drawn from them and seat assignments.
const ENTITLE: &str = r"
CREATE TABLE grants (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,			-- 'grt_<ULID>'
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	key		TEXT NOT NULL,
	amount		INTEGER NOT NULL CHECK (amount >= 0),
	valid_from	INTEGER NOT NULL,
	valid_until	INTEGER,				-- NULL = forever
	source		TEXT NOT NULL
			CHECK (source IN ('SUBSCRIPTION', 'PURCHASE', 'REWARD', 'MANUAL', 'TRIAL')),
	source_ref	TEXT,					-- NULL is never deduplicated
	created_at	INTEGER NOT NULL,
	UNIQUE (org_id, key, source, source_ref)
);

CREATE INDEX idx_grants_active ON grants(org_id, key, valid_until);

-- One row per grant a debit drew from, numbered by `seq`; the unique index is what makes a
-- retried (org, idem_key) debit once. An overdraw with no active grant draws on a zero
-- `MANUAL`/`overdraft` grant; `grant_id` NULL only once its grant is deleted.
CREATE TABLE usage (
	id		INTEGER NOT NULL PRIMARY KEY,
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	key		TEXT NOT NULL,
	grant_id	INTEGER REFERENCES grants(id) ON DELETE CASCADE,
	amount		INTEGER NOT NULL,
	at		INTEGER NOT NULL,
	idem_key	TEXT NOT NULL,
	seq		INTEGER NOT NULL,
	account_id	INTEGER,				-- no FK: the ledger outlives the account
	UNIQUE (org_id, idem_key, seq)
);

CREATE INDEX idx_usage_grant ON usage(grant_id);

-- One active row per (org, key, account), counted against the key's limit.
CREATE TABLE seat_assignments (
	id		INTEGER NOT NULL PRIMARY KEY,
	org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
	key		TEXT NOT NULL,				-- a declared `Limit` entitlement
	account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
	assigned_at	INTEGER NOT NULL,
	released_at	INTEGER					-- NULL = active; erase releases, never deletes
);

CREATE UNIQUE INDEX idx_seat_active ON seat_assignments(org_id, key, account_id)
	WHERE released_at IS NULL;
CREATE INDEX idx_seat_account ON seat_assignments(account_id) WHERE released_at IS NULL;
";

/// `mintworks-plans`' offer catalogue, subscriptions and the invoices they caused.
const PLANS: &str = r"
CREATE TABLE offers (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,			-- 'ofr_<ULID>'
	seller_org_id	INTEGER NOT NULL REFERENCES orgs(id),
	code		TEXT NOT NULL,
	name		TEXT NOT NULL,
	kind		TEXT NOT NULL CHECK (kind IN ('ONE_TIME', 'RECURRING')),
	service_id	INTEGER NOT NULL REFERENCES services(id),
	family		TEXT,					-- tiers: one live sub per (org, family)
	rank		INTEGER NOT NULL DEFAULT 0,
	interval	TEXT CHECK (interval IN ('MONTH', 'YEAR')),
	interval_count	INTEGER CHECK (interval_count > 0),
	validity_days	INTEGER CHECK (validity_days > 0),	-- ONE_TIME; NULL = forever
	trial_days	INTEGER NOT NULL DEFAULT 0 CHECK (trial_days >= 0),
	active		INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
	created_at	INTEGER NOT NULL,
	updated_at	INTEGER NOT NULL,
	UNIQUE (seller_org_id, code),
	CHECK ((kind = 'RECURRING') = (interval IS NOT NULL AND interval_count IS NOT NULL))
);

CREATE TABLE offer_prices (
	offer_id	INTEGER NOT NULL REFERENCES offers(id) ON DELETE CASCADE,
	currency	TEXT NOT NULL REFERENCES currencies(code),
	amount		INTEGER NOT NULL CHECK (amount >= 0),	-- minor units
	PRIMARY KEY (offer_id, currency)
) WITHOUT ROWID;

CREATE TABLE offer_entitlements (
	offer_id	INTEGER NOT NULL REFERENCES offers(id) ON DELETE CASCADE,
	key		TEXT NOT NULL,
	amount		INTEGER NOT NULL CHECK (amount >= 0),
	per_seat	INTEGER NOT NULL DEFAULT 0 CHECK (per_seat IN (0, 1)),
	PRIMARY KEY (offer_id, key)
) WITHOUT ROWID;

CREATE TABLE subscriptions (
	id			INTEGER NOT NULL PRIMARY KEY,
	uid			TEXT NOT NULL UNIQUE,		-- 'sub_<ULID>'
	org_id			INTEGER NOT NULL REFERENCES orgs(id),
	offer_id		INTEGER NOT NULL REFERENCES offers(id),
	family			TEXT,
	qty			INTEGER NOT NULL DEFAULT 1 CHECK (qty > 0),
	status			TEXT NOT NULL
				CHECK (status IN ('TRIALING', 'ACTIVE', 'PAST_DUE', 'SUSPENDED', 'CANCELED')),
	currency		TEXT NOT NULL REFERENCES currencies(code),
	price			INTEGER NOT NULL CHECK (price >= 0),	-- per seat per period, grandfathered
	period_start		INTEGER NOT NULL,
	period_end		INTEGER NOT NULL,
	cancel_at_period_end	INTEGER NOT NULL DEFAULT 0 CHECK (cancel_at_period_end IN (0, 1)),
	next_offer_id		INTEGER REFERENCES offers(id),
	next_qty		INTEGER CHECK (next_qty > 0),
	pay_method		TEXT NOT NULL CHECK (pay_method IN ('CARD', 'TRANSFER')),
	provider		TEXT,
	recurrence_ref		TEXT,				-- gateway reference, not a credential
	coupon_ref_id		INTEGER REFERENCES refs(id),
	coupon_periods_left	INTEGER,
	created_at		INTEGER NOT NULL,
	updated_at		INTEGER NOT NULL,
	billing_anchor		INTEGER NOT NULL DEFAULT 0	-- first paid period start; renewals step from it
);

-- Integrity, not a lookup aid: one live subscription per (org, family).
CREATE UNIQUE INDEX idx_sub_family_live ON subscriptions(org_id, family)
	WHERE family IS NOT NULL AND status <> 'CANCELED';
CREATE INDEX idx_sub_org ON subscriptions(org_id);
CREATE INDEX idx_sub_due ON subscriptions(period_end)
	WHERE status IN ('TRIALING', 'ACTIVE', 'PAST_DUE');

-- Why an invoice exists. CASCADE: a deleted or swept draft takes its link with it.
CREATE TABLE plan_invoices (
	invoice_id	INTEGER NOT NULL PRIMARY KEY REFERENCES invoices(id) ON DELETE CASCADE,
	subscription_id	INTEGER REFERENCES subscriptions(id),
	offer_id	INTEGER NOT NULL REFERENCES offers(id),
	kind		TEXT NOT NULL CHECK (kind IN ('PURCHASE', 'SUBSCRIBE', 'RENEWAL', 'UPGRADE')),
	qty		INTEGER NOT NULL CHECK (qty > 0),
	period_start	INTEGER,
	period_end	INTEGER,
	coupon_ref_id	INTEGER REFERENCES refs(id),
	prev_offer_id	INTEGER REFERENCES offers(id),	-- UPGRADE: the tier it replaced
	prev_qty	INTEGER,
	CHECK ((kind = 'PURCHASE') = (subscription_id IS NULL))
);

CREATE INDEX idx_plan_invoices_sub ON plan_invoices(subscription_id, period_start);
";

// vim: ts=4
