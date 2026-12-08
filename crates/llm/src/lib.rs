// SPDX-License-Identifier: MPL-2.0
//! An OpenAI-compatible and native Anthropic chat client behind role profiles and provider fallback; spend is
//! recorded through `mintworks-spend`.
#![forbid(unsafe_code)]

mod anthropic;
mod config;
mod fake;
mod pricing;
mod prompts;
pub mod provider;
mod service;
mod sse;
mod structured;
mod wire;

pub use anthropic::Anthropic;
pub use config::{Target, parse_profile};
pub use fake::{Canned, FakeQueue};
pub use prompts::Prompts;
pub use prompts::lang_code;
pub use provider::{ChatStream, OpenAi, Provider};
pub use service::E_CONFIG;
pub use service::{CallSpec, Completion, Llm, LlmState, LlmStream};
pub use wire::{ChatEvent, ChatRequest, Effort, Message, Tool, ToolCall, Usage};

use mintworks_core::settings::SettingDef;

/// What [`install`] takes: the prompt registry, loaded by the application at boot.
pub struct LlmConfig {
	pub prompts: Prompts,
}

/// Registers [`SETTINGS`], [`SECRETS`], one [`LlmState`] (every `fake`-kind provider shares its
/// queue) and the prompts.
pub fn install(builder: mintworks_core::AppBuilder, cfg: LlmConfig) -> mintworks_core::AppBuilder {
	builder
		.settings(SETTINGS)
		.secrets(SECRETS)
		.extension(LlmState::default())
		.extension(std::sync::Arc::new(cfg.prompts))
}

/// The `kind` this crate's ledger rows carry.
pub const KIND: &str = "llm";

/// This crate's declared settings, registered with `AppBuilder::settings(mintworks_llm::SETTINGS)`.
/// Per-provider keys are families suffixed by provider name: families match a prefix only.
pub static SETTINGS: &[SettingDef] = &[
	SettingDef::text(
		"llm.base_url.",
		"",
		"A provider's base URL, without /v1 (anthropic kind: blank means https://api.anthropic.com).",
	)
	.family(),
	SettingDef::text(
		"llm.path.",
		"/v1/chat/completions",
		"A provider's chat-completions path under its base URL (Gemini: /v1beta/openai/chat/completions; the anthropic kind uses /v1/messages unless set).",
	)
	.family(),
	SettingDef::choice(
		"llm.kind.",
		&["openai", "anthropic", "fake"],
		"openai",
		"A provider's wire protocol.",
	)
	.family(),
	SettingDef::choice(
		"llm.effort.",
		&["send", "omit"],
		"send",
		"Whether a call's reasoningEffort reaches the provider (omit: it rejects or ignores it), on both kinds.",
	)
	.family(),
	SettingDef::int("llm.max_concurrent.", "4", "Concurrent calls allowed to one provider.")
		.family()
		.range(1, 256),
	SettingDef::flag(
		"llm.allow_internal.",
		"0",
		"Let a provider's base URL be a loopback or private address (a self-hosted model).",
	)
	.family(),
	SettingDef::int(
		"llm.slot_wait_secs",
		"10",
		"How long a call waits for a provider slot before the next profile entry; 0 = no wait.",
	)
	.range(0, 600),
	SettingDef::text(
		"llm.profile.",
		"",
		"A role's ordered provider:model fallback list, comma-separated.",
	)
	.family()
	.check(config::check_profile)
	// operator_only: script-writable must not let an org admin's script write it at `#{org}`.
	.script_writable()
	.operator_only(),
	// The key is `llm.price.<provider>:<model>` in the model's own spelling.
	SettingDef::text(
		"llm.price.",
		"",
		"A model's input,output[,cached-input] price in integer micro-EUR per 1M tokens.",
	)
	.family()
	.check(config::check_price),
];

/// `llm.api_key.<provider>`: a family, per the trailing `.`.
pub static SECRETS: &[&str] = &["llm.api_key."];

// vim: ts=4
