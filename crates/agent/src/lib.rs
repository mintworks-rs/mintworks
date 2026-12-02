// SPDX-License-Identifier: MPL-2.0
//! The agent harness: **threads** of messages in the app DB, **runs** over a thread in the core
//! DB, each run driving the LLM through tool calls and recording what it streamed as events.
#![forbid(unsafe_code)]

mod compact;
mod hook;
pub mod ids;
mod pool;
mod routes;
mod run;
mod service;
mod skills;
mod store;
mod tool;
mod tools;

pub use hook::AgentHook;
pub use pool::{Admitted, E_BUSY, Live, RunPool};
pub use routes::runs;
pub use run::{E_LIMIT, RunSpec};
pub use service::{Agent, E_CONFIG};
pub use skills::Skills;
pub use store::{
	AgentRunStore, EventKind, Message, NewMessage, NewRun, Run, RunEvent, RunStatus, Thread,
	ThreadStore,
};
pub use tool::shown;
pub use tool::{Access, SpaceGrant, Tool, ToolRun, Tools};
pub use tools::SKILL_READ;
pub use tools::memory_tools;

/// What [`install`] takes: the skills loaded from `<app-dir>/skills`, the app-DB thread store and
/// the org lookup the lifecycle hooks need before an `App` exists.
pub struct AgentConfig {
	pub skills: Skills,
	pub threads: std::sync::Arc<dyn ThreadStore>,
	pub orgs: std::sync::Arc<dyn mintworks_auth::store::AuthStore>,
}

/// Registers [`SETTINGS`], the [`RunPool`], the skills, the thread store, the [`AgentHook`] on
/// `AccountExport` (section `"agent"`) / `AccountErase` / `OrgDeleted`, the boot sweep that ends
/// a previous process's live runs `interrupted`, and the [`ids`] prefixes. The
/// `Arc<dyn AgentRunStore>` extension and the `Tools` stay the application's.
pub fn install(
	builder: mintworks_core::AppBuilder,
	cfg: AgentConfig,
) -> mintworks_core::AppBuilder {
	use mintworks_auth::hooks::{AccountErase, AccountExport, ExportInput, OrgDeleted};
	use mintworks_core::app::RouterScopeExt;
	use std::sync::Arc;
	let hook = Arc::new(AgentHook { threads: Arc::clone(&cfg.threads), orgs: cfg.orgs });
	let (ex, er, od) = (Arc::clone(&hook), Arc::clone(&hook), hook);
	builder
		.bundle("agent.runs", |g| routes::runs(g).scope("agent"))
		.settings(SETTINGS)
		.extension(RunPool::default())
		.extension(Arc::new(cfg.skills))
		.extension(cfg.threads)
		.hook::<AccountExport, _, _>(move |_, _, input: ExportInput| {
			let h = Arc::clone(&ex);
			async move { input.section("agent", h.export(&input.account).await?) }
		})
		.hook::<AccountErase, _, _>(move |_, _, acc| {
			let h = Arc::clone(&er);
			async move { h.erase(&acc).await }
		})
		// Logged, not returned: an `Err` would skip the implementations after this one.
		.hook::<OrgDeleted, _, _>(move |_, _, org| {
			let h = Arc::clone(&od);
			async move {
				if let Err(e) = h.org_deleted(&org).await {
					tracing::error!(org = org.as_str(), "agent org_deleted: {}", e);
				}
				Ok(())
			}
		})
		// No silent resume: whatever a previous process left live ends `interrupted`.
		.on_init(|app: mintworks_core::App| async move { pool::sweep(&app).await.map(|_| ()) })
		.id_prefix(ids::RunId::PREFIX, "mintworks-agent")
		.id_prefix(ids::ThreadId::PREFIX, "mintworks-agent")
}

use mintworks_core::settings::SettingDef;

/// This crate's declared settings, registered with
/// `AppBuilder::settings(mintworks_agent::SETTINGS)`.
pub static SETTINGS: &[SettingDef] = &[
	SettingDef::int("agent.max_concurrent", "8", "Live agent runs allowed in this process.")
		.range(1, 1024),
	SettingDef::int(
		"agent.max_concurrent_per_org",
		"1",
		"Live agent runs allowed per org; a run spec may override it.",
	)
	.range(1, 1024)
	.org_scoped(),
	SettingDef::int(
		"agent.queue_max",
		"32",
		"Runs allowed to wait for a slot before E-AGENT-BUSY.",
	)
	.range(0, 10_000),
	SettingDef::int(
		"agent.compact_after_tokens",
		"24000",
		"A thread's estimated context size past which older turns are summarised.",
	)
	.range(1000, 10_000_000),
];

// vim: ts=4
