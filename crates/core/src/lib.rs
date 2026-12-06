// SPDX-License-Identifier: MPL-2.0
//! Shared foundation for every `mintworks-*` crate: the error type and HTTP envelope, the
//! three-state `Patch`, timestamps, prefixed-ULID identifiers and fixed-point money.
//!
//! Dependencies point inward only — `mintworks-core` depends on no other `mintworks-*` crate.

#![forbid(unsafe_code)]

pub mod alert;
pub mod app;
pub mod audit;
pub mod auth_mw;
pub mod blob;
pub mod cache;
pub mod config;
pub mod crypto;
pub mod ctx;
pub mod error;
pub mod gencache;
pub mod health;
pub mod hooks;
pub mod http;
pub mod ids;
pub mod job;
// Request-id plumbing, mounted by `AppBuilder::run` itself. Nothing outside the crate names it.
pub(crate) mod log;
pub mod money;
pub mod prelude;
pub mod ratelimit;
pub mod refs;
pub mod secrets;
pub mod settings;
pub mod settings_admin;
pub mod store;
pub mod str_enum;
pub mod types;

pub use app::{App, AppBuilder, AppState};
pub use ctx::{Actor, Ctx};
pub use error::{ClResult, Error, Retry};

/// Registers the framework-wide blob uploads and the cache: [`blob::SETTINGS`] and
/// [`cache::SETTINGS`], both sweep handlers and their first jobs. The
/// `AccountExport`/`AccountErase` hooks for [`blob::BlobHook`] are the composition's: this crate
/// cannot name `mintworks-auth`'s hook points.
pub fn install(builder: AppBuilder, _cfg: ()) -> AppBuilder {
	// `register` installs the handler only; without the seed the sweep never runs.
	builder
		.bundle("refs", refs::routes)
		.settings(blob::SETTINGS)
		.jobs(blob::register)
		.settings(cache::SETTINGS)
		.jobs(cache::register)
		.on_init(|app: App| async move {
			blob::seed(&app.store).await?;
			cache::seed(&app.store).await
		})
}

// There is deliberately no `mintworks_core::routes` bundle to merge: `AppBuilder::run` already
// mounts `health::public()`, so merging it too trips axum's duplicate-route check and panics at
// process start, outside `CatchPanicLayer`.

// vim: ts=4
