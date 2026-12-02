// SPDX-License-Identifier: MPL-2.0
//! GDPR: an account's documents are its personal org's. Shared orgs' documents are the org's,
//! not the person's, so neither path touches them.

use std::sync::Arc;

use mintworks_core::{ClResult, ids::AccountId};
use serde_json::{Value, json};

use crate::DocumentStore;

/// Pairs with `mintworks_core::blob::BlobHook`, which erases the PDFs themselves: a document's
/// bytes are a blob of its org.
pub struct DocumentHook {
	pub docs: Arc<dyn DocumentStore>,
}

/// Registered on `mintworks_auth::hooks` by the composition root, as export section `"documents"`.
impl DocumentHook {
	pub async fn export(&self, acc: &AccountId) -> ClResult<Value> {
		let docs: Vec<Value> = self
			.docs
			.documents_for_account(acc)
			.await?
			.into_iter()
			.map(|d| {
				json!({
					"uid": d.uid.as_str(),
					"template": d.template,
					"createdAt": d.created_at,
					"sha256": d.sha256,
					"bytes": d.bytes,
				})
			})
			.collect();
		Ok(json!(docs))
	}

	pub async fn erase(&self, acc: &AccountId) -> ClResult<()> {
		self.docs.documents_erase_account(acc).await
	}
}

// vim: ts=4
