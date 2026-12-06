// SPDX-License-Identifier: MPL-2.0
//! `cache_entries` conformance: the first writer wins, a key is scoped by its org (global = no
//! org), an expired entry is a miss, eviction takes the least recently used first, and an org's
//! entries go with the org.

use mintworks_core::store::{CacheEntry, CoreStore};
use mintworks_core::types::Timestamp;
use serde_json::json;

use crate::{Harness, fresh};

fn entry(org_id: Option<i64>, key: &str, sha: &str, size: i64, at: i64) -> CacheEntry {
	CacheEntry {
		id: 0,
		org_id,
		key: key.to_owned(),
		sha256: sha.to_owned(),
		mime: "audio/mpeg".to_owned(),
		size,
		created_at: Timestamp(at),
		last_used_at: Timestamp(at),
		expires_at: None,
	}
}

async fn org<H: Harness>(h: &H, uid: &str) -> i64
where
	H::Store: CoreStore,
{
	let root = h.store().root_org_id().await.unwrap();
	h.exec(
		"INSERT INTO orgs (uid, parent_id, kind, name, created_at) VALUES (?, ?, 'SHARED', 'x', 0)",
		&[json!(uid), json!(root)],
	)
	.await;
	h.scalar_i64("SELECT id FROM orgs WHERE uid = ?", &[json!(uid)]).await
}

/// A second put under a live key stores nothing and answers the first writer's row.
pub async fn the_first_writer_wins<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-first-wins");
	let store = h.store();
	let (first, freed) = store.cache_put(&entry(None, "k", "aa", 3, 100)).await.unwrap();
	assert_eq!(freed, None);
	assert_eq!(first.sha256, "aa");
	let (second, freed) = store.cache_put(&entry(None, "k", "bb", 5, 200)).await.unwrap();
	assert_eq!(freed, None);
	assert_eq!(second, first);
	assert_eq!(store.cache_get(None, "k", Timestamp(300)).await.unwrap(), Some(first));
	assert!(store.cache_sha_in_use("aa").await.unwrap());
	assert!(!store.cache_sha_in_use("bb").await.unwrap());
}

/// A dropped entry answers its sha once, and the next put under its key wins.
pub async fn a_dropped_entry_frees_its_key<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-drop");
	let store = h.store();
	let (first, _) = store.cache_put(&entry(None, "k", "aa", 3, 100)).await.unwrap();
	assert_eq!(store.cache_drop(first.id).await.unwrap().as_deref(), Some("aa"));
	assert_eq!(store.cache_drop(first.id).await.unwrap(), None);
	assert!(!store.cache_sha_in_use("aa").await.unwrap());
	let (second, freed) = store.cache_put(&entry(None, "k", "bb", 5, 200)).await.unwrap();
	assert_eq!((second.sha256.as_str(), freed), ("bb", None));
}

/// One key in the global scope and in two orgs is three entries, each counted in its own budget.
pub async fn a_key_is_scoped_by_its_org<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-scope");
	let store = h.store();
	let a = org(&h, "org_cache_a").await;
	let b = org(&h, "org_cache_b").await;
	store.cache_put(&entry(None, "k", "g", 1, 100)).await.unwrap();
	store.cache_put(&entry(Some(a), "k", "a", 10, 100)).await.unwrap();
	store.cache_put(&entry(Some(b), "k", "b", 100, 100)).await.unwrap();
	let at = Timestamp(200);
	assert_eq!(store.cache_get(None, "k", at).await.unwrap().unwrap().sha256, "g");
	assert_eq!(store.cache_get(Some(a), "k", at).await.unwrap().unwrap().sha256, "a");
	assert_eq!(store.cache_get(Some(b), "k", at).await.unwrap().unwrap().sha256, "b");
	assert_eq!(store.cache_get(Some(a), "other", at).await.unwrap(), None);
	assert_eq!(store.cache_bytes(None).await.unwrap(), 1);
	assert_eq!(store.cache_bytes(Some(a)).await.unwrap(), 10);
	assert_eq!(store.cache_bytes(Some(b)).await.unwrap(), 100);
	assert_eq!(store.cache_orgs_over(50).await.unwrap(), [b]);
	assert_eq!(store.cache_orgs_over(5).await.unwrap(), [a, b]);
}

/// An expired entry is a miss, a put replaces it (handing back its sha), and the sweep takes it.
pub async fn an_expired_entry_is_a_miss_and_swept<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-expiry");
	let store = h.store();
	let mut e = entry(None, "k", "old", 3, 100);
	e.expires_at = Some(Timestamp(150));
	store.cache_put(&e).await.unwrap();
	assert!(store.cache_get(None, "k", Timestamp(149)).await.unwrap().is_some());
	assert_eq!(store.cache_get(None, "k", Timestamp(150)).await.unwrap(), None);

	let (stored, freed) = store.cache_put(&entry(None, "k", "new", 4, 160)).await.unwrap();
	assert_eq!(freed.as_deref(), Some("old"));
	assert_eq!(stored.sha256, "new");

	let mut gone = entry(None, "j", "gone", 3, 100);
	gone.expires_at = Some(Timestamp(120));
	store.cache_put(&gone).await.unwrap();
	assert!(store.cache_sweep_expired(Timestamp(119), 10).await.unwrap().is_empty());
	assert_eq!(store.cache_sweep_expired(Timestamp(200), 10).await.unwrap(), ["gone"]);
	assert!(store.cache_get(None, "k", Timestamp(200)).await.unwrap().is_some());
}

/// Eviction keeps the most recently used entries that fit and takes only its own budget.
pub async fn eviction_takes_the_least_recently_used_first<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-evict");
	let store = h.store();
	let a = org(&h, "org_cache_evict").await;
	let (oldest, _) = store.cache_put(&entry(None, "1", "s1", 10, 100)).await.unwrap();
	store.cache_put(&entry(None, "2", "s2", 10, 200)).await.unwrap();
	store.cache_put(&entry(None, "3", "s3", 10, 300)).await.unwrap();
	store.cache_put(&entry(Some(a), "1", "o1", 10, 50)).await.unwrap();

	// A recent hit moves the oldest to the front; a touch within the window writes nothing.
	store.cache_touch(oldest.id, Timestamp(400), Timestamp(390)).await.unwrap();
	store.cache_touch(oldest.id, Timestamp(500), Timestamp(390)).await.unwrap();
	let hit = store.cache_get(None, "1", Timestamp(500)).await.unwrap().unwrap();
	assert_eq!(hit.last_used_at, Timestamp(400));

	assert_eq!(store.cache_evict(None, 20, Timestamp(500)).await.unwrap(), ["s2"]);
	assert_eq!(store.cache_bytes(None).await.unwrap(), 20);
	assert!(store.cache_evict(None, 20, Timestamp(500)).await.unwrap().is_empty());
	let mut left = store.cache_evict(None, 0, Timestamp(500)).await.unwrap();
	left.sort();
	assert_eq!(left, ["s1", "s3"]);
	assert_eq!(store.cache_bytes(Some(a)).await.unwrap(), 10);
}

/// Over budget, an expired entry goes before a live one, however recently it was used.
pub async fn eviction_takes_expired_entries_first<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-evict-expired");
	let store = h.store();
	store.cache_put(&entry(None, "live", "live", 10, 100)).await.unwrap();
	let mut dead = entry(None, "dead", "dead", 10, 200);
	dead.expires_at = Some(Timestamp(250));
	store.cache_put(&dead).await.unwrap();
	assert_eq!(store.cache_evict(None, 10, Timestamp(300)).await.unwrap(), ["dead"]);
	assert!(store.cache_sha_in_use("live").await.unwrap());
}

/// The total budget spans the global scope and every org: the least recently used go first.
pub async fn the_total_budget_spans_every_scope<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-evict-total");
	let store = h.store();
	let a = org(&h, "org_cache_total_a").await;
	let b = org(&h, "org_cache_total_b").await;
	store.cache_put(&entry(Some(a), "k", "a", 10, 100)).await.unwrap();
	store.cache_put(&entry(None, "k", "g", 10, 200)).await.unwrap();
	store.cache_put(&entry(Some(b), "k", "b", 10, 300)).await.unwrap();
	assert!(store.cache_evict_total(30, Timestamp(400)).await.unwrap().is_empty());
	let mut gone = store.cache_evict_total(15, Timestamp(400)).await.unwrap();
	gone.sort();
	assert_eq!(gone, ["a", "g"]);
	assert!(store.cache_sha_in_use("b").await.unwrap());
}

/// Deleting an org deletes its entries and leaves the global ones.
pub async fn an_orgs_entries_go_with_the_org<H: Harness>()
where
	H::Store: CoreStore,
{
	let h = fresh!(H, "cache-cascade");
	let store = h.store();
	let a = org(&h, "org_cache_gone").await;
	store.cache_put(&entry(Some(a), "k", "o", 3, 100)).await.unwrap();
	store.cache_put(&entry(None, "k", "g", 3, 100)).await.unwrap();
	h.exec("DELETE FROM orgs WHERE id = ?", &[json!(a)]).await;
	assert_eq!(store.cache_get(Some(a), "k", Timestamp(200)).await.unwrap(), None);
	assert!(!store.cache_sha_in_use("o").await.unwrap());
	assert!(store.cache_get(None, "k", Timestamp(200)).await.unwrap().is_some());
}

// vim: ts=4
