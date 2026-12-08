// SPDX-License-Identifier: MPL-2.0
//! `llm::` — `mintworks-llm` for script.
//!
//! Compiled into every `ai` build; without `app.feature("llm")` the `LlmState` extension is
//! absent and a call fails `E-LLM-CONFIG`, the same gate `invoice::` has without `invoice`.

use std::sync::Arc;

use mintworks_core::error::{Error, StatusCode};
use mintworks_llm::{CallSpec, ChatRequest, E_CONFIG, Effort, Llm, Message, Prompts, Tool};
use rune::{ContextError, Module, Value, runtime::Ref};
use serde::Deserialize;
use serde_json::{Value as Json, json};

use crate::{
	ctx::ScriptCtx,
	error::{R, bad},
	tx,
	value::{ScriptError, from_json, to_json},
};

/// The `#{…}` argument of `llm::complete`. Unknown keys are refused so a misspelt `schema`
/// does not silently return unvalidated text.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Args {
	role: String,
	/// `<pack>/<step>`, rendered from the app's `packs/*/prompts/` as the system message.
	prompt: Option<String>,
	lang: String,
	vars: Json,
	messages: Vec<Message>,
	/// Offered to the model; the script runs its own tool loop over the returned `toolCalls`.
	tools: Vec<ToolArg>,
	schema: Option<Json>,
	subject: Option<String>,
	step: Option<String>,
	run: Option<String>,
	prefer: Option<String>,
	#[serde(rename = "temperatureMilli")]
	temperature_milli: Option<i64>,
	#[serde(rename = "maxTokens")]
	max_tokens: Option<u32>,
	/// `low` | `medium` | `high`; any other value fails deserialization, a 400.
	#[serde(rename = "reasoningEffort")]
	reasoning_effort: Option<Effort>,
}

impl Default for Args {
	fn default() -> Self {
		Self {
			role: String::new(),
			prompt: None,
			lang: "en".into(),
			vars: json!({}),
			messages: Vec::new(),
			tools: Vec::new(),
			schema: None,
			subject: None,
			step: None,
			run: None,
			prefer: None,
			temperature_milli: None,
			max_tokens: None,
			reasoning_effort: None,
		}
	}
}

/// One `tools` entry of `llm::complete`; `schema` is the wire `parameters`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolArg {
	name: String,
	#[serde(default)]
	description: String,
	schema: Json,
}

/// `llm::complete(ctx, #{role, prompt, lang, vars, messages, tools, schema, subject, step, run,
/// prefer, temperatureMilli, maxTokens, reasoningEffort})`
/// → `#{text, json, toolCalls, finish, usage, provider, model}`.
#[rune::function]
async fn complete(c: Ref<ScriptCtx>, args: Value) -> R<Value> {
	tx::outside_tx("llm::")?;
	let (app, ctx) = (c.app()?.clone(), c.ctx().clone());
	drop(c);
	let args: Args =
		serde_json::from_value(to_json(&args)?).map_err(|e| bad(format!("llm::complete: {e}")))?;
	if args.role.is_empty() {
		return Err(bad("llm::complete: role is required"));
	}
	let temperature_milli = match args.temperature_milli {
		None => None,
		Some(t) => Some(
			u16::try_from(t)
				.ok()
				.filter(|t| *t <= 2000)
				.ok_or_else(|| bad("llm::complete: temperatureMilli must be 0..=2000"))?,
		),
	};

	let mut messages = args.messages;
	if let Some(prompt) = &args.prompt {
		let prompts = app.extensions.get::<Arc<Prompts>>().cloned().ok_or_else(|| {
			ScriptError(Error::coded(
				StatusCode::SERVICE_UNAVAILABLE,
				E_CONFIG,
				"no prompt registry: the app did not declare app.feature(\"llm\")",
			))
		})?;
		let content = prompts.render(prompt, &args.lang, &args.vars).map_err(ScriptError)?;
		messages.insert(0, Message::System { content });
	}
	if messages.is_empty() {
		return Err(bad("llm::complete: a prompt or messages is required"));
	}

	let spec = CallSpec {
		step: args.step.or_else(|| args.prompt.clone()).unwrap_or_else(|| args.role.clone()),
		role: args.role,
		request: ChatRequest {
			messages,
			tools: args
				.tools
				.into_iter()
				.map(|t| Tool { name: t.name, description: t.description, parameters: t.schema })
				.collect(),
			max_tokens: args.max_tokens,
			temperature_milli,
			reasoning_effort: args.reasoning_effort,
		},
		schema: args.schema,
		subject: args.subject,
		run: args.run,
		prefer: args.prefer,
	};
	let done = Llm::from_app(&app)?.complete(&ctx, &spec).await.map_err(ScriptError)?;

	let tool_calls: Vec<Json> = done
		.tool_calls
		.iter()
		.map(|t| json!({ "id": t.id, "name": t.name, "arguments": t.arguments }))
		.collect();
	let usage = done.usage.map(|u| json!({ "input": u.input, "output": u.output }));
	from_json(&json!({
		"text": done.text,
		"json": done.json,
		"toolCalls": tool_calls,
		"finish": done.finish,
		"usage": usage,
		"provider": done.target.provider,
		"model": done.target.model,
	}))
	.map_err(ScriptError)
}

/// Registers `llm::`.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["llm"])?;
	m.function_meta(complete)?;
	Ok(m)
}

// vim: ts=4
