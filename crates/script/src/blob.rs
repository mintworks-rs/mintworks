// SPDX-License-Identifier: MPL-2.0
//! `blob::` — `mintworks_core::blob::Blobs` for script: store a `.raw()` route's body or an
//! `http::stream` reply, claim and release it per holder, list its holders, and open it for
//! `resp::stream`. Ids are `Ref<str>`, not `String`: a `String` parameter is taken, emptying the
//! caller's local.

use std::sync::{Arc, Mutex, PoisonError};

use mintworks_core::{
	auth_mw::member_role_on,
	blob::{Blobs, SpoolError, Upload, quota_error, sniff, sniff_image, spool},
};
use rune::{Any, ContextError, Module, Value, runtime::Ref};

use crate::{
	ScriptCtx,
	error::{R, bad},
	stream::{FileHandle, HttpStream},
	tx,
	value::{ScriptError, org_id, out, to_json},
};

/// `req.body` on a `.raw()` route: the spooled body, opaque to the script. One `blob::put` takes
/// it; an untaken one is deleted with the request.
#[derive(Any)]
pub struct RequestBody {
	upload: Arc<Mutex<Option<Upload>>>,
}

impl RequestBody {
	pub(crate) fn new(upload: Upload) -> Self {
		Self { upload: Arc::new(Mutex::new(Some(upload))) }
	}
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PutOpts {
	org: String,
	mime: String,
	#[serde(default)]
	name: Option<String>,
	/// Refuse a body that is not a PNG or JPEG whose magic bytes agree with `mime`.
	#[serde(default)]
	image_only: bool,
	/// Refuse a body whose magic bytes disagree with `mime` (`text/*`: one holding a NUL), and
	/// a scriptable type outright. A ZIP passes as DOCX: a container's first bytes cannot tell.
	#[serde(default)]
	sniff: bool,
}

/// The DOCX type: a ZIP container, so its magic bytes sniff as `application/zip`.
const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

/// HTML, any XML (SVG, XHTML, RSS, XSL…) and script types: a stored same-origin script passes
/// `script-src 'self'` even under `nosniff`. `mime` is lowercased and parameter-free.
fn scriptable(mime: &str) -> bool {
	mime == "text/html"
		|| mime.ends_with("/xml")
		|| mime.ends_with("+xml")
		|| matches!(
			mime,
			"text/xsl"
				| "text/javascript"
				| "application/javascript"
				| "text/ecmascript"
				| "application/ecmascript"
		)
}

/// Whether `head` (a body's first bytes) fits `mime`, compared without parameters or case: no NUL
/// for `text/*`, else [`sniff`] agrees (a DOCX is a ZIP); never a [`scriptable`] type.
fn sniff_agrees(head: &[u8], mime: &str) -> bool {
	let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
	if scriptable(&mime) {
		return false;
	}
	if mime.starts_with("text/") {
		return !head.contains(&0);
	}
	match sniff(head) {
		Some("application/zip") => mime == "application/zip" || mime == DOCX,
		Some(m) => m == mime,
		None => false,
	}
}

/// `blob::put(ctx, body, #{org, mime, name?, image_only?, sniff?})` — a new unclaimed blob of
/// `org`, as `blb_…`. `body` is a `.raw()` route's `req.body`, or an `http::stream` reply whose
/// 2xx body is spooled under `script.max_body_bytes`. `image_only: true` refuses a body that is
/// not a PNG or JPEG matching `mime`; `sniff: true` one whose first 512 bytes do not fit `mime`
/// ([`sniff_agrees`]), and an HTML, XML or script type outright.
#[rune::function]
async fn put(c: Ref<ScriptCtx>, body: Value, opts: Value) -> R<String> {
	tx::outside_tx("blob::put")?;
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	// Arguments first: a bad call leaves the body for a corrected retry.
	let o: PutOpts = serde_json::from_value(to_json(&opts).map_err(ScriptError)?)
		.map_err(|e| bad(format!("blob::put: {e}")))?;
	let org = org_id(&app, &o.org).await?;
	let blobs = Blobs::from_app(&app)?;
	let upload = match take_body(&body, "blob::put")? {
		PutBody::Spooled(upload) => upload,
		PutBody::Stream(stream) => {
			// Before spooling, so an over-quota org is not told only after the whole download;
			// the membership check first, so a non-member learns nothing of a foreign org's quota.
			member_role_on(&app, &ctx, org).await?;
			if blobs.over_quota(org).await? {
				return Err(ScriptError(quota_error()));
			}
			let max = app.settings.int("script.max_body_bytes").await?;
			spool_stream(&app.config.data_dir, stream, max, "blob::put").await?
		}
	};
	if o.image_only || o.sniff {
		let head = upload.head(512).map_err(|e| {
			ScriptError(mintworks_core::Error::Unavailable(format!("blob::put: {e}")))
		})?;
		if o.image_only && sniff_image(&head) != Some(o.mime.as_str()) {
			return Err(bad("blob::put: the body is not a PNG or JPEG image of type `mime`"));
		}
		if o.sniff && !sniff_agrees(&head, &o.mime) {
			return Err(bad("blob::put: the body's content is not of type `mime`"));
		}
	}
	let uid = blobs
		.put_upload(&ctx, org, upload, &o.mime, o.name.as_deref())
		.await
		.map_err(ScriptError)?;
	Ok(uid.to_string())
}

/// What a `put` takes as its body: a `.raw()` route's `req.body`, already spooled, or a 2xx
/// `http::stream` reply still to spool. Shared by `blob::put` and `cache::put`; `what` names the
/// caller in errors.
pub(crate) enum PutBody {
	Spooled(Upload),
	Stream(mintworks_core::http::BodyStream),
}

pub(crate) fn take_body(body: &Value, what: &str) -> R<PutBody> {
	if let Ok(b) = body.borrow_ref::<RequestBody>() {
		let upload = b.upload.lock().unwrap_or_else(PoisonError::into_inner).take();
		return Ok(PutBody::Spooled(
			upload.ok_or_else(|| bad(format!("{what}: body already stored")))?,
		));
	}
	if let Ok(h) = body.borrow_ref::<HttpStream>() {
		if !(200..300).contains(&h.status) {
			return Err(bad(format!("{what}: the upstream answered {}", h.status)));
		}
		// The bytes are stored as they arrive, so a compressed reply would be stored compressed.
		if let Some(enc) = h.headers.get("content-encoding").filter(|e| *e != "identity") {
			return Err(bad(format!(
				"{what}: the upstream reply is {enc}-encoded; request it uncompressed"
			)));
		}
		return Ok(PutBody::Stream(h.take()?));
	}
	Err(bad(format!("{what} takes a .raw() route's req.body or an http::stream reply")))
}

/// An upstream reply spooled like a `.raw()` body, capped at `script.max_body_bytes`; `what`
/// names the caller in errors.
pub(crate) async fn spool_stream(
	data_dir: &str,
	body: mintworks_core::http::BodyStream,
	max: i64,
	what: &str,
) -> R<Upload> {
	let chunks = futures_util::stream::try_unfold(body, |mut b| async move {
		Ok::<_, mintworks_core::Error>(b.next_chunk().await?.map(|c| (c, b)))
	});
	let body = http_body_util::Limited::new(
		axum::body::Body::from_stream(chunks),
		usize::try_from(max).unwrap_or(usize::MAX),
	);
	spool(data_dir, body).await.map_err(|e| match e {
		SpoolError::Body(e) if e.is::<http_body_util::LengthLimitError>() => {
			bad(format!("{what}: the upstream body exceeds script.max_body_bytes"))
		}
		SpoolError::Body(e) => {
			ScriptError(mintworks_core::Error::Unavailable(format!("{what}: {e}")))
		}
		SpoolError::Io(e) => ScriptError(e),
	})
}

/// `blob::claim(ctx, uid, ref)` — idempotent per `ref`; joins an open `tx::run`.
#[rune::function]
async fn claim(c: Ref<ScriptCtx>, uid: Ref<str>, holder: Ref<str>) -> R<()> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	Blobs::from_app(&app)?.claim(&ctx, &uid, &holder).await.map_err(ScriptError)
}

/// `blob::release(ctx, uid, ref)` — the last release starts `blob.unclaimed_ttl_secs`.
#[rune::function]
async fn release(c: Ref<ScriptCtx>, uid: Ref<str>, holder: Ref<str>) -> R<()> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	Blobs::from_app(&app)?.release(&ctx, &uid, &holder).await.map_err(ScriptError)
}

/// `blob::adopt(ctx, uid, ref)` — moves a blob of the ctx's org (another via `sys::in_org`) to
/// the holder `ref`; init and job handlers only (an escalated or request ctx is
/// `E-AUTH-FORBIDDEN`).
#[rune::function]
async fn adopt(c: Ref<ScriptCtx>, uid: Ref<str>, owner_ref: Ref<str>) -> R<()> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	Blobs::from_app(&app)?.adopt(&ctx, &uid, &owner_ref).await.map_err(ScriptError)
}

/// `blob::refs(ctx, uid)` — the holders, as `[ref]`.
#[rune::function]
async fn refs(c: Ref<ScriptCtx>, uid: Ref<str>) -> R<Vec<String>> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	Blobs::from_app(&app)?.refs(&ctx, &uid).await.map_err(ScriptError)
}

/// `blob::open(ctx, uid)` — a handle `resp::stream` serves with the blob's own mime.
#[rune::function]
async fn open(c: Ref<ScriptCtx>, uid: Ref<str>) -> R<FileHandle> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let (blob, path) = Blobs::from_app(&app)?.open(&ctx, &uid).await.map_err(ScriptError)?;
	Ok(FileHandle::blob(path, blob.mime, blob.name))
}

/// `blob::meta(ctx, uid)` — `#{mime, size}` as `blob::put` stored them: the `mime` its caller
/// gave and the byte length the server counted. Visible as to `blob::open`; another org's uid
/// is `E-CORE-NOTFOUND`.
#[rune::function]
async fn meta(c: Ref<ScriptCtx>, uid: Ref<str>) -> R<Value> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let blob = Blobs::from_app(&app)?.get(&ctx, &uid).await.map_err(ScriptError)?;
	out(&serde_json::json!({ "mime": blob.mime, "size": blob.size }))
}

/// # Errors
/// Whatever Rune raises registering a type or a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["blob"])?;
	m.ty::<RequestBody>()?;
	m.function_meta(put)?;
	m.function_meta(claim)?;
	m.function_meta(release)?;
	m.function_meta(adopt)?;
	m.function_meta(refs)?;
	m.function_meta(open)?;
	m.function_meta(meta)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::{DOCX, sniff_agrees, spool_stream};

	#[test]
	fn sniff_agrees_with_the_named_type() {
		assert!(sniff_agrees(b"%PDF-1.7", "application/pdf"));
		assert!(!sniff_agrees(b"hello", "application/pdf"));
		assert!(!sniff_agrees(b"%PDF-1.7", "image/png"));
		assert!(sniff_agrees(b"PK\x03\x04", DOCX));
		assert!(sniff_agrees(b"PK\x03\x04", "application/zip"));
		assert!(!sniff_agrees(b"PK\x03\x04", "application/pdf"));
		assert!(sniff_agrees("h\u{e9}llo".as_bytes(), "text/plain"));
		assert!(!sniff_agrees(b"a\0b", "text/markdown"));
		assert!(!sniff_agrees(b"hello", "application/octet-stream"));
		assert!(sniff_agrees(b"%PDF-1.7", "Application/PDF"));
		assert!(sniff_agrees(b"%PDF-1.7", "application/pdf; x=y"));
		assert!(sniff_agrees(b"hello", "Text/Plain"));
		assert!(!sniff_agrees(b"<p>hi</p>", "text/html"));
		assert!(!sniff_agrees(b"<svg/>", "image/svg+xml"));
		for mime in ["text/javascript", "application/rss+xml", "text/xsl"] {
			assert!(!sniff_agrees(b"x", mime), "{mime}");
		}
	}

	async fn upstream(body: &[u8]) -> (wiremock::MockServer, mintworks_core::http::BodyStream) {
		use wiremock::{Mock, ResponseTemplate, matchers::any};
		let server = wiremock::MockServer::builder().start().await;
		Mock::given(any())
			.respond_with(ResponseTemplate::new(200).set_body_bytes(body))
			.mount(&server)
			.await;
		let d = std::time::Duration::from_secs(5);
		let url = format!("{}/x", server.uri());
		let (_, _, body) =
			mintworks_core::http::stream_external("GET", &url, &[], vec![], d, d, true)
				.await
				.unwrap();
		(server, body)
	}

	#[tokio::test]
	async fn an_upstream_body_spools_whole_and_past_the_cap_is_refused() {
		struct Rm(std::path::PathBuf);
		impl Drop for Rm {
			fn drop(&mut self) {
				let _ = std::fs::remove_dir_all(&self.0);
			}
		}
		let nanos = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap()
			.as_nanos();
		let rm =
			Rm(std::env::temp_dir().join(format!("mw-blob-spool-{}-{nanos}", std::process::id())));
		let dir = rm.0.to_str().unwrap();
		let bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
		let (_s, body) = upstream(&bytes).await;
		let up = spool_stream(dir, body, 100_000, "blob::put").await.unwrap();
		assert_eq!(up.size, 100_000);
		assert_eq!(up.head(4).unwrap(), &bytes[..4]);
		let (_s, body) = upstream(&bytes).await;
		let err = spool_stream(dir, body, 99_999, "blob::put").await.err().unwrap();
		assert!(err.0.to_string().contains("max_body_bytes"), "{err:?}");
	}
}

// vim: ts=4
