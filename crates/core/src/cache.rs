// SPDX-License-Identifier: MPL-2.0
//! A deployment-wide cache of rebuildable bytes: one `cache_entries` row per `(org, key)`, the
//! bytes on disk by sha256 under `{data_dir}/cache/`, apart from `blobs/`, so a blob API can never
//! name a cache entry or the other way round.
//!
//! A global entry (no org) is readable and writable by any ctx, a public one included: only data
//! rebuildable from non-personal inputs belongs there. An org entry checks membership like a blob
//! and goes with its org. The first writer of a key wins. A put evicts least-recently-used
//! entries of its scope until `cache.max_bytes` (global) or `cache.max_org_bytes` (each org)
//! fits, then across every scope until `cache.max_total_bytes` does; [`KIND_SWEEP`] removes
//! expired entries and re-applies the budgets. No account is recorded, so there is no GDPR hook.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::app::App;
use crate::auth_mw::member_role_on;
use crate::blob::{ShaTree, Upload, collect_files, reap, sha_path, tmp_dir};
use crate::ctx::Ctx;
use crate::error::{ClResult, Error};
use crate::job::{self, Runner};
use crate::settings::SettingDef;
use crate::store::{CacheEntry, CoreStore};
use crate::types::Timestamp;

/// The hourly sweep: expiry, then LRU eviction down to the budgets, then orphaned files.
pub const KIND_SWEEP: &str = "CACHE_SWEEP";

const SWEEP_BATCH: i64 = 500;
const MAX_KEY: usize = 256;
const MAX_MIME: usize = 255;
/// A hit bumps `last_used_at` only when it is older than this, so reads stay reads.
const TOUCH_SECS: i64 = 86_400;

pub static SETTINGS: &[SettingDef] = &[
	SettingDef::int(
		"cache.max_bytes",
		"1073741824",
		"Bytes of global cache entries kept; least recently used go first.",
	)
	.range(1_048_576, i64::MAX),
	SettingDef::int(
		"cache.max_org_bytes",
		"104857600",
		"Bytes of cache entries kept per org; least recently used go first.",
	)
	.range(1_048_576, i64::MAX),
	SettingDef::int(
		"cache.max_total_bytes",
		"10737418240",
		"Bytes of cache entries kept across the global scope and every org; least recently used \
		 go first.",
	)
	.range(1_048_576, i64::MAX),
];

/// `{data_dir}/cache/{sha[0..2]}/{sha[2..4]}/{sha}`.
pub fn cache_path(data_dir: &str, sha256: &str) -> ClResult<PathBuf> {
	sha_path(data_dir, "cache", sha256, "")
}

fn check_key(key: &str) -> ClResult<()> {
	if key.is_empty() || key.len() > MAX_KEY {
		return Err(Error::Validation(format!("cache key must be 1..={MAX_KEY} bytes")));
	}
	Ok(())
}

/// The cache service handle. An org-scoped call needs membership of that org (`System`
/// reaches every org, an escalated ctx only its own); a global call checks nothing.
#[derive(Clone)]
pub struct Cache {
	app: App,
}

impl Cache {
	/// Infallible; `ClResult` for the shape every handle shares.
	pub fn from_app(app: &App) -> ClResult<Self> {
		Ok(Self { app: app.clone() })
	}

	/// The lowercase sha256 hex of `input`: a key for content too long or too personal to be one.
	pub fn key(input: &str) -> String {
		hex::encode(Sha256::digest(input.as_bytes()))
	}

	async fn scope(&self, ctx: &Ctx, org_id: Option<i64>, key: &str) -> ClResult<()> {
		check_key(key)?;
		if let Some(org) = org_id {
			member_role_on(&self.app, ctx, org).await?;
		}
		Ok(())
	}

	/// The live entry under `(org_id, key)` and the path of its bytes; an expired entry, or one
	/// whose file is missing or short (a failed write), is a miss.
	pub async fn get(
		&self,
		ctx: &Ctx,
		org_id: Option<i64>,
		key: &str,
	) -> ClResult<Option<(CacheEntry, PathBuf)>> {
		self.scope(ctx, org_id, key).await?;
		let now = Timestamp::now();
		let Some(e) = self.app.store.cache_get(org_id, key, now).await? else { return Ok(None) };
		let path = cache_path(&self.app.config.data_dir, &e.sha256)?;
		let whole = tokio::fs::metadata(&path)
			.await
			.is_ok_and(|m| i64::try_from(m.len()).ok() == Some(e.size));
		if !whole {
			// Dropped, or the first-writer-wins put would keep answering this broken row.
			if let Some(sha) = self.app.store.cache_drop(e.id).await? {
				reap(&self.app, ShaTree::Cache, &sha).await?;
			}
			return Ok(None);
		}
		let stale = Timestamp(now.0.saturating_sub(TOUCH_SECS));
		if e.last_used_at.0 < stale.0 {
			self.app.store.cache_touch(e.id, now, stale).await?;
		}
		Ok(Some((e, path)))
	}

	/// Every check [`Self::put_upload`] makes before it touches the body, so a caller can refuse
	/// a bad argument or a non-member before reading the body at all.
	pub async fn check_put(
		&self,
		ctx: &Ctx,
		org_id: Option<i64>,
		key: &str,
		mime: &str,
		ttl_secs: Option<i64>,
	) -> ClResult<()> {
		if mime.is_empty() || mime.len() > MAX_MIME {
			return Err(Error::Validation(format!("cache mime must be 1..={MAX_MIME} bytes")));
		}
		if ttl_secs.is_some_and(|t| t < 1) {
			return Err(Error::Validation("cache ttl must be at least 1 second".into()));
		}
		self.scope(ctx, org_id, key).await
	}

	/// Stores a [`crate::blob::spool`]ed body under `(org_id, key)`, expiring after `ttl_secs`
	/// if given, then evicts least-recently-used entries of the scope down to its budget. The
	/// first writer wins: every caller gets the stored entry and its path, which may name other
	/// bytes than `upload`'s. An entry larger than its scope's budget or the total one is
	/// `E-CORE-VALIDATION`.
	pub async fn put_upload(
		&self,
		ctx: &Ctx,
		org_id: Option<i64>,
		key: &str,
		upload: Upload,
		mime: &str,
		ttl_secs: Option<i64>,
	) -> ClResult<(CacheEntry, PathBuf)> {
		self.check_put(ctx, org_id, key, mime, ttl_secs).await?;
		let budget = self
			.app
			.settings
			.int(if org_id.is_some() { "cache.max_org_bytes" } else { "cache.max_bytes" })
			.await?;
		let total = self.app.settings.int("cache.max_total_bytes").await?;
		if upload.size > budget.min(total) {
			return Err(Error::Validation("cache entry exceeds the cache budget".into()));
		}
		let now = Timestamp::now();
		let entry = CacheEntry {
			id: 0,
			org_id,
			key: key.to_owned(),
			sha256: upload.sha256.clone(),
			mime: mime.to_owned(),
			size: upload.size,
			created_at: now,
			last_used_at: now,
			expires_at: ttl_secs.map(|t| Timestamp(now.0.saturating_add(t))),
		};
		// File before row, so a row always names bytes that exist; a file left without a row is
		// aged out by `sweep`.
		let upload = Arc::new(upload);
		self.write_file(&upload).await?;
		let (stored, freed) = self.app.store.cache_put(&entry).await?;
		let mut gone: Vec<String> = freed.into_iter().collect();
		if stored.sha256 == upload.sha256 {
			// Re-placed if a concurrent `reap` discarded it before the row landed.
			self.write_file(&upload).await?;
		} else {
			gone.push(upload.sha256.clone());
			// The winner is what this call returns, so the eviction below must not take it.
			let used = Timestamp(now.0.saturating_add(1));
			self.app.store.cache_touch(stored.id, now, used).await?;
		}
		let path = cache_path(&self.app.config.data_dir, &stored.sha256)?;
		if self.app.store.cache_bytes(org_id).await? > budget {
			gone.extend(self.app.store.cache_evict(org_id, budget, now).await?);
		}
		// Full scan of cache_entries per put; track a running total if puts get hot.
		gone.extend(self.app.store.cache_evict_total(total, now).await?);
		for sha in &gone {
			if let Err(e) = reap(&self.app, ShaTree::Cache, sha).await {
				tracing::warn!(sha, error = %e, "cache reap after put failed");
			}
		}
		Ok((stored, path))
	}

	async fn write_file(&self, upload: &Arc<Upload>) -> ClResult<()> {
		let dir = self.app.config.data_dir.clone();
		let dest = cache_path(&dir, &upload.sha256)?;
		let upload = Arc::clone(upload);
		tokio::task::spawn_blocking(move || write(&dir, &dest, &upload))
			.await
			.map_err(|e| Error::internal(format!("cache: write task: {e}")))?
			.map_err(|e| Error::Unavailable(format!("cache: write: {e}")))
	}
}

/// Places `upload`'s bytes at `dest` unless a file of the same size is already there.
fn write(data_dir: &str, dest: &Path, upload: &Upload) -> std::io::Result<()> {
	if std::fs::metadata(dest).is_ok_and(|m| i64::try_from(m.len()).ok() == Some(upload.size)) {
		return Ok(());
	}
	let dir = tmp_dir(data_dir, ShaTree::Cache);
	std::fs::create_dir_all(&dir)?;
	let tmp = dir.join(ulid::Ulid::generate().to_string());
	// A copy, not a rename: a lost race in `put_upload` places the source a second time.
	let placed = (|| {
		match upload.path() {
			Some(src) => std::fs::copy(src, &tmp).map(drop)?,
			None => drop(std::fs::File::create(&tmp)?),
		}
		std::fs::File::open(&tmp)?.sync_all()?;
		if let Some(parent) = dest.parent() {
			std::fs::create_dir_all(parent)?;
		}
		std::fs::rename(&tmp, dest)
	})();
	if placed.is_err() {
		let _ = std::fs::remove_file(&tmp);
	}
	placed
}

/// Installs [`KIND_SWEEP`]; seed it with [`seed`].
pub fn register(runner: &mut Runner, app: App) {
	runner.register_periodic(KIND_SWEEP, 3_600, move |_job| {
		let app = app.clone();
		async move { sweep(&app).await }
	});
}

/// Seeds the periodic sweep. Call once at boot.
pub async fn seed(store: &Arc<dyn CoreStore>) -> ClResult<()> {
	job::seed_periodic(store, KIND_SWEEP).await
}

/// One sweep pass — the [`KIND_SWEEP`] job body: expiry, budgets a lowered setting left
/// exceeded, then files no row names.
///
/// # Errors
/// A store failure; a file that cannot be removed is logged and left.
pub async fn sweep(app: &App) -> ClResult<()> {
	let now = Timestamp::now();
	loop {
		let shas = app.store.cache_sweep_expired(now, SWEEP_BATCH).await?;
		for sha in &shas {
			reap(app, ShaTree::Cache, sha).await?;
		}
		if i64::try_from(shas.len()).unwrap_or(i64::MAX) < SWEEP_BATCH {
			break;
		}
	}
	let max_global = app.settings.int("cache.max_bytes").await?;
	for sha in app.store.cache_evict(None, max_global, now).await? {
		reap(app, ShaTree::Cache, &sha).await?;
	}
	let max_org = app.settings.int("cache.max_org_bytes").await?;
	for org in app.store.cache_orgs_over(max_org).await? {
		for sha in app.store.cache_evict(Some(org), max_org, now).await? {
			reap(app, ShaTree::Cache, &sha).await?;
		}
	}
	let max_total = app.settings.int("cache.max_total_bytes").await?;
	for sha in app.store.cache_evict_total(max_total, now).await? {
		reap(app, ShaTree::Cache, &sha).await?;
	}
	// An org's cascade deletes its rows without returning their shas; a crash can leave a
	// tomb or a file. Found here instead.
	collect_files(app, ShaTree::Cache, crate::blob::TMP_MAX_AGE).await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn cache_files_live_apart_from_blobs() {
		let p = cache_path("/data", "abcdef").unwrap();
		assert_eq!(p, PathBuf::from("/data/cache/ab/cd/abcdef"));
		assert_eq!(tmp_dir("/data", ShaTree::Cache), PathBuf::from("/data/cache/tmp"));
	}

	#[test]
	fn keys_are_one_to_256_bytes() {
		assert!(check_key("").is_err());
		assert!(check_key("k").is_ok());
		assert!(check_key(&"k".repeat(256)).is_ok());
		assert!(check_key(&"k".repeat(257)).is_err());
	}

	#[test]
	fn key_is_lowercase_sha256_hex() {
		assert_eq!(
			Cache::key("abc"),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
	}
}

// vim: ts=4
