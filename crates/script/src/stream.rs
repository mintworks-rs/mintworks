// SPDX-License-Identifier: MPL-2.0
//! The opaque handles `http::stream` and `fs::open` return, and `resp::stream`, which hands one
//! to axum. The script never iterates a body: Rune 0.14 has no `Send` path for per-chunk
//! execution, and the script's deadline ends at `return` (`claude-docs/port-features.md` §3).

use std::{
	collections::HashMap,
	path::{Path, PathBuf},
	sync::Mutex,
};

use axum::{
	body::Body,
	http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header},
	response::Response,
};
use mintworks_core::{
	error::{ClResult, Error},
	http::BodyStream,
};
use rune::{
	Any, ContextError, Module, Value,
	runtime::{Protocol, Ref},
};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
	error::{self, R},
	value::{ScriptError, from_json, to_json},
};

/// `http::stream`'s reply: `.status`, `.headers` and `.text()`, which consumes the body.
#[derive(Any)]
pub struct HttpStream {
	#[rune(get, copy)]
	pub status: u16,
	pub headers: HashMap<String, String>,
	body: Mutex<Option<BodyStream>>,
}

impl HttpStream {
	pub(crate) fn new(status: u16, headers: HashMap<String, String>, body: BodyStream) -> Self {
		Self { status, headers, body: Mutex::new(Some(body)) }
	}

	pub(crate) fn take(&self) -> R<BodyStream> {
		self.body
			.lock()
			.ok()
			.and_then(|mut b| b.take())
			.ok_or_else(|| ScriptError(error::runtime("the stream body was already consumed")))
	}
}

/// `stream.text()` — the whole body, still capped at `mintworks_core::http::MAX_RESPONSE_BYTES`.
#[rune::function(instance)]
async fn text(this: Ref<HttpStream>) -> R<String> {
	let body = this.take()?;
	drop(this);
	let buf = body.collect().await.map_err(ScriptError)?;
	Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// `fs::open`'s and `blob::open`'s handle: a path already confined under its root. `mime` and
/// `name` are the blob's; `fs::open` leaves both `()`.
#[derive(Any)]
pub struct FileHandle {
	pub(crate) path: PathBuf,
	pub(crate) mime: Option<String>,
	pub(crate) name: Option<String>,
	/// A blob: served with `Content-Disposition`. An `fs::open` file keeps the bare response.
	pub(crate) attachment: bool,
}

impl FileHandle {
	/// A blob's handle, as `blob::open` returns it: `resp::stream` serves it with `mime` and a
	/// `Content-Disposition` naming `name`. For a host that resolves the blob itself, after its
	/// own access check; `path` must come from `mintworks_core::blob::Blobs::open`.
	pub fn blob(path: PathBuf, mime: String, name: Option<String>) -> Self {
		Self { path, mime: Some(mime), name, attachment: true }
	}
}

pub(crate) enum Source {
	/// Status, body and the upstream `content-encoding`, which the bytes still carry.
	Http(u16, BodyStream, Option<String>),
	/// The path, the blob's name and whether to send `Content-Disposition` (blobs only).
	File(PathBuf, Option<String>, bool),
}

/// What `resp::stream` returns; `routes::Reply` takes the source out of it.
#[derive(Any)]
pub struct Streamed {
	source: Mutex<Option<Source>>,
	content_type: Option<String>,
	cache_control: Option<HeaderValue>,
}

impl Streamed {
	pub(crate) fn take(&self) -> Option<(Source, Option<String>, Option<HeaderValue>)> {
		let source = self.source.lock().ok()?.take()?;
		Some((source, self.content_type.clone(), self.cache_control.clone()))
	}
}

/// `resp::stream(handle, #{content_type?, cache_control?})` — an `HttpStream` keeps its upstream
/// status and, unless overridden, its content type; a `FileHandle` is served with Range and
/// conditional requests. `cache_control`: see [`with_cache`].
#[rune::function(keep)]
pub fn stream(handle: Value, opts: Value) -> R<Streamed> {
	let opts = to_json(&opts)?;
	let mut content_type =
		opts.get("content_type").and_then(serde_json::Value::as_str).map(str::to_owned);
	// Parsed before the handle is taken, so a bad value leaves the body unconsumed.
	let cache_control = match opts.get("cache_control") {
		None | Some(serde_json::Value::Null) => None,
		Some(v) => {
			let v = v.as_str().filter(|s| s.is_ascii() && !s.trim().is_empty());
			Some(v.and_then(|s| HeaderValue::from_str(s).ok()).ok_or_else(|| {
				ScriptError(error::runtime(
					"resp::stream cache_control is not a valid header value",
				))
			})?)
		}
	};
	let source = if let Ok(h) = handle.borrow_ref::<HttpStream>() {
		content_type = content_type.or_else(|| h.headers.get("content-type").cloned());
		Source::Http(h.status, h.take()?, h.headers.get("content-encoding").cloned())
	} else if let Ok(f) = handle.borrow_ref::<FileHandle>() {
		content_type = content_type.or_else(|| f.mime.clone());
		Source::File(f.path.clone(), f.name.clone(), f.attachment)
	} else {
		return Err(ScriptError(error::runtime(
			"resp::stream takes an http::stream, fs::open or blob::open handle",
		)));
	};
	Ok(Streamed { source: Mutex::new(Some(source)), content_type, cache_control })
}

/// `Cache-Control` only on 2xx/304: an upstream or file error must never become a cached one.
/// Verbatim on a `.public()` route. On an `authed` one `public`/`s-maxage` becomes `private, no-store`
/// (dropping it would leave `Last-Modified` to a shared cache's heuristics), and a value without a
/// bare `private` or `no-store` gets `private` prepended.
pub(crate) fn with_cache(
	mut res: Response,
	cache_control: Option<HeaderValue>,
	authed: bool,
) -> Response {
	let s = res.status();
	let Some(v) = cache_control.filter(|_| s.is_success() || s == StatusCode::NOT_MODIFIED) else {
		return res;
	};
	let v = if authed { private_cache(v) } else { v };
	res.headers_mut().insert(header::CACHE_CONTROL, v);
	res
}

fn private_cache(v: HeaderValue) -> HeaderValue {
	let raw = v.to_str().unwrap_or_default();
	let directives = || raw.split(',').map(str::trim);
	let named = |n: &str| {
		directives().any(|d| d.split('=').next().unwrap_or_default().trim().eq_ignore_ascii_case(n))
	};
	// `private="Set-Cookie"` only privatises that field, so only a bare `private` counts.
	let bare = |n: &str| directives().any(|d| d.eq_ignore_ascii_case(n));
	if named("public") || named("s-maxage") {
		tracing::warn!(
			cache_control = raw,
			"shared Cache-Control on an authenticated route replaced"
		);
		HeaderValue::from_static("private, no-store")
	} else if bare("private") || bare("no-store") {
		v
	} else {
		HeaderValue::from_str(&format!("private, {raw}"))
			.unwrap_or(HeaderValue::from_static("private, no-store"))
	}
}

fn with_type(mut res: Response, content_type: Option<&str>) -> Response {
	if let Some(v) = content_type.and_then(|ct| HeaderValue::from_str(ct).ok()) {
		res.headers_mut().insert(header::CONTENT_TYPE, v);
	}
	// Proxied or stored bytes are untrusted, and served from the app's own origin.
	let h = res.headers_mut();
	h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
	h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox"));
	res
}

/// A trickling upstream otherwise holds the response open indefinitely: the idle timeout
/// bounds each chunk, this the whole body.
const STREAM_TOTAL: std::time::Duration = std::time::Duration::from_mins(10);

/// Upstream bytes as they arrive; each chunk waits at most the stream's idle timeout.
pub(crate) fn http_response(
	status: u16,
	content_type: Option<&str>,
	encoding: Option<&str>,
	body: BodyStream,
) -> Response {
	let start = tokio::time::Instant::now();
	let chunks = futures_util::stream::unfold(Some(body), move |state| async move {
		let mut body = state?;
		if start.elapsed() >= STREAM_TOTAL {
			return Some((Err(std::io::Error::other("upstream stream over its total cap")), None));
		}
		match body.next_chunk().await {
			Ok(Some(chunk)) => Some((Ok(chunk), Some(body))),
			Ok(None) => None,
			Err(e) => Some((Err(std::io::Error::other(e.to_string())), None)),
		}
	});
	let mut res = Response::new(Body::from_stream(chunks));
	// `@mintworks/client` reads a 401 as its own session ending, so an upstream's must not pass.
	let status = if matches!(status, 401 | 403) { 502 } else { status };
	*res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
	if let Some(v) = encoding.and_then(|e| HeaderValue::from_str(e).ok()) {
		res.headers_mut().insert(header::CONTENT_ENCODING, v);
	}
	with_type(res, content_type)
}

/// The request's own headers reach `ServeFile`, so `Range` and `If-None-Match` apply. The method
/// is forced to GET (HEAD kept): `ServeFile` answers 405 to anything else, and the route's own
/// method is the script's business.
pub(crate) async fn file_response(
	path: &Path,
	name: Option<&str>,
	attachment: bool,
	content_type: Option<&str>,
	method: &Method,
	uri: &Uri,
	headers: &HeaderMap,
) -> ClResult<Response> {
	let method = if method == Method::HEAD { Method::HEAD } else { Method::GET };
	let mut req = Request::builder()
		.method(method)
		.uri(uri.clone())
		.body(Body::empty())
		.map_err(|e| Error::internal(format!("file request: {e}")))?;
	*req.headers_mut() = headers.clone();
	// Re-checked at serve time; the remaining window needs a non-script writer in the fs root
	// (scripts cannot create symlinks).
	if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
		return Err(Error::NotFound);
	}
	let res = ServeFile::new(path)
		.oneshot(req)
		.await
		.map_err(|e| Error::internal(format!("{}: {e}", path.display())))?;
	let res = with_type(res.map(Body::new), content_type);
	Ok(if attachment { with_disposition(res, name) } else { res })
}

/// `inline` only for what a browser renders without running script: raster images and PDF.
/// Everything else downloads, so stored HTML is never a page of the app's origin.
fn with_disposition(mut res: Response, name: Option<&str>) -> Response {
	let ct = res
		.headers()
		.get(header::CONTENT_TYPE)
		.and_then(|v| v.to_str().ok())
		.unwrap_or("");
	let ct = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
	let inline = (ct.starts_with("image/") && ct != "image/svg+xml") || ct == "application/pdf";
	let mut v = String::from(if inline { "inline" } else { "attachment" });
	if let Some(n) = name {
		// ASCII only: a header value refuses the rest, and losing the header would serve inline.
		v.push_str("; filename=\"");
		v.extend(
			n.chars()
				.filter(|c| !matches!(c, '"' | '\\') && !c.is_control())
				.map(|c| if c.is_ascii() { c } else { '_' }),
		);
		v.push('"');
	}
	if let Ok(v) = HeaderValue::from_str(&v) {
		res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
	}
	res
}

/// Registers the handle types and `HttpStream::text`. In the base set: a type no function hands
/// out reaches nothing, so `fs`/`http` stay the gate.
///
/// # Errors
/// Whatever Rune raises registering a type or a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::new();
	m.ty::<HttpStream>()?;
	m.function_meta(text)?;
	// A field getter, not `#[rune(get)]`: that derive needs `TryClone`, which `HashMap` lacks.
	m.field_function(&Protocol::GET, "headers", |this: &HttpStream| -> R<Value> {
		from_json(&serde_json::json!(this.headers)).map_err(ScriptError)
	})?;
	m.ty::<FileHandle>()?;
	m.field_function(&Protocol::GET, "mime", |this: &FileHandle| this.mime.clone())?;
	m.field_function(&Protocol::GET, "name", |this: &FileHandle| this.name.clone())?;
	m.ty::<Streamed>()?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_streamed_reply_is_never_sniffed_nor_scripted() {
		let res = with_type(Response::new(Body::empty()), Some("text/html"));
		assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
		assert_eq!(res.headers()[header::CONTENT_SECURITY_POLICY], "sandbox");
	}

	#[test]
	fn a_served_file_downloads_unless_it_is_a_raster_image_or_pdf() {
		let disp = |ct, name| {
			let res = with_disposition(with_type(Response::new(Body::empty()), Some(ct)), name);
			res.headers()[header::CONTENT_DISPOSITION].to_str().unwrap().to_owned()
		};
		assert_eq!(disp("text/html", None), "attachment");
		assert_eq!(disp("image/svg+xml", None), "attachment");
		assert_eq!(disp("image/png", Some("a\"b\\c.png")), "inline; filename=\"abc.png\"");
		assert_eq!(disp("application/pdf; x=1", None), "inline");
	}

	#[tokio::test]
	async fn only_a_blob_response_carries_a_disposition() {
		let path = std::env::temp_dir().join(format!("mw-stream-{}", std::process::id()));
		std::fs::write(&path, "x").unwrap();
		let serve = |attachment| {
			let (m, u, h) = (Method::GET, Uri::from_static("/f"), HeaderMap::new());
			let path = path.clone();
			async move {
				file_response(&path, None, attachment, Some("text/html"), &m, &u, &h)
					.await
					.unwrap()
			}
		};
		assert!(!serve(false).await.headers().contains_key(header::CONTENT_DISPOSITION));
		assert_eq!(serve(true).await.headers()[header::CONTENT_DISPOSITION], "attachment");
		std::fs::remove_file(&path).unwrap();
	}

	async fn upstream(status: u16, body: &str) -> (wiremock::MockServer, BodyStream, StatusCode) {
		use wiremock::{Mock, ResponseTemplate, matchers::any};
		let server = wiremock::MockServer::builder().start().await;
		Mock::given(any())
			.respond_with(
				ResponseTemplate::new(status)
					.insert_header("content-encoding", "gzip")
					.set_body_bytes(body.as_bytes()),
			)
			.mount(&server)
			.await;
		let d = std::time::Duration::from_secs(5);
		let url = format!("{}/x", server.uri());
		let (status, _, body) =
			mintworks_core::http::stream_external("GET", &url, &[], vec![], d, d, true)
				.await
				.unwrap();
		(server, body, status)
	}

	#[tokio::test]
	async fn a_proxied_body_streams_through_with_its_encoding() {
		let (_server, body, status) = upstream(200, "chunked body").await;
		let res = http_response(status.as_u16(), Some("text/plain"), Some("gzip"), body);
		assert_eq!(res.status(), StatusCode::OK);
		assert_eq!(res.headers()[header::CONTENT_ENCODING], "gzip");
		assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
		assert_eq!(res.headers()[header::CONTENT_SECURITY_POLICY], "sandbox");
		let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
		assert_eq!(&bytes[..], b"chunked body");
	}

	#[tokio::test]
	async fn collect_reads_the_whole_body() {
		let (_server, body, _) = upstream(200, "chunked body").await;
		assert_eq!(&body.collect().await.unwrap()[..], b"chunked body");
	}

	#[tokio::test]
	async fn cache_control_is_sent_on_a_success_only() {
		let cc = || Some(HeaderValue::from_static("public, max-age=60"));
		let (_server, body, status) = upstream(200, "ok").await;
		let res = with_cache(http_response(status.as_u16(), None, None, body), cc(), false);
		assert_eq!(res.headers()[header::CACHE_CONTROL], "public, max-age=60");
		assert_eq!(res.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
		assert_eq!(res.headers()[header::CONTENT_SECURITY_POLICY], "sandbox");
		let (_server, body, status) = upstream(404, "no").await;
		let res = with_cache(http_response(status.as_u16(), None, None, body), cc(), false);
		assert!(!res.headers().contains_key(header::CACHE_CONTROL));

		let path = std::env::temp_dir().join(format!("mw-stream-cc-{}", std::process::id()));
		std::fs::write(&path, "x").unwrap();
		let (m, u, h) = (Method::GET, Uri::from_static("/f"), HeaderMap::new());
		let res = file_response(&path, None, false, None, &m, &u, &h).await.unwrap();
		let modified = res.headers()[header::LAST_MODIFIED].clone();
		assert_eq!(
			with_cache(res, cc(), false).headers()[header::CACHE_CONTROL],
			"public, max-age=60"
		);
		let mut cond = HeaderMap::new();
		cond.insert(header::IF_MODIFIED_SINCE, modified);
		let res = file_response(&path, None, false, None, &m, &u, &cond).await.unwrap();
		assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
		assert_eq!(
			with_cache(res, cc(), false).headers()[header::CACHE_CONTROL],
			"public, max-age=60"
		);
		std::fs::remove_file(&path).unwrap();
		let res = file_response(&path, None, false, None, &m, &u, &h).await.unwrap();
		assert_eq!(res.status(), StatusCode::NOT_FOUND);
		assert!(!with_cache(res, cc(), false).headers().contains_key(header::CACHE_CONTROL));
	}

	#[test]
	fn an_authenticated_stream_is_never_shared_cacheable() {
		let cc = |v: &'static str| {
			let res = axum::response::IntoResponse::into_response(StatusCode::OK);
			with_cache(res, Some(HeaderValue::from_static(v)), true)
				.headers()
				.get(header::CACHE_CONTROL)
				.cloned()
		};
		assert_eq!(cc("max-age=60").unwrap(), "private, max-age=60");
		assert_eq!(cc("public, max-age=60").unwrap(), "private, no-store");
		assert_eq!(cc("max-age=60, S-MAXAGE=600").unwrap(), "private, no-store");
		assert_eq!(
			cc("private=\"Set-Cookie\", max-age=60").unwrap(),
			"private, private=\"Set-Cookie\", max-age=60"
		);
		assert_eq!(cc("no-store").unwrap(), "no-store");
		assert_eq!(cc("Private, max-age=5").unwrap(), "Private, max-age=5");
	}

	#[test]
	fn an_invalid_cache_control_is_a_runtime_error() {
		for bad in ["a\nb", "", "  ", "max-age=60, x=é"] {
			let opts = from_json(&serde_json::json!({ "cache_control": bad })).unwrap();
			let Err(ScriptError(e)) = stream(Value::empty(), opts) else {
				panic!("accepted {bad:?}")
			};
			assert!(e.to_string().contains("cache_control"), "{e}");
		}
	}

	#[tokio::test]
	async fn an_upstream_401_is_a_bad_gateway() {
		let (_server, body, status) = upstream(401, "no").await;
		let res = http_response(status.as_u16(), None, None, body);
		assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
	}
}

// vim: ts=4
