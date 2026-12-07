// SPDX-License-Identifier: MPL-2.0
//! `DocumentStore` and the `jobs.result` column `RENDER_DOC` hands its sha256 back through —
//! the conformance a store adapter must pass for `mintworks-pdf`.

use mintworks_core::ids::{AccountId, BlobId};
use mintworks_core::store::{Blob, CoreStore};
use mintworks_core::types::Timestamp;
use mintworks_pdf::DocumentStore;
use mintworks_pdf::ids::DocId;
use serde_json::json;

use crate::{Harness, fresh};

async fn seed_org<H: Harness>(h: &H, id: i64, uid: &str, kind: &str) {
	h.exec(
		"INSERT INTO accounts (id, uid, email, created_at) VALUES (1, 'acc_t', 't@e.st', 0)
		 ON CONFLICT DO NOTHING",
		&[],
	)
	.await;
	h.exec(
		"INSERT INTO orgs (id, uid, parent_id, kind, name, owner_account_id, created_at)
		 VALUES (?, ?, (SELECT id FROM orgs WHERE kind = 'ROOT'), ?, 'Teszt', 1, 0)",
		&[json!(id), json!(uid), json!(kind)],
	)
	.await;
}

/// A rendered PDF's blob row in `org_id`; returns its row id and uid.
async fn blob<H: Harness>(h: &H, org_id: i64, sha: &str) -> (i64, BlobId)
where
	H::Store: CoreStore,
{
	let uid = BlobId::generate();
	let row = Blob {
		id: 0,
		uid: uid.clone(),
		org_id: Some(org_id),
		owner_ref: None,
		sha256: sha.to_owned(),
		mime: "application/pdf".to_owned(),
		size: 42,
		name: None,
		created_by: None,
		created_at: Timestamp(0),
		unref_at: Some(Timestamp(0)),
	};
	(h.store().blob_insert(&row, i64::MAX).await.unwrap().unwrap(), uid)
}

pub async fn a_document_is_pending_until_rendered_and_confined_to_its_org<H: Harness>()
where
	H::Store: DocumentStore + CoreStore,
{
	let h = fresh!(H, "pdf-documents");
	let store = h.store();
	seed_org(&h, 100, "org_a", "SHARED").await;
	seed_org(&h, 101, "org_b", "SHARED").await;

	let uid = DocId::generate();
	store
		.document_insert(100, &uid, "templates/demo.typ", "pdf:doc:x")
		.await
		.unwrap();

	let doc = store.document_get(100, &uid).await.unwrap().unwrap();
	assert_eq!(
		(doc.template.as_str(), doc.job_key.as_str(), doc.blob, doc.sha256, doc.bytes),
		("templates/demo.typ", "pdf:doc:x", None, None, None)
	);
	assert!(store.document_get(101, &uid).await.unwrap().is_none(), "another org's uid");

	let (_, b) = blob(&h, 100, "abc123").await;
	assert!(store.document_rendered(&uid, &b).await.unwrap());
	let doc = store.document_get(100, &uid).await.unwrap().unwrap();
	assert_eq!(
		(doc.blob.as_ref(), doc.sha256.as_deref(), doc.bytes),
		(Some(&b), Some("abc123"), Some(42))
	);

	// Unknown uid is `false`, not an error: the org may have been erased mid-render.
	assert!(!store.document_rendered(&DocId::generate(), &b).await.unwrap());
}

pub async fn deleting_the_org_or_the_blob_deletes_the_document<H: Harness>()
where
	H::Store: DocumentStore + CoreStore,
{
	let h = fresh!(H, "pdf-documents-cascade");
	let store = h.store();
	seed_org(&h, 100, "org_a", "SHARED").await;
	seed_org(&h, 101, "org_b", "SHARED").await;
	let (on_org, on_blob) = (DocId::generate(), DocId::generate());
	store.document_insert(100, &on_org, "t.typ", "k").await.unwrap();
	store.document_insert(101, &on_blob, "t.typ", "k").await.unwrap();
	let (blob_id, b) = blob(&h, 101, "abc123").await;
	assert!(store.document_rendered(&on_blob, &b).await.unwrap());

	h.exec("DELETE FROM orgs WHERE id = 100", &[]).await;
	assert!(store.document_get(100, &on_org).await.unwrap().is_none());
	h.exec("DELETE FROM blobs WHERE id = ?", &[json!(blob_id)]).await;
	assert!(store.document_get(101, &on_blob).await.unwrap().is_none());
}

/// Erasure takes the personal org's documents, rendered or not, and leaves a shared org's.
pub async fn account_erasure_takes_only_the_personal_orgs_documents<H: Harness>()
where
	H::Store: DocumentStore + CoreStore,
{
	let h = fresh!(H, "pdf-documents-erase");
	let store = h.store();
	seed_org(&h, 100, "org_s", "SHARED").await;
	seed_org(&h, 102, "org_p", "PERSONAL").await;
	let shared = DocId::generate();
	store.document_insert(100, &shared, "t.typ", "k").await.unwrap();
	for rendered in [true, false] {
		let uid = DocId::generate();
		store.document_insert(102, &uid, "t.typ", "k").await.unwrap();
		if rendered {
			let (_, b) = blob(&h, 102, "aa11").await;
			assert!(store.document_rendered(&uid, &b).await.unwrap());
		}
	}

	let acc = AccountId::from_trusted("acc_t".to_owned());
	assert_eq!(store.documents_for_account(&acc).await.unwrap().len(), 2);
	store.documents_erase_account(&acc).await.unwrap();
	assert!(store.documents_for_account(&acc).await.unwrap().is_empty());
	assert!(store.document_get(100, &shared).await.unwrap().is_some(), "the shared org's");
	store.documents_erase_account(&acc).await.unwrap();
}

pub async fn a_job_result_is_read_back_by_its_dedup_key<H: Harness>()
where
	H::Store: DocumentStore + CoreStore,
{
	let h = fresh!(H, "pdf-job-result");
	let store = h.store();

	assert!(store.job_result_by_key("pdf:doc:x").await.unwrap().is_none());
	let id = store
		.job_enqueue("RENDER_DOC", "{}", Some("pdf:doc:x"), Timestamp(0), None)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(
		store.job_result_by_key("pdf:doc:x").await.unwrap(),
		Some(("PENDING".to_owned(), None))
	);

	store.job_set_result(id, "deadbeef").await.unwrap();
	assert_eq!(store.job_claim(Timestamp(1)).await.unwrap().unwrap().id, id);
	store.job_complete(id, Timestamp(1)).await.unwrap();
	assert_eq!(
		store.job_result_by_key("pdf:doc:x").await.unwrap(),
		Some(("DONE".to_owned(), Some("deadbeef".to_owned())))
	);

	// A keyed row is the record the caller reads back, so the sweep must not reclaim it.
	store.job_sweep(Timestamp(i64::MAX)).await.unwrap();
	assert!(store.job_result_by_key("pdf:doc:x").await.unwrap().is_some());
}

// vim: ts=4
