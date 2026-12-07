// SPDX-License-Identifier: MPL-2.0
//! `DocumentHook` over the real store: export carries the blob's hash, erasure removes the
//! personal org's documents and nothing else, and a retry is a no-op. Plus `Documents::create`'s
//! quota gate.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use mintworks_core::ids::{AccountId, BlobId};
use mintworks_core::store::{Blob, CoreStore};
use mintworks_core::{config::Config, prelude::Timestamp};
use mintworks_pdf::ids::DocId;
use mintworks_pdf::{DocumentHook, DocumentStore, Documents};
use mintworks_store_sqlite::{FRAMEWORK, SqliteStore};

struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir =
			std::env::temp_dir().join(format!("mintworks-pdf-hook-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		Self(dir)
	}
}

fn config(db: &TmpDb) -> Config {
	Config {
		master_key: [0; 32],
		db_path: db.0.join("test.db").to_string_lossy().into_owned(),
		data_dir: db.0.to_string_lossy().into_owned(),
		listen: String::new(),
		base_url: String::new(),
		jobs_workers: Some(0),
	}
}

fn blob_row(org_id: i64) -> Blob {
	Blob {
		id: 0,
		uid: BlobId::generate(),
		org_id: Some(org_id),
		owner_ref: None,
		sha256: "aa11".to_owned(),
		mime: "application/pdf".to_owned(),
		size: 4,
		name: None,
		created_by: None,
		created_at: Timestamp(0),
		unref_at: Some(Timestamp(0)),
	}
}

impl Drop for TmpDb {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

#[tokio::test]
async fn erase_takes_only_the_personal_orgs_documents() {
	let db = TmpDb::new("erase");
	let store = SqliteStore::open(&config(&db)).await.unwrap();
	store.migrate(&[FRAMEWORK]).await.unwrap();
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_t', 't@e.st', 0);
		 INSERT INTO orgs (id, uid, parent_id, kind, name, owner_account_id, created_at)
		 VALUES (100, 'org_p', (SELECT id FROM orgs WHERE kind = 'ROOT'), 'PERSONAL', 'P', 1, 0),
		        (101, 'org_s', (SELECT id FROM orgs WHERE kind = 'ROOT'), 'SHARED', 'S', 1, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let mut shared = None;
	for org in [100, 100, 101] {
		let (uid, row) = (DocId::generate(), blob_row(org));
		let blob = row.uid.clone();
		store.blob_insert(&row, i64::MAX).await.unwrap().unwrap();
		store.document_insert(org, &uid, "t.typ", "k").await.unwrap();
		assert!(store.document_rendered(&uid, &blob).await.unwrap());
		if org == 101 {
			shared = Some(uid);
		}
	}
	let docs = Arc::new(store) as Arc<dyn DocumentStore>;
	let hook = DocumentHook { docs: Arc::clone(&docs) };
	let acc = AccountId::from_trusted("acc_t".to_owned());

	let out = hook.export(&acc).await.unwrap();
	assert_eq!(out.as_array().unwrap().len(), 2);
	assert_eq!(out[0]["sha256"], "aa11");
	hook.erase(&acc).await.unwrap();
	assert!(hook.export(&acc).await.unwrap().as_array().unwrap().is_empty());
	assert!(docs.document_get(101, &shared.unwrap()).await.unwrap().is_some(), "the shared org's");
	hook.erase(&acc).await.unwrap();
}

/// An over-quota org's render would fail terminally in the job's `put`; `create` refuses first.
#[tokio::test]
async fn create_refuses_an_over_quota_org() {
	let db = TmpDb::new("quota");
	let store = SqliteStore::open(&config(&db)).await.unwrap();
	store.migrate(&[FRAMEWORK]).await.unwrap();
	sqlx::raw_sql(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_t', 't@e.st', 0);
		 INSERT INTO orgs (id, uid, parent_id, kind, name, owner_account_id, created_at)
		 VALUES (101, 'org_s', (SELECT id FROM orgs WHERE kind = 'ROOT'), 'SHARED', 'S', 1, 0);",
	)
	.execute(store.write_pool())
	.await
	.unwrap();
	let big = Blob { size: 1 << 20, ..blob_row(101) };
	store.blob_insert(&big, i64::MAX).await.unwrap().unwrap();
	let app = mintworks_core::AppBuilder::new()
		.config(config(&db))
		.store(Arc::new(store.clone()) as Arc<dyn CoreStore>)
		.settings(mintworks_core::blob::SETTINGS)
		.setting_default("blob.max_org_bytes", "1048576")
		.extension(Arc::new(store) as Arc<dyn DocumentStore>)
		.build()
		.await
		.unwrap();
	let ctx = mintworks_core::Ctx::system("test").with_org(101);
	let err = Documents::from_app(&app)
		.unwrap()
		.create(&ctx, "t/main.typ", serde_json::json!({}))
		.await
		.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-QUOTA");
}

// vim: ts=4
