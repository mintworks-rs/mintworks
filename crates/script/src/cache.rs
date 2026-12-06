// SPDX-License-Identifier: MPL-2.0
//! `cache::` — `mintworks_core::cache::Cache` for script: rebuildable bytes under a key, global
//! (any ctx, public included) or scoped to an org the caller belongs to. Global entries hold only
//! data rebuildable from non-personal inputs. First writer wins; entries are bounded and
//! evictable, so a hit is never guaranteed. Keys are `Ref<str>`, not `String`: a `String`
//! parameter is taken, emptying the caller's local.

use mintworks_core::cache::Cache;
use rune::{ContextError, Module, Value, runtime::Ref};

use crate::{
	ScriptCtx,
	blob::{PutBody, spool_stream, take_body},
	error::{R, bad},
	stream::FileHandle,
	tx,
	value::{ScriptError, org_id, to_json},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GetOpts {
	#[serde(default)]
	org: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PutOpts {
	mime: String,
	#[serde(default)]
	org: Option<String>,
	/// Seconds until the entry reads as a miss.
	#[serde(default)]
	ttl: Option<i64>,
}

/// Disposition as for a blob (only raster images and PDF inline): the mime is the first
/// writer's choice, and a global entry's first writer may be anyone.
fn handle(path: std::path::PathBuf, mime: String) -> FileHandle {
	FileHandle { path, mime: Some(mime), name: None, attachment: true }
}

async fn org_of(app: &mintworks_core::App, uid: Option<&str>) -> R<Option<i64>> {
	Ok(match uid {
		Some(u) => Some(org_id(app, u).await?),
		None => None,
	})
}

/// `cache::get(ctx, key, #{org?})` — the live entry's handle for `resp::stream`, or `None`.
/// Served with a blob's disposition: only raster images and PDF inline.
#[rune::function]
async fn get(c: Ref<ScriptCtx>, key: Ref<str>, opts: Value) -> R<Option<FileHandle>> {
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let o: GetOpts = serde_json::from_value(to_json(&opts).map_err(ScriptError)?)
		.map_err(|e| bad(format!("cache::get: {e}")))?;
	let org = org_of(&app, o.org.as_deref()).await?;
	let hit = Cache::from_app(&app)?.get(&ctx, org, &key).await.map_err(ScriptError)?;
	Ok(hit.map(|(e, path)| handle(path, e.mime)))
}

/// `cache::put(ctx, key, body, #{mime, org?, ttl?})` — stores `body` (as `blob::put` takes it: a
/// `.raw()` route's `req.body`, or an `http::stream` reply whose 2xx body is spooled under
/// `script.max_body_bytes`) unless the key already holds a live entry, and returns the stored
/// entry's handle. Outside `tx::run` only.
#[rune::function]
async fn put(c: Ref<ScriptCtx>, key: Ref<str>, body: Value, opts: Value) -> R<FileHandle> {
	tx::outside_tx("cache::put")?;
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	// Every check first: a bad call leaves the body for a corrected retry, and a non-member
	// is refused before a stream is downloaded.
	let o: PutOpts = serde_json::from_value(to_json(&opts).map_err(ScriptError)?)
		.map_err(|e| bad(format!("cache::put: {e}")))?;
	let org = org_of(&app, o.org.as_deref()).await?;
	let cache = Cache::from_app(&app)?;
	cache.check_put(&ctx, org, &key, &o.mime, o.ttl).await.map_err(ScriptError)?;
	let upload = match take_body(&body, "cache::put")? {
		PutBody::Spooled(upload) => upload,
		PutBody::Stream(stream) => {
			let max = app.settings.int("script.max_body_bytes").await?;
			spool_stream(&app.config.data_dir, stream, max, "cache::put").await?
		}
	};
	let (e, path) = cache
		.put_upload(&ctx, org, &key, upload, &o.mime, o.ttl)
		.await
		.map_err(ScriptError)?;
	Ok(handle(path, e.mime))
}

/// `cache::key(input)` — the lowercase sha256 hex of `input`.
#[rune::function]
fn key(input: Ref<str>) -> String {
	Cache::key(&input)
}

/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["cache"])?;
	m.function_meta(get)?;
	m.function_meta(put)?;
	m.function_meta(key)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	fn compiles(body: &str) -> bool {
		let mut c = rune::Context::with_default_modules().unwrap();
		c.install(crate::ctx::module().unwrap()).unwrap();
		c.install(crate::stream::module().unwrap()).unwrap();
		c.install(super::module().unwrap()).unwrap();
		let src = [("t".to_owned(), body.to_owned())];
		crate::vm::Script::compile(&c, &src, None).is_ok()
	}

	#[test]
	fn cache_is_reachable() {
		assert!(compiles(
			"pub async fn main(ctx, b) { let k = cache::key(\"x\"); \
			 cache::get(ctx, k, #{}).await; cache::put(ctx, k, b, #{ mime: \"a/b\" }).await }"
		));
		assert!(!compiles("pub fn main() { cache::nope() }"));
	}
}

// vim: ts=4
