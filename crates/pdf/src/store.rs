// SPDX-License-Identifier: MPL-2.0
//! `DocumentStore`: the `documents` rows that give a rendered PDF an org owner. The bytes are a
//! core blob, held under [`blob_holder`].

use crate::ids::DocId;
use async_trait::async_trait;
use mintworks_core::error::ClResult;
use mintworks_core::ids::{AccountId, BlobId};
use mintworks_core::prelude::Timestamp;

#[derive(Debug, Clone)]
pub struct Document {
	pub uid: DocId,
	/// Path relative to the template root, as passed to [`crate::Documents::create`].
	pub template: String,
	/// The `RENDER_DOC` job's `dedup_key`.
	pub job_key: String,
	/// `None` until the job has stored the PDF.
	pub blob: Option<BlobId>,
	/// The blob's `sha256` and `size`, `None` alongside `blob`.
	pub sha256: Option<String>,
	pub bytes: Option<i64>,
	pub created_at: Timestamp,
}

/// The prefix of [`blob_holder`]; a pin (`AppBuilder::blob_pin`).
pub const BLOB_HOLDER_PREFIX: &str = "document:";

/// The `blob_refs.ref` a document's blob is claimed under: `document:doc_<ULID>`.
pub fn blob_holder(uid: &DocId) -> String {
	format!("{BLOB_HOLDER_PREFIX}{}", uid.as_str())
}

#[async_trait]
pub trait DocumentStore: Send + Sync {
	async fn document_insert(
		&self,
		org_id: i64,
		uid: &DocId,
		template: &str,
		job_key: &str,
	) -> ClResult<()>;

	/// Points the document at its rendered `blob`. `false` for an unknown `uid`: the document
	/// or its org went while it rendered.
	async fn document_rendered(&self, uid: &DocId, blob: &BlobId) -> ClResult<bool>;

	/// Confined to `org_id`: another org's uid is `None`.
	async fn document_get(&self, org_id: i64, uid: &DocId) -> ClResult<Option<Document>>;

	/// The documents of `acc`'s personal org, oldest first; empty once the account is gone.
	async fn documents_for_account(&self, acc: &AccountId) -> ClResult<Vec<Document>>;

	/// Deletes the documents of `acc`'s personal org; a no-op once they are gone. Their blobs
	/// are `BlobHook`'s to erase, and a blob's deletion cascades to its document.
	async fn documents_erase_account(&self, acc: &AccountId) -> ClResult<()>;
}

// vim: ts=4
