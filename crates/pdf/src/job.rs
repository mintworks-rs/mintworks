// SPDX-License-Identifier: MPL-2.0
//! `RENDER_DOC`: render a template directory to a PDF stored as a blob of the document's org.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::ids::DocId;
use axum::body::Bytes;
use mintworks_core::app::App;
use mintworks_core::blob::Blobs;
use mintworks_core::ctx::Ctx;
use mintworks_core::error::{ClResult, Error};
use mintworks_core::job::{Job, Runner};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::store::{DocumentStore, blob_holder};

pub const KIND_RENDER_DOC: &str = "RENDER_DOC";

/// The enqueued JSON. The enqueuer picks the `dedup_key` and reads the sha256 back through
/// `CoreStore::job_result_by_key`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
	/// Template directory, relative to the root given to [`register`].
	dir: String,
	/// Entry file, a key of the loaded set (`"report.typ"`).
	main: String,
	/// Each entry becomes `sys.inputs.<key>`.
	#[serde(default)]
	inputs: BTreeMap<String, String>,
	/// The `documents.uid` to mark rendered.
	doc: String,
	/// The document's `org_id`, which owns the blob.
	org: i64,
}

/// Registers the `RENDER_DOC` handler; payload directories resolve under `root`. Every payload
/// names a document, so a job without `docs` fails.
pub fn register(
	runner: &mut Runner,
	app: App,
	root: PathBuf,
	docs: Option<Arc<dyn DocumentStore>>,
) {
	runner.register(KIND_RENDER_DOC, move |job: Job| {
		let (app, root, docs) = (app.clone(), root.clone(), docs.clone());
		async move {
			let p: Payload = serde_json::from_str(&job.payload).map_err(|e| {
				Error::internal(format!("mintworks-pdf: bad {KIND_RENDER_DOC} payload: {e}"))
			})?;
			let docs = docs.as_ref().ok_or_else(|| {
				Error::internal("mintworks-pdf: RENDER_DOC without a DocumentStore")
			})?;
			let (uid, org) = (DocId::from_trusted(p.doc.clone()), p.org);
			let (sha256, pdf) = run(&root, p).await?;
			// Claimed before the row names it, so `BLOB_GC` never collects a live document.
			let (ctx, blobs, holder) =
				(Ctx::system("pdf-render"), Blobs::from_app(&app)?, blob_holder(&uid));
			let blob = blobs.put(&ctx, org, Bytes::from(pdf), "application/pdf", None).await?;
			blobs.claim(&ctx, blob.as_str(), &holder).await?;
			if docs.document_rendered(&uid, &blob).await? {
				blobs.release_others(&ctx, &holder, &blob).await?;
			} else {
				blobs.release(&ctx, blob.as_str(), &holder).await?;
			}
			app.store.job_set_result(job.id, &sha256).await
		}
	});
}

/// Normal components only, so a payload path cannot leave the template root.
pub(crate) fn is_contained(rel: &Path) -> bool {
	rel.components().all(|c| matches!(c, Component::Normal(_)))
}

/// The PDF and its sha256, which the job row hands back as its result.
async fn run(root: &Path, p: Payload) -> ClResult<(String, Vec<u8>)> {
	let rel = Path::new(&p.dir);
	if !is_contained(rel) {
		return Err(Error::internal(format!(
			"mintworks-pdf: template dir escapes root: {}",
			p.dir
		)));
	}
	let dir = root.join(rel);
	tokio::task::spawn_blocking(move || -> ClResult<(String, Vec<u8>)> {
		let files = crate::load_dir(&dir)?;
		let pdf = crate::render(&files, &p.main, &p.inputs, false)?;
		Ok((hex::encode(Sha256::digest(&pdf)), pdf))
	})
	.await
	.map_err(|e| Error::internal(format!("mintworks-pdf: render task: {e}")))?
}

// vim: ts=4
