// SPDX-License-Identifier: MPL-2.0
//! Everything `mintworks-core` persists, as one trait the store adapter implements.
//!
//! `mintworks-core` runs no SQL and holds no pool: [`crate::AppState`] carries an
//! `Arc<dyn CoreStore>` and every framework read or write goes through it. Domain types
//! cross this boundary — `Timestamp`, `i64`, `String`, `Vec<u8>` and the plain structs
//! below — never database types.
//!
//! Unlike the feature crates' stores, this one is a dedicated `AppState` field rather than
//! an `Extensions` entry: the auth middleware runs on every request and cannot fall back on
//! a runtime `Error::internal` for a store the consumer forgot to register.
//!
//! The `accounts`, `orgs` and `memberships` reads live here — not in `mintworks-auth` — because
//! `mintworks-invoice` and `mintworks-nav` call [`crate::auth_mw::require_operator`], and moving
//! the middleware would force a `mintworks-invoice -> mintworks-auth` edge. The adapter already
//! depends on both crates and can implement all three.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::ClResult;
use crate::ids::{AccountId, ApiKeyId, BlobId};
use crate::job::{Job, JobOrigin};
use crate::types::Timestamp;

/// One `audit_logs` row, exactly the columns the insert binds. `at` is stamped by
/// [`crate::audit::log`] so the caller's clock is the one recorded.
#[derive(Clone, Debug)]
pub struct AuditEntry {
	pub at: Timestamp,
	pub account_id: Option<i64>,
	pub org_id: Option<i64>,
	pub ip: Option<String>,
	pub entity: String,
	pub entity_id: Option<String>,
	pub action: String,
	/// The JSON detail, already serialized.
	pub detail: Option<String>,
	pub request_id: Option<String>,
}

/// What the bearer-token path reads off `accounts`. `status` is the raw column value:
/// `auth_mw` owns the `PENDING`/`SUSPENDED`/anonymized mapping.
#[derive(Clone, Debug)]
pub struct TokenAccount {
	pub id: i64,
	pub token_epoch: i64,
	/// An accepted `ADMIN`-or-`OWNER` membership on the root org, which is what an operator
	/// now is. Derived by the adapter's join, not a column — `accounts.is_operator` is gone.
	pub is_root_admin: bool,
	pub status: String,
}

/// One `api_keys` row — the key **plus** the account, org and membership columns every read
/// carries.
///
/// In `mintworks-core` rather than `mintworks-auth` because the per-request bearer path verifies
/// keys here and must not grow a `mintworks-core -> mintworks-auth` edge. The caller's account, org
/// and membership travel with every read for the same reason `token_epoch` does: a removed
/// membership or a suspended account has to kill a key on the next request, not wait out the
/// token that named it.
#[derive(Clone, Debug)]
pub struct ApiKey {
	pub id: i64,
	pub uid: ApiKeyId,
	pub org_id: i64,
	pub account_id: i64,
	pub name: String,
	pub prefix: String,
	/// The stored hash of the full key. SHA-256 hex, not a password hash — the key is 256 bits
	/// of server-generated randomness, so there is no low-entropy secret to stretch.
	pub key_hash: String,
	/// The `scopes` column as written: a JSON array of `<bundle>:<read|write>` strings.
	pub scopes: String,
	pub created_at: Timestamp,
	pub last_used_at: Option<Timestamp>,
	pub expires_at: Option<Timestamp>,
	pub revoked_at: Option<Timestamp>,
	/// `accounts.status`, the raw column value.
	pub account_status: String,
	/// `orgs.status`, the raw column value.
	pub org_status: String,
	/// An **accepted** membership on the key's org **or any ancestor of it** links the key's
	/// account to it, at the read.
	pub member: bool,
}

impl ApiKey {
	/// Whether the key may act at `now`: unrevoked, unexpired, its account and org `ACTIVE`, and
	/// its account still a member.
	#[must_use]
	pub fn usable(&self, now: Timestamp) -> bool {
		self.revoked_at.is_none()
			&& self.expires_at.is_none_or(|at| at > now)
			&& self.account_status == "ACTIVE"
			&& self.org_status == "ACTIVE"
			&& self.member
	}
}

/// API key input; the plaintext key never reaches the store.
#[derive(Clone, Debug)]
pub struct NewApiKey {
	pub org_id: i64,
	pub account_id: i64,
	pub name: String,
	pub prefix: String,
	pub key_hash: String,
	pub scopes: String,
	pub expires_at: Option<Timestamp>,
}

/// `memberships.role`, and the effective role after the ancestor walk. Re-read from the
/// database on privileged routes rather than trusted from the access token.
///
/// In `mintworks-core` rather than `mintworks-auth` because [`CoreStore::org_membership_role`]
/// returns it on every authenticated request; `mintworks-auth` re-exports it as
/// `mintworks_auth::store::Role`. The `Ord` derive follows declaration order and is what `min:
/// Role` comparisons rely on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Role {
	Member,
	Admin,
	Owner,
}

crate::str_enum!(Role { Member => "MEMBER", Admin => "ADMIN", Owner => "OWNER" });

/// One candidate of [`CoreStore::setting_rows_chain`]. `depth` is the org's distance from the
/// queried org along `parent_id`, `None` for a row at `org_id = 0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingChainRow {
	pub org_id: i64,
	pub account_id: i64,
	pub depth: Option<i64>,
	pub value: String,
}

/// One `blobs` row. `unref_at` is set while no `blob_refs` row holds the blob — from the
/// upload until the first claim, and again from the last release — and is what the sweep ages.
/// Exactly one of `org_id` and `owner_ref` is set: an upload is org-owned, and
/// [`CoreStore::blob_adopt`] moves it to a holder ref, outside every org.
#[derive(Clone, Debug)]
pub struct Blob {
	pub id: i64,
	pub uid: BlobId,
	pub org_id: Option<i64>,
	/// The holder ref that adopted the blob; `None` while it is org-owned.
	pub owner_ref: Option<String>,
	pub sha256: String,
	pub mime: String,
	pub size: i64,
	pub name: Option<String>,
	pub created_by: Option<i64>,
	pub created_at: Timestamp,
	pub unref_at: Option<Timestamp>,
}

/// One `cache_entries` row. `org_id` is `None` for a deployment-wide entry. `(org_id, key)` is
/// unique, NULL counting as one org. The file under `cache/` is named by `sha256` and shared by
/// every entry with the same bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheEntry {
	pub id: i64,
	pub org_id: Option<i64>,
	pub key: String,
	pub sha256: String,
	pub mime: String,
	pub size: i64,
	pub created_at: Timestamp,
	pub last_used_at: Timestamp,
	/// An entry at or past this reads as a miss and is swept.
	pub expires_at: Option<Timestamp>,
}

/// One `(kind, status)` group of the `jobs` table, for `GET /metrics`. Aggregates only: no
/// org, payload or error text, so the scrape cannot leak org data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobCount {
	pub kind: String,
	pub status: String,
	pub n: i64,
	/// The earliest `run_at` among the group's rows when `status` is `PENDING`, else `None`.
	/// `run_at`, not `created_at`: a periodic kind enqueued at the end of its last run is not a
	/// backlog until it falls due.
	pub oldest_pending_at: Option<Timestamp>,
}

#[async_trait]
pub trait CoreStore: Send + Sync + 'static {
	// ---- settings ------------------------------------------------------------------

	/// The `settings` row at exactly `(org_id, account_id)`, or `None` when there is none. `0`
	/// means "no org" / "no account", so `(0, 0)` is the global level. No environment, registry
	/// default or chain fallback — [`crate::settings::Settings`] owns that.
	async fn setting_get(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
	) -> ClResult<Option<String>>;

	/// Upsert on `(org_id, account_id, key)`; `raw` arrives validated and trimmed.
	async fn setting_set(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
		raw: &str,
		updated_by: Option<i64>,
	) -> ClResult<()>;

	/// Removes the row at exactly `(org_id, account_id, key)`; no row is not an error.
	async fn setting_delete(&self, org_id: i64, account_id: i64, key: &str) -> ClResult<()>;

	/// Every row for `key` a resolution from `(org_id, account_id)` may use, in **one** query:
	/// the rows at `org_id` and at each of its ancestors whose `account_id` is `0` or the given
	/// one, tagged with that org's distance from `org_id` (`depth: Some(0)` is `org_id` itself),
	/// plus the `(0, 0)` and `(0, account_id)` rows with `depth: None`. Unordered —
	/// [`crate::settings::Settings::get_for`] picks. The walk ignores org status (a suspended
	/// ancestor still configures its subtree) and is bounded at the adapter's org depth cap.
	async fn setting_rows_chain(
		&self,
		org_id: i64,
		account_id: i64,
		key: &str,
	) -> ClResult<Vec<SettingChainRow>>;

	// ---- secrets -------------------------------------------------------------------

	/// `(nonce, ciphertext)` at `org_id` (0 = the global level), or `None` when the secret has
	/// never been set there. Exact match only — no fallback to org 0 or to an ancestor. Encryption
	/// stays in [`crate::secrets::SecretStore`]; only the blobs cross.
	async fn secret_get(&self, org_id: i64, key: &str) -> ClResult<Option<(Vec<u8>, Vec<u8>)>>;

	/// Upsert on `(org_id, key)`, replacing any earlier value.
	async fn secret_set(
		&self,
		org_id: i64,
		key: &str,
		nonce: &[u8],
		ciphertext: &[u8],
		updated_by: Option<i64>,
	) -> ClResult<()>;

	/// Insert at org 0 only when the key is free; a collision is a no-op, never an error.
	///
	/// Not expressible as `secret_get` + `secret_set`: `SecretStore::get_or_create` relies on
	/// the loser of a race leaving the winner's value in place, and a read-then-write would
	/// let two workers both mint `auth.jwt_key` — the loser having already signed sessions
	/// with a key that is now gone.
	async fn secret_put_if_absent(
		&self,
		key: &str,
		nonce: &[u8],
		ciphertext: &[u8],
	) -> ClResult<()>;

	/// When the secret at `org_id` last changed, or `None` when it is unset. Never the value.
	async fn secret_updated_at(&self, org_id: i64, key: &str) -> ClResult<Option<Timestamp>>;

	// ---- audit ---------------------------------------------------------------------

	/// Append one row, joining the transaction the calling **handle** is bound to, so a rollback
	/// takes it with it; unbound, it writes immediately. This is the method for a record of a
	/// mutation that succeeded — undoing the operation makes the row wrong, not informative.
	///
	/// **Call it on the handle the caller is inside.** A *pooled* handle used within a transaction
	/// goes to the pool for the connection that transaction holds and blocks until
	/// `acquire_timeout` — 30 seconds, then a swallowed `Error::Unavailable` and a missing row.
	/// `app.store` is pooled.
	///
	/// Append-only is a property of the trait's shape, not of a database trigger.
	async fn audit_log(&self, entry: &AuditEntry) -> ClResult<()>;

	/// Append one row **outside every transaction the caller holds**: it must be written whether
	/// that transaction commits or rolls back. This is the method for evidence of something that
	/// happened on a path that fails, where the rollback ending the caller would take the only
	/// record with it.
	///
	/// SQLite has one writer connection, so the adapter buffers the row on the bound handle until
	/// the transaction ends; an engine with a second writer connection writes it immediately.
	///
	/// **Call it on the handle the caller is inside.** A *pooled* handle used within a transaction
	/// cannot buffer — it goes to the pool for the connection the transaction holds and blocks
	/// there until `acquire_timeout`. `app.store` is pooled.
	///
	/// The guarantee degrades in one case: a transaction dropped with no runtime left to send
	/// the insert to cannot write anything, and the buffered rows survive only as `error!` log
	/// lines carrying the whole entry.
	async fn audit_detached(&self, entry: &AuditEntry) -> ClResult<()>;

	// ---- jobs ----------------------------------------------------------------------

	/// Queue a job. The new row's id, or `None` when `dedup_key` is already taken — a
	/// collision is a no-op. A `None` key means no deduplication at all. `origin` is stored
	/// as `confined_org_id`/`on_behalf_of`/`via_key_id` and handed back on [`Job::origin`] by `job_claim`.
	async fn job_enqueue(
		&self,
		kind: &str,
		payload: &str,
		dedup_key: Option<&str>,
		run_at: Timestamp,
		origin: Option<&JobOrigin>,
	) -> ClResult<Option<i64>>;

	/// Whether an unconfined job of this kind is still able to run (`PENDING` or `RUNNING`).
	/// `besides` excludes one row — the reschedule path asks while its own job is still `RUNNING`.
	/// A confined row never counts: it does not carry a periodic or `seed_next` chain.
	async fn job_has_live(&self, kind: &str, besides: Option<i64>) -> ClResult<bool>;

	/// Enqueue `kind` at `run_at` only if no unconfined `PENDING` or `RUNNING` row of that kind
	/// exists; a confined row of the kind cannot block the seed.
	/// `Some(id)` when it was inserted, `None` when a live row already held the chain.
	///
	/// One statement, not [`Self::job_has_live`] + [`Self::job_enqueue`]: two processes booting
	/// a rolling deploy both passed the read and both seeded, and the chain doubled permanently.
	async fn job_seed_periodic(&self, kind: &str, run_at: Timestamp) -> ClResult<Option<i64>>;

	/// `(dedup_key, status)` for the keys that are taken, in no particular order, a free key
	/// simply being absent. `dedup_key` is unique, so a key yields one row or none.
	///
	/// What a rejected [`CoreStore::job_enqueue`] cannot say: a key is spent by a `DONE` or
	/// `FAILED` row as much as it is held by a live one, and only the first of those needs a
	/// person. `mintworks_nav`'s `NAV_SWEEP` tests a page of batches' owner jobs with it. `keys`
	/// is unbounded: the store chunks the `IN (…)` list itself.
	async fn job_statuses_by_keys(&self, keys: &[String]) -> ClResult<Vec<(String, String)>>;

	/// The `status` of one row, or `None` when the id is unknown.
	///
	/// Read only on a terminal write that matched zero rows, to tell "the row left `RUNNING`
	/// under me" from "my previous attempt already landed": [`crate::job::thrice`] retries the
	/// whole write, so a committed [`Self::job_fail`] whose answer was lost looks identical in
	/// the row count alone — and mistaking one for the other minted a second live row for a
	/// periodic chain, permanently.
	async fn job_status(&self, id: i64) -> ClResult<Option<String>>;

	/// Record a handler's output on its own row (`mintworks_pdf`'s document sha256). Written before
	/// the handler returns `Ok`; a retry overwrites it.
	async fn job_set_result(&self, id: i64, result: &str) -> ClResult<()>;

	/// `(status, result)` of the row holding `dedup_key`, or `None` when the key is free. A keyed
	/// row is never swept, so a result stays readable by the key its enqueuer chose.
	async fn job_result_by_key(
		&self,
		dedup_key: &str,
	) -> ClResult<Option<(String, Option<String>)>>;

	/// Claim at most one due job, incrementing `attempts`. Must hand a row to exactly one
	/// caller.
	async fn job_claim(&self, now: Timestamp) -> ClResult<Option<Job>>;

	/// Mark `DONE` and blank the payload — it carries activation and reset links that a
	/// `DONE` row has no further use for. `dedup_key` is untouched.
	///
	/// Only a `RUNNING` row is touched, and the count of rows changed comes back: `0` means
	/// the row left `RUNNING` while the handler was still in flight (a lease reclaim handed it
	/// on), and the caller must leave it as it stands rather than overwrite it.
	async fn job_complete(&self, id: i64, now: Timestamp) -> ClResult<u64>;

	/// Back to `PENDING` at `run_at` with **no failure recorded**: `last_error` and `err_code`
	/// are cleared, so the row does not answer [`Self::job_retrying_kinds`] and does not feed
	/// `A-JOB-STALE`. `attempts` is left alone — a deferral is still an execution.
	///
	/// `RUNNING`-guarded and row-counted like [`Self::job_complete`]: `0` means the row left
	/// `RUNNING` while the handler ran, and it must stay as it stands.
	async fn job_defer(&self, id: i64, run_at: Timestamp) -> ClResult<u64>;

	/// Pull the `PENDING` rows keyed by any of `dedup_keys` forward to `now`, for a deferral
	/// whose reason just went away. A row already due, running or finished is left alone.
	/// Returns how many moved.
	async fn job_wake(&self, dedup_keys: &[String], now: Timestamp) -> ClResult<u64>;

	/// Back to `PENDING` at `run_at`, recording `err` and the stable `errCode` behind it
	/// (`None` when no `Error` stands behind the failure). The backoff is computed by the
	/// caller.
	///
	/// `RUNNING`-guarded and counted like [`CoreStore::job_complete`]: `0` rows means the job
	/// left `RUNNING` under the handler, and it must not be rescheduled.
	async fn job_fail(
		&self,
		id: i64,
		run_at: Timestamp,
		err: &str,
		err_code: Option<&str>,
	) -> ClResult<u64>;

	/// Terminal failure: `FAILED`, recording `err` and its `errCode`. **`dedup_key` is kept** —
	/// it is a permanent idempotency record, so "an invoice is never reported to NAV twice"
	/// holds across a terminal failure too; re-running such a job means resetting that row
	/// ([`Self::job_revive`]).
	///
	/// `RUNNING`-guarded and counted like [`Self::job_complete`] and [`Self::job_fail`], and for
	/// the same reason: without the guard this overwrote the `last_error` and `err_code` already
	/// on a row that left `RUNNING`, and the `A-JOB-FAILED` alert then reported the wrong cause.
	/// `0` rows means exactly that happened, and the caller must leave the row as it stands.
	async fn job_terminate(
		&self,
		id: i64,
		now: Timestamp,
		err: &str,
		err_code: Option<&str>,
	) -> ClResult<u64>;

	/// Move the unconfined `FAILED` or `DONE` row of `kind` holding `dedup_key` back to `PENDING`
	/// at `run_at`, with `payload` rewritten and its attempt count and recorded failure cleared.
	/// Returns how many rows moved; a live, confined or other-kind row is left alone — a request
	/// body may choose the key, and reviving such a row would run it unconfined.
	///
	/// This overrides the once-only record a `dedup_key` otherwise is, so **the caller must have
	/// proved from durable state that the run is needed**. [`crate::job::ensure`] is the way in.
	/// Do not reach for this to "retry a job".
	///
	/// `payload` is re-supplied because `job_complete` blanks it.
	async fn job_revive(
		&self,
		dedup_key: &str,
		kind: &str,
		payload: &str,
		run_at: Timestamp,
	) -> ClResult<u64>;

	/// Whether the unconfined row of `kind` holding `dedup_key` is `PENDING` or `RUNNING`: the
	/// twin of [`Self::job_revive`]'s filter, so [`crate::job::ensure`] never reads another
	/// kind's or a confined row as its own live run.
	async fn job_key_live(&self, dedup_key: &str, kind: &str) -> ClResult<bool>;

	/// Put every `RUNNING` row claimed before `before` back to `PENDING`, except those of
	/// `skip_kinds`; returns how many. Runs at boot with nothing skipped, then from
	/// [`crate::job::Runner::reclaim_loop`] beside live workers.
	///
	/// The cutoff is the lease: without it a second process starting during a rolling deploy
	/// stole the live rows of the process it was replacing and both ran the same handler. A row
	/// with no `claimed_at` predates the column and is always reclaimed.
	async fn job_reclaim(&self, before: Timestamp, skip_kinds: &[String]) -> ClResult<u64>;

	/// Delete `DONE` and `FAILED` rows finished before `cutoff` whose `dedup_key` is either
	/// absent or a [`crate::job::PERIODIC_KEY_PREFIX`] token; returns how many. Nothing else
	/// bounds this table, and `issued_without_document` scans it.
	///
	/// The `dedup_key` restriction is load-bearing, not a nicety: a handler-supplied key
	/// survives `DONE` on purpose, and that is the whole of "an invoice is never reported to
	/// NAV twice". Deleting such a row releases its key, so a replayed enqueue would file the
	/// same invoice a second time. `NULL` means no dedup guarantee was ever claimed, and a
	/// `periodic:` key is a scheduling token with a lifetime of one period — every framework
	/// period is at most a day and `jobs.retention_days` is at least one, so a reclaimed one
	/// can never collide with a live successor.
	async fn job_sweep(&self, cutoff: Timestamp) -> ClResult<u64>;

	/// One `(status, count, oldest created_at, newest transition)` row per status actually
	/// present. Feeds [`crate::alert::alerts`]'s `A-JOB-FAILED` and `A-JOB-BACKLOG`, and the
	/// `jobs` counter block of `GET /api/admin/stats`; one grouped read rather than a query
	/// per status.
	///
	/// The fourth column is the newest *transition* into the status — the newest
	/// `COALESCE(done_at, created_at)`, not the newest enqueue — and is what age-bounds
	/// `A-JOB-FAILED`. `MAX(created_at)` hid a filing cancelled today on a job enqueued last
	/// week; the coalesce is because `done_at` is NULL for `PENDING`/`RUNNING`.
	async fn job_status_counts(&self) -> ClResult<Vec<(String, i64, Timestamp, Timestamp)>>;

	/// One row per `(kind, status)` actually present, for `GET /metrics`
	/// ([`crate::health`]). [`Self::job_status_counts`] groups by status alone.
	async fn job_counts(&self) -> ClResult<Vec<JobCount>>;

	/// The distinct kinds holding at least one job that is `PENDING` **after an attempt that
	/// reached a verdict** — i.e. currently in backoff. Bounded by the number of job kinds,
	/// and normally empty; it exists because the staleness threshold is per kind
	/// (`settings['jobs.alert_after.<KIND>']`), which SQL cannot join against.
	///
	/// That test is `last_error IS NOT NULL`, **not** `attempts > 0`: [`Self::job_claim`]
	/// increments `attempts` before the handler runs and [`Self::job_reclaim`] returns a
	/// crashed `RUNNING` job to `PENDING` without resetting it, so a restart made a job that
	/// had never failed raise `A-JOB-STALE`. Every failure path writes `last_error`;
	/// [`Self::job_complete`] and [`Self::job_revive`] clear it.
	async fn job_retrying_kinds(&self) -> ClResult<Vec<String>>;

	/// `(count, oldest created_at)` of `kind`'s jobs that are `PENDING`, have already failed
	/// at least once (the same `last_error IS NOT NULL` test as [`Self::job_retrying_kinds`],
	/// which the two must agree on), and were enqueued before `before`. `None` when there are
	/// none.
	async fn job_stale(&self, kind: &str, before: Timestamp) -> ClResult<Option<(i64, Timestamp)>>;

	// ---- vars ----------------------------------------------------------------------

	/// A framework-internal scalar out of `vars`, or `None` when nothing has written it.
	/// Not settings: `vars` is the framework's own scratch space, never operator-editable.
	async fn var_get(&self, name: &str) -> ClResult<Option<String>>;

	/// Writes one `vars` row, inserting or replacing. [`crate::alert::sweep`] holds the
	/// previous sweep's computed set here, which is what makes alerting state-free.
	async fn var_set(&self, name: &str, value: &str) -> ClResult<()>;

	// ---- health --------------------------------------------------------------------

	/// The applied schema version, `0` when nothing has been migrated. An `Err` is `/readyz`'s
	/// `db: "fail"`.
	async fn db_version(&self) -> ClResult<i64>;

	// ---- auth middleware -----------------------------------------------------------

	/// The account behind a token's `sub`, or `None` when the uid is unknown.
	async fn account_for_token(&self, uid: &str) -> ClResult<Option<TokenAccount>>;

	/// The API key behind a key's 8-char prefix, with the account, org and membership columns
	/// the caller re-reads on every request. The only key read: [`crate::auth_mw`] verifies
	/// with it and `AuthStore::create_api_key` / `AuthStore::api_keys_for_org` return the same
	/// shape.
	///
	/// The stored hash is returned, not checked: the caller compares it, so a second store
	/// adapter is not the one deciding what constant-time means. `None` when the prefix is
	/// unknown — indistinguishable from a wrong hash on purpose.
	async fn api_key_by_prefix(&self, prefix: &str) -> ClResult<Option<ApiKey>>;

	/// The key with row id `id`, revoked or not; `None` when no such row exists.
	async fn api_key_by_id(&self, id: i64) -> ClResult<Option<ApiKey>>;

	/// Stamp `last_used_at`. The caller fires it only when the row it already read is stale,
	/// so a busy key does not write once per request against the single writer connection.
	async fn touch_api_key(&self, id: i64, at: Timestamp) -> ClResult<()>;

	/// The org's internal id and the caller's **effective** role on it — the highest role
	/// held on the org itself or on any ancestor of it. `None` when the org is unknown, not
	/// `ACTIVE`, or reached by no accepted membership. That join is the authorization check —
	/// a removed member or a suspended org must lose access without waiting out the token.
	///
	/// One call, returning both, because `auth_mw::verify` runs it on every authenticated
	/// request and must not grow a second round trip.
	async fn org_membership_role(
		&self,
		account_id: i64,
		org_uid: &str,
	) -> ClResult<Option<(i64, Role)>>;

	/// The same ancestor walk keyed by internal id, for [`crate::auth_mw::require_role_on`]
	/// on a route that already resolved the org.
	async fn org_role(&self, account_id: i64, org_id: i64) -> ClResult<Option<Role>>;

	/// The role the account would have on a child of `org_id`: [`CoreStore::org_role`]'s walk
	/// counting only `inherits` rows, the one on `org_id` included. What a grant on `org_id` may
	/// pass down: a non-inheriting admin cannot hand out reach it lacks.
	async fn org_reach_role(&self, account_id: i64, org_id: i64) -> ClResult<Option<Role>>;

	/// The root org — the one row with `kind = 'ROOT'`, which
	/// [`crate::auth_mw::require_operator`] gates on. Never a hardcoded id.
	async fn root_org_id(&self) -> ClResult<i64>;

	// ---- blobs ---------------------------------------------------------------------

	/// Insert `b` (its `id` is ignored) and return the new row's id; `None`, inserting nothing,
	/// when the org's bytes plus `b.size` would exceed `max_org_bytes`. The check and the insert
	/// are one write, so concurrent puts cannot overshoot.
	async fn blob_insert(&self, b: &Blob, max_org_bytes: i64) -> ClResult<Option<i64>>;

	async fn blob_get(&self, uid: &BlobId) -> ClResult<Option<Blob>>;

	/// Idempotent per `holder`: clears `unref_at` (locking the row, so a concurrent
	/// [`CoreStore::blob_sweep`] skips it), then `INSERT … ON CONFLICT DO NOTHING` recording
	/// `claimed_by`; answers the hold's `claimed_by`, i.e. the first claimer's. A blob already
	/// swept is `NotFound`, and so is an adopted one (`owner_ref` set). Joins a held transaction.
	async fn blob_claim(
		&self,
		blob_id: i64,
		holder: &str,
		claimed_by: Option<i64>,
		at: Timestamp,
	) -> ClResult<Option<i64>>;

	/// Moves an org-owned blob to the holder ref `owner_ref` (`org_id` NULL, `owner_ref` set) in
	/// one transaction, locking the row first as [`CoreStore::blob_claim`] does. It clears
	/// `unref_at`, deletes every `blob_refs` row but `owner_ref`'s and inserts `owner_ref`'s hold
	/// (`claimed_by` NULL) if missing, so `true` means the owner hold stands now. Re-adopting
	/// with the same `owner_ref` revives the blob the same way. `false`, changing nothing, when
	/// another `owner_ref` holds it or a hold whose ref starts with one of `pins` (other than
	/// `owner_ref`'s) stands; `NotFound` when the blob is gone. One-way: no call moves it back.
	///
	/// A pin is a hold claimed *before* the row naming the blob is written; adopt and claim both
	/// lock the blob row first, so an adopt after the claim sees the pin and a claim after the
	/// adopt is `NotFound`. That ordering is why no feature table is named here.
	async fn blob_adopt(
		&self,
		uid: &BlobId,
		owner_ref: &str,
		pins: &[&str],
		at: Timestamp,
	) -> ClResult<bool>;

	/// Drops `holder`'s row — only if `by` is `None` or claimed it — and stamps `unref_at = at`
	/// when no holder is left; `true` if a row went. Never touches the file:
	/// [`CoreStore::blob_sweep`] does, after the grace period.
	async fn blob_release(
		&self,
		blob_id: i64,
		holder: &str,
		by: Option<i64>,
		at: Timestamp,
	) -> ClResult<bool>;

	/// Drops every `holder` row except the one on `keep_blob_id`, stamping `unref_at = at` on
	/// each blob left with no holder (the same `unref_at IS NULL` guard as
	/// [`CoreStore::blob_release`]). A re-render's earlier PDF, or a crashed attempt's, goes.
	/// The blob whose `owner_ref` is `holder` keeps its hold: adoption is released only explicitly.
	async fn blob_release_holder_except(
		&self,
		holder: &str,
		keep_blob_id: i64,
		at: Timestamp,
	) -> ClResult<()>;

	/// The holders of one blob, ordered.
	async fn blob_refs(&self, blob_id: i64) -> ClResult<Vec<String>>;

	/// Deletes up to `limit` rows whose `unref_at` is before `older_than` and that no holder
	/// claims, returning their shas. A blob an invoice document references is never swept: it is
	/// the statutory copy, kept whatever its holders. The file goes only once
	/// [`CoreStore::blob_sha_in_use`] is false: two uploads of the same bytes share one file.
	async fn blob_sweep(&self, older_than: Timestamp, limit: i64) -> ClResult<Vec<String>>;

	async fn blob_sha_in_use(&self, sha256: &str) -> ClResult<bool>;

	/// Whether `org_id` holds a blob with these bytes.
	async fn blob_sha_in_org(&self, sha256: &str, org_id: i64) -> ClResult<bool>;

	/// Every blob the account uploaded, for its GDPR export.
	async fn blobs_by_creator(&self, account: &AccountId) -> ClResult<Vec<Blob>>;

	/// Bytes of all of `org_id`'s blobs, claimed or not.
	async fn blob_org_bytes(&self, org_id: i64) -> ClResult<i64>;

	/// GDPR erasure, in one transaction: deletes every blob of the account's personal org and
	/// clears `name` on the rest it uploaded. The files go to `BLOB_GC`'s tree scan.
	async fn blobs_erase(&self, account: &AccountId) -> ClResult<()>;

	/// Deletes one row, for an upload whose file write failed.
	async fn blob_delete(&self, blob_id: i64) -> ClResult<()>;

	// ---- cache ---------------------------------------------------------------------

	/// First writer wins: inserts `e` (its `id` is ignored, `e.created_at` is "now") unless a
	/// live entry holds `(e.org_id, e.key)`, and returns the stored row either way. An expired
	/// entry under that key is replaced; its sha comes back as the second value, for the caller
	/// to remove once [`CoreStore::cache_sha_in_use`] is false. One write, never a held
	/// transaction's.
	async fn cache_put(&self, e: &CacheEntry) -> ClResult<(CacheEntry, Option<String>)>;

	/// The live entry under `(org_id, key)`: one whose `expires_at` is unset or after `now`.
	async fn cache_get(
		&self,
		org_id: Option<i64>,
		key: &str,
		now: Timestamp,
	) -> ClResult<Option<CacheEntry>>;

	/// Sets `last_used_at = at` on entry `id` only if it is before `older_than`, so a hot entry
	/// is not rewritten on every hit.
	async fn cache_touch(&self, id: i64, at: Timestamp, older_than: Timestamp) -> ClResult<()>;

	/// Deletes up to `limit` entries whose `expires_at` is at or before `now`, returning their
	/// shas. A file goes only once [`CoreStore::cache_sha_in_use`] is false.
	async fn cache_sweep_expired(&self, now: Timestamp, limit: i64) -> ClResult<Vec<String>>;

	/// Deletes entries of one budget (`None` = the global entries, else one org's) until its
	/// bytes are at most `max_bytes`, returning their shas: those expired at `now` first, then
	/// the least recently used.
	async fn cache_evict(
		&self,
		org_id: Option<i64>,
		max_bytes: i64,
		now: Timestamp,
	) -> ClResult<Vec<String>>;

	/// [`CoreStore::cache_evict`] across every entry, the global and all orgs' together.
	async fn cache_evict_total(&self, max_bytes: i64, now: Timestamp) -> ClResult<Vec<String>>;

	/// Deletes entry `id`, returning its sha if it existed: a row whose file is missing or
	/// short. A file goes only once [`CoreStore::cache_sha_in_use`] is false.
	async fn cache_drop(&self, id: i64) -> ClResult<Option<String>>;

	async fn cache_sha_in_use(&self, sha256: &str) -> ClResult<bool>;

	/// Bytes of one budget: `None` = the global entries, else one org's.
	async fn cache_bytes(&self, org_id: Option<i64>) -> ClResult<i64>;

	/// The orgs whose entries exceed `max_org_bytes`, ordered by id.
	async fn cache_orgs_over(&self, max_org_bytes: i64) -> ClResult<Vec<i64>>;
}

// vim: ts=4
