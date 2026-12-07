// SPDX-License-Identifier: MPL-2.0
//! The `mintworks-core` unit tests that need a real database: the job runner, the audit trail,
//! the secret store and the two rate-limit cases that go through `Settings` or a built `App`.
//!
//! An integration test, not an inline `mod tests`: the `#[cfg(test)]` build of a crate is a
//! distinct crate from the one `mintworks-store-sqlite` links against, so the store impls would
//! not unify (`E0599`). The adapter is therefore a dev-dependency, a cycle Cargo permits.
//!
//! The harness is a real file database in a temp dir, never `sqlite::memory:` — an in-memory
//! URL gives each connection its own database, so two stores would never contend for the
//! write lock.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use mintworks_core::auth_mw::ClientIp;
use mintworks_core::config::Config;
use mintworks_core::ctx::{Actor, Ctx};
use mintworks_core::error::{Error, Retry};
use mintworks_core::job::{
	DEFAULT_MAX_ATTEMPTS, Ensured, Job, Next, Runner, backoff_secs, enqueue, enqueue_as, ensure,
	has_live,
};
use mintworks_core::ratelimit::{RateLimiter, default_mw};
use mintworks_core::secrets::SecretStore;
use mintworks_core::settings::{Registry, SettingDef, SettingDefault, Settings};
use mintworks_core::store::{CacheEntry, CoreStore, Role};
use mintworks_core::types::Timestamp;
use mintworks_core::{AppBuilder, audit};
use mintworks_store_sqlite::SqliteStore;

/// A temp directory that takes the database with it. `sqlite::memory:` gives each
/// *connection* its own database, and the reader pool opens `create_if_missing(false)`, so
/// the store needs a file.
struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir =
			std::env::temp_dir().join(format!("mintworks-core-test-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		Self(dir)
	}

	fn config(&self) -> Config {
		Config {
			master_key: [7; 32],
			db_path: self.0.join("test.db").to_string_lossy().into_owned(),
			data_dir: self.0.to_string_lossy().into_owned(),
			listen: String::new(),
			base_url: String::new(),
			jobs_workers: None,
		}
	}
}

impl Drop for TmpDb {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

/// The `TmpDb` comes back with the store: dropping it deletes the database, so the caller
/// has to hold it for the length of the test.
async fn fresh(name: &str) -> (TmpDb, Arc<dyn CoreStore>, SqliteStore) {
	let db = TmpDb::new(name);
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let store: Arc<dyn CoreStore> = Arc::new(sql.clone());
	(db, store, sql)
}

/// Stand-ins for the feature-crate keys these tests exercise: `mintworks-core` declares only its
/// own, and may not depend on `mintworks-email` or `mintworks-invoice` to borrow theirs.
static TEST_SETTINGS: &[SettingDef] = &[
	SettingDef::text("email.from", "", "Sender address.").required(),
	SettingDef::text("email.smtp.host", "", "SMTP host.").required(),
	SettingDef::int("email.smtp.port", "587", "SMTP port.").range(1, 65535),
	SettingDef::text("currency.base", "HUF", "Accounting currency.").range(3, 3),
];

/// Composed per call, not cached: the environment snapshot is taken here, and the re-exec
/// harness below is what puts a variable in it.
fn registry() -> Arc<Registry> {
	let (registry, errors) = Registry::build(
		&[mintworks_core::settings::SETTINGS, TEST_SETTINGS],
		&[],
		&["auth.jwt_key", "email.smtp.password", "payment.barion.pos_key"],
	);
	assert!(errors.is_empty(), "{errors:?}");
	Arc::new(registry)
}

fn settings(store: Arc<dyn CoreStore>) -> Settings {
	Settings::new(store, registry())
}

fn secret_store(store: Arc<dyn CoreStore>, master_key: [u8; 32]) -> SecretStore {
	SecretStore::new(store, master_key, registry())
}

/// Re-runs one test in a child process with `var` set, and returns `true` in the parent — which
/// must then `return`. `std::env::set_var` is `unsafe` on edition 2024 and this workspace forbids
/// `unsafe`, and a process-wide variable would reach every other test in this binary.
///
/// The child's other framework and bootstrap variables are cleared.
fn reexec(name: &str, var: &str, value: &str) -> bool {
	reexec_with(name, &[(var, value)])
}

/// [`reexec`] with more than one variable, for a table whose rows resolve different scopes.
fn reexec_with(name: &str, vars: &[(&str, &str)]) -> bool {
	/// The framework's bootstrap variables, which `Config::from_env` reads and which
	/// `examples/booking/app-rust/.env` also exports.
	const BOOTSTRAP: [&str; 5] = ["MASTER_KEY", "DB_PATH", "DATA_DIR", "LISTEN", "BASE_URL"];

	/// Top-level namespaces of the declared keys, which with no prefix on the variable is what
	/// "a framework variable" means. A developer's exported `EMAIL_SMTP_HOST` must not reach a
	/// child asserting a registry default.
	const NAMESPACES: [&str; 15] = [
		"ADMIN_",
		"AUTH_",
		"CURRENCY_",
		"DEPLOYMENT_",
		"DUNNING_",
		"EMAIL_",
		"HTTP_",
		"INVOICE_",
		"JOBS_",
		"METRICS_",
		"NAV_",
		"PAYMENT_",
		"POW_",
		"RATELIMIT_",
		"STORAGE_",
	];

	/// Set on the child only, so the guard cannot be satisfied by a developer's shell: comparing
	/// the *value* meant an exported `CURRENCY_BASE=EUR` skipped the re-exec entirely. Inert as
	/// a setting — `test.reexec` is declared nowhere, so it is never read.
	const MARKER: &str = "TEST_REEXEC";

	if std::env::var(MARKER).is_ok() {
		return false;
	}
	let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
	cmd.args([name, "--exact", "--nocapture"])
		.envs(vars.iter().copied())
		.env(MARKER, name);
	for (k, _) in std::env::vars().filter(|(k, _)| {
		(NAMESPACES.iter().any(|p| k.starts_with(p)) || BOOTSTRAP.contains(&k.as_str()))
			&& !vars.iter().any(|(v, _)| v == k)
			&& k != MARKER
	}) {
		cmd.env_remove(k);
	}
	let out = cmd.output().unwrap();
	let (stdout, stderr) =
		(String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
	// `1 passed`, not just a zero exit: libtest exits 0 when `--exact` matches nothing, so a
	// renamed test went on passing while running nothing at all.
	assert!(out.status.success() && stdout.contains("1 passed"), "{name}: {stdout}{stderr}");
	true
}

/// [`reexec`] with no override: the child gets the cleared environment and nothing else, which is
/// what a test asserting a *registry* default needs.
fn reexec_clean(name: &str) -> bool {
	reexec(name, "TEST_CLEAN_ENV", "1")
}

// ---------------------------------------------------------------- job runner

/// Delegates every `CoreStore` call to a real store except [`CoreStore::account_for_token`],
/// which always answers `E-CORE-UNAVAILABLE` — the reader pool being down. `.1` makes that
/// many [`CoreStore::setting_get`] calls answer the same way, for a *transient* outage, and
/// `.2` makes that many [`CoreStore::job_fail`] calls **commit and then fail**: the lost-answer
/// shape, which the row count alone cannot tell from a row that left `RUNNING`.
/// `.3` terminates that job on every [`CoreStore::setting_get`], which is how a test moves a row
/// inside a tick that has already claimed it.
struct PoolDown(
	Arc<dyn CoreStore>,
	std::sync::atomic::AtomicI64,
	std::sync::atomic::AtomicI64,
	Option<i64>,
	/// Remaining `job_status` reads to fail.
	std::sync::atomic::AtomicI64,
	/// `blob_sha_in_use` calls left to pass before every later one fails.
	std::sync::atomic::AtomicI64,
);

impl PoolDown {
	fn new(inner: Arc<dyn CoreStore>) -> Self {
		Self::of(inner, 0, 0, None, 0)
	}

	fn settings_down(inner: Arc<dyn CoreStore>, reads: i64) -> Self {
		Self::of(inner, reads, 0, None, 0)
	}

	fn fails_lost(inner: Arc<dyn CoreStore>, writes: i64) -> Self {
		Self::of(inner, 0, writes, None, 0)
	}

	fn status_down(inner: Arc<dyn CoreStore>, reads: i64) -> Self {
		Self::of(inner, 0, 0, None, reads)
	}

	fn terminates_on_setting_read(inner: Arc<dyn CoreStore>, id: i64) -> Self {
		Self::of(inner, 0, 0, Some(id), 0)
	}

	fn of(
		inner: Arc<dyn CoreStore>,
		reads: i64,
		writes: i64,
		terminate: Option<i64>,
		statuses: i64,
	) -> Self {
		use std::sync::atomic::AtomicI64;
		Self(
			inner,
			AtomicI64::new(reads),
			AtomicI64::new(writes),
			terminate,
			AtomicI64::new(statuses),
			AtomicI64::new(i64::MAX),
		)
	}
}

#[async_trait::async_trait]
impl CoreStore for PoolDown {
	async fn account_for_token(
		&self,
		_uid: &str,
	) -> Result<Option<mintworks_core::store::TokenAccount>, Error> {
		Err(Error::Unavailable("reader pool is down".to_owned()))
	}

	async fn api_key_by_prefix(
		&self,
		prefix: &str,
	) -> Result<Option<mintworks_core::store::ApiKey>, Error> {
		self.0.api_key_by_prefix(prefix).await
	}

	async fn api_key_by_id(&self, id: i64) -> Result<Option<mintworks_core::store::ApiKey>, Error> {
		self.0.api_key_by_id(id).await
	}

	async fn touch_api_key(&self, id: i64, at: Timestamp) -> Result<(), Error> {
		self.0.touch_api_key(id, at).await
	}

	async fn setting_get(
		&self,
		org: i64,
		account: i64,
		key: &str,
	) -> Result<Option<String>, Error> {
		if self.1.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 0 {
			return Err(Error::Unavailable("reader pool is down".to_owned()));
		}
		if let Some(id) = self.3 {
			self.0.job_terminate(id, Timestamp(0), "terminated elsewhere", None).await?;
		}
		self.0.setting_get(org, account, key).await
	}
	async fn setting_set(
		&self,
		org: i64,
		account: i64,
		k: &str,
		raw: &str,
		by: Option<i64>,
	) -> Result<(), Error> {
		self.0.setting_set(org, account, k, raw, by).await
	}
	async fn setting_delete(&self, org: i64, account: i64, k: &str) -> Result<(), Error> {
		self.0.setting_delete(org, account, k).await
	}
	async fn setting_rows_chain(
		&self,
		org: i64,
		account: i64,
		k: &str,
	) -> Result<Vec<mintworks_core::store::SettingChainRow>, Error> {
		self.0.setting_rows_chain(org, account, k).await
	}
	async fn secret_get(&self, org: i64, key: &str) -> Result<Option<(Vec<u8>, Vec<u8>)>, Error> {
		self.0.secret_get(org, key).await
	}
	async fn secret_set(
		&self,
		org: i64,
		key: &str,
		nonce: &[u8],
		ct: &[u8],
		by: Option<i64>,
	) -> Result<(), Error> {
		self.0.secret_set(org, key, nonce, ct, by).await
	}
	async fn secret_put_if_absent(&self, key: &str, nonce: &[u8], ct: &[u8]) -> Result<(), Error> {
		self.0.secret_put_if_absent(key, nonce, ct).await
	}
	async fn secret_updated_at(&self, org: i64, key: &str) -> Result<Option<Timestamp>, Error> {
		self.0.secret_updated_at(org, key).await
	}
	async fn audit_log(&self, entry: &mintworks_core::store::AuditEntry) -> Result<(), Error> {
		self.0.audit_log(entry).await
	}
	async fn audit_detached(&self, entry: &mintworks_core::store::AuditEntry) -> Result<(), Error> {
		self.0.audit_detached(entry).await
	}
	async fn job_enqueue(
		&self,
		kind: &str,
		payload: &str,
		dedup: Option<&str>,
		run_at: Timestamp,
		origin: Option<&mintworks_core::job::JobOrigin>,
	) -> Result<Option<i64>, Error> {
		self.0.job_enqueue(kind, payload, dedup, run_at, origin).await
	}
	async fn job_has_live(&self, kind: &str, besides: Option<i64>) -> Result<bool, Error> {
		self.0.job_has_live(kind, besides).await
	}
	async fn job_seed_periodic(&self, kind: &str, run_at: Timestamp) -> Result<Option<i64>, Error> {
		self.0.job_seed_periodic(kind, run_at).await
	}
	async fn job_statuses_by_keys(&self, keys: &[String]) -> Result<Vec<(String, String)>, Error> {
		self.0.job_statuses_by_keys(keys).await
	}
	async fn job_set_result(&self, id: i64, result: &str) -> Result<(), Error> {
		self.0.job_set_result(id, result).await
	}
	async fn job_result_by_key(
		&self,
		dedup_key: &str,
	) -> Result<Option<(String, Option<String>)>, Error> {
		self.0.job_result_by_key(dedup_key).await
	}
	async fn job_revive(
		&self,
		dedup_key: &str,
		kind: &str,
		payload: &str,
		run_at: Timestamp,
	) -> Result<u64, Error> {
		self.0.job_revive(dedup_key, kind, payload, run_at).await
	}
	async fn job_key_live(&self, dedup_key: &str, kind: &str) -> Result<bool, Error> {
		self.0.job_key_live(dedup_key, kind).await
	}
	async fn job_status(&self, id: i64) -> Result<Option<String>, Error> {
		if self.4.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) > 0 {
			return Err(Error::Unavailable("pool timed out".to_owned()));
		}
		self.0.job_status(id).await
	}
	async fn job_claim(&self, now: Timestamp) -> Result<Option<Job>, Error> {
		self.0.job_claim(now).await
	}
	async fn job_complete(&self, id: i64, now: Timestamp) -> Result<u64, Error> {
		self.0.job_complete(id, now).await
	}
	async fn job_defer(&self, id: i64, run_at: Timestamp) -> Result<u64, Error> {
		self.0.job_defer(id, run_at).await
	}
	async fn job_wake(&self, keys: &[String], now: Timestamp) -> Result<u64, Error> {
		self.0.job_wake(keys, now).await
	}
	async fn job_fail(
		&self,
		id: i64,
		run_at: Timestamp,
		err: &str,
		code: Option<&str>,
	) -> Result<u64, Error> {
		let done = self.0.job_fail(id, run_at, err, code).await?;
		if self.2.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 0 {
			// Committed, then the answer lost: exactly what a dropped connection does.
			return Err(Error::Unavailable("the writer went away after the commit".to_owned()));
		}
		Ok(done)
	}
	async fn job_terminate(
		&self,
		id: i64,
		now: Timestamp,
		err: &str,
		code: Option<&str>,
	) -> Result<u64, Error> {
		self.0.job_terminate(id, now, err, code).await
	}
	async fn job_reclaim(&self, before: Timestamp, skip_kinds: &[String]) -> Result<u64, Error> {
		self.0.job_reclaim(before, skip_kinds).await
	}
	async fn job_sweep(&self, cutoff: Timestamp) -> Result<u64, Error> {
		self.0.job_sweep(cutoff).await
	}
	async fn job_status_counts(&self) -> Result<Vec<(String, i64, Timestamp, Timestamp)>, Error> {
		self.0.job_status_counts().await
	}
	async fn job_counts(&self) -> Result<Vec<mintworks_core::store::JobCount>, Error> {
		self.0.job_counts().await
	}
	async fn job_retrying_kinds(&self) -> Result<Vec<String>, Error> {
		self.0.job_retrying_kinds().await
	}
	async fn job_stale(
		&self,
		kind: &str,
		before: Timestamp,
	) -> Result<Option<(i64, Timestamp)>, Error> {
		self.0.job_stale(kind, before).await
	}
	async fn var_get(&self, name: &str) -> Result<Option<String>, Error> {
		self.0.var_get(name).await
	}
	async fn var_set(&self, name: &str, value: &str) -> Result<(), Error> {
		self.0.var_set(name, value).await
	}
	async fn db_version(&self) -> Result<i64, Error> {
		self.0.db_version().await
	}
	async fn org_membership_role(&self, id: i64, uid: &str) -> Result<Option<(i64, Role)>, Error> {
		self.0.org_membership_role(id, uid).await
	}
	async fn org_role(&self, account_id: i64, org_id: i64) -> Result<Option<Role>, Error> {
		self.0.org_role(account_id, org_id).await
	}
	async fn org_reach_role(&self, account_id: i64, org_id: i64) -> Result<Option<Role>, Error> {
		self.0.org_reach_role(account_id, org_id).await
	}
	async fn root_org_id(&self) -> Result<i64, Error> {
		self.0.root_org_id().await
	}
	async fn blob_insert(
		&self,
		b: &mintworks_core::store::Blob,
		max_org_bytes: i64,
	) -> Result<Option<i64>, Error> {
		self.0.blob_insert(b, max_org_bytes).await
	}
	async fn blob_get(
		&self,
		uid: &mintworks_core::ids::BlobId,
	) -> Result<Option<mintworks_core::store::Blob>, Error> {
		self.0.blob_get(uid).await
	}
	async fn blob_claim(
		&self,
		blob_id: i64,
		holder: &str,
		by: Option<i64>,
		at: Timestamp,
	) -> Result<Option<i64>, Error> {
		self.0.blob_claim(blob_id, holder, by, at).await
	}
	async fn blob_adopt(
		&self,
		uid: &mintworks_core::ids::BlobId,
		owner_ref: &str,
		pins: &[&str],
		at: Timestamp,
	) -> Result<bool, Error> {
		self.0.blob_adopt(uid, owner_ref, pins, at).await
	}
	async fn blob_release(
		&self,
		blob_id: i64,
		holder: &str,
		by: Option<i64>,
		at: Timestamp,
	) -> Result<bool, Error> {
		self.0.blob_release(blob_id, holder, by, at).await
	}
	async fn blob_release_holder_except(
		&self,
		holder: &str,
		keep_blob_id: i64,
		at: Timestamp,
	) -> Result<(), Error> {
		self.0.blob_release_holder_except(holder, keep_blob_id, at).await
	}
	async fn blob_refs(&self, blob_id: i64) -> Result<Vec<String>, Error> {
		self.0.blob_refs(blob_id).await
	}
	async fn blob_sweep(&self, older_than: Timestamp, limit: i64) -> Result<Vec<String>, Error> {
		self.0.blob_sweep(older_than, limit).await
	}
	async fn blob_sha_in_use(&self, sha256: &str) -> Result<bool, Error> {
		if self.5.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) <= 0 {
			return Err(Error::Unavailable("reader pool is down".to_owned()));
		}
		self.0.blob_sha_in_use(sha256).await
	}
	async fn blob_sha_in_org(&self, sha256: &str, org_id: i64) -> Result<bool, Error> {
		self.0.blob_sha_in_org(sha256, org_id).await
	}
	async fn blobs_by_creator(
		&self,
		account: &mintworks_core::ids::AccountId,
	) -> Result<Vec<mintworks_core::store::Blob>, Error> {
		self.0.blobs_by_creator(account).await
	}
	async fn blob_org_bytes(&self, org_id: i64) -> Result<i64, Error> {
		self.0.blob_org_bytes(org_id).await
	}
	async fn blobs_erase(&self, account: &mintworks_core::ids::AccountId) -> Result<(), Error> {
		self.0.blobs_erase(account).await
	}
	async fn blob_delete(&self, blob_id: i64) -> Result<(), Error> {
		self.0.blob_delete(blob_id).await
	}
	async fn cache_put(&self, e: &CacheEntry) -> Result<(CacheEntry, Option<String>), Error> {
		self.0.cache_put(e).await
	}
	async fn cache_get(
		&self,
		org_id: Option<i64>,
		key: &str,
		now: Timestamp,
	) -> Result<Option<CacheEntry>, Error> {
		self.0.cache_get(org_id, key, now).await
	}
	async fn cache_touch(
		&self,
		id: i64,
		at: Timestamp,
		older_than: Timestamp,
	) -> Result<(), Error> {
		self.0.cache_touch(id, at, older_than).await
	}
	async fn cache_sweep_expired(&self, now: Timestamp, limit: i64) -> Result<Vec<String>, Error> {
		self.0.cache_sweep_expired(now, limit).await
	}
	async fn cache_evict(
		&self,
		org_id: Option<i64>,
		max_bytes: i64,
		now: Timestamp,
	) -> Result<Vec<String>, Error> {
		self.0.cache_evict(org_id, max_bytes, now).await
	}
	async fn cache_evict_total(
		&self,
		max_bytes: i64,
		now: Timestamp,
	) -> Result<Vec<String>, Error> {
		self.0.cache_evict_total(max_bytes, now).await
	}
	async fn cache_drop(&self, id: i64) -> Result<Option<String>, Error> {
		self.0.cache_drop(id).await
	}
	async fn cache_sha_in_use(&self, sha256: &str) -> Result<bool, Error> {
		self.0.cache_sha_in_use(sha256).await
	}
	async fn cache_bytes(&self, org_id: Option<i64>) -> Result<i64, Error> {
		self.0.cache_bytes(org_id).await
	}
	async fn cache_orgs_over(&self, max_org_bytes: i64) -> Result<Vec<i64>, Error> {
		self.0.cache_orgs_over(max_org_bytes).await
	}
}

async fn row(sql: &SqliteStore, id: i64) -> (String, i64, i64) {
	sqlx::query_as("SELECT status, attempts, run_at FROM jobs WHERE id = ?")
		.bind(id)
		.fetch_one(sql.read_pool())
		.await
		.unwrap()
}

async fn status_and_key(sql: &SqliteStore, id: i64) -> (String, Option<String>) {
	sqlx::query_as("SELECT status, dedup_key FROM jobs WHERE id = ?")
		.bind(id)
		.fetch_one(sql.read_pool())
		.await
		.unwrap()
}

#[tokio::test]
async fn dedup_claim_backoff_and_terminal_failure() {
	let (_db, store, sql) = fresh("job-dedup").await;

	let id = enqueue(&store, "boom", "{}", Some("k"), Timestamp(0)).await.unwrap().unwrap();
	// A dedup collision is a silent no-op — that is the once-only guarantee.
	assert!(enqueue(&store, "boom", "{}", Some("k"), Timestamp(0)).await.unwrap().is_none());

	let mut r = Runner::new(Arc::clone(&store));
	// `Retry::Backoff`, or the first failure would be the last: `Retry::Never` terminates
	// on attempt one, which is what the attempt-spending loop below needs not to happen.
	r.register("boom", |_| async { Err(Error::Unavailable("nope".to_owned())) });

	// Claimed, run, failed: back to PENDING one backoff step into the future. The tick
	// itself is `Ok(true)` — a handler failure is the job's, not the runner's, and
	// `fail_hard` swallows a transient writer error rather than stranding the row `RUNNING`.
	assert!(r.tick(Timestamp(0)).await.unwrap());
	// The literal, not `backoff_secs(1, 3600)`: the function is pinned by its own unit test,
	// and an expectation computed from the code under test asserts nothing.
	assert_eq!(row(&sql, id).await, ("PENDING".to_owned(), 1, 2));
	// And not claimable again until then.
	assert!(!r.tick(Timestamp(0)).await.unwrap());

	// Spend the remaining attempts, stepping `now` by the backoff cap each time so the
	// row is always claimable again.
	for i in 1..DEFAULT_MAX_ATTEMPTS {
		assert!(r.tick(Timestamp((1 << 40) + i * 3600)).await.unwrap());
	}
	let (status, attempts, _) = row(&sql, id).await;
	assert_eq!((status.as_str(), attempts), ("FAILED", DEFAULT_MAX_ATTEMPTS));
	// Terminal means terminal: nothing is claimable any more.
	assert!(!r.tick(Timestamp(1 << 40)).await.unwrap());
}

/// `email.smtp.host` unset used to be a silent success: the `SEND_EMAIL` job reached `DONE`,
/// `job_complete` blanked the payload and the activation link was gone, with no alert. The
/// boot gate names **every** missing key at once — one per restart is the other failure mode.
#[tokio::test]
async fn a_required_setting_left_blank_refuses_to_boot() {
	let (_db, store, _sql) = fresh("settings-required").await;
	let settings = settings(Arc::clone(&store));

	let err = settings.check_required("email.").await.unwrap_err();
	let msg = err.to_string();
	assert!(msg.contains("email.from"), "{msg}");
	assert!(msg.contains("email.smtp.host"), "{msg}");

	// Per feature prefix: a consumer embedding only `mintworks-auth` is not made to configure NAV.
	assert!(!msg.contains("nav."), "{msg}");

	settings.set("email.from", "noreply@e.st", None).await.unwrap();
	settings.set("email.smtp.host", "smtp.e.st", None).await.unwrap();
	settings.check_required("email.").await.unwrap();
}

#[tokio::test]
async fn a_clashing_id_prefix_refuses_to_boot() {
	use mintworks_core::ids::OrgId;
	for (name, ids) in [
		("id-prefix-core", [(OrgId::PREFIX, "test"), ("y_", "test")]),
		("id-prefix-twice", [("x_", "a"), ("x_", "b")]),
	] {
		let (db, store, _sql) = fresh(name).await;
		let built = AppBuilder::new()
			.config(db.config())
			.store(Arc::clone(&store))
			.id_prefix(ids[0].0, ids[0].1)
			.id_prefix(ids[1].0, ids[1].1)
			.build()
			.await;
		let Err(e) = built else { panic!("{name} booted") };
		assert!(e.to_string().contains("id prefix"), "{name}: {e}");
	}
}

/// `Runner::fail` was the only attempts ceiling, and it is reached only when a handler
/// *returns*. A handler that killed the process left its row `PENDING` with the claim's
/// increment already banked, so every boot re-claimed it and `attempts` climbed forever.
#[tokio::test]
async fn a_job_past_its_attempt_ceiling_is_not_claimed_again() {
	let (_db, store, sql) = fresh("job-poison").await;
	let settings = settings(Arc::clone(&store));
	settings.set("jobs.max_attempts.poison", "2", None).await.unwrap();

	// A handler that succeeds: if the ceiling let the job through, the row reads `DONE`.
	let mut r = Runner::new(Arc::clone(&store));
	r.register("poison", |_| async { Ok(()) });

	let stranded = async |attempts: i64, key: &str| {
		let id = enqueue(&store, "poison", "{}", Some(key), Timestamp(0)).await.unwrap().unwrap();
		sqlx::query("UPDATE jobs SET attempts = ? WHERE id = ?")
			.bind(attempts)
			.bind(id)
			.execute(sql.write_pool())
			.await
			.unwrap();
		id
	};

	// The claim increments first, so `attempts = 2` is a job on its second and final
	// permitted attempt: it still runs.
	let last_chance = stranded(1, "poison:ok").await;
	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert_eq!(row(&sql, last_chance).await.0, "DONE");

	let poisoned = stranded(3, "poison:dead").await;
	assert!(r.tick(Timestamp(0)).await.unwrap());
	let (status, err_code): (String, Option<String>) =
		sqlx::query_as("SELECT status, err_code FROM jobs WHERE id = ?")
			.bind(poisoned)
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!((status.as_str(), err_code.as_deref()), ("FAILED", Some("E-CORE-JOB-POISON")));
	assert!(!r.tick(Timestamp(0)).await.unwrap(), "terminal means terminal");
}

/// The poison path's "is the row still live" read was a bare `?` between the claim and
/// `terminate_hard`, so one reader stall left the row `RUNNING` — invisible to `job_claim`,
/// `job_stale` and `job_retrying_kinds` alike — until the next process start.
#[tokio::test]
async fn a_poisoned_job_is_failed_even_when_its_status_read_fails() {
	let (_db, store, sql) = fresh("job-poison-status-down").await;
	let settings = settings(Arc::clone(&store));
	settings.set("jobs.max_attempts.poison", "2", None).await.unwrap();

	let id = enqueue(&store, "poison", "{}", Some("k"), Timestamp(0)).await.unwrap().unwrap();
	sqlx::query("UPDATE jobs SET attempts = 3 WHERE id = ?")
		.bind(id)
		.execute(sql.write_pool())
		.await
		.unwrap();

	// One failing read, and it is the poison guard's: `limits` reads settings, `terminate`'s
	// own fallback read never runs because `job_terminate` moves the row.
	let flaky: Arc<dyn CoreStore> = Arc::new(PoolDown::status_down(Arc::clone(&store), 1));
	let mut r = Runner::new(flaky);
	r.register("poison", |_| async { Ok(()) });
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let (status, err_code): (String, Option<String>) =
		sqlx::query_as("SELECT status, err_code FROM jobs WHERE id = ?")
			.bind(id)
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!((status.as_str(), err_code.as_deref()), ("FAILED", Some("E-CORE-JOB-POISON")));
}

/// A bare `?` on the per-kind ceiling read sat between the claim and every `*_hard` write, so
/// a settings read that failed left the row `RUNNING` — invisible to `job_claim`, `job_stale`
/// and `job_retrying_kinds`, all PENDING-only — until the next process start's `reclaim`.
///
/// `fail` then re-read the two retry settings itself, so a *persistent* outage failed all three
/// `thrice` attempts: nothing was written and `fail_hard`'s `false` skipped the reschedule,
/// killing a periodic chain for the life of the process.
///
/// The chain is carried by the *retry* rather than by a successor: a ceiling that could not be
/// read is not a ceiling, so the fallback is unbounded and even a row past
/// `DEFAULT_MAX_ATTEMPTS` goes back to `PENDING`, keeping the kind at exactly one live row.
#[tokio::test]
async fn a_failed_settings_read_leaves_the_job_pending_not_running() {
	// `reads = 1` is the claim's ceiling lookup alone — `fail`'s own reads succeed, so the
	// test asserts the missing `?` rather than the outage. `99` is the sustained outage.
	for (label, periodic, banked, reads) in [
		("one failing ceiling read", false, 0, 1),
		("one failing read on a periodic chain", true, DEFAULT_MAX_ATTEMPTS, 1),
		("a sustained outage on a periodic chain", true, DEFAULT_MAX_ATTEMPTS, 99),
	] {
		let (_db, store, sql) = fresh(&format!("job-settings-read-{reads}-{periodic}")).await;
		let kind = if periodic { "sweepy" } else { "broken" };
		let key = (!periodic).then_some("k");
		let id = enqueue(&store, kind, "{}", key, Timestamp(0)).await.unwrap().unwrap();
		if banked > 0 {
			// Past the family ceiling, which no longer decides anything here: the read that
			// failed is what would have supplied it.
			sqlx::query("UPDATE jobs SET attempts = ? WHERE id = ?")
				.bind(banked)
				.bind(id)
				.execute(sql.write_pool())
				.await
				.unwrap();
		}

		let flaky: Arc<dyn CoreStore> =
			Arc::new(PoolDown::settings_down(Arc::clone(&store), reads));
		let mut r = Runner::new(flaky);
		let boom = |_| async { panic!("the handler must never be reached") };
		if periodic {
			r.register_periodic(kind, 60, boom);
		} else {
			r.register(kind, boom);
		}

		assert!(r.tick(Timestamp(0)).await.unwrap(), "{label}");
		let (status, attempts, run_at) = row(&sql, id).await;
		assert_eq!(status, "PENDING", "{label}: not stranded RUNNING, and not given up on");
		assert_eq!(attempts, banked + 1, "{label}");
		let base = backoff_secs(banked + 1, 3600);
		let want_run_at = if periodic { base + id.rem_euclid(base / 4 + 1) } else { base };
		assert_eq!(run_at, want_run_at, "{label}: the normal backoff, not a stranded row");
		assert_eq!(successors(&sql, kind).await, 1, "{label}: the retry carries the chain");
	}
}

/// `tick` awaited the handler with no deadline, and the `jobs` table has no lease column, so a
/// relay trickling a byte every 29 s held a worker forever with its row `RUNNING` — invisible
/// to `job_claim`, `job_stale` and every alert until a restart.
#[tokio::test]
async fn a_handler_that_never_returns_is_not_left_running_forever() {
	let (_db, store, sql) = fresh("job-handler-deadline").await;
	let settings = settings(Arc::clone(&store));
	settings.set("jobs.timeout_secs.wedged", "1", None).await.unwrap();
	let id = enqueue(&store, "wedged", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register("wedged", |_| async {
		tokio::time::sleep(std::time::Duration::from_mins(10)).await;
		Ok(())
	});

	assert!(r.tick(Timestamp(0)).await.unwrap());
	let (status, attempts, _) = row(&sql, id).await;
	assert_eq!((status.as_str(), attempts), ("PENDING", 1), "back in reach of `job_stale`");
	let code: Option<String> = sqlx::query_scalar("SELECT err_code FROM jobs WHERE id = ?")
		.bind(id)
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(code.as_deref(), Some("E-CORE-TIMEOUT"));
}

#[tokio::test]
async fn a_poisoned_periodic_job_still_reschedules_its_successor() {
	let (_db, store, sql) = fresh("job-periodic-poison").await;
	let settings = settings(Arc::clone(&store));
	settings.set("jobs.max_attempts.sweepy", "2", None).await.unwrap();
	let id = enqueue(&store, "sweepy", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	sqlx::query("UPDATE jobs SET attempts = 9 WHERE id = ?")
		.bind(id)
		.execute(sql.write_pool())
		.await
		.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register_periodic("sweepy", 60, |_| async { panic!("the handler must never be reached") });

	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert_eq!(row(&sql, id).await.0, "FAILED");
	assert_eq!(successors(&sql, "sweepy").await, 2, "the chain must have a successor");
}

/// A row terminated elsewhere during the ceiling read mints no periodic successor.
#[tokio::test]
async fn a_row_terminated_during_a_poisoned_tick_stops_the_periodic_chain() {
	let (_db, store, sql) = fresh("job-poison-cancel").await;
	let settings = settings(Arc::clone(&store));
	settings.set("jobs.max_attempts.sweepy", "2", None).await.unwrap();
	let id = enqueue(&store, "sweepy", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	sqlx::query("UPDATE jobs SET attempts = 9 WHERE id = ?")
		.bind(id)
		.execute(sql.write_pool())
		.await
		.unwrap();

	// It lands after the claim, on the settings read the poison check sits behind.
	let terminating: Arc<dyn CoreStore> =
		Arc::new(PoolDown::terminates_on_setting_read(Arc::clone(&store), id));
	let mut r = Runner::new(terminating);
	r.register_periodic("sweepy", 60, |_| async { panic!("the handler must never be reached") });

	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert_eq!(row(&sql, id).await.0, "FAILED");
	assert_eq!(successors(&sql, "sweepy").await, 1, "the row left RUNNING, so no successor");
}

/// How many `jobs` rows the periodic chain for `kind` has, the seed included.
async fn successors(sql: &SqliteStore, kind: &str) -> i64 {
	sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = ?")
		.bind(kind)
		.fetch_one(sql.read_pool())
		.await
		.unwrap()
}

/// `job_sweep`'s `LIKE` folds ASCII case, so it reclaimed a caller's `PERIODIC:…` key — the
/// permanent idempotency record "an invoice is never reported to NAV twice" rests on.
#[tokio::test]
async fn the_sweep_reclaims_only_the_lowercase_periodic_namespace() {
	let (_db, store, sql) = fresh("job-sweep-case").await;
	for key in ["periodic:x", "PERIODIC:x", "nav:inv_1"] {
		sqlx::query(
			"INSERT INTO jobs (kind, payload, dedup_key, status, run_at, created_at, done_at)
			 VALUES ('k', '', ?, 'DONE', 0, 0, 0)",
		)
		.bind(key)
		.execute(sql.write_pool())
		.await
		.unwrap();
	}
	assert_eq!(store.job_sweep(Timestamp(1)).await.unwrap(), 1);

	let left: Vec<String> = sqlx::query_scalar("SELECT dedup_key FROM jobs ORDER BY dedup_key")
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(left, vec!["PERIODIC:x".to_owned(), "nav:inv_1".to_owned()]);

	// And the guard that keeps such a key out in the first place.
	enqueue(&store, "k", "{}", Some("PERIODIC:x2"), Timestamp(0)).await.unwrap_err();
}

/// A `SEND_EMAIL` payload carries the full `{base_url}/activate?token=…` link, so a `DONE` row
/// holding it is an account-takeover credential in any backup or read-only operator query for
/// the 24 h (2 h for reset) those tokens live — and `jobs` is outside both `export_account` and
/// `anonymize_account`, so nothing else ever clears it.
#[tokio::test]
async fn a_completed_job_keeps_its_dedup_key_and_loses_its_payload() {
	let (_db, store, sql) = fresh("job-payload").await;
	let secret = r#"{"url":"https://app.example/reset-password?token=live-secret"}"#;
	let done = enqueue(&store, "mail", secret, Some("mail:1"), Timestamp(0))
		.await
		.unwrap()
		.unwrap();
	let doomed = enqueue(&store, "boom", secret, Some("boom:1"), Timestamp(0))
		.await
		.unwrap()
		.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register("mail", |_| async { Ok(()) });
	r.register("boom", |_| async { Err(Error::internal("nope")) });
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let (status, payload, key): (String, String, Option<String>) =
		sqlx::query_as("SELECT status, payload, dedup_key FROM jobs WHERE id = ?")
			.bind(done)
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(status, "DONE");
	assert_eq!(payload, "", "a DONE job never runs again and must not hold its link");
	// The once-only guarantee — "an invoice is never reported to NAV twice" — rests on
	// the key surviving `DONE`.
	assert_eq!(key.as_deref(), Some("mail:1"));

	// A FAILED job keeps its payload: it is the diagnostic, and a failed email job is one
	// that never delivered, so the link is the lesser concern next to not knowing why.
	for i in 0..DEFAULT_MAX_ATTEMPTS {
		r.tick(Timestamp((1 << 40) + i * 3600)).await.unwrap();
	}
	let (status, payload): (String, String) =
		sqlx::query_as("SELECT status, payload FROM jobs WHERE id = ?")
			.bind(doomed)
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(status, "FAILED");
	assert_eq!(payload, secret, "a failed job's payload is its diagnostic");
}

/// Nothing deleted from `jobs`, so the table grew one row per email, NAV report and PDF
/// render forever — and `issued_without_document` correlates over `jobs.payload`. The hazard
/// the retention has to respect: `dedup_key` survives `DONE` **on purpose**, and that is the
/// whole of "an invoice is never reported to NAV twice", so deleting a keyed row would
/// release its key and let a replayed enqueue file the same invoice a second time.
#[tokio::test]
async fn retention_drops_unkeyed_rows_and_never_releases_a_dedup_key() {
	let (_db, store, sql) = fresh("job-retention").await;

	let keyed = enqueue(&store, "nav", "{}", Some("nav:invoice:1"), Timestamp(0))
		.await
		.unwrap()
		.unwrap();
	let unkeyed = enqueue(&store, "mail", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	for id in [keyed, unkeyed] {
		// `job_complete` is `RUNNING`-guarded, so the row has to be claimed first.
		assert_eq!(store.job_claim(Timestamp(0)).await.unwrap().unwrap().id, id);
		store.job_complete(id, Timestamp(1_000)).await.unwrap();
	}
	// A pending row of each kind, which retention must not touch whatever its age.
	let live = enqueue(&store, "mail", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	// Nothing is old enough yet.
	assert_eq!(store.job_sweep(Timestamp(1_000)).await.unwrap(), 0, "done_at < cutoff, strictly");
	assert_eq!(store.job_sweep(Timestamp(1_001)).await.unwrap(), 1);

	let survivors: Vec<i64> = sqlx::query_scalar("SELECT id FROM jobs ORDER BY id")
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(survivors, [keyed, live], "the keyed row or the pending one was swept");

	// The once-only guarantee still holds after retention has run.
	assert!(
		enqueue(&store, "nav", "{}", Some("nav:invoice:1"), Timestamp(0))
			.await
			.unwrap()
			.is_none(),
		"retention released a dedup key and the invoice could be filed twice"
	);
}

/// A *periodic* successor's key is a scheduling token, not an idempotency record — see
/// `job::PERIODIC_KEY_PREFIX`. `ALERT_SWEEP` runs every 60s, so before retention could
/// reclaim that namespace the framework minted one permanently undeletable `DONE` row per
/// minute: ~525k rows a year on an idle deployment. A `FAILED` row is swept too, so
/// `A-JOB-FAILED` can eventually clear.
#[tokio::test]
async fn retention_reclaims_a_spent_periodic_key_and_failed_rows() {
	let (_db, store, sql) = fresh("job-retention-periodic").await;

	let periodic = reserved(&store, "ALERT_SWEEP", "periodic:ALERT_SWEEP:60", Timestamp(0)).await;
	let nav = enqueue(&store, "nav", "{}", Some("nav:invoice:1"), Timestamp(0))
		.await
		.unwrap()
		.unwrap();
	let failed = enqueue(&store, "mail", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	for id in [periodic, nav] {
		assert_eq!(store.job_claim(Timestamp(0)).await.unwrap().unwrap().id, id);
		store.job_complete(id, Timestamp(1_000)).await.unwrap();
	}
	assert_eq!(store.job_claim(Timestamp(0)).await.unwrap().unwrap().id, failed);
	store.job_terminate(failed, Timestamp(1_000), "gave up", None).await.unwrap();

	assert_eq!(store.job_sweep(Timestamp(1_001)).await.unwrap(), 2);
	let survivors: Vec<i64> = sqlx::query_scalar("SELECT id FROM jobs ORDER BY id")
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(survivors, [nav], "a handler-supplied dedup key was released");

	// The reclaimed namespace is reusable; the NAV one still is not.
	assert!(
		store
			.job_enqueue("ALERT_SWEEP", "{}", Some("periodic:ALERT_SWEEP:60"), Timestamp(0), None)
			.await
			.unwrap()
			.is_some()
	);
	assert!(
		enqueue(&store, "nav", "{}", Some("nav:invoice:1"), Timestamp(0))
			.await
			.unwrap()
			.is_none()
	);
}

/// `A-JOB-FAILED` had no age bound while nothing ever deleted a `FAILED` row, so one
/// `SEND_EMAIL` that failed a year ago — or one deliberate `Nav::cancel_filing` — pinned
/// `/api/admin/stats` at ERROR forever, and an always-on error indicator is one nobody reads.
#[tokio::test]
async fn a_stale_failure_no_longer_raises_a_job_failed() {
	let (db, store, sql) = fresh("alert-job-failed-window").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();

	let now = Timestamp::now();
	let id = enqueue(&store, "mail", "{}", None, now).await.unwrap().unwrap();
	store.job_claim(now).await.unwrap().unwrap();
	store.job_terminate(id, now, "gave up", None).await.unwrap();

	let raised =
		|alerts: &[mintworks_core::alert::Alert]| alerts.iter().any(|a| a.code == "A-JOB-FAILED");
	assert!(
		raised(&mintworks_core::alert::alerts(&app).await.unwrap()),
		"a fresh failure is silent"
	);

	// `jobs.failed_alert_hours` defaults to 24; age the row past it. **Both** timestamps: the
	// window is on the newest *transition*, not the newest enqueue.
	let age = |created: i64, done: i64| {
		sqlx::query("UPDATE jobs SET created_at = ?, done_at = ? WHERE id = ?")
			.bind(now.0 - created)
			.bind(now.0 - done)
			.bind(id)
			.execute(sql.write_pool())
	};
	age(40 * 3600, 40 * 3600).await.unwrap();
	assert!(
		!raised(&mintworks_core::alert::alerts(&app).await.unwrap()),
		"a failure older than the window still pins the dashboard at ERROR"
	);

	// The converse, and the reason the window moved off `created_at`: an operator calling
	// `Nav::cancel_filing` today on a job enqueued three days ago fails it *now*. Bounding on
	// the enqueue hid the cancelled statutory filing the alert exists to surface.
	age(72 * 3600, 0).await.unwrap();
	assert!(
		raised(&mintworks_core::alert::alerts(&app).await.unwrap()),
		"a failure that happened just now was aged out by its enqueue time"
	);
}

/// `/readyz` reports the *framework* module's version, and an unmigrated database is genuinely
/// version 0 rather than an error — the two states an operator most needs to tell apart.
#[tokio::test]
async fn db_version_reports_the_framework_module_and_zero_when_absent() {
	let (_db, store, sql) = fresh("db-version").await;
	assert!(store.db_version().await.unwrap() > 0);

	// A consumer module's row is not the answer, however high its version.
	sqlx::query("INSERT INTO schema_version (module, version, updated_at) VALUES ('myapp', 9, 0)")
		.execute(sql.write_pool())
		.await
		.unwrap();
	assert_eq!(store.db_version().await.unwrap(), mintworks_store_sqlite::schema::VERSION);

	sqlx::query("DELETE FROM schema_version WHERE module = 'mintworks'")
		.execute(sql.write_pool())
		.await
		.unwrap();
	assert_eq!(store.db_version().await.unwrap(), 0, "an absent row is genuinely version 0");
}

/// This branch used a bare `?` on `terminate`, so a transient writer error left the row
/// `RUNNING` — invisible to `claim`, which selects only `PENDING` — with its `dedup_key`
/// still held, neither runnable nor reclaimable until the next process start. It goes through
/// `terminate_hard` now, which is what leaves the row `FAILED` here. The key it keeps is
/// deliberate — see `a_terminal_failure_keeps_the_dedup_key`.
#[tokio::test]
async fn unknown_kind_fails_without_retrying_and_keeps_its_dedup_key() {
	let (_db, store, sql) = fresh("job-unknown-kind").await;
	let id = enqueue(&store, "nobody", "{}", Some("k"), Timestamp(0)).await.unwrap().unwrap();
	assert!(Runner::new(Arc::clone(&store)).tick(Timestamp(0)).await.unwrap());
	// `Error::Unsupported` is `Retry::Never`: terminal on attempt one, no backoff.
	let (status, attempts, _) = row(&sql, id).await;
	assert_eq!((status.as_str(), attempts), ("FAILED", 1));

	let key: Option<String> = sqlx::query_scalar("SELECT dedup_key FROM jobs WHERE id = ?")
		.bind(id)
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(key, Some("k".to_owned()));
	assert!(
		enqueue(&store, "nobody", "{}", Some("k"), Timestamp(0))
			.await
			.unwrap()
			.is_none()
	);
}

/// The chain has to survive its own ticks: each occurrence is what schedules the next,
/// so one lost reschedule stops `FETCH_RATES` (and every other cron kind) for good.
#[tokio::test]
async fn a_periodic_chain_survives_two_ticks() {
	let (_db, store, sql) = fresh("job-two-ticks").await;
	enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register_periodic("sweep", 60, |_| async { Ok(()) });
	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert!(r.tick(Timestamp(60)).await.unwrap());

	let third: i64 =
		sqlx::query_scalar("SELECT run_at FROM jobs WHERE kind = 'sweep' AND status = 'PENDING'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(third, 120);
}

/// Mints a `periodic:`-prefixed dedup key, which `job::enqueue` reserves for the runner's own
/// reschedule. Tests that simulate a collision on one have to go straight to the store.
async fn reserved(store: &Arc<dyn CoreStore>, kind: &str, key: &str, run_at: Timestamp) -> i64 {
	store.job_enqueue(kind, "{}", Some(key), run_at, None).await.unwrap().unwrap()
}

/// A periodic chain that spends every attempt must still leave a successor. Nothing but
/// `seed_periodic` re-seeds one, and that runs from `AppBuilder::on_init` only — so eight
/// consecutive failures killed `NAV_SWEEP` for the life of the process.
#[tokio::test]
async fn a_periodic_chain_that_terminates_still_leaves_a_successor() {
	let (_db, store, sql) = fresh("job-terminated-chain").await;
	enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	// `Retry::Backoff`: the point of the test is a chain that spends every attempt.
	r.register_periodic("sweep", 60, |_| async { Err(Error::Unavailable("nope".to_owned())) });
	// Step past the backoff cap each time so the row is always claimable again.
	for i in 0..DEFAULT_MAX_ATTEMPTS {
		assert!(r.tick(Timestamp((1 << 40) + i * 3600)).await.unwrap());
	}

	let failed: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'sweep' AND status='FAILED'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(failed, 1, "the chain did terminate");
	let pending: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'sweep' AND status = 'PENDING'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(pending, 1, "a terminated periodic chain must re-seed itself");
}

/// The backoff runs from the end of the handler, not the tick's start. A 30 s NAV timeout
/// otherwise put the first four retries in the past, and `claim` fired them back-to-back.
#[tokio::test]
async fn the_backoff_starts_from_the_end_of_the_handler() {
	let (_db, store, sql) = fresh("job-backoff-origin").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	// `job_fail` only matches a `RUNNING` row, so claim it first.
	store.job_claim(Timestamp(0)).await.unwrap();
	let job = Job { id, kind: "boom".into(), payload: "{}".into(), attempts: 1, origin: None };
	Runner::new(Arc::clone(&store))
		.fail(&job, Timestamp(100), 30, DEFAULT_MAX_ATTEMPTS, 3600, "timeout", None, None)
		.await
		.unwrap();
	// The same id-keyed jitter `Runner::fail` adds, so the assertion stays on the origin.
	let base = backoff_secs(1, 3600);
	assert_eq!(row(&sql, id).await.2, 100 + 30 + base + id.rem_euclid(base / 4 + 1));
}

/// `Error::RateLimit(n)` carried NAV's own `Retry-After` and the runner ignored the number, so
/// a throttled job retried on `2^attempts` and earned another 429. The upstream's delay wins
/// when it is longer than ours; the jitter and the `elapsed` offset are unchanged.
#[tokio::test]
async fn a_rate_limited_job_waits_the_delay_the_upstream_named() {
	let (_db, store, sql) = fresh("job-rate-limited").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	store.job_claim(Timestamp(0)).await.unwrap();
	let job = Job { id, kind: "boom".into(), payload: "{}".into(), attempts: 1, origin: None };
	Runner::new(Arc::clone(&store))
		.fail(&job, Timestamp(100), 0, DEFAULT_MAX_ATTEMPTS, 3600, "throttled", None, Some(300))
		.await
		.unwrap();
	let jitter = id.rem_euclid(300 / 4 + 1);
	assert_eq!(row(&sql, id).await.2, 100 + 300 + jitter);
}

/// A poll that NAV has not answered yet used to return `Err(Unavailable)`: it wrote
/// `last_error`, so `job_retrying_kinds` counted it and `A-JOB-STALE` fired on a job doing
/// exactly what it was asked to. `Next::Again` is a success carrying a schedule instead.
#[tokio::test]
async fn a_deferred_job_is_not_a_retrying_one() {
	let (_db, store, sql) = fresh("job-defer").await;
	let id = enqueue(&store, "later", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	// A failure first, so the deferral has a `last_error` to clear.
	let mut r = Runner::new(Arc::clone(&store));
	r.register("later", |_| async { Err(Error::Unavailable("not yet".into())) });
	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert_eq!(store.job_retrying_kinds().await.unwrap(), vec!["later".to_owned()]);

	let mut r = Runner::new(Arc::clone(&store));
	r.register_next("later", |_| async { Ok(Next::Again { at: Timestamp(9_000) }) });
	assert!(r.tick(Timestamp(1_000)).await.unwrap());

	let (status, attempts, run_at) = row(&sql, id).await;
	assert_eq!(status, "PENDING");
	assert_eq!(run_at, 9_000, "the handler's own schedule, not the runner's backoff");
	assert_eq!(attempts, 2, "a deferral is still an execution, so the ceiling still bounds it");
	let last_error: Option<String> = sqlx::query_scalar("SELECT last_error FROM jobs WHERE id = ?")
		.bind(id)
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(last_error, None, "nothing is wrong with this row");
	assert!(store.job_retrying_kinds().await.unwrap().is_empty(), "so it is not retrying");
}

/// `Next::Again` mints no periodic successor, exactly like `Failure::Live`: the row it
/// deferred still carries the chain, and a second one would double the schedule permanently.
#[tokio::test]
async fn a_deferred_periodic_job_mints_no_successor() {
	let (_db, store, sql) = fresh("job-defer-periodic").await;
	store.job_seed_periodic("beat", Timestamp(0)).await.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register_next("beat", |_| async { Ok(Next::Again { at: Timestamp(9_000) }) });
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'beat'")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(rows, 1, "the deferred row is the chain");
}

/// A row terminated mid-handler stays terminal: `job_defer` is `RUNNING`-guarded for the reason
/// `job_complete` is.
#[tokio::test]
async fn a_terminated_row_is_not_revived_by_a_deferral() {
	let (_db, store, sql) = fresh("job-defer-terminated").await;
	let id = enqueue(&store, "later", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	store.job_claim(Timestamp(0)).await.unwrap();
	store.job_terminate(id, Timestamp(1), "stopped", Some("E-X")).await.unwrap();

	assert_eq!(store.job_defer(id, Timestamp(9_000)).await.unwrap(), 0);
	assert_eq!(row(&sql, id).await.0, "FAILED", "it must stay terminal");
}

/// `DONE` rows keep their `dedup_key`, so a replayed same-second key makes the reschedule a
/// silent no-op. The tick still succeeds; the collision is the signal.
///
/// Which collision it is decides the chain. A *live* row on the key already carries it. A
/// *spent* one carries nothing, so silently dropping the reschedule there stopped the cron for
/// good — the one-second step is what walks past it. Spent rows on *both* candidate keys is
/// genuinely dead until the next process start, and the second `enqueue`'s return used to be
/// discarded, so it died without even the `error!` its `has_live` sibling logs.
#[tokio::test]
async fn a_taken_dedup_key_makes_the_reschedule_a_no_op() {
	// (label, keys already taken and whether each is spent, run_at of every PENDING row after)
	for (n, (label, taken, want)) in [
		("a live row holds the key", &[("periodic:sweep:60", false)][..], &[999_i64][..]),
		("a spent row holds the key", &[("periodic:sweep:60", true)], &[61]),
		(
			"spent rows hold both candidate keys",
			&[("periodic:sweep:60", true), ("periodic:sweep:61", true)],
			&[],
		),
	]
	.into_iter()
	.enumerate()
	{
		let (_db, store, sql) = fresh(&format!("job-key-collision-{n}")).await;
		enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();
		for (key, spent) in taken {
			let held = reserved(&store, "sweep", key, Timestamp(999)).await;
			if *spent {
				sqlx::query("UPDATE jobs SET status = 'DONE' WHERE id = ?")
					.bind(held)
					.execute(sql.write_pool())
					.await
					.unwrap();
			}
		}

		let mut r = Runner::new(Arc::clone(&store));
		r.register_periodic("sweep", 60, |_| async { Ok(()) });
		// The tick still succeeds — the handler ran, and its success is not the reschedule's
		// to undo.
		assert!(r.tick(Timestamp(0)).await.unwrap(), "{label}");

		let pending: Vec<i64> = sqlx::query_scalar(
			"SELECT run_at FROM jobs WHERE kind = 'sweep' AND status = 'PENDING' ORDER BY run_at",
		)
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
		assert_eq!(pending, want, "{label}");
		assert!(
			store
				.job_enqueue("sweep", "{}", Some("periodic:sweep:60"), Timestamp(60), None)
				.await
				.unwrap()
				.is_none(),
			"{label}: the key stays taken, so no second occurrence can be minted",
		);
	}
}

/// A fixed dedup key on the seed made it a one-shot: the key outlives `DONE`, so every
/// later boot collided and a chain that had stopped stayed stopped. `has_live` is the
/// guard instead — this is the shape `mintworks_nav::job::seed` uses.
#[tokio::test]
async fn a_has_live_guarded_seed_revives_a_dead_chain() {
	let (_db, store, sql) = fresh("job-guarded-seed").await;

	let seed = |store: Arc<dyn CoreStore>| async move {
		if !has_live(&store, "sweep", None).await.unwrap() {
			enqueue(&store, "sweep", "{}", None, Timestamp(0)).await.unwrap();
		}
	};

	seed(Arc::clone(&store)).await;
	// A live chain is not re-seeded.
	seed(Arc::clone(&store)).await;
	let live: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'sweep'")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(live, 1);

	// The chain dies — the last occurrence is `DONE` and nothing succeeded it.
	sqlx::query("UPDATE jobs SET status = 'DONE' WHERE kind = 'sweep'")
		.execute(sql.write_pool())
		.await
		.unwrap();
	seed(Arc::clone(&store)).await;
	let revived: i64 =
		sqlx::query_scalar("SELECT count(*) FROM jobs WHERE kind = 'sweep' AND status = 'PENDING'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(revived, 1, "the next boot re-enqueues rather than colliding forever");
}

/// A panic in one handler used to end `run()` permanently: every later job stopped and
/// the claimed row stayed `RUNNING`, still holding its dedup key.
#[tokio::test]
async fn a_panicking_handler_fails_only_its_own_job() {
	let (_db, store, sql) = fresh("job-panicking-handler").await;
	let boom = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	// Due only after the loop below, so the loop's ticks can only pick up `boom`.
	let fine = enqueue(&store, "fine", "{}", None, Timestamp(1 << 41)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register("boom", |_| async { panic!("handler exploded") });
	r.register("fine", |_| async { Ok(()) });

	// Spend every attempt: a handler that panics every time terminates like any other
	// repeatedly failing job instead of looping.
	for i in 0..DEFAULT_MAX_ATTEMPTS {
		assert!(r.tick(Timestamp((1 << 40) + i * 3600)).await.unwrap());
	}
	let (status, attempts, _) = row(&sql, boom).await;
	assert_eq!((status.as_str(), attempts), ("FAILED", DEFAULT_MAX_ATTEMPTS));

	// The runner is still working: the following job runs.
	assert!(r.tick(Timestamp(1 << 41)).await.unwrap());
	assert_eq!(row(&sql, fine).await.0, "DONE");
}

/// A crash between `claim` and `complete` leaves the row `RUNNING`, and `claim` only ever
/// looks at `PENDING`. Without the reclaim the job is stranded for good.
#[tokio::test]
async fn a_running_row_is_reclaimed_at_startup() {
	let (_db, store, _sql) = fresh("job-reclaim").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	let r = Runner::new(Arc::clone(&store));

	assert_eq!(r.claim(Timestamp(0)).await.unwrap().map(|j| j.id), Some(id));
	assert!(r.claim(Timestamp(0)).await.unwrap().is_none(), "a RUNNING row is not claimable");

	assert_eq!(r.reclaim().await.unwrap(), 1);
	assert_eq!(r.claim(Timestamp(0)).await.unwrap().map(|j| j.id), Some(id));
}

/// A `0` timeout means no deadline bounds the handler, so only a boot may take its row back.
#[tokio::test]
async fn the_live_reclaim_skips_a_kind_with_no_timeout() {
	let (_db, store, sql) = fresh("job-reclaim-live").await;
	settings(Arc::clone(&store))
		.set("jobs.timeout_secs.unbounded", "0", None)
		.await
		.unwrap();
	let bounded = enqueue(&store, "bounded", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	let unbounded = enqueue(&store, "unbounded", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	let mut r = Runner::new(Arc::clone(&store));
	r.register("bounded", |_| async { Ok(()) });
	r.register("unbounded", |_| async { Ok(()) });
	r.claim(Timestamp(0)).await.unwrap().unwrap();
	r.claim(Timestamp(0)).await.unwrap().unwrap();

	assert_eq!(r.reclaim_live().await.unwrap(), 1);
	assert_eq!(row(&sql, bounded).await.0, "PENDING");
	assert_eq!(row(&sql, unbounded).await.0, "RUNNING");

	assert_eq!(r.reclaim().await.unwrap(), 1, "the boot pass covers every kind");
	assert_eq!(row(&sql, unbounded).await.0, "PENDING");
}

/// One outcome per state of the key, in `ensure`'s own order.
#[tokio::test]
async fn ensure_answers_for_each_state_of_the_key() {
	let (_db, store, sql) = fresh("job-ensure").await;

	let queued = ensure(&store, "E", "{}", "k", Timestamp(100), false).await.unwrap();
	assert_eq!(queued, Ensured::Queued);
	let id: i64 = sqlx::query_scalar("SELECT id FROM jobs WHERE dedup_key = 'k'")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();

	// `PENDING`: only `wake` moves it, so a supervisor cannot defeat a backoff.
	let live = ensure(&store, "E", "{}", "k", Timestamp(50), false).await.unwrap();
	assert_eq!((live, row(&sql, id).await.2), (Ensured::Live, 100));
	let live = ensure(&store, "E", "{}", "k", Timestamp(50), true).await.unwrap();
	assert_eq!((live, row(&sql, id).await.2), (Ensured::Live, 50));

	// `RUNNING`.
	store.job_claim(Timestamp(50)).await.unwrap().unwrap();
	let live = ensure(&store, "E", "{}", "k", Timestamp(60), true).await.unwrap();
	assert_eq!((live, row(&sql, id).await), (Ensured::Live, ("RUNNING".to_owned(), 1, 50)));

	// `DONE`, then `FAILED`: back to `PENDING` with the attempts cleared and the payload given.
	store.job_complete(id, Timestamp(60)).await.unwrap();
	let revived = ensure(&store, "E", "{\"a\":1}", "k", Timestamp(70), false).await.unwrap();
	assert_eq!((revived, row(&sql, id).await), (Ensured::Revived, ("PENDING".to_owned(), 0, 70)));
	let job = store.job_claim(Timestamp(70)).await.unwrap().unwrap();
	assert_eq!(job.payload, "{\"a\":1}");
	store.job_terminate(id, Timestamp(80), "boom", None).await.unwrap();
	let revived = ensure(&store, "E", "{}", "k", Timestamp(90), false).await.unwrap();
	assert_eq!((revived, row(&sql, id).await), (Ensured::Revived, ("PENDING".to_owned(), 0, 90)));

	assert!(ensure(&store, "E", "{}", "periodic:x", Timestamp(0), false).await.is_err());
}

/// `job_revive` refuses another kind's row, so a finished holder used to read as `Live` forever.
#[tokio::test]
async fn ensure_errors_when_key_held_by_other_kind() {
	let (_db, store, _sql) = fresh("job-ensure-kind").await;
	let id = enqueue(&store, "A", "{}", Some("k"), Timestamp(0)).await.unwrap().unwrap();
	store.job_claim(Timestamp(0)).await.unwrap().unwrap();
	store.job_complete(id, Timestamp(1)).await.unwrap();
	assert!(ensure(&store, "B", "{}", "k", Timestamp(2), false).await.is_err());
}

/// The liveness read ignored kind, so another kind's live row read as `Live` and was woken.
#[tokio::test]
async fn ensure_errors_when_key_held_by_live_other_kind() {
	let (_db, store, sql) = fresh("job-ensure-live-kind").await;
	let id = enqueue(&store, "A", "{}", Some("k"), Timestamp(50)).await.unwrap().unwrap();
	assert!(ensure(&store, "B", "{}", "k", Timestamp(2), true).await.is_err());
	assert_eq!(row(&sql, id).await, ("PENDING".to_owned(), 0, 50), "nothing was woken");
}

/// `enqueue_as` may queue a periodic kind; its confined run must not start a framework chain.
#[tokio::test]
async fn a_confined_periodic_run_mints_no_successor() {
	let (_db, store, sql) = fresh("job-confined-periodic").await;
	let user = Ctx { actor: Actor::User { account_id: 1 }, ..Ctx::system("t").with_org(10) };
	enqueue_as(&store, &user, "sweep", "{}", None, Timestamp(0))
		.await
		.unwrap()
		.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register_periodic("sweep", 60, |_| async { Ok(()) });
	r.confinable("sweep");
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let rows: Vec<String> = sqlx::query_scalar("SELECT status FROM jobs WHERE kind = 'sweep'")
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(rows, ["DONE"]);
}

/// Only the script runner reads `Job::origin`, so a native handler ran a confined row unconfined.
#[tokio::test]
async fn a_confined_row_fails_unless_the_kind_is_confinable() {
	let (_db, store, sql) = fresh("job-confinable").await;
	let user = Ctx { actor: Actor::User { account_id: 1 }, ..Ctx::system("t").with_org(10) };
	let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
	for confinable in [false, true] {
		let id = enqueue_as(&store, &user, "plain", "{}", None, Timestamp(0))
			.await
			.unwrap()
			.unwrap();
		let mut r = Runner::new(Arc::clone(&store));
		let n = Arc::clone(&ran);
		r.register("plain", move |_| {
			n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			async { Ok(()) }
		});
		if confinable {
			r.confinable("plain");
		}
		assert!(r.tick(Timestamp(0)).await.unwrap());
		let want = if confinable { "DONE" } else { "FAILED" };
		assert_eq!(row(&sql, id).await.0, want);
		assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), usize::from(confinable));
	}
}

/// A confined job with no account to act for skipped the run-time membership re-check.
#[tokio::test]
async fn enqueue_as_refuses_a_ctx_with_no_account() {
	let (_db, store, _sql) = fresh("job-confined-noacc").await;
	let ctx = Ctx { escalated: true, ..Ctx::system("t").with_org(10) };
	let err = enqueue_as(&store, &ctx, "A", "{}", None, Timestamp(0)).await.unwrap_err();
	assert_eq!(err.parts().1, "E-AUTH-FORBIDDEN");
}

/// `as_system` re-actored a key ctx to `System` and dropped `key_id`, so revoking the key left
/// the escalated ctx's jobs running.
#[tokio::test]
async fn an_escalated_key_ctx_records_its_key_on_the_job() {
	let (_db, store, _sql) = fresh("job-escalated-key").await;
	let key = Ctx { actor: Actor::Key { account_id: 1, key_id: 7 }, ..Ctx::system("t") }
		.with_org(10)
		.as_system("t");
	enqueue_as(&store, &key, "A", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	let job = store.job_claim(Timestamp(0)).await.unwrap().unwrap();
	assert_eq!(job.origin.and_then(|o| o.key_id), Some(7));
}

#[tokio::test]
async fn enqueue_refuses_confined_prefix() {
	let (_db, store, _sql) = fresh("job-confined-prefix").await;
	for key in ["confined:1:nav", "CONFINED:1:nav"] {
		assert!(enqueue(&store, "A", "{}", Some(key), Timestamp(0)).await.is_err(), "{key}");
	}
}

/// A confined key shared the framework's namespace, so a script could take `nav:invoice:…` first.
#[tokio::test]
async fn enqueue_as_namespaces_key_per_org() {
	let (_db, store, sql) = fresh("job-confined-ns").await;
	let user = |org| Ctx { actor: Actor::User { account_id: 1 }, ..Ctx::system("t").with_org(org) };
	for org in [10, 11] {
		let id = enqueue_as(&store, &user(org), "A", "{}", Some("nav:x"), Timestamp(0)).await;
		assert!(id.unwrap().is_some(), "org {org}");
	}
	assert!(enqueue(&store, "A", "{}", Some("nav:x"), Timestamp(0)).await.unwrap().is_some());
	let key: String = sqlx::query_scalar("SELECT dedup_key FROM jobs WHERE confined_org_id = 10")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(key, "confined:10:nav:x");
}

/// Nothing could stop the runner — `run` was an unconditional loop and `AppBuilder::run` served
/// with no graceful shutdown — so every rolling deploy was a crash: the handler in flight died
/// and re-ran from the top at the next boot's `reclaim`.
#[tokio::test]
async fn a_shutdown_lets_the_job_in_hand_finish_and_claims_no_more() {
	let (_db, store, sql) = fresh("job-shutdown").await;
	let running = enqueue(&store, "slow", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	let queued = enqueue(&store, "slow", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	r.register("slow", |_| async {
		tokio::time::sleep(std::time::Duration::from_millis(300)).await;
		Ok(())
	});
	let stop = r.stopper();
	let worker = tokio::spawn(Arc::new(r).run(0));

	// Ordered on the row actually being claimed, not on a sleep: signalling before the worker
	// has started would pass without exercising anything.
	while row(&sql, running).await.0 != "RUNNING" {
		tokio::time::sleep(std::time::Duration::from_millis(5)).await;
	}
	stop.send_replace(true);
	worker.await.unwrap();

	assert_eq!(row(&sql, running).await.0, "DONE", "the job in hand is finished, not abandoned");
	assert_eq!(row(&sql, queued).await.0, "PENDING", "a stopping worker claims no more");
}

/// The key is a permanent idempotency record, so a terminal failure keeps it: "an invoice is
/// never reported to NAV twice" has to hold across termination too, or a replayed enqueue
/// files it a second time. Re-driving a terminal job is an explicit reset of that row.
#[tokio::test]
async fn a_terminal_failure_keeps_the_dedup_key() {
	let (_db, store, sql) = fresh("job-terminal-release").await;
	let key = "nav:invoice:1";
	let id = enqueue(&store, "NAV_REPORT", "{}", Some(key), Timestamp(0))
		.await
		.unwrap()
		.unwrap();
	assert!(
		enqueue(&store, "NAV_REPORT", "{}", Some(key), Timestamp(0))
			.await
			.unwrap()
			.is_none(),
		"the key is held while the job can still run"
	);

	// Claimed first: `terminate` is `RUNNING`-guarded, exactly as `job_complete` and `job_fail`
	// are. Every real caller (`Runner::fail`, `Runner::terminate_hard`) holds a claimed row.
	assert_eq!(store.job_claim(Timestamp(0)).await.unwrap().map(|j| j.id), Some(id));
	Runner::new(Arc::clone(&store))
		.terminate(id, Timestamp(0), "nav unreachable", None)
		.await
		.unwrap();

	assert_eq!(status_and_key(&sql, id).await, ("FAILED".to_owned(), Some(key.to_owned())));
	assert!(
		enqueue(&store, "NAV_REPORT", "{}", Some(key), Timestamp(0))
			.await
			.unwrap()
			.is_none(),
		"a terminal row still holds the key, so the filing cannot be enqueued twice"
	);
}

/// The at-most-once side of the queue: once a handler has succeeded, the row must be
/// `DONE` even if the periodic reschedule beside it fails — otherwise it stays `RUNNING`,
/// `claim` never sees it again, and the next process start's `reclaim` runs the handler a
/// **second** time. For `SEND_EMAIL` that is a second delivery.
#[tokio::test]
async fn a_succeeded_handler_never_runs_twice_across_a_reclaim() {
	use std::sync::atomic::{AtomicUsize, Ordering};

	let (_db, store, sql) = fresh("job-at-most-once").await;
	let id = enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0))
		.await
		.unwrap()
		.unwrap();

	// The key the reschedule will want, already held by a live row, so the reschedule
	// takes its collision branch while the handler has already succeeded. (A period of 0
	// no longer collides with this row's own key: `reschedule` floors the step at one
	// second past the handler, or a periodic job would re-claim itself immediately.)
	enqueue(&store, "sweep", "{}", Some("sweep:1"), Timestamp(999))
		.await
		.unwrap()
		.unwrap();

	let runs = Arc::new(AtomicUsize::new(0));
	let mut r = Runner::new(Arc::clone(&store));
	let counter = Arc::clone(&runs);
	r.register_periodic("sweep", 0, move |_| {
		let counter = Arc::clone(&counter);
		async move {
			counter.fetch_add(1, Ordering::SeqCst);
			Ok(())
		}
	});

	assert!(r.tick(Timestamp(0)).await.unwrap());
	assert_eq!(row(&sql, id).await.0, "DONE", "a succeeded handler must leave DONE");

	// A restart: nothing to reclaim, so nothing re-runs.
	assert_eq!(r.reclaim().await.unwrap(), 0);
	assert_eq!(runs.load(Ordering::SeqCst), 1, "the handler ran exactly once");
}

/// `next` was `now + period` with `now` captured before the handler ran, so a handler
/// that outran its period scheduled its successor into the past — `claim` took it
/// immediately and the "hourly" chain became a continuous loop. `NAV_SWEEP` during a NAV
/// outage is exactly that: a self-inflicted hammering of a government API.
#[tokio::test]
async fn a_handler_that_outruns_its_period_does_not_reschedule_into_the_past() {
	let (_db, store, sql) = fresh("job-outruns-period").await;
	enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	// One second of period against a handler that takes longer than that.
	r.register_periodic("sweep", 1, |_| async {
		tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
		Ok(())
	});
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let next: i64 =
		sqlx::query_scalar("SELECT run_at FROM jobs WHERE kind = 'sweep' AND status = 'PENDING'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(next, 2, "the successor must fall strictly after the handler finished");
	// And it is not claimable at the moment the handler ended, which is what spun.
	assert!(!r.tick(Timestamp(1)).await.unwrap());
}

// ---------------------------------------------------------------- audit trail

async fn one_row(sql: &SqliteStore) -> (Option<i64>, Option<i64>, String, Option<String>, String) {
	sqlx::query_as("SELECT account_id, org_id, entity, entity_id, action FROM audit_logs")
		.fetch_one(sql.read_pool())
		.await
		.unwrap()
}

async fn detail_of(sql: &SqliteStore) -> Option<String> {
	sqlx::query_scalar("SELECT detail FROM audit_logs")
		.fetch_one(sql.read_pool())
		.await
		.unwrap()
}

#[tokio::test]
async fn a_row_lands_with_the_actor_and_the_target() {
	let (_db, store, sql) = fresh("audit-actor").await;
	let ctx = Ctx {
		actor: Actor::User { account_id: 42 },
		org_id: Some(7),
		ip: Some("2001:db8::1".parse().unwrap()),
		auth_at: None,
		ses: None,
		request_id: "req-1".to_owned(),
		on_behalf_of: None,
		escalated: false,
		impersonated: false,
		via_key_id: None,
	};
	audit::log(&store, &ctx, "invoice", Some("inv_x"), "ISSUE", None).await;

	assert_eq!(
		one_row(&sql).await,
		(Some(42), Some(7), "invoice".to_owned(), Some("inv_x".to_owned()), "ISSUE".to_owned())
	);
	// The audit trail keeps the *full* address; only `ratelimit::bucket_key` masks it.
	let ip: Option<String> = sqlx::query_scalar("SELECT ip FROM audit_logs")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(ip.as_deref(), Some("2001:db8::1"));
}

/// `Ctx::system` builds from scratch, so escalating with it dropped the account, the IP and the
/// request id at once and every row a checkout wrote was unattributable.
#[tokio::test]
async fn an_escalated_call_still_names_the_account_that_made_it() {
	let (_db, store, sql) = fresh("audit-escalated").await;
	let ctx = Ctx {
		actor: Actor::User { account_id: 42 },
		org_id: Some(7),
		ip: Some("2001:db8::1".parse().unwrap()),
		auth_at: None,
		ses: None,
		request_id: "req-1".to_owned(),
		on_behalf_of: None,
		escalated: false,
		impersonated: false,
		via_key_id: None,
	}
	.as_system("checkout");
	audit::log(&store, &ctx, "invoice", Some("inv_x"), "ISSUE", None).await;

	assert_eq!(one_row(&sql).await.0, Some(42), "the acting human, not NULL");
	// `detail.source` still says *through what*, so the two are distinguishable.
	assert_eq!(detail_of(&sql).await.as_deref(), Some(r#"{"source":"checkout"}"#));
	let (ip, request_id): (Option<String>, Option<String>) =
		sqlx::query_as("SELECT ip, request_id FROM audit_logs")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!((ip.as_deref(), request_id.as_deref()), (Some("2001:db8::1"), Some("req-1")));
}

#[tokio::test]
async fn a_second_escalation_keeps_the_account_the_first_one_recorded() {
	let (_db, store, sql) = fresh("audit-escalated-twice").await;
	let ctx = Ctx {
		actor: Actor::User { account_id: 42 },
		org_id: Some(7),
		ip: None,
		auth_at: None,
		ses: None,
		request_id: "req-1".to_owned(),
		on_behalf_of: None,
		escalated: false,
		impersonated: false,
		via_key_id: None,
	}
	.as_system("checkout")
	.as_system("payment");
	audit::log(&store, &ctx, "invoice", Some("inv_x"), "ISSUE", None).await;

	assert_eq!(one_row(&sql).await.0, Some(42), "the acting human, not NULL");
	assert_eq!(detail_of(&sql).await.as_deref(), Some(r#"{"source":"payment"}"#));
}

/// The nine unauthenticated handlers used to build `Ctx::system`, and `System` is the
/// *most* privileged actor there is — `require_operator` grants it unconditionally and
/// `require_stepup` exempts it. `Actor::Public` is what they carry now, and both gates must
/// refuse it.
#[tokio::test]
async fn both_authorization_gates_refuse_an_anonymous_caller() {
	use mintworks_core::auth_mw::{require_operator, require_stepup};

	let db = TmpDb::new("actor-public");
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::new(sql) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();

	let public = Ctx::public("auth.login");
	assert_eq!(require_operator(&app, &public).await.unwrap_err().parts().1, "E-AUTH-FORBIDDEN");
	assert_eq!(
		require_stepup(&app, &public).await.unwrap_err().parts().1,
		"E-AUTH-STEPUP-IMPOSSIBLE"
	);
	assert_eq!(public.actor.account_id(), None, "an anonymous caller names no account");

	// The application's own code is still trusted by both, which is what `System` is for.
	let system = Ctx::system("nav_sweep");
	assert!(require_operator(&app, &system).await.is_ok());
	assert!(require_stepup(&app, &system).await.is_ok());
}

/// The admin view names the environment as a value's source but never returns the value; a row
/// written over it is returned again.
#[tokio::test]
async fn the_settings_admin_hides_an_environment_value() {
	use mintworks_core::settings_admin;
	const NAME: &str = "the_settings_admin_hides_an_environment_value";
	if reexec(NAME, "ADMIN_ALERT_INTERVAL_MINUTES", "30") {
		return;
	}
	let (_db, app, _sql) = authz_app("settings-admin-env").await;
	let sys = Ctx::system("test");
	let key = "admin.alert_interval_minutes";
	let item = settings_admin::get(&app, &sys, key).await.unwrap();
	assert_eq!((item.value, item.source), (None, "env"));
	assert_eq!(app.settings.int(key).await.unwrap(), 30);
	let listed = settings_admin::list(&app, &sys).await.unwrap();
	assert!(listed.iter().any(|i| i.key == key && i.value.is_none()));

	let item = settings_admin::put(&app, &sys, key, Some(Some(&serde_json::json!(45))))
		.await
		.unwrap();
	assert_eq!(
		(item.value, item.source),
		(Some(mintworks_core::settings::SettingValue::Int(45)), "db")
	);
	let secret = settings_admin::get(&app, &sys, mintworks_core::auth_mw::JWT_SECRET_KEY).await;
	assert_eq!(secret.unwrap_err().parts().1, "E-CORE-SETTING");
}

#[tokio::test]
async fn the_settings_admin_names_an_application_default_and_refuses_a_blank_required_key() {
	use mintworks_core::settings::SettingValue;
	use mintworks_core::settings_admin;
	static REQ: &[SettingDef] = &[SettingDef::text("app.req", "x", "Required.").required()];
	let builder = AppBuilder::new()
		.settings(REQ)
		.setting_default("admin.alert_interval_minutes", "45");
	let (_db, app, _sql) = authz_app_with("settings-admin-app", builder).await;
	let sys = Ctx::system("test");
	let item = settings_admin::get(&app, &sys, "admin.alert_interval_minutes").await.unwrap();
	assert_eq!((item.value, item.source), (Some(SettingValue::Int(45)), "app"));
	let blank = app.settings.set("app.req", "  ", None).await.unwrap_err();
	assert_eq!(blank.parts().1, "E-CORE-SETTING");
	assert_eq!(app.settings.text("app.req").await.unwrap(), "x");
}

async fn authz_app(name: &str) -> (TmpDb, mintworks_core::App, SqliteStore) {
	authz_app_with(name, AppBuilder::new()).await
}

async fn authz_app_with(
	name: &str,
	builder: AppBuilder,
) -> (TmpDb, mintworks_core::App, SqliteStore) {
	let db = TmpDb::new(name);
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let app = builder
		.config(db.config())
		.store(Arc::new(sql.clone()) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();
	(db, app, sql)
}

#[tokio::test]
async fn an_escalated_public_ctx_stays_confined_to_its_org() {
	use mintworks_core::auth_mw::{require_framework, require_role_on};
	let (_db, app, _sql) = authz_app("escalated-public").await;
	let root = app.store.root_org_id().await.unwrap();

	let ctx = Ctx::public("x").with_org(root + 1).as_system("s");
	assert!(ctx.is_escalated());
	assert_eq!(require_framework(&ctx).unwrap_err().parts().1, "E-AUTH-FORBIDDEN");
	assert!(matches!(require_role_on(&app, &ctx, root, Role::Admin).await, Err(Error::NotFound)));
	assert!(!Ctx::system("job").as_system("s").is_escalated(), "escalation never confines a job");
}

#[tokio::test]
async fn an_escalated_ctx_reads_no_other_accounts_setting() {
	use mintworks_core::settings::{Scope, read_scoped};
	static KEYS: &[SettingDef] = &[SettingDef::text("app.acct", "d", "test").scope(Scope::Account)];
	let (db, store, _) = fresh("escalated-setting").await;
	let app = AppBuilder::new().config(db.config()).store(store).settings(KEYS).build().await;
	let app = app.unwrap();
	let root = app.store.root_org_id().await.unwrap();

	let esc = Ctx::public("x").with_org(root).as_system("s");
	let got = read_scoped(&app, &esc, "app.acct", None, Some(999)).await;
	assert!(matches!(got, Err(Error::NotFound)), "{got:?}");
	assert!(
		read_scoped(&app, &Ctx::system("job"), "app.acct", None, Some(999))
			.await
			.is_ok()
	);
}

#[tokio::test]
async fn a_key_holds_no_role_outside_the_org_it_was_minted_for() {
	use mintworks_core::auth_mw::require_role_on;
	let (_db, app, sql) = authz_app("key-other-org").await;
	let root = app.store.root_org_id().await.unwrap();
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (900, 'acc_k', 'k@e.st', 0);
		 INSERT INTO orgs (id, uid, parent_id, kind, name, owner_account_id, created_at)
		 VALUES (901, 'org_a', NULL, 'SHARED', 'A', 900, 0);
		 INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES (901, 900, 'MEMBER', 0, 0);",
	)
	.execute(sql.write_pool())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES (?, 900, 'ADMIN', 0, 0)",
	)
	.bind(root)
	.execute(sql.write_pool())
	.await
	.unwrap();
	let key =
		Ctx { actor: Actor::Key { account_id: 900, key_id: 1 }, ..Ctx::system("t") }.with_org(901);
	let err = require_role_on(&app, &key, root, Role::Admin).await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-NOTFOUND");
	let user = Ctx { actor: Actor::User { account_id: 900 }, ..Ctx::system("t") };
	assert!(require_role_on(&app, &user, root, Role::Admin).await.is_ok());
}

/// `Actor::System` has no `account_id`, so `source` is the only thing that says which of
/// the application's own code paths acted.
#[tokio::test]
async fn a_system_actor_records_its_source_whatever_the_detail_shape_is() {
	let ctx = Ctx::system("nav_sweep");

	let (_db, store, sql) = fresh("audit-system-none").await;
	audit::log(&store, &ctx, "invoice", None, "REPORT", None).await;
	assert_eq!(detail_of(&sql).await.as_deref(), Some(r#"{"source":"nav_sweep"}"#));
	assert_eq!(one_row(&sql).await.0, None, "System has no account_id");

	// An object detail is merged into.
	let (_db, store, sql) = fresh("audit-system-object").await;
	audit::log(&store, &ctx, "invoice", None, "REPORT", Some(serde_json::json!({ "n": 3 }))).await;
	assert_eq!(detail_of(&sql).await.as_deref(), Some(r#"{"n":3,"source":"nav_sweep"}"#));

	// A non-object detail has nowhere to take the key, and used to drop the source
	// silently. It is nested rather than lost.
	let (_db, store, sql) = fresh("audit-system-array").await;
	audit::log(&store, &ctx, "invoice", None, "REPORT", Some(serde_json::json!(["a", "b"]))).await;
	assert_eq!(
		detail_of(&sql).await.as_deref(),
		Some(r#"{"detail":["a","b"],"source":"nav_sweep"}"#)
	);
}

/// Best-effort by design: auditing must never break an operation that already succeeded.
#[tokio::test]
async fn a_failed_insert_is_swallowed() {
	let (_db, store, sql) = fresh("audit-swallowed").await;
	sqlx::query("DROP TABLE audit_logs").execute(sql.write_pool()).await.unwrap();
	// Returns `()`; the point is that it does not panic or propagate.
	audit::log(&store, &Ctx::system("test"), "invoice", None, "ISSUE", None).await;
}

/// The other half of the pair: `ISSUE`, `STORNO` and NAV's `SUBMIT` rows are Számv. tv.
/// evidence, not diagnostics, and the write happens past the caller's commit — so a lost one
/// is unrecoverable and the caller, not a log line nobody reads, decides what it means.
#[tokio::test]
async fn a_statutory_audit_row_that_cannot_be_written_is_an_error_not_a_log_line() {
	let (_db, store, sql) = fresh("audit-statutory").await;
	sqlx::query("DROP TABLE audit_logs").execute(sql.write_pool()).await.unwrap();
	let ctx = Ctx::system("test");

	assert!(
		audit::try_log(&store, &ctx, "invoice", Some("inv_x"), "ISSUE", None)
			.await
			.is_err()
	);
	// And the best-effort sibling over the same store still swallows it.
	audit::log(&store, &ctx, "invoice", Some("inv_x"), "ISSUE", None).await;
}

// ---------------------------------------------------------------- secret store

/// `pow::hmac_key` minted through `set`, which overwrites. Two workers racing on an
/// unseeded `auth.jwt_key` both minted and both stored — and the loser had already signed
/// real login responses with a key that was now gone, killing every one of those sessions
/// on its next request. Concurrent callers must converge on one value.
#[tokio::test]
async fn get_or_create_converges_under_concurrency() {
	let (_db, store, _sql) = fresh("secrets-race").await;
	let secrets = Arc::new(secret_store(store, [7; 32]));

	let racers: Vec<_> = (0..8)
		.map(|_| {
			let secrets = Arc::clone(&secrets);
			tokio::spawn(async move { secrets.get_or_create("auth.jwt_key", 32).await.unwrap() })
		})
		.collect();

	let mut keys = Vec::new();
	for r in racers {
		keys.push(r.await.unwrap());
	}
	assert_eq!(keys[0].len(), 32);
	assert!(keys.iter().all(|k| *k == keys[0]), "the losers minted a key of their own");
	// And a later read still returns it — nothing overwrote what was signed with.
	assert_eq!(secrets.get("auth.jwt_key").await.unwrap().as_ref(), Some(&keys[0]));
}

/// An already-set secret is returned untouched: this is a read first and a mint second.
#[tokio::test]
async fn get_or_create_never_replaces_an_existing_secret() {
	let (_db, store, _sql) = fresh("secrets-no-replace").await;
	let secrets = secret_store(store, [7; 32]);
	secrets.set("auth.jwt_key", b"an operator's own key", None).await.unwrap();
	assert_eq!(secrets.get_or_create("auth.jwt_key", 32).await.unwrap(), b"an operator's own key");
}

/// The module's headline property: `Hkdf::expand(master_key, name)` binds the key
/// material to the secret's *name*, so the name is authenticated without a separate AAD. A
/// refactor that derived from the master key alone would leave every other test green while
/// making `auth.jwt_key` and `nav.signing_key` interchangeable.
#[tokio::test]
async fn a_row_moved_to_another_name_fails_to_authenticate() {
	let (_db, store, sql) = fresh("secrets-moved-name").await;
	secret_store(Arc::clone(&store), [7; 32])
		.set("nav.signing_key", b"the plaintext", None)
		.await
		.unwrap();
	sqlx::query("UPDATE secrets SET key = 'auth.jwt_key' WHERE key = 'nav.signing_key'")
		.execute(sql.write_pool())
		.await
		.unwrap();

	// A fresh store, so the plaintext cache cannot answer from the old name.
	let secrets = secret_store(store, [7; 32]);
	assert!(
		matches!(secrets.get("auth.jwt_key").await, Err(Error::Internal(_))),
		"a row under the wrong name decrypted"
	);
}

/// The wrong `MASTER_KEY` is an authentication failure, not garbage plaintext — which is
/// what tells an operator who mixed up two deployments' env files apart from one whose
/// database is corrupt.
#[tokio::test]
async fn a_wrong_master_key_fails_to_authenticate() {
	let (_db, store, _sql) = fresh("secrets-wrong-master").await;
	secret_store(Arc::clone(&store), [7; 32])
		.set("auth.jwt_key", b"the plaintext", None)
		.await
		.unwrap();

	let wrong = secret_store(store, [8; 32]);
	assert!(matches!(wrong.get("auth.jwt_key").await, Err(Error::Internal(_))));
}

/// Reads are cached process-locally, so a rotation that did not invalidate would keep
/// serving the old key until the next restart — and `auth_mw` reads the JWT signing key
/// on every authenticated request, so the rotation would appear to have done nothing.
#[tokio::test]
async fn a_rotation_is_visible_to_the_next_read() {
	let (_db, store, _sql) = fresh("secrets-rotation").await;
	let secrets = secret_store(store, [7; 32]);
	secrets.set("auth.jwt_key", b"first", None).await.unwrap();
	assert_eq!(secrets.get("auth.jwt_key").await.unwrap().as_deref(), Some(&b"first"[..]));
	secrets.set("auth.jwt_key", b"second", None).await.unwrap();
	assert_eq!(secrets.get("auth.jwt_key").await.unwrap().as_deref(), Some(&b"second"[..]));
}

/// A secret resolves from `the matching variable` exactly as a setting does, so a value cannot be read
/// before a seeding step has written it — the ordering bug that killed a first boot with
/// `email.smtp.username` configured and the `email.smtp.password` row still empty.
///
/// Re-runs itself in a child process with the variables set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn a_secret_resolves_from_the_environment() {
	const NAME: &str = "a_secret_resolves_from_the_environment";
	// Blank is absent: `.env.example` ships the credentials empty, and a copied blank must not
	// shadow a real row with an empty secret.
	if reexec_with(NAME, &[("EMAIL_SMTP_PASSWORD", "from-env"), ("PAYMENT_BARION_POS_KEY", "  ")]) {
		return;
	}

	let (_db, store, _sql) = fresh("secrets-env").await;
	let secrets = secret_store(store, [7; 32]);

	assert_eq!(
		secrets.get("email.smtp.password").await.unwrap().as_deref(),
		Some(&b"from-env"[..])
	);
	let status = secrets.status("email.smtp.password").await.unwrap();
	assert!(status.set && status.updated_at.is_none(), "configured, but with no row to date");

	secrets.set("payment.barion.pos_key", b"from-row", None).await.unwrap();
	assert_eq!(
		secrets.get("payment.barion.pos_key").await.unwrap().as_deref(),
		Some(&b"from-row"[..])
	);

	secrets.set("nav.sign_key", b"no variable", None).await.unwrap();
	assert_eq!(secrets.get("nav.sign_key").await.unwrap().as_deref(), Some(&b"no variable"[..]));
}

/// The environment is the source of truth and rotation is a redeploy, so a write is refused
/// rather than landing a row every later read would shadow.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn the_environment_beats_a_stored_secret() {
	const NAME: &str = "the_environment_beats_a_stored_secret";
	if reexec(NAME, "EMAIL_SMTP_PASSWORD", "from-env") {
		return;
	}

	let (_db, store, _sql) = fresh("secrets-env-wins").await;
	let secrets = secret_store(store, [7; 32]);

	let err = secrets.set("email.smtp.password", b"from-row", None).await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-CONFLICT");
	assert_eq!(
		secrets.get("email.smtp.password").await.unwrap().as_deref(),
		Some(&b"from-env"[..])
	);
}

/// Nothing is persisted: `get_or_create` short-circuits at the `get`, so every replica of a
/// multi-replica deployment shares the one `auth.jwt_key` from the environment instead of each
/// minting its own and invalidating the others' sessions.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn an_env_secret_is_never_minted() {
	const NAME: &str = "an_env_secret_is_never_minted";
	const KEY: &str = "0123456789abcdef0123456789abcdef";
	if reexec(NAME, "AUTH_JWT_KEY", KEY) {
		return;
	}

	let (_db, store, _sql) = fresh("secrets-env-no-mint").await;
	let secrets = secret_store(Arc::clone(&store), [7; 32]);

	assert_eq!(secrets.get_or_create("auth.jwt_key", 32).await.unwrap(), KEY.as_bytes());
	assert!(
		store.secret_updated_at(0, "auth.jwt_key").await.unwrap().is_none(),
		"no row was written"
	);
}

#[tokio::test]
async fn an_org_secret_is_invisible_to_other_orgs_and_to_the_global_level() {
	let (_db, store, _sql) = fresh("secrets-org-isolation").await;
	let secrets = secret_store(store, [7; 32]);
	secrets.set_at(5, "nav.sign_key", b"org five", None).await.unwrap();

	assert_eq!(secrets.get_at(5, "nav.sign_key").await.unwrap().as_deref(), Some(&b"org five"[..]));
	assert_eq!(secrets.get_at(6, "nav.sign_key").await.unwrap(), None);
	assert_eq!(secrets.get("nav.sign_key").await.unwrap(), None);
	assert!(secrets.status_at(5, "nav.sign_key").await.unwrap().set);
	assert!(!secrets.status_at(6, "nav.sign_key").await.unwrap().set);
	assert!(!secrets.status("nav.sign_key").await.unwrap().set);

	// And the other way round: a global row is not an org's.
	secrets.set("nav.sign_key", b"global", None).await.unwrap();
	assert_eq!(secrets.get_at(6, "nav.sign_key").await.unwrap(), None);
	assert_eq!(secrets.get_at(5, "nav.sign_key").await.unwrap().as_deref(), Some(&b"org five"[..]));
}

/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn the_environment_never_reaches_an_org_secret() {
	const NAME: &str = "the_environment_never_reaches_an_org_secret";
	if reexec(NAME, "EMAIL_SMTP_PASSWORD", "from-env") {
		return;
	}

	let (_db, store, _sql) = fresh("secrets-org-no-env").await;
	let secrets = secret_store(store, [7; 32]);
	assert_eq!(secrets.get_at(3, "email.smtp.password").await.unwrap(), None);
	assert!(!secrets.status_at(3, "email.smtp.password").await.unwrap().set);
	// Nor does it shadow, so an org write is not refused for it.
	secrets.set_at(3, "email.smtp.password", b"org row", None).await.unwrap();
	assert_eq!(
		secrets.get_at(3, "email.smtp.password").await.unwrap().as_deref(),
		Some(&b"org row"[..])
	);
}

#[tokio::test]
async fn an_org_secret_row_moved_to_another_org_fails_to_decrypt() {
	let (_db, store, sql) = fresh("secrets-org-moved").await;
	secret_store(Arc::clone(&store), [7; 32])
		.set_at(5, "nav.sign_key", b"the plaintext", None)
		.await
		.unwrap();
	sqlx::query("UPDATE secrets SET org_id = 6 WHERE org_id = 5")
		.execute(sql.write_pool())
		.await
		.unwrap();

	let secrets = secret_store(store, [7; 32]);
	assert!(matches!(secrets.get_at(6, "nav.sign_key").await, Err(Error::Internal(_))));
}

/// Org 0 must stay the bare-name derivation, or every row written before secrets were
/// org-scoped would stop decrypting.
#[tokio::test]
async fn org_zero_is_the_global_secret() {
	let (_db, store, _sql) = fresh("secrets-org-zero").await;
	let secrets = secret_store(Arc::clone(&store), [7; 32]);
	secrets.set_at(0, "auth.jwt_key", b"global", None).await.unwrap();
	assert_eq!(secrets.get("auth.jwt_key").await.unwrap().as_deref(), Some(&b"global"[..]));

	secrets.set("nav.sign_key", b"via set", None).await.unwrap();
	let fresh_store = secret_store(store, [7; 32]);
	assert_eq!(
		fresh_store.get_at(0, "nav.sign_key").await.unwrap().as_deref(),
		Some(&b"via set"[..])
	);
	assert!(fresh_store.status_at(0, "nav.sign_key").await.unwrap().set);
	assert!(fresh_store.get_at(-1, "nav.sign_key").await.is_err());
}

/// AES-GCM is catastrophically broken by a repeated (key, nonce) pair, and the key is
/// fixed per secret name — so every write has to draw a fresh nonce.
#[tokio::test]
async fn every_write_draws_a_fresh_nonce() {
	let (_db, store, sql) = fresh("secrets-nonce").await;
	let secrets = secret_store(store, [7; 32]);
	let nonce = || async {
		sqlx::query_scalar::<_, Vec<u8>>("SELECT nonce FROM secrets WHERE key = 'k'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap()
	};

	secrets.set("k", b"same value twice", None).await.unwrap();
	let first = nonce().await;
	secrets.set("k", b"same value twice", None).await.unwrap();
	let second = nonce().await;

	assert_eq!(first.len(), 12);
	assert_ne!(first, second, "the nonce was reused across two writes of the same key");
}

// ---------------------------------------------------------------- rate limiting

/// Every route without a scope of its own gets a blanket budget; before `default_mw` existed,
/// `ratelimit.default` was read by nothing at all and `POST /api/auth/refresh` was unthrottled.
#[tokio::test]
async fn the_blanket_layer_denies_past_the_default_budget() {
	use axum::body::Body;
	use axum::http::Request;
	use axum::middleware::Next;
	use http_body_util::BodyExt;
	use tower::ServiceExt;

	// The cleared the environment environment is the point: this asserts the *registry* default, which
	// an operator's `RATELIMIT_DEFAULT` would otherwise answer instead.
	const NAME: &str = "the_blanket_layer_denies_past_the_default_budget";
	if reexec_clean(NAME) {
		return;
	}

	let db = TmpDb::new("ratelimit-blanket");
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::new(sql) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();

	let router = axum::Router::new()
		.route("/x", axum::routing::get(|| async { "ok" }))
		.layer(axum::middleware::from_fn_with_state(app.clone(), default_mw))
		.layer(axum::middleware::from_fn(|mut req: Request<Body>, next: Next| async move {
			req.extensions_mut().insert(ClientIp("1.2.3.4".parse().unwrap()));
			next.run(req).await
		}))
		.with_state(app.clone());

	// `ratelimit.default` ships as 120/min/ip.
	for n in 1..=120 {
		let res = router
			.clone()
			.oneshot(Request::get("/x").body(Body::empty()).unwrap())
			.await
			.unwrap();
		assert_eq!(res.status(), 200, "request {n}");
	}
	let res = router.oneshot(Request::get("/x").body(Body::empty()).unwrap()).await.unwrap();
	assert_eq!(res.status(), 429);
	let bytes = res.into_body().collect().await.unwrap().to_bytes();
	let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(body["error"]["errCode"], "E-CORE-RATELIMIT");
}

/// `GET /metrics` is off (404) until `metrics.token` is set, refuses a wrong bearer with 401,
/// and with the right one reports per-(kind, status) counts and the oldest due pending job.
#[tokio::test]
async fn metrics_is_token_gated_and_reports_job_counts() {
	use axum::body::Body;
	use axum::http::Request;
	use http_body_util::BodyExt;
	use tower::ServiceExt;

	// A developer's exported `METRICS_TOKEN` would shadow the stored row.
	const NAME: &str = "metrics_is_token_gated_and_reports_job_counts";
	if reexec_clean(NAME) {
		return;
	}

	let (db, store, sql) = fresh("metrics").await;
	let app = AppBuilder::new()
		// No workers: one would claim the due `mx_kind` row, which has no handler.
		.config(Config { jobs_workers: Some(0), ..db.config() })
		.store(Arc::new(sql) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();
	let router = mintworks_core::health::public().with_state(app.clone());
	let get = |auth: Option<&str>| {
		let mut req = Request::get("/metrics");
		if let Some(a) = auth {
			req = req.header("authorization", a);
		}
		router.clone().oneshot(req.body(Body::empty()).unwrap())
	};

	assert_eq!(get(Some("Bearer s3cret")).await.unwrap().status(), 404);

	app.secrets.set("metrics.token", b"s3cret", None).await.unwrap();
	let _ = enqueue(&store, "mx_kind", "{}", None, Timestamp(Timestamp::now().0 - 60))
		.await
		.unwrap();
	let _ = enqueue(&store, "mx_kind", "{}", None, Timestamp(Timestamp::now().0 + 3600))
		.await
		.unwrap();

	assert_eq!(get(None).await.unwrap().status(), 401);
	let res = get(Some("Bearer wrong")).await.unwrap();
	assert_eq!(res.status(), 401);
	let bytes = res.into_body().collect().await.unwrap().to_bytes();
	let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(body["error"]["errCode"], "E-AUTH-TOKEN");

	let res = get(Some("Bearer s3cret")).await.unwrap();
	assert_eq!(res.status(), 200);
	assert_eq!(res.headers()["content-type"], "text/plain; version=0.0.4");
	let text =
		String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
	assert!(text.contains("mintworks_up 1\n"), "{text}");
	assert!(text.contains("mintworks_jobs{kind=\"mx_kind\",status=\"PENDING\"} 2\n"), "{text}");
	let age: i64 = text
		.lines()
		.find_map(|l| l.strip_prefix("mintworks_jobs_oldest_pending_seconds{kind=\"mx_kind\"} "))
		.unwrap()
		.parse()
		.unwrap();
	assert!((60..120).contains(&age), "{text}");
}

/// A wrong `/metrics` bearer charges the IP's `metrics.auth` bucket (20/5min): the 21st is
/// 429, and so is the right token from that IP, or brute force would still find it.
#[tokio::test]
async fn metrics_token_guesses_are_rate_limited() {
	use axum::body::Body;
	use axum::http::Request;
	use mintworks_core::auth_mw::ClientIp;
	use tower::ServiceExt;

	const NAME: &str = "metrics_token_guesses_are_rate_limited";
	if reexec_clean(NAME) {
		return;
	}
	let (db, _store, sql) = fresh("metrics-rl").await;
	let app = AppBuilder::new()
		.config(Config { jobs_workers: Some(0), ..db.config() })
		.store(Arc::new(sql) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();
	app.secrets.set("metrics.token", b"s3cret", None).await.unwrap();
	let router = mintworks_core::health::public().with_state(app.clone());
	let get = |auth: &str| {
		let mut req = Request::get("/metrics")
			.header("authorization", auth)
			.body(Body::empty())
			.unwrap();
		req.extensions_mut().insert(ClientIp("203.0.113.9".parse().unwrap()));
		router.clone().oneshot(req)
	};
	for _ in 0..20 {
		assert_eq!(get("Bearer wrong").await.unwrap().status(), 401);
	}
	assert_eq!(get("Bearer wrong").await.unwrap().status(), 429);
	assert_eq!(get("Bearer s3cret").await.unwrap().status(), 429);
}

/// `/metrics` has its own failed-token bucket: login failures behind the scraper's NAT that
/// drain `AUTH_FAILED` must not 429 the scrape.
#[tokio::test]
async fn a_drained_auth_failed_bucket_does_not_429_the_scraper() {
	const NAME: &str = "a_drained_auth_failed_bucket_does_not_429_the_scraper";
	if reexec_clean(NAME) {
		return;
	}
	let (db, _store, sql) = fresh("metrics-own-bucket").await;
	let app = AppBuilder::new()
		.config(Config { jobs_workers: Some(0), ..db.config() })
		.store(Arc::new(sql) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();
	app.secrets.set("metrics.token", b"s3cret", None).await.unwrap();
	let ip: std::net::IpAddr = "203.0.113.9".parse().unwrap();
	let key = mintworks_core::ratelimit::bucket_key(ip);
	for _ in 0..20 {
		app.limits
			.check(&app.settings, mintworks_core::ratelimit::AUTH_FAILED, &key)
			.await
			.unwrap();
	}
	assert!(app.limits.exhausted(mintworks_core::ratelimit::AUTH_FAILED, &key));
	let text = mintworks_core::health::metrics_text(&app, Some(ip), "s3cret").await.unwrap();
	assert!(text.contains("mintworks_up 1\n"), "{text}");
}

/// `check` consulted `SCOPES` and `ratelimit.default` only, so the documented
/// `ratelimit.<scope>` family validated, wrote, invalidated the cache — and changed
/// nothing. The naive fix (`settings.text`) is worse than the bug: the family default
/// answers for every unset key, which would *loosen* every entry in `SCOPES`.
#[tokio::test]
async fn an_explicit_override_wins_and_an_unset_one_leaves_scopes_alone() {
	let (_db, store, _sql) = fresh("ratelimit-override").await;
	let settings = settings(store);
	let rl = RateLimiter::new();

	// Nothing set: `login.ip` keeps its 10/5min, not the family's 120/min.
	for _ in 0..10 {
		rl.check(&settings, "login.ip", "1.2.3.4").await.unwrap();
	}
	assert!(matches!(rl.check(&settings, "login.ip", "1.2.3.4").await, Err(Error::RateLimit(_))));

	// An operator tightening it is honoured.
	settings.set("ratelimit.login.ip", "1/h/ip", None).await.unwrap();
	rl.check(&settings, "login.ip", "9.9.9.9").await.unwrap();
	assert!(matches!(rl.check(&settings, "login.ip", "9.9.9.9").await, Err(Error::RateLimit(_))));

	// A malformed override is refused where it is written — it used to be stored happily
	// and then fail on every request in the scope, with nothing said at the point of
	// change. The bucket keeps the last good limit rather than being silently disabled.
	assert!(matches!(
		settings.set("ratelimit.login.ip", "nan/min/ip", None).await,
		Err(Error::Setting(_))
	));
	assert!(matches!(
		rl.check(&settings, "login.ip", "7.7.7.7")
			.await
			.and(rl.check(&settings, "login.ip", "7.7.7.7").await),
		Err(Error::RateLimit(_))
	));
}

/// Resolution is row, then environment, then the registry default — and a value that will not
/// parse falls through to the next, never to unlimited: failing open on a rate limit is worse
/// than the 400 this used to answer with the operator's bad value rendered into the body (400
/// is exempt from the 5xx mask).
///
/// Each of the three paths broke separately. A malformed row reached `parse_limit(&raw)?` on
/// every request in its scope. `default_mw` maps every route but the probes to the scope
/// `"default"`, which is deliberately not in `SCOPES`, so a malformed `RATELIMIT_DEFAULT`
/// 400'd *every* request in the process. And `check` read the row and then went straight to
/// `SCOPES`, so `RATELIMIT_REGISTER` had no effect and no error while `RATELIMIT_DEFAULT`
/// worked, because that one path goes through `Settings::text`.
///
/// Re-runs itself in a child process with both variables set: `std::env::set_var` is `unsafe` on
/// edition 2024 and the workspace forbids `unsafe`, and a process-wide variable would reach
/// every other test in this binary.
#[tokio::test]
async fn a_bad_or_overridden_limit_resolves_to_the_next_source() {
	const NAME: &str = "a_bad_or_overridden_limit_resolves_to_the_next_source";
	if reexec_with(
		NAME,
		&[("RATELIMIT_DEFAULT", "120/fortnight/ip"), ("RATELIMIT_REGISTER", "1/h/ip")],
	) {
		return;
	}

	// (label, scope, a row written straight to the store, the budget that must survive)
	for (label, scope, row, budget) in [
		// Straight to the store: `Settings::set`'s check hook is exactly what refuses this, so
		// a row like it can only predate the hook — which is the case being covered.
		(
			"a malformed row falls back to the scope's 10/5min/ip",
			"login.ip",
			Some("10/5week/ip"),
			10,
		),
		("a malformed default falls back to the registry's 120/min/ip", "default", None, 120),
		("an environment override tightens past the 3/h default", "register", None, 1),
	] {
		let (_db, store, _sql) = fresh(&format!("ratelimit-resolve-{scope}")).await;
		if let Some(raw) = row {
			store.setting_set(0, 0, &format!("ratelimit.{scope}"), raw, None).await.unwrap();
		}
		let settings = settings(store);
		let rl = RateLimiter::new();
		for n in 0..budget {
			rl.check(&settings, scope, "1.2.3.4")
				.await
				.unwrap_or_else(|e| panic!("{label} at {n}: {e}"));
		}
		let over = rl.check(&settings, scope, "1.2.3.4").await;
		assert!(matches!(over, Err(Error::RateLimit(_))), "{label}: {over:?}");
	}

	// A row still wins over the environment, which is the documented order.
	let (_db, store, _sql) = fresh("ratelimit-row-beats-env").await;
	let settings = settings(store);
	let rl = RateLimiter::new();
	settings.set("ratelimit.register", "5/h/ip", None).await.unwrap();
	for _ in 0..5 {
		rl.check(&settings, "register", "9.9.9.9").await.unwrap();
	}
	assert!(matches!(rl.check(&settings, "register", "9.9.9.9").await, Err(Error::RateLimit(_))));
}

/// `DbExt::db` mapped every driver error to `Error::internal`, so a write that waited out
/// `BUSY_TIMEOUT` behind another process's lock arrived as an un-retryable `500` — the one
/// failure the caller most obviously *should* retry. `Error::Unavailable` and `Error::Timeout`
/// already existed for exactly this and are exempt from the 5xx body mask.
#[tokio::test]
async fn a_write_blocked_past_the_busy_timeout_is_retryable() {
	let (db, store, _sql) = fresh("busy-write").await;

	// A squatter holds the write lock for longer than the store's 5 s `busy_timeout`.
	let holder = sqlx::sqlite::SqlitePoolOptions::new()
		.max_connections(1)
		.connect(&format!("sqlite://{}", db.config().db_path))
		.await
		.unwrap();
	let mut held = holder.begin().await.unwrap();
	sqlx::query("INSERT INTO vars (name, value) VALUES ('squatter', '1')")
		.execute(&mut *held)
		.await
		.unwrap();

	let err = enqueue(&store, "BLOCKED", "{}", None, Timestamp::now())
		.await
		.expect_err("the write cannot land while the lock is held");
	held.rollback().await.unwrap();

	assert!(
		matches!(err, Error::Unavailable(_) | Error::Timeout(_)),
		"a busy database must be retryable, not a 500: {err:?}"
	);
	let (status, code) = err.parts();
	assert!(matches!(code, "E-CORE-UNAVAILABLE" | "E-CORE-TIMEOUT"), "{status} {code}");
	assert!(status.is_server_error() && status.as_u16() != 500);
}

/// `map_db`'s catch-all answered `Error::Unavailable` for every variant it did not recognise,
/// and `Unavailable` is `Retry::Backoff`. A `no such column` after a bad migration, a `CHECK`
/// violation and every decode failure answer identically however many times they are sent, so
/// on a kind whose `jobs.max_attempts` is 0 — `NAV_REPORT` is, deliberately — that was an
/// unbounded retry loop against the tax authority over a defect, and a 503 + `Retry-After`
/// over HTTP for a bug.
///
/// Only the defect half is asserted here: `PoolTimedOut` and `SQLITE_BUSY` must stay
/// `Backoff`, but neither is provokable in-process and `map_db` is `pub(crate)`, so there is
/// nothing this suite can address them through.
#[tokio::test]
async fn a_driver_defect_is_never_retried() {
	let (_db, store, sql) = fresh("driver-defect").await;

	// Exactly the bad-migration case: the column the insert names is no longer there.
	sqlx::query("ALTER TABLE jobs RENAME COLUMN payload TO payload_gone")
		.execute(sql.write_pool())
		.await
		.unwrap();

	let err = enqueue(&store, "boom", "{}", None, Timestamp(0))
		.await
		.expect_err("a missing column is a defect, not a busy database");
	assert!(matches!(err.retry(), Retry::Never), "{err:?}");
	assert_eq!(err.parts().1, "E-CORE-INTERNAL");
}

/// A row a lease reclaim took from under its handler is no longer this worker's to complete.
#[tokio::test]
async fn a_job_terminated_while_running_is_not_completed() {
	let (_db, store, sql) = fresh("job-left-complete").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	let other = Arc::clone(&store);
	r.register("boom", move |job| {
		let store = Arc::clone(&other);
		async move {
			let n = store.job_terminate(job.id, Timestamp(1), "stopped", None).await?;
			assert_eq!(n, 1, "the RUNNING row is what gets terminated");
			Ok(())
		}
	});
	assert!(r.tick(Timestamp(0)).await.unwrap());

	assert_eq!(row(&sql, id).await.0, "FAILED", "a successful handler must not resurrect it");
}

/// With `jobs.max_attempts.<KIND>` at 0, a reschedule here would retry a finished job forever.
#[tokio::test]
async fn a_job_terminated_while_running_is_not_rescheduled() {
	let (_db, store, sql) = fresh("job-left-fail").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	let other = Arc::clone(&store);
	r.register("boom", move |job| {
		let store = Arc::clone(&other);
		async move {
			store.job_terminate(job.id, Timestamp(1), "stopped", None).await?;
			// `Retry::Backoff`, so without the guard this reschedules.
			Err(Error::Unavailable("nope".to_owned()))
		}
	});
	assert!(r.tick(Timestamp(0)).await.unwrap());

	assert_eq!(row(&sql, id).await.0, "FAILED", "a terminal job must not go back to PENDING");
}

/// The periodic form of the same rule: `tick` rescheduled a periodic kind on both terminal paths
/// regardless of what the row actually did.
#[tokio::test]
async fn a_terminated_periodic_occurrence_mints_no_successor() {
	for (name, succeeds) in [("periodic-left-ok", true), ("periodic-left-err", false)] {
		let (_db, store, sql) = fresh(name).await;
		enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();

		let mut r = Runner::new(Arc::clone(&store));
		let other = Arc::clone(&store);
		r.register_periodic("sweep", 60, move |job| {
			let store = Arc::clone(&other);
			async move {
				let n = store.job_terminate(job.id, Timestamp(1), "stopped", None).await?;
				assert_eq!(n, 1, "the RUNNING occurrence is what gets terminated");
				if succeeds { Ok(()) } else { Err(Error::Unavailable("nope".to_owned())) }
			}
		});
		assert!(r.tick(Timestamp(0)).await.unwrap());

		let live: i64 = sqlx::query_scalar(
			"SELECT COUNT(*) FROM jobs WHERE kind = 'sweep' AND status IN ('PENDING','RUNNING')",
		)
		.fetch_one(sql.read_pool())
		.await
		.unwrap();
		assert_eq!(live, 0, "{name}: a terminated occurrence must not carry the chain on");
	}
}

/// A handler failing after the row is `FAILED` leaves its `last_error` and `err_code`, or the
/// `A-JOB-FAILED` alert reports the wrong cause.
#[tokio::test]
async fn a_job_terminated_while_running_keeps_the_first_reason() {
	let (_db, store, sql) = fresh("job-left-terminate").await;
	let id = enqueue(&store, "boom", "{}", None, Timestamp(0)).await.unwrap().unwrap();

	let mut r = Runner::new(Arc::clone(&store));
	let other = Arc::clone(&store);
	r.register("boom", move |job| {
		let store = Arc::clone(&other);
		async move {
			store
				.job_terminate(job.id, Timestamp(1), "the first reason", Some("E-FIRST"))
				.await?;
			// `Retry::Never`, so the runner terminates rather than reschedules.
			Err(Error::internal("nope"))
		}
	});
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let (status, err, code): (String, Option<String>, Option<String>) =
		sqlx::query_as("SELECT status, last_error, err_code FROM jobs WHERE id = ?")
			.bind(id)
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(status, "FAILED");
	assert_eq!(err.as_deref(), Some("the first reason"));
	assert_eq!(code.as_deref(), Some("E-FIRST"));
}

// ---------------------------------------------------------------- alerts

/// A `prev` dated now, written before `build`, is what keeps the seeded `ALERT_SWEEP` from
/// racing the test: its worker starts claiming the moment `build` returns, and the interval
/// gate turns that first run into a no-op. It does not come round again for 60 seconds.
async fn quiet_sweep(store: &Arc<dyn CoreStore>, now: Timestamp) {
	store
		.var_set("alert.prev", &format!("{{\"at\":{},\"codes\":{{}}}}", now.0))
		.await
		.unwrap();
	// A built `App` seeds `ALERT_SWEEP` and spawns workers that run it, so the background tick
	// races anything the test asserts about mails. Parking a live row a day out makes
	// `seed_periodic`'s `has_live` skip: the only sweeps that run are the ones the test calls.
	enqueue(store, mintworks_core::job::KIND_ALERT_SWEEP, "{}", None, Timestamp(now.0 + 86_400))
		.await
		.unwrap();
}

#[tokio::test]
async fn alerts_are_derived_from_the_job_table() {
	let (db, store, sql) = fresh("alerts-jobs").await;
	let now = Timestamp::now();
	quiet_sweep(&store, now).await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();
	app.settings.set("jobs.backlog_warn", "1", None).await.unwrap();

	// `run_at` far out for all three: a worker must not claim them out from under the test.
	// `NAV_POLL` is old enough for its own `jobs.alert_after` (86_400); `FRESH` falls to the
	// family default of an hour and is younger than it, which is the case that must not fire.
	// `boom` is fresh because `A-JOB-FAILED` is age-bounded by `jobs.failed_alert_hours` —
	// see `a_stale_failure_no_longer_raises_a_job_failed`.
	for (kind, status, attempts, created) in [
		("boom", "FAILED", 8, now.0),
		("NAV_POLL", "PENDING", 3, now.0 - 90_000),
		("FRESH", "PENDING", 1, now.0),
	] {
		// `last_error` non-NULL on all three: that, not `attempts`, is what marks a job as
		// having actually failed — see `a_reclaimed_job_is_not_a_retrying_one`.
		sqlx::query(
			"INSERT INTO jobs (kind, payload, status, run_at, attempts, created_at, last_error)
			 VALUES (?, '{}', ?, ?, ?, ?, 'boom')",
		)
		.bind(kind)
		.bind(status)
		.bind(1_i64 << 40)
		.bind(attempts)
		.bind(created)
		.execute(sql.write_pool())
		.await
		.unwrap();
	}

	let out = mintworks_core::alert::alerts(&app).await.unwrap();
	let find = |code: &str| out.iter().find(|a| a.code == code).cloned();

	// Most severe first. `NAV_POLL` is ERROR too — `jobs.max_attempts.NAV_POLL` is 0, see
	// `an_unbounded_kind_goes_stale_at_error_not_warn` — and a stable sort keeps the failed job
	// ahead of it, which is the order it was pushed in.
	assert_eq!(out.first().map(|a| a.code), Some("A-JOB-FAILED"));
	let failed = find("A-JOB-FAILED").unwrap();
	assert_eq!((failed.severity, failed.count), (mintworks_core::alert::Severity::Error, 1));
	assert_eq!(find("A-JOB-BACKLOG").unwrap().severity, mintworks_core::alert::Severity::Warn);

	// One stale kind, not two: `FRESH` is retrying but has not passed its threshold.
	assert_eq!(out.iter().filter(|a| a.code == "A-JOB-STALE").count(), 1);
	let stale = find("A-JOB-STALE").unwrap();
	assert_eq!(stale.count, 1);
	assert!(stale.message.contains("NAV_POLL"), "{}", stale.message);
	// An unset `auth.jwt_key` is not a stale one, and `TmpDb`'s empty `data_dir` cannot be
	// stat'd — both are absences, not alerts.
	assert!(find("A-SECRET-STALE").is_none() && find("A-DISK-LOW").is_none());
}

/// A kind whose `max_attempts` is 0 never reaches FAILED, so `A-JOB-STALE` is its only alert —
/// and `admin.alert_min_severity` defaults to ERROR, which a WARN never clears. That set is the
/// statutory kinds (`NAV_REPORT`, `NAV_POLL`, `RENDER_PDF`), so at WARN a filing stuck forever
/// mailed nobody.
#[tokio::test]
async fn an_unbounded_kind_goes_stale_at_error_not_warn() {
	let (db, store, sql) = fresh("alert-stale-severity").await;
	let now = Timestamp::now();
	quiet_sweep(&store, now).await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();
	app.settings.set("jobs.max_attempts.UNBOUND", "0", None).await.unwrap();
	app.settings.set("jobs.max_attempts.YOUNG", "0", None).await.unwrap();
	for kind in ["UNBOUND", "BOUNDED"] {
		app.settings.set(&format!("jobs.alert_after.{kind}"), "1", None).await.unwrap();
	}

	// `YOUNG` keeps the family's 3600 and is seconds old: the gate `A-JOB-STALE` has always had,
	// which this escalation must not turn into a page on the first failed attempt.
	for (kind, created) in [
		("UNBOUND", now.0 - 60),
		("UNBOUND", now.0 - 60),
		("BOUNDED", now.0 - 60),
		("YOUNG", now.0),
	] {
		sqlx::query(
			"INSERT INTO jobs (kind, payload, status, run_at, attempts, created_at, last_error)
			 VALUES (?, '{}', 'PENDING', ?, 1, ?, 'boom')",
		)
		.bind(kind)
		.bind(1_i64 << 40)
		.bind(created)
		.execute(sql.write_pool())
		.await
		.unwrap();
	}

	let out = mintworks_core::alert::alerts(&app).await.unwrap();
	let stale = |kind: &str| {
		out.iter()
			.find(|a| a.code == "A-JOB-STALE" && a.message.contains(kind))
			.cloned()
	};

	// One alert per kind, carrying the count — an outage that strands 500 filings is one email.
	let unbound = stale("UNBOUND").expect("the unbounded kind is past its threshold");
	assert_eq!((unbound.severity, unbound.count), (mintworks_core::alert::Severity::Error, 2));
	assert_eq!(out.iter().filter(|a| a.code == "A-JOB-STALE").count(), 2, "{out:?}");

	// A kind that can reach FAILED raises `A-JOB-FAILED` on its own, so it stays WARN here.
	assert_eq!(stale("BOUNDED").unwrap().severity, mintworks_core::alert::Severity::Warn);
	assert!(stale("YOUNG").is_none(), "a fresh failure must not alert, whatever its severity");
}

/// `job_claim` increments `attempts` *before* the handler runs and `job_reclaim` returns a
/// crashed `RUNNING` job to `PENDING` without resetting it, so `attempts > 0` reported a job
/// that had never failed as "still retrying". A restart during a long job raised `A-JOB-STALE`
/// on it; `last_error IS NOT NULL` is what distinguishes the two.
#[tokio::test]
async fn a_reclaimed_job_is_not_a_retrying_one() {
	let (db, store, sql) = fresh("alert-job-reclaimed").await;
	let now = Timestamp::now();
	quiet_sweep(&store, now).await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();

	// Old enough to be past `NAV_POLL`'s own `jobs.alert_after` (86_400), and `run_at` far out
	// so the `App`'s own workers cannot claim it out from under the test — the state a claim
	// leaves is written here instead: `RUNNING`, one attempt, and nothing failed.
	let far = 1_i64 << 40;
	let running = |id: Option<i64>| {
		sqlx::query(
			"INSERT INTO jobs (id, kind, payload, status, run_at, attempts, created_at)
			 VALUES (COALESCE(?, NULL), 'NAV_POLL', '{}', 'RUNNING', ?, 1, ?)
			 ON CONFLICT (id) DO UPDATE SET status = 'RUNNING'",
		)
		.bind(id)
		.bind(far)
		.bind(now.0 - 90_000)
		.execute(sql.write_pool())
	};
	running(None).await.unwrap();
	let id: i64 = sqlx::query_scalar("SELECT id FROM jobs WHERE kind = 'NAV_POLL'")
		.fetch_one(sql.read_pool())
		.await
		.unwrap();

	// The process dies and the next start reclaims it: `PENDING`, `attempts` still 1. The count
	// is not asserted — the `App`'s own periodic seeds may be `RUNNING` alongside it.
	assert!(store.job_reclaim(Timestamp::now(), &[]).await.unwrap() >= 1);
	let stale = |alerts: &[mintworks_core::alert::Alert]| {
		alerts.iter().any(|a| a.code == "A-JOB-STALE" && a.message.contains("NAV_POLL"))
	};
	assert!(
		!stale(&mintworks_core::alert::alerts(&app).await.unwrap()),
		"a crash-reclaimed job was reported as retrying"
	);

	// And a genuine failure still is one. `job_fail` is `RUNNING`-guarded, hence the round trip.
	running(Some(id)).await.unwrap();
	assert_eq!(store.job_fail(id, Timestamp(far), "boom", None).await.unwrap(), 1);
	assert!(
		stale(&mintworks_core::alert::alerts(&app).await.unwrap()),
		"a job in backoff after a real failure went unreported"
	);
}

/// The sweep is state-free by design: what it mails is decided by comparing against the previous
/// sweep's set in `vars`, so these three cases are the whole of it — new, unchanged, worsened.
#[tokio::test]
async fn sweep_mails_an_alert_once_and_again_when_it_worsens() {
	let (db, store, sql) = fresh("alert-sweep").await;
	let now = Timestamp::now();
	quiet_sweep(&store, now).await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();
	app.settings.set("admin.alert_email", "ops@example.test", None).await.unwrap();
	sqlx::query(
		"INSERT INTO jobs (kind, payload, status, run_at, attempts, created_at)
		 VALUES ('boom', '{}', 'FAILED', ?, 8, ?)",
	)
	.bind(1_i64 << 40)
	// Fresh: `A-JOB-FAILED` is age-bounded by `jobs.failed_alert_hours`.
	.bind(now.0)
	.execute(sql.write_pool())
	.await
	.unwrap();

	// `at: 0` opens the interval gate; `codes` is what the sweep compares against.
	let set_prev = |codes: &str| {
		let raw = format!("{{\"at\":0,\"codes\":{codes}}}");
		let store = Arc::clone(&store);
		async move { store.var_set("alert.prev", &raw).await.unwrap() }
	};
	let mails = || async {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM jobs WHERE kind = 'SEND_EMAIL'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap()
	};

	// `memo_key` is the code, a unit separator and the link, so the one alert this raises has
	// a composite memo key, not a bare code.
	let failed = r#""A-JOB-FAILED\u001f/api/admin/jobs?status=FAILED""#;

	// New: nothing was holding before, so it is mailed.
	set_prev("{}").await;
	mintworks_core::alert::sweep(&app).await.unwrap();
	assert_eq!(mails().await, 1);
	// The stored set is the comparison keys, not a round-tripped `Vec<Alert>`.
	let raw = store.var_get("alert.prev").await.unwrap().unwrap();
	assert!(raw.contains(&format!("{failed}:\"ERROR\"")), "{raw}");

	// Unchanged: same code, same severity, no second mail.
	set_prev(&format!("{{{failed}:\"ERROR\"}}")).await;
	mintworks_core::alert::sweep(&app).await.unwrap();
	assert_eq!(mails().await, 1);

	// Worsened: the same code at a lower severity last time is mailed again.
	set_prev(&format!("{{{failed}:\"WARN\"}}")).await;
	mintworks_core::alert::sweep(&app).await.unwrap();
	assert_eq!(mails().await, 2);
}

/// `job::thrice` retries `fail` as a whole, so an attempt that committed and lost its answer
/// made the next one see `rows_affected == 0` — indistinguishable, by the count alone, from an
/// operator's cancel. Calling it a cancel minted a periodic successor beside the row that was
/// already `PENDING` for its own retry, and every completion minted another: the doubling was
/// permanent. The 0-row path reads the row instead.
#[tokio::test]
async fn a_committed_fail_with_a_lost_response_leaves_one_live_row() {
	let db = TmpDb::new("job-fail-lost-answer");
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let inner: Arc<dyn CoreStore> = Arc::new(sql.clone());
	let store: Arc<dyn CoreStore> = Arc::new(PoolDown::fails_lost(inner, 1));

	enqueue(&store, "sweep", "{}", Some("sweep:0"), Timestamp(0)).await.unwrap();
	let mut r = Runner::new(Arc::clone(&store));
	// `Retry::Backoff` and an unspent budget, so the row goes back to `PENDING` and *is* the
	// live chain; a successor beside it is the doubling.
	r.register_periodic("sweep", 60, |_| async { Err(Error::Unavailable("nope".to_owned())) });
	assert!(r.tick(Timestamp(0)).await.unwrap());

	let live: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM jobs WHERE kind = 'sweep' AND status IN ('PENDING','RUNNING')",
	)
	.fetch_one(sql.read_pool())
	.await
	.unwrap();
	assert_eq!(live, 1, "the retrying row carries the chain; a successor beside it doubles it");
}

// ---------------------------------------------------------------- auth middleware

/// `authenticate`'s `Err(e) if required` arm sat above the arms that inspect the error, so a
/// reader-pool 500 was charged to the `AUTH_FAILED` bucket — and once it drained,
/// `charge_auth_failure` answered the 429 *instead of* the 500, laundering a database outage
/// into `E-CORE-RATELIMIT`.
#[tokio::test]
async fn a_reader_pool_outage_is_never_charged_to_the_auth_failed_bucket() {
	use axum::body::Body;
	use axum::http::Request;
	use axum::middleware::Next;
	use mintworks_core::auth_mw::{Claims, JWT_SECRET_KEY, require_auth};
	use tower::ServiceExt;

	let db = TmpDb::new("auth-pool-down");
	let sql = SqliteStore::open(&db.config()).await.unwrap();
	sql.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let inner: Arc<dyn CoreStore> = Arc::new(sql);
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::new(PoolDown::new(inner)) as Arc<dyn CoreStore>)
		.build()
		.await
		.unwrap();

	// A *valid* token: the decode has to succeed, or `verify` never reaches the store.
	let key = app.secrets.get_or_create(JWT_SECRET_KEY, 32).await.unwrap();
	let claims = Claims {
		sub: "acc_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_owned(),
		org: None,
		rol: None,
		opr: false,
		ep: 0,
		auth_at: None,
		ses: None,
		imp: None,
		typ: None,
		iat: 0,
		exp: i64::from(u32::MAX),
	};
	let token = jsonwebtoken::encode(
		&jsonwebtoken::Header::default(),
		&claims,
		&jsonwebtoken::EncodingKey::from_secret(&key).unwrap(),
	)
	.unwrap();

	let router = axum::Router::new()
		.route("/x", axum::routing::get(|| async { "ok" }))
		.layer(axum::middleware::from_fn(require_auth))
		.layer(axum::middleware::from_fn(|mut req: Request<Body>, next: Next| async move {
			req.extensions_mut().insert(ClientIp("9.9.9.9".parse().unwrap()));
			next.run(req).await
		}))
		.layer(axum::Extension(app.clone()));

	// `ratelimit.auth_failed` ships as 20/5min/ip, so the 21st request is the one that used
	// to flip to 429. Every one of them must still be the outage.
	for n in 1..=25 {
		let res = router
			.clone()
			.oneshot(
				Request::get("/x")
					.header("authorization", format!("Bearer {token}"))
					.body(Body::empty())
					.unwrap(),
			)
			.await
			.unwrap();
		assert_eq!(res.status(), 503, "request {n} must stay the outage, not become a 429");
	}
}
/// `seed_periodic` skips a kind that has a live row, and `RUNNING` counts as live — while
/// `job_claim` selects `PENDING` only. So a row a crash left `RUNNING` was neither reclaimed
/// nor re-seeded, and the chain was dead until the next process start with `/readyz` green.
/// `reclaim` has to run first, and a failed one has to be fatal.
#[tokio::test]
async fn a_periodic_row_left_running_by_a_crash_is_reclaimed_before_seeding() {
	let (db, store, sql) = fresh("boot-reclaim").await;
	sqlx::query(
		"INSERT INTO jobs (kind, payload, status, run_at, attempts, created_at)
		 VALUES (?, '{}', 'RUNNING', 0, 1, 0)",
	)
	.bind(mintworks_core::job::KIND_SWEEP)
	.execute(sql.write_pool())
	.await
	.unwrap();

	let _app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();

	let rows: Vec<(String,)> = sqlx::query_as("SELECT status FROM jobs WHERE kind = ?")
		.bind(mintworks_core::job::KIND_SWEEP)
		.fetch_all(sql.read_pool())
		.await
		.unwrap();
	assert_eq!(rows.len(), 1, "the reclaimed row is the seed, not a second one");
	assert_eq!(rows[0].0, "PENDING", "a RUNNING row no worker can claim is not 'live'");
}

/// `job_sweep` deletes finished rows whose `dedup_key` carries `PERIODIC_KEY_PREFIX`, so a
/// consumer key spelled `periodic:billing:cust_x` lost the permanent once-only record the
/// module promises and a replayed enqueue re-ran the work. The namespace is reserved now.
#[tokio::test]
async fn the_periodic_dedup_namespace_is_reserved() {
	let (_db, store, sql) = fresh("periodic-namespace").await;

	let err = enqueue(&store, "billing", "{}", Some("periodic:billing:cust_x"), Timestamp(0))
		.await
		.expect_err("a consumer must not mint a periodic scheduling token");
	assert!(matches!(err, Error::Internal(_)), "{err:?}");
	// Far out, so it is never the row `tick` below claims instead of the periodic one.
	assert!(
		enqueue(&store, "billing", "{}", Some("billing:cust_x"), Timestamp(1 << 40))
			.await
			.is_ok()
	);

	// The framework's own chain still seeds, reschedules under the prefix, and sweeps it.
	let mut r = Runner::new(Arc::clone(&store));
	r.register_periodic("sweep", 60, |_| async { Ok(()) });
	mintworks_core::job::seed_periodic(&store, "sweep").await.unwrap();
	assert!(r.tick(Timestamp(Timestamp::now().0 + 1)).await.unwrap());

	let successor: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM jobs WHERE kind = 'sweep' AND dedup_key LIKE 'periodic:%'",
	)
	.fetch_one(sql.read_pool())
	.await
	.unwrap();
	assert_eq!(successor, 1, "the reschedule still mints its prefixed token");

	// `job_sweep` reclaims a *finished* one, which is what the prefix is for.
	sqlx::query("UPDATE jobs SET status = 'DONE', done_at = 0 WHERE dedup_key LIKE 'periodic:%'")
		.execute(sql.write_pool())
		.await
		.unwrap();
	assert!(store.job_sweep(Timestamp(1 << 40)).await.unwrap() >= 1);
	let left: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE dedup_key LIKE 'periodic:%'")
			.fetch_one(sql.read_pool())
			.await
			.unwrap();
	assert_eq!(left, 0, "a finished periodic token is reclaimed");
}

/// `build` always constructed a `Runner` and always called `reclaim`, which flips **every**
/// `RUNNING` row back to `PENDING` — and `jobs.workers` is a *setting*, so it could not differ
/// between two processes sharing one database. A second instance (a rolling deploy, a
/// web+worker split) therefore yanked the first's in-flight `NAV_REPORT` and `SEND_EMAIL`
/// rows back to `PENDING` and had them run twice. `JOBS_WORKERS=0` is how a process says it
/// runs none.
#[tokio::test]
async fn a_worker_less_process_reclaims_nothing() {
	let (db, store, sql) = fresh("workers-zero").await;
	let id = enqueue(&store, "mail", "{}", None, Timestamp(0)).await.unwrap().unwrap();
	assert_eq!(store.job_claim(Timestamp(0)).await.unwrap().unwrap().id, id);
	assert_eq!(row(&sql, id).await.0, "RUNNING");

	AppBuilder::new()
		.config(Config { jobs_workers: Some(0), ..db.config() })
		.store(Arc::clone(&store))
		.build()
		.await
		.unwrap();

	assert_eq!(
		row(&sql, id).await.0,
		"RUNNING",
		"another process's in-flight job was reclaimed and will now run twice"
	);
}

/// `Settings::get`'s "no row" arm — the normal case for a key nobody ever set — called
/// `std::env::var` on every read, and `ratelimit`'s blanket limiter and `client_ip_mw` both
/// route through it, so the process-wide environment lock was taken on every HTTP request.
/// The snapshot is taken in `Settings::new`, and the row/env/default order must not change.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`a_named_scope_honours_its_environment_override`] gives: `std::env::set_var` is `unsafe`
/// on edition 2024 and this workspace forbids `unsafe`.
#[tokio::test]
async fn an_env_override_is_read_when_settings_is_built() {
	const NAME: &str = "an_env_override_is_read_when_settings_is_built";
	if reexec(NAME, "CURRENCY_BASE", "EUR") {
		return;
	}

	let (_db, store, _sql) = fresh("settings-env-snapshot").await;
	let settings = settings(store);
	assert_eq!(settings.text("currency.base").await.unwrap(), "EUR", "env beats the default");

	settings.set("currency.base", "USD", None).await.unwrap();
	assert_eq!(settings.text("currency.base").await.unwrap(), "USD", "a row beats the env");
}

/// A blank variable is **absent**, not an empty override — for a setting as it already was for
/// a secret. `.env.example` ships every key with an empty value, so a copied one used to
/// shadow the registry default with `""`: here that is a `range(3, 3)` violation on every read
/// of `currency.base`, which no row and no default could have caused.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn a_blank_variable_does_not_shadow_a_default() {
	const NAME: &str = "a_blank_variable_does_not_shadow_a_default";
	if reexec(NAME, "CURRENCY_BASE", "   ") {
		return;
	}

	let (_db, store, _sql) = fresh("settings-blank-env").await;
	assert_eq!(settings(store).text("currency.base").await.unwrap(), "HUF");
}

/// `check_required` only tested `required` keys for blankness, so a value that does not *parse*
/// first surfaced inside a job handler — as `Error::Setting`, which is `Retry::Never`, so one
/// operator mistake destroyed every queued activation link instead of delaying it. Every
/// declared key under the prefix goes through `Settings::get` now, which is what resolves the
/// environment fallback, so the process refuses to boot instead.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn check_required_refuses_a_setting_that_only_the_environment_breaks() {
	const NAME: &str = "check_required_refuses_a_setting_that_only_the_environment_breaks";
	if reexec(NAME, "EMAIL_SMTP_PORT", "99999") {
		return;
	}

	let (_db, store, _sql) = fresh("settings-check-required-env").await;
	let settings = settings(store);
	// Every `required` email key configured, so blankness is not what this trips on — and no
	// row for `email.smtp.port`, so it resolves through the environment.
	for (key, value) in
		[("email.from", "billing@example.com"), ("email.smtp.host", "smtp.example.com")]
	{
		settings.set(key, value, None).await.unwrap();
	}
	assert!(settings.int("email.smtp.port").await.is_err(), "the override is out of range");

	let err = settings.check_required("email.").await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-SETTING");
	assert!(err.to_string().contains("email.smtp.port"), "{err}");
}

/// `deployment.env` chooses which system every filing and every card charge goes to, and
/// `check_required` was only ever called with `"nav."` and `"email."`. `DEPLOYMENT_ENV=prod`
/// booted clean and first surfaced inside `REPORT_INVOICE` as `Retry::Never` — filing dead.
///
/// Re-runs itself in a child process with the variable set, for the reason
/// [`an_env_override_is_read_when_settings_is_built`] gives.
#[tokio::test]
async fn check_required_refuses_an_unknown_deployment_env() {
	const NAME: &str = "check_required_refuses_an_unknown_deployment_env";
	if reexec(NAME, "DEPLOYMENT_ENV", "prod") {
		return;
	}

	let (_db, store, _sql) = fresh("settings-check-deployment").await;
	let settings = settings(store);

	let err = settings.check_required("deployment.").await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-SETTING");
	assert!(err.to_string().contains("deployment.env"), "{err}");
}

/// A placeholder compiled in for NAV's test system must not satisfy `required` in production.
#[tokio::test]
async fn an_env_scoped_default_applies_only_under_its_deployment_env() {
	const NAME: &str = "an_env_scoped_default_applies_only_under_its_deployment_env";
	if reexec_clean(NAME) {
		return;
	}

	let (_db, store, _sql) = fresh("settings-env-scoped-default").await;
	let (registry, errors) = Registry::build(
		&[mintworks_core::settings::SETTINGS, TEST_SETTINGS],
		&[
			SettingDefault { env: Some("test"), key: "email.from", value: "test@example.test" },
			SettingDefault { env: None, key: "currency.base", value: "EUR" },
			SettingDefault { env: Some("test"), key: "currency.base", value: "USD" },
		],
		&[],
	);
	assert!(errors.is_empty(), "{errors:?}");
	let settings = Settings::new(store, Arc::new(registry));
	settings.set("email.smtp.host", "smtp.example.com", None).await.unwrap();
	settings.set("deployment.env", "test", None).await.unwrap();

	assert_eq!(settings.text("email.from").await.unwrap(), "test@example.test");
	assert_eq!(settings.text("currency.base").await.unwrap(), "USD");
	settings.check_required("email.").await.unwrap();

	settings.set("deployment.env", "production", None).await.unwrap();
	assert_eq!(settings.text("email.from").await.unwrap(), "");
	assert_eq!(settings.text("currency.base").await.unwrap(), "EUR");
	let err = settings.check_required("email.").await.unwrap_err();
	assert!(err.to_string().contains("email.from"), "{err}");
}

/// An application's `ratelimit.<scope>` default is what `check` enforces, above `SCOPES`.
#[tokio::test]
async fn an_app_default_sets_a_rate_limit() {
	let (_db, store, _sql) = fresh("ratelimit-app-default").await;
	let (registry, errors) = Registry::build(
		&[mintworks_core::settings::SETTINGS],
		&[SettingDefault { env: None, key: "ratelimit.register", value: "1/min/ip" }],
		&[],
	);
	assert!(errors.is_empty(), "{errors:?}");
	let settings = Settings::new(store, Arc::new(registry));
	let rl = RateLimiter::new();
	rl.check(&settings, "register", "1.2.3.4").await.unwrap();
	assert!(matches!(rl.check(&settings, "register", "1.2.3.4").await, Err(Error::RateLimit(_))));
}

/// A scoped bundle reaches [`mintworks_core::app::AppState::route_scopes`], the prefix list
/// `GET /api/api-keys/scopes` serves and mint validation checks against.
#[tokio::test]
async fn a_scoped_bundle_keeps_its_prefixes_through_the_builder() {
	use std::collections::BTreeSet;

	use axum::Router;
	use mintworks_core::app::{App, RouterScopeExt};

	let (db, store, _sql) = fresh("route-scopes").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.routes(
			Router::<App>::new()
				.route("/probe", axum::routing::get(|| async { "ok" }))
				.scope("invoice")
				.with(|r| r.fallback(|| async { "spa" })),
		)
		.build()
		.await
		.unwrap();

	assert_eq!(app.route_scopes, BTreeSet::from(["invoice"]));
}

#[tokio::test]
async fn an_unscoped_bundle_is_served_but_adds_no_scope() {
	use std::collections::BTreeSet;

	use axum::Router;
	use mintworks_core::app::{App, RouterScopeExt};

	let (db, store, _sql) = fresh("route-unscoped").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.routes(
			Router::<App>::new()
				.route("/probe", axum::routing::get(|| async { "ok" }))
				.scope("invoice"),
		)
		.unscoped_routes(Router::new().route("/plain", axum::routing::get(|| async { "ok" })))
		.build()
		.await
		.unwrap();

	assert_eq!(app.route_scopes, BTreeSet::from(["invoice"]));
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Pinged {
	ping_id: u32,
}

impl mintworks_core::hooks::EventKind for Pinged {
	const NAME: &'static str = "test.pinged";
}

#[tokio::test]
async fn an_emitted_event_reaches_handlers_past_a_failing_one() {
	use mintworks_core::hooks::emit;

	let (db, store, _sql) = fresh("event-hook").await;
	let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
	let named: mintworks_core::hooks::NamedEventFn =
		Arc::new(move |_: mintworks_core::App, json: serde_json::Value| {
			let tx = tx.clone();
			Box::pin(async move {
				tx.send(json).unwrap();
				Ok(())
			}) as std::pin::Pin<Box<dyn Future<Output = mintworks_core::ClResult<()>> + Send>>
		});
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.on::<Pinged, _, _>(|_, _| async { Err(Error::internal("handler failed")) })
		.on_named("test.pinged", named)
		.build()
		.await
		.unwrap();

	emit(&app, Pinged { ping_id: 7 });
	let got = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
		.await
		.unwrap();
	assert_eq!(got, Some(serde_json::json!({ "kind": "test.pinged", "pingId": 7 })));
}

#[tokio::test]
async fn emitted_event_handlers_run_in_registration_order() {
	use mintworks_core::hooks::emit;

	let (db, store, _sql) = fresh("event-order").await;
	let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
	let (tx1, tx2) = (tx.clone(), tx);
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&store))
		.on::<Pinged, _, _>(move |_, _| {
			let tx = tx1.clone();
			async move {
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
				tx.send(1).unwrap();
				Ok(())
			}
		})
		.on::<Pinged, _, _>(move |_, _| {
			let tx = tx2.clone();
			async move {
				tx.send(2).unwrap();
				Ok(())
			}
		})
		.build()
		.await
		.unwrap();

	emit(&app, Pinged { ping_id: 1 });
	let mut got = Vec::new();
	for _ in 0..2 {
		let n = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
			.await
			.unwrap();
		got.push(n.unwrap());
	}
	assert_eq!(got, [1, 2]);
}

/// A JSON or unbounded text value is user-writable, so every value has a ceiling.
#[test]
fn a_setting_value_past_64_kib_is_refused() {
	let def = SettingDef::json("app.j", "{}", "test");
	let at = |n: usize| format!("\"{}\"", "a".repeat(n - 2));
	assert!(mintworks_core::settings::parse(&def, &at(65_536)).is_ok());
	let err = mintworks_core::settings::parse(&def, &at(65_537)).unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-SETTING");
}

/// A write evicts every level of its own key, and no other key's cached value.
#[tokio::test]
async fn a_setting_write_evicts_only_its_own_key() {
	use mintworks_core::settings::{Scope, SettingValue};
	static KEYS: &[SettingDef] = &[
		SettingDef::text("app.x", "d", "test").scope(Scope::Org),
		SettingDef::text("app.y", "d", "test"),
	];
	let (_db, store, _) = fresh("setting-evict").await;
	let (registry, errors) = Registry::build(&[mintworks_core::settings::SETTINGS, KEYS], &[], &[]);
	assert!(errors.is_empty(), "{errors:?}");
	let settings = Settings::new(Arc::clone(&store), Arc::new(registry));
	let root = store.root_org_id().await.unwrap();
	let d = SettingValue::Text("d".into());
	assert_eq!(settings.get("app.y").await.unwrap(), d);
	assert_eq!(settings.get_for(root, 0, "app.x").await.unwrap(), d);

	// Behind the cache's back, so only a stale-but-kept entry still answers "d".
	store.setting_set(0, 0, "app.y", "raw", None).await.unwrap();
	settings.set_at(root, 0, "app.x", Some("v"), None).await.unwrap();
	let v = SettingValue::Text("v".into());
	assert_eq!(settings.get_for(root, 0, "app.x").await.unwrap(), v);
	assert_eq!(settings.get("app.y").await.unwrap(), d, "app.y was evicted by app.x's write");
}

// ---- blobs -----------------------------------------------------------------------------

async fn blob_app(name: &str) -> (TmpDb, mintworks_core::App, SqliteStore) {
	let (db, store, sql) = fresh(name).await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(store)
		.settings(mintworks_core::blob::SETTINGS)
		.settings(mintworks_core::cache::SETTINGS)
		.build()
		.await
		.unwrap();
	(db, app, sql)
}

/// An org-scoped cache call needs membership of that org; a global one checks nothing but the key.
#[tokio::test]
async fn a_cache_call_outside_the_callers_org_is_refused() {
	use mintworks_core::cache::Cache;
	let (_db, app, _sql) = blob_app("cache-scope").await;
	let root = app.store.root_org_id().await.unwrap();
	let cache = Cache::from_app(&app).unwrap();

	let stranger = Ctx { actor: Actor::User { account_id: 900 }, ..Ctx::system("t") };
	let got = cache.get(&stranger, Some(root), "k").await;
	assert!(matches!(got, Err(Error::NotFound)), "{got:?}");
	let esc = Ctx::public("x").with_org(root + 1).as_system("s");
	let got = cache.get(&esc, Some(root), "k").await;
	assert!(matches!(got, Err(Error::NotFound)), "{got:?}");

	assert!(cache.get(&Ctx::public("x"), None, "k").await.unwrap().is_none());
	assert!(cache.get(&Ctx::system("job"), Some(root), "k").await.unwrap().is_none());
	for bad in [String::new(), "k".repeat(257)] {
		let got = cache.get(&Ctx::public("x"), None, &bad).await;
		assert!(matches!(got, Err(Error::Validation(_))), "{got:?}");
	}
}

async fn spooled(app: &mintworks_core::App, bytes: Vec<u8>) -> mintworks_core::blob::Upload {
	let body = http_body_util::Full::new(axum::body::Bytes::from(bytes));
	mintworks_core::blob::spool(&app.config.data_dir, body).await.unwrap()
}

async fn cache_put(
	app: &mintworks_core::App,
	org: Option<i64>,
	key: &str,
	bytes: Vec<u8>,
) -> Result<(CacheEntry, std::path::PathBuf), Error> {
	let up = spooled(app, bytes).await;
	let cache = mintworks_core::cache::Cache::from_app(app).unwrap();
	cache.put_upload(&Ctx::system("t"), org, key, up, "text/plain", None).await
}

#[tokio::test]
async fn put_places_the_file_and_get_returns_it() {
	let (_db, app, _sql) = blob_app("cache-put").await;
	let (e, path) = cache_put(&app, None, "k", b"hello".to_vec()).await.unwrap();
	let cache = mintworks_core::cache::Cache::from_app(&app).unwrap();
	let (got, got_path) = cache.get(&Ctx::public("x"), None, "k").await.unwrap().unwrap();
	assert_eq!((got.sha256, &got_path), (e.sha256, &path));
	assert_eq!(std::fs::read(&path).unwrap(), b"hello");
}

#[tokio::test]
async fn a_short_file_is_a_miss() {
	let (_db, app, _sql) = blob_app("cache-short").await;
	let (_, path) = cache_put(&app, None, "k", b"hello".to_vec()).await.unwrap();
	std::fs::write(&path, b"he").unwrap();
	let cache = mintworks_core::cache::Cache::from_app(&app).unwrap();
	assert!(cache.get(&Ctx::public("x"), None, "k").await.unwrap().is_none());
}

/// A row whose file vanished is dropped on read, so the next put is not answered by it.
#[tokio::test]
async fn a_missing_file_is_dropped_and_stored_again() {
	let (_db, app, _sql) = blob_app("cache-missing").await;
	let (_, path) = cache_put(&app, None, "k", b"hello".to_vec()).await.unwrap();
	std::fs::remove_file(&path).unwrap();
	let cache = mintworks_core::cache::Cache::from_app(&app).unwrap();
	assert!(cache.get(&Ctx::public("x"), None, "k").await.unwrap().is_none());
	let (_, path) = cache_put(&app, None, "k", b"again".to_vec()).await.unwrap();
	assert_eq!(std::fs::read(&path).unwrap(), b"again");
}

#[tokio::test]
async fn a_losing_put_gets_the_winners_existing_file() {
	let (_db, app, _sql) = blob_app("cache-race").await;
	let (first, _) = cache_put(&app, None, "k", b"one".to_vec()).await.unwrap();
	let (second, path) = cache_put(&app, None, "k", b"two".to_vec()).await.unwrap();
	assert_eq!(second.sha256, first.sha256);
	assert_eq!(std::fs::read(&path).unwrap(), b"one");
}

/// A losing put reaps its own file now and counts as a use of the winner, so the eviction it
/// triggers takes another entry rather than the one it returns.
#[tokio::test]
async fn a_losing_put_reaps_its_file_and_keeps_the_winner() {
	let (db, app, sql) = blob_app("cache-race-evict").await;
	let root = app.store.root_org_id().await.unwrap();
	let (_, a) = cache_put(&app, Some(root), "k", vec![1; 700 * 1024]).await.unwrap();
	let (_, o) = cache_put(&app, None, "o", vec![2; 400 * 1024]).await.unwrap();
	sqlx::query("UPDATE cache_entries SET last_used_at = last_used_at - 10")
		.execute(sql.write_pool())
		.await
		.unwrap();
	app.settings.set("cache.max_total_bytes", "1048576", None).await.unwrap();
	let body = vec![3; 700 * 1024];
	let lost = sha_of(&body);
	let (_, path) = cache_put(&app, Some(root), "k", body).await.unwrap();
	assert_eq!(path, a);
	assert!(path.exists());
	assert!(!o.exists(), "the older entry is evicted, not the winner");
	let data_dir = &db.config().data_dir;
	let lost = mintworks_core::cache::cache_path(data_dir, &lost).unwrap();
	assert!(!lost.exists(), "the losing file is reaped");
}

#[tokio::test]
async fn a_failed_write_leaves_no_row() {
	let (db, app, _sql) = blob_app("cache-failed").await;
	let blocker = std::path::Path::new(&db.config().data_dir).join("cache");
	std::fs::write(&blocker, b"not a dir").unwrap();
	let got = cache_put(&app, None, "k", b"one".to_vec()).await;
	assert!(matches!(got, Err(Error::Unavailable(_))), "{got:?}");
	std::fs::remove_file(&blocker).unwrap();
	let (e, path) = cache_put(&app, None, "k", b"two".to_vec()).await.unwrap();
	assert_eq!(std::fs::read(&path).unwrap(), b"two", "{e:?}");
}

#[tokio::test]
async fn put_evicts_lru_over_the_org_budget() {
	let (_db, app, _sql) = blob_app("cache-evict").await;
	let root = app.store.root_org_id().await.unwrap();
	app.settings.set("cache.max_org_bytes", "1048576", None).await.unwrap();
	let (_, a) = cache_put(&app, Some(root), "a", vec![1; 600 * 1024]).await.unwrap();
	let (_, b) = cache_put(&app, Some(root), "b", vec![2; 600 * 1024]).await.unwrap();
	let cache = mintworks_core::cache::Cache::from_app(&app).unwrap();
	let ctx = Ctx::system("t");
	assert!(cache.get(&ctx, Some(root), "a").await.unwrap().is_none());
	assert!(!a.exists() && b.exists());
	let got = cache_put(&app, Some(root), "big", vec![3; 1024 * 1024 + 1]).await;
	assert!(matches!(got, Err(Error::Validation(_))), "{got:?}");
	app.settings.set("cache.max_org_bytes", "2097152", None).await.unwrap();
	app.settings.set("cache.max_total_bytes", "1048576", None).await.unwrap();
	let got = cache_put(&app, Some(root), "big", vec![3; 1024 * 1024 + 1]).await;
	assert!(matches!(got, Err(Error::Validation(_))), "over the total budget: {got:?}");
}

#[tokio::test]
async fn sweep_reaps_orphans_and_recovers_tombs() {
	let (db, app, _sql) = blob_app("cache-sweep").await;
	let data_dir = db.config().data_dir;
	let orphan = mintworks_core::cache::cache_path(&data_dir, &"ab".repeat(32)).unwrap();
	std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
	std::fs::write(&orphan, b"orphan").unwrap();
	let old = std::time::SystemTime::now() - std::time::Duration::from_hours(2);
	std::fs::File::options()
		.write(true)
		.open(&orphan)
		.unwrap()
		.set_modified(old)
		.unwrap();
	let (e, live) = cache_put(&app, None, "k", b"live".to_vec()).await.unwrap();
	let tomb = std::path::Path::new(&data_dir).join(format!("cache/tmp/{}.tomb", e.sha256));
	std::fs::rename(&live, &tomb).unwrap();

	mintworks_core::cache::sweep(&app).await.unwrap();
	assert!(!orphan.exists());
	assert!(!tomb.exists());
	assert_eq!(std::fs::read(&live).unwrap(), b"live");
}

/// Claimed then released far enough back that any `blob.unclaimed_ttl_secs` has run out.
async fn age_blob(app: &mintworks_core::App, uid: &mintworks_core::ids::BlobId) {
	let id = app.store.blob_get(uid).await.unwrap().unwrap().id;
	let now = Timestamp::now().0;
	app.store.blob_claim(id, "h", None, Timestamp(now)).await.unwrap();
	app.store
		.blob_release(id, "h", None, Timestamp(now - 100_000_000))
		.await
		.unwrap();
}

#[tokio::test]
async fn gc_removes_an_aged_unclaimed_blob_and_its_file() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	let (db, app, _sql) = blob_app("blob-gc").await;
	let root = app.store.root_org_id().await.unwrap();
	let ctx = Ctx::system("test");
	let uid = Blobs::from_app(&app)
		.unwrap()
		.put(&ctx, root, "gone".into(), "text/plain", None)
		.await
		.unwrap();
	let blob = app.store.blob_get(&uid).await.unwrap().unwrap();
	let path = blob_path(&db.config().data_dir, &blob.sha256).unwrap();
	assert!(path.exists());

	age_blob(&app, &uid).await;
	gc(&app).await.unwrap();
	assert!(app.store.blob_get(&uid).await.unwrap().is_none());
	assert!(!path.exists());
}

#[tokio::test]
async fn gc_keeps_a_file_another_row_still_names() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	let (db, app, _sql) = blob_app("blob-gc-twin").await;
	let root = app.store.root_org_id().await.unwrap();
	let (ctx, blobs) = (Ctx::system("test"), Blobs::from_app(&app).unwrap());
	let old = blobs.put(&ctx, root, "twin".into(), "text/plain", None).await.unwrap();
	let kept = blobs.put(&ctx, root, "twin".into(), "text/plain", None).await.unwrap();
	let sha = app.store.blob_get(&kept).await.unwrap().unwrap().sha256;

	age_blob(&app, &old).await;
	gc(&app).await.unwrap();
	assert!(app.store.blob_get(&old).await.unwrap().is_none());
	assert!(app.store.blob_get(&kept).await.unwrap().is_some());
	assert!(blob_path(&db.config().data_dir, &sha).unwrap().exists());
}

#[tokio::test]
async fn gc_restores_a_tomb_left_for_an_in_use_sha() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	let (db, app, _sql) = blob_app("blob-gc-tomb").await;
	let root = app.store.root_org_id().await.unwrap();
	let uid = Blobs::from_app(&app)
		.unwrap()
		.put(&Ctx::system("test"), root, "buried".into(), "text/plain", None)
		.await
		.unwrap();
	let sha = app.store.blob_get(&uid).await.unwrap().unwrap().sha256;
	let path = blob_path(&db.config().data_dir, &sha).unwrap();
	let tomb = std::path::Path::new(&db.config().data_dir).join(format!("blobs/tmp/{sha}.tomb"));
	std::fs::rename(&path, &tomb).unwrap();

	gc(&app).await.unwrap();
	assert_eq!(std::fs::read(&path).unwrap(), b"buried");
	assert!(!tomb.exists());
}

#[tokio::test]
async fn blob_hook_exports_the_uploaders_blobs() {
	use mintworks_core::blob::{BlobHook, Blobs};
	let (_db, app, sql) = blob_app("blob-export").await;
	sqlx::query("INSERT INTO accounts (uid, email, created_at) VALUES ('acc_up', 'u@e.st', 0)")
		.execute(sql.write_pool())
		.await
		.unwrap();
	let id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE uid = 'acc_up'")
		.fetch_one(sql.write_pool())
		.await
		.unwrap();
	let root = app.store.root_org_id().await.unwrap();
	sqlx::query(
		"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES (?, ?, 'MEMBER', 0, 0)",
	)
	.bind(root)
	.bind(id)
	.execute(sql.write_pool())
	.await
	.unwrap();
	let ctx = Ctx { actor: Actor::User { account_id: id }, ..Ctx::system("test") };
	let uid = Blobs::from_app(&app)
		.unwrap()
		.put(&ctx, root, "data".into(), "text/plain", Some("cv.txt"))
		.await
		.unwrap();
	let sha = app.store.blob_get(&uid).await.unwrap().unwrap().sha256;

	let acc = mintworks_core::ids::AccountId::from_trusted("acc_up".into());
	let out = BlobHook { store: Arc::clone(&app.store) }.export(&acc).await.unwrap();
	assert_eq!(out[0]["uid"], uid.as_str());
	assert_eq!(out[0]["sha256"], sha.as_str());
	assert_eq!(out[0]["mime"], "text/plain");
	assert_eq!(out[0]["size"], 4);
	assert_eq!(out[0]["name"], "cv.txt");

	BlobHook { store: Arc::clone(&app.store) }.erase(&acc).await.unwrap();
	assert!(app.store.blob_get(&uid).await.unwrap().unwrap().name.is_none());
}

/// `adopt` is framework-only and confined to the ctx's org: a member and an escalated `System` are
/// refused, as is a framework ctx with no org or another one. Afterwards the org's own admin cannot
/// see the blob, while the framework still can, and a second ref finds nothing to adopt.
#[tokio::test]
async fn adopt_is_framework_only_and_hides_the_blob_from_its_org() {
	use mintworks_core::blob::Blobs;
	let (_db, app, sql) = blob_app("blob-adopt").await;
	sqlx::query("INSERT INTO accounts (uid, email, created_at) VALUES ('acc_adm', 'a@e.st', 0)")
		.execute(sql.write_pool())
		.await
		.unwrap();
	let id: i64 = sqlx::query_scalar("SELECT id FROM accounts WHERE uid = 'acc_adm'")
		.fetch_one(sql.write_pool())
		.await
		.unwrap();
	let root = app.store.root_org_id().await.unwrap();
	sqlx::query(
		"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES (?, ?, 'ADMIN', 0, 0)",
	)
	.bind(root)
	.bind(id)
	.execute(sql.write_pool())
	.await
	.unwrap();
	let admin = Ctx { actor: Actor::User { account_id: id }, ..Ctx::system("test") };
	let escalated = Ctx { escalated: true, ..Ctx::system("test").with_org(root) };
	let system = Ctx::system("test");
	let framework = Ctx::system("test").with_org(root);
	let blobs = Blobs::from_app(&app).unwrap();
	let uid = blobs.put(&admin, root, "pic".into(), "text/plain", None).await.unwrap();

	for ctx in [&admin, &escalated, &system] {
		let err = blobs.adopt(ctx, uid.as_str(), "rec_1").await.unwrap_err();
		assert_eq!(err.parts().1, "E-AUTH-FORBIDDEN");
	}
	let other = Ctx::system("test").with_org(root + 1);
	let err = blobs.adopt(&other, uid.as_str(), "rec_1").await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-NOTFOUND");
	blobs.get(&admin, uid.as_str()).await.unwrap();
	blobs.adopt(&framework, uid.as_str(), "rec_1").await.unwrap();
	blobs.adopt(&framework, uid.as_str(), "rec_1").await.unwrap();
	let err = blobs.adopt(&framework, uid.as_str(), "rec_2").await.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-NOTFOUND");

	for ctx in [&admin, &escalated] {
		let err = blobs.get(ctx, uid.as_str()).await.unwrap_err();
		assert_eq!(err.parts().1, "E-CORE-NOTFOUND");
		let err = blobs.open(ctx, uid.as_str()).await.unwrap_err();
		assert_eq!(err.parts().1, "E-CORE-NOTFOUND");
	}
	assert_eq!(blobs.get(&system, uid.as_str()).await.unwrap().owner_ref.as_deref(), Some("rec_1"));
	blobs.open(&system, uid.as_str()).await.unwrap();
}

/// An adopted blob lives while its owner's hold stands; once released and aged, `gc` removes it.
#[tokio::test]
async fn gc_removes_an_adopted_blob_only_after_its_owner_releases() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	let (db, app, _sql) = blob_app("blob-adopt-gc").await;
	let root = app.store.root_org_id().await.unwrap();
	let ctx = Ctx::system("test").with_org(root);
	let blobs = Blobs::from_app(&app).unwrap();
	let uid = blobs.put(&ctx, root, "kept".into(), "text/plain", None).await.unwrap();
	blobs.adopt(&ctx, uid.as_str(), "rec_1").await.unwrap();
	let blob = app.store.blob_get(&uid).await.unwrap().unwrap();
	let path = blob_path(&db.config().data_dir, &blob.sha256).unwrap();

	gc(&app).await.unwrap();
	assert!(path.exists());

	let now = Timestamp::now().0;
	app.store
		.blob_release(blob.id, "rec_1", None, Timestamp(now - 100_000_000))
		.await
		.unwrap();
	gc(&app).await.unwrap();
	assert!(!path.exists());
}

#[tokio::test]
async fn put_over_the_org_quota_is_refused() {
	use mintworks_core::blob::Blobs;
	let (_db, app, _sql) = blob_app("blob-quota").await;
	let root = app.store.root_org_id().await.unwrap();
	let (ctx, blobs) = (Ctx::system("test"), Blobs::from_app(&app).unwrap());
	app.settings.set("blob.max_org_bytes", "1048576", None).await.unwrap();
	let big = axum::body::Bytes::from(vec![0u8; 1_048_000]);
	blobs.put(&ctx, root, big, "application/octet-stream", None).await.unwrap();
	let err = blobs
		.put(&ctx, root, vec![1u8; 1_000].into(), "text/plain", None)
		.await
		.unwrap_err();
	assert!(matches!(err, Error::Coded { code, .. } if code == "E-CORE-QUOTA"), "{err:?}");
}

#[tokio::test]
async fn a_claimed_upload_still_counts_toward_the_quota() {
	use mintworks_core::blob::Blobs;
	let (_db, app, _sql) = blob_app("blob-quota-claimed").await;
	let root = app.store.root_org_id().await.unwrap();
	let (ctx, blobs) = (Ctx::system("test"), Blobs::from_app(&app).unwrap());
	app.settings.set("blob.max_org_bytes", "1048576", None).await.unwrap();
	let big = axum::body::Bytes::from(vec![0u8; 1_048_000]);
	let uid = blobs.put(&ctx, root, big, "application/octet-stream", None).await.unwrap();
	blobs.claim(&ctx, uid.as_str(), "lesson:1").await.unwrap();
	let err = blobs
		.put(&ctx, root, vec![1u8; 1_000].into(), "text/plain", None)
		.await
		.unwrap_err();
	assert!(matches!(err, Error::Coded { code, .. } if code == "E-CORE-QUOTA"), "{err:?}");
}

/// A blob app over a [`PoolDown`] whose `blob_sha_in_use` knob the test turns.
async fn flaky_blob_app(name: &str) -> (TmpDb, mintworks_core::App, Arc<PoolDown>) {
	let (db, store, _) = fresh(name).await;
	let flaky = Arc::new(PoolDown::new(store));
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::clone(&flaky) as Arc<dyn CoreStore>)
		.settings(mintworks_core::blob::SETTINGS)
		.build()
		.await
		.unwrap();
	(db, app, flaky)
}

#[tokio::test]
async fn gc_restores_a_buried_file_when_the_recheck_fails() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	use std::sync::atomic::Ordering;
	let (db, app, flaky) = flaky_blob_app("blob-gc-recheck").await;
	let root = app.store.root_org_id().await.unwrap();
	let uid = Blobs::from_app(&app)
		.unwrap()
		.put(&Ctx::system("test"), root, "kept".into(), "text/plain", None)
		.await
		.unwrap();
	let sha = app.store.blob_get(&uid).await.unwrap().unwrap().sha256;
	age_blob(&app, &uid).await;

	flaky.5.store(1, Ordering::SeqCst);
	gc(&app).await.unwrap_err();
	assert!(blob_path(&db.config().data_dir, &sha).unwrap().exists());
}

/// Backdates `path`'s mtime past any `blob.unclaimed_ttl_secs` of 60.
fn backdate(path: &std::path::Path) {
	let then = std::time::SystemTime::now() - std::time::Duration::from_mins(2);
	std::fs::File::options()
		.write(true)
		.open(path)
		.unwrap()
		.set_modified(then)
		.unwrap();
}

fn sha_of(bytes: &[u8]) -> String {
	use sha2::Digest as _;
	hex::encode(sha2::Sha256::digest(bytes))
}

#[tokio::test]
async fn a_sweep_that_fails_midway_leaves_files_for_the_tree_scan() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	use std::sync::atomic::Ordering;
	let (db, app, flaky) = flaky_blob_app("blob-gc-batch").await;
	let root = app.store.root_org_id().await.unwrap();
	let (ctx, blobs) = (Ctx::system("test"), Blobs::from_app(&app).unwrap());
	let a = blobs.put(&ctx, root, "one".into(), "text/plain", None).await.unwrap();
	let b = blobs.put(&ctx, root, "two".into(), "text/plain", None).await.unwrap();
	age_blob(&app, &a).await;
	age_blob(&app, &b).await;

	flaky.5.store(0, Ordering::SeqCst);
	gc(&app).await.unwrap_err();
	assert!(app.store.blob_get(&a).await.unwrap().is_none());
	assert!(app.store.blob_get(&b).await.unwrap().is_none());
	let paths: Vec<_> = [&b"one"[..], b"two"]
		.iter()
		.map(|c| blob_path(&db.config().data_dir, &sha_of(c)).unwrap())
		.collect();
	assert!(paths.iter().all(|p| p.exists()), "rows went, files stayed");

	flaky.5.store(i64::MAX, Ordering::SeqCst);
	app.settings.set("blob.unclaimed_ttl_secs", "60", None).await.unwrap();
	for p in &paths {
		backdate(p);
	}
	gc(&app).await.unwrap();
	assert!(paths.iter().all(|p| !p.exists()));
}

#[tokio::test]
async fn gc_reaps_an_old_file_no_row_names_and_keeps_a_named_one() {
	use mintworks_core::blob::{Blobs, blob_path, gc};
	let (db, app, _sql) = blob_app("blob-gc-orphan").await;
	let root = app.store.root_org_id().await.unwrap();
	let (ctx, blobs) = (Ctx::system("test"), Blobs::from_app(&app).unwrap());
	let orphan = blobs.put(&ctx, root, "orphan".into(), "text/plain", None).await.unwrap();
	let kept = blobs.put(&ctx, root, "kept".into(), "text/plain", None).await.unwrap();
	blobs.claim(&ctx, kept.as_str(), "h").await.unwrap();
	let row = app.store.blob_get(&orphan).await.unwrap().unwrap();
	app.store.blob_delete(row.id).await.unwrap();
	let gone = blob_path(&db.config().data_dir, &row.sha256).unwrap();
	let stays = blob_path(&db.config().data_dir, &sha_of(b"kept")).unwrap();
	backdate(&gone);
	backdate(&stays);

	app.settings.set("blob.unclaimed_ttl_secs", "60", None).await.unwrap();
	gc(&app).await.unwrap();
	assert!(!gone.exists());
	assert_eq!(std::fs::read(&stays).unwrap(), b"kept");
}

#[tokio::test]
async fn put_replaces_a_truncated_file() {
	use mintworks_core::blob::{Blobs, blob_path};
	let (db, app, _sql) = blob_app("blob-truncated").await;
	let root = app.store.root_org_id().await.unwrap();
	let path = blob_path(&db.config().data_dir, &sha_of(b"whole")).unwrap();
	std::fs::create_dir_all(path.parent().unwrap()).unwrap();
	std::fs::write(&path, b"w").unwrap();
	Blobs::from_app(&app)
		.unwrap()
		.put(&Ctx::system("test"), root, "whole".into(), "text/plain", None)
		.await
		.unwrap();
	assert_eq!(std::fs::read(&path).unwrap(), b"whole");
}

#[tokio::test]
async fn a_failed_file_write_leaves_no_row() {
	use mintworks_core::blob::Blobs;
	let (db, app, _sql) = blob_app("blob-write-fail").await;
	let root = app.store.root_org_id().await.unwrap();
	let sha = sha_of(b"nowhere");
	let blocker = std::path::Path::new(&db.config().data_dir).join("blobs").join(&sha[0..2]);
	std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
	std::fs::write(&blocker, b"").unwrap();
	Blobs::from_app(&app)
		.unwrap()
		.put(&Ctx::system("test"), root, "nowhere".into(), "text/plain", None)
		.await
		.unwrap_err();
	assert_eq!(app.store.blob_org_bytes(root).await.unwrap(), 0);
}

/// An org admin must not hand-craft a type another crate authorizes: an `invoice_download` ref
/// serves whatever invoice its `target` names.
#[tokio::test]
async fn refs_create_refuses_every_reserved_type() {
	use mintworks_core::refs::{CreateRef, RESERVED_TYPES, RefStore, Refs};
	let (db, store, sql) = fresh("refs-reserved").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(store)
		.extension(Arc::new(sql) as Arc<dyn RefStore>)
		.build()
		.await
		.unwrap();
	let refs = Refs::from_app(&app).unwrap();
	let ctx = Ctx::system("test").with_org(1);
	assert!(RESERVED_TYPES.contains(&"invoice_download"));
	for t in RESERVED_TYPES {
		let req = CreateRef { ref_type: (*t).to_owned(), ..CreateRef::default() };
		assert_eq!(refs.create(&ctx, &req).await.unwrap_err().parts().1, "E-CORE-REF-TYPE", "{t}");
	}
}

/// A guessed random code must not answer `E-CORE-SLUG-TAKEN`, so the spelling is refused outright.
#[tokio::test]
async fn a_custom_code_cannot_probe_a_random_one() {
	use mintworks_core::refs::{CreateRef, RefStore, Refs};
	let (db, store, sql) = fresh("refs-probe").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(store)
		.extension(Arc::new(sql) as Arc<dyn RefStore>)
		.build()
		.await
		.unwrap();
	let refs = Refs::from_app(&app).unwrap();
	let ctx = Ctx::system("test").with_org(1);
	let req = |code: Option<String>| CreateRef {
		ref_type: "promo".to_owned(),
		code,
		..CreateRef::default()
	};

	let minted = refs.create(&ctx, &req(None)).await.unwrap();
	for guess in [minted.code.to_lowercase(), "abcdefghjkmn".to_owned()] {
		let err = refs.create(&ctx, &req(Some(guess.clone()))).await.unwrap_err();
		assert_eq!(err.parts().1, "E-CORE-SLUG-INVALID", "{guess}");
	}
	// `u` is outside the alphabet and `-` too, and eleven chars cannot be a random code.
	for slug in ["summersalesu", "summer-sales", "abcdefghjkm"] {
		assert!(refs.create(&ctx, &req(Some(slug.to_owned()))).await.is_ok(), "{slug}");
	}
}

/// An `invoice_download` code opens the public PDF route, which `refs` scope must not reach.
#[tokio::test]
async fn listing_refs_withholds_a_bearer_code() {
	use mintworks_core::ids::RefId;
	use mintworks_core::refs::{NewRef, RefStore, Refs};
	let (db, store, sql) = fresh("refs-bearer").await;
	let app = AppBuilder::new()
		.config(db.config())
		.store(store)
		.extension(Arc::new(sql.clone()) as Arc<dyn RefStore>)
		.build()
		.await
		.unwrap();
	let org_id = app.store.root_org_id().await.unwrap();
	let insert = async |code: &str, ref_type: &str| {
		let new = NewRef {
			uid: RefId::generate(),
			code: code.to_owned(),
			ref_type: ref_type.to_owned(),
			org_id,
			created_by: None,
			target: None,
			email: None,
			params: serde_json::json!({}),
			uses_left: None,
			expires_at: None,
		};
		sql.ref_insert(&new).await.unwrap()
	};
	let link = insert("LINKCODE", "invoice_download").await;
	insert("SAVE10", "coupon").await;

	let ctx = Ctx::system("test").with_org(org_id);
	let rows = Refs::from_app(&app).unwrap().list(&ctx, None).await.unwrap();
	let of = |t: &str| rows.iter().find(|r| r.ref_type == t).unwrap();
	assert_eq!(of("invoice_download").code, "");
	assert_eq!(of("invoice_download").uid, link.uid);
	assert_eq!(of("coupon").code, "SAVE10");
}

// vim: ts=4
