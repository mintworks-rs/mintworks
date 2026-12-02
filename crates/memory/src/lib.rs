// SPDX-License-Identifier: MPL-2.0
//! Markdown memory: org-scoped **spaces** hold path-addressed **docs** whose content is a chain
//! of immutable **versions**, with full-text search over each doc's current body.
#![forbid(unsafe_code)]

mod hook;
mod service;
mod store;

pub use service::{E_AUTHOR, E_CONFIG, E_KEY, E_PATH, Memory};
pub use store::{Doc, MemoryStore, NewVersion, SearchHit, Space, Version, WriteMode};

use std::sync::Arc;

use mintworks_auth::hooks::{AccountErase, AccountExport, ExportInput};
use mintworks_auth::store::AuthStore;
use mintworks_core::AppBuilder;

/// What [`install`] takes: the app-DB store and the org lookup, both needed before an `App`
/// exists to build the handle the hooks hold.
pub struct MemoryConfig {
	pub store: Arc<dyn MemoryStore>,
	pub orgs: Arc<dyn AuthStore>,
}

/// Registers the store, one shared `Arc<Memory>` (for `memory::`, the agent tools and these
/// hooks) and the `AccountExport` (section `"memory"`) / `AccountErase` hooks. The `OrgDeleted`
/// hook stays the application's: it logs rather than returns, and this crate has no logger.
pub fn install(builder: AppBuilder, cfg: MemoryConfig) -> AppBuilder {
	let memory = Arc::new(Memory::new(Arc::clone(&cfg.store), cfg.orgs));
	let (ex, er) = (Arc::clone(&memory), Arc::clone(&memory));
	builder
		.extension(memory)
		.extension(cfg.store)
		.hook::<AccountExport, _, _>(move |_, _, input: ExportInput| {
			let m = Arc::clone(&ex);
			async move { input.section("memory", m.export(&input.account).await?) }
		})
		.hook::<AccountErase, _, _>(move |_, _, acc| {
			let m = Arc::clone(&er);
			async move { m.erase(&acc).await }
		})
}

// vim: ts=4
