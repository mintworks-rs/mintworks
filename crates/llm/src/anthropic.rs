// SPDX-License-Identifier: MPL-2.0
//! The `anthropic` kind: Claude through the native `/v1/messages` API. Anthropic's
//! OpenAI-compatible endpoint ignores `reasoning_effort`, rejects `temperature` and has no prompt
//! caching, so Claude gets its own request shape and event parser.

use std::{
	collections::{BTreeMap, VecDeque},
	time::Duration,
};

use mintworks_core::{ClResult, Error, error::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
	provider::{E_REFUSED, E_UPSTREAM, broken, post_sse},
	sse::SseParser,
	wire::{ChatEvent, ChatRequest, Message, ToolCall, Usage},
};

/// Used when `llm.base_url.<provider>` is blank.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
/// This version rejects sampling parameters: `temperature_milli` is dropped, never sent.
const VERSION: &str = "2026-10-21";
/// Without a caller cap: the reply's budget, plus headroom since adaptive thinking spends from
/// `max_tokens` too.
const DEFAULT_MAX_TOKENS: u32 = 4096;
const THINKING_HEADROOM: u32 = 4000;
// One fixed ceiling though per-model output limits vary; `llm.max_tokens.<p>` is the upgrade.
const MAX_TOKENS_CAP: u32 = 64_000;

/// A native Anthropic Messages endpoint.
#[derive(Clone)]
pub struct Anthropic {
	/// Without `/v1`.
	pub base_url: String,
	/// The messages path appended to `base_url`.
	pub path: String,
	pub api_key: Option<String>,
	/// Bounds the wait for the status line.
	pub deadline: Duration,
	/// Bounds each gap between chunks after it.
	pub idle: Duration,
	/// Let `base_url` be a loopback or private address (a proxy, a test server).
	pub allow_internal: bool,
	/// Write a request's `reasoning_effort` (`llm.effort.<provider> == send`).
	pub send_effort: bool,
	/// Bounds the whole buffered read; memory is already bounded by the HTTP body cap.
	pub total: Duration,
}

impl Anthropic {
	pub fn new(base_url: impl Into<String>, api_key: Option<String>) -> Self {
		Self {
			base_url: base_url.into(),
			path: "/v1/messages".into(),
			api_key,
			deadline: Duration::from_mins(2),
			idle: Duration::from_mins(1),
			allow_internal: false,
			send_effort: true,
			total: Duration::from_mins(10),
		}
	}

	/// The whole completion's events. A cut stream, an `error` event or a timeout fails
	/// retryably and a `refusal` as `E-LLM-REFUSED`, so the profile's next entry is tried; an
	/// error after the 200 carries the usage reported so far, which was billed.
	// Read to the end before the first event, not streamed live: a refusal arrives last and
	// fallback is only possible before the first event.
	pub(crate) async fn complete(
		&self,
		model: &str,
		req: &ChatRequest,
		schema: Option<&Value>,
	) -> Result<VecDeque<ChatEvent>, (Error, Option<Usage>)> {
		let mut headers = vec![("anthropic-version", VERSION)];
		if let Some(key) = &self.api_key {
			headers.push(("x-api-key", key.as_str()));
		}
		let mut stream = post_sse(
			&self.base_url,
			&self.path,
			&headers,
			&body(req, model, schema, self.send_effort),
			self.deadline,
			self.idle,
			self.allow_internal,
		)
		.await
		.map_err(|e| (e, None))?;
		let mut parse = Parse::default();
		let read = async {
			let mut sse = SseParser::default();
			loop {
				while !parse.stopped
					&& let Some(data) = sse.next_event()
				{
					parse.event(&data)?;
				}
				if parse.stopped {
					break;
				}
				match stream.next_chunk().await {
					Ok(Some(bytes)) => sse.push(&bytes),
					Ok(None) => {
						if let Some(data) = sse.finish() {
							parse.event(&data)?;
						}
						break;
					}
					Err(e) => return Err(broken(&e.to_string())),
				}
			}
			Ok(())
		};
		let read = match tokio::time::timeout(self.total, read).await {
			Ok(r) => r,
			Err(_) => Err(Error::coded_retry(
				StatusCode::BAD_GATEWAY,
				E_UPSTREAM,
				"LLM provider timed out",
			)),
		};
		let usage = parse.usage.map(RawUsage::usage);
		read.and_then(|()| parse.finish()).map_err(|e| (e, usage))
	}
}

/// The Messages request body. System turns lift into one cached top-level `system`; the rest
/// must open on a user turn and must not end on an assistant one (a prefill, which Claude
/// rejects).
pub(crate) fn body(
	req: &ChatRequest,
	model: &str,
	schema: Option<&Value>,
	send_effort: bool,
) -> Value {
	let mut system = Vec::new();
	let mut turns: Vec<(&str, Vec<Value>)> = Vec::new();
	for m in &req.messages {
		let (role, blocks) = match m {
			Message::System { content } => {
				system.push(content.as_str());
				continue;
			}
			Message::User { content } => ("user", text(content)),
			Message::Assistant { content, tool_calls } => {
				let mut blocks = text(content.as_deref().unwrap_or_default());
				blocks.extend(tool_calls.iter().map(|c| {
					// `input` must be an object; a model's invalid arguments text is not one.
					let input = serde_json::from_str::<Value>(&c.arguments)
						.ok()
						.filter(Value::is_object)
						.unwrap_or_else(|| json!({}));
					json!({"type": "tool_use", "id": c.id, "name": c.name, "input": input})
				}));
				("assistant", blocks)
			}
			Message::Tool { tool_call_id, content } => {
				let result =
					json!({"type": "tool_result", "tool_use_id": tool_call_id, "content": content});
				match turns.last_mut() {
					// Parallel results share the one user turn after the calls, ahead of any text:
					// Anthropic requires the tool results first.
					Some((r, b)) if *r == "user" => {
						let at = b.iter().take_while(|x| x["type"] == "tool_result").count();
						b.insert(at, result);
					}
					_ => turns.push(("user", vec![result])),
				}
				continue;
			}
		};
		if blocks.is_empty() {
			continue;
		}
		match turns.last_mut() {
			Some((r, b)) if *r == role => b.extend(blocks),
			_ => turns.push((role, blocks)),
		}
	}
	if turns.first().is_none_or(|(r, _)| *r != "user") {
		turns.insert(0, ("user", text("Begin.")));
	}
	if turns.last().is_some_and(|(r, _)| *r != "user") {
		turns.push(("user", text("Continue.")));
	}
	let messages: Vec<Value> = turns
		.into_iter()
		.map(|(role, content)| json!({"role": role, "content": content}))
		.collect();
	let mut body = json!({
		"model": model,
		"max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS + THINKING_HEADROOM).min(MAX_TOKENS_CAP),
		"messages": messages,
		"stream": true,
	});
	if let Some(e) = req.reasoning_effort.filter(|_| send_effort) {
		body["output_config"]["effort"] = json!(e);
	}
	if let Some(format) = schema.and_then(strict) {
		body["output_config"]["format"] = json!({"type": "json_schema", "schema": format});
	}
	if !system.is_empty() {
		body["system"] = json!([{
			"type": "text",
			"text": system.join("\n\n"),
			"cache_control": { "type": "ephemeral" },
		}]);
	}
	if !req.tools.is_empty() {
		body["tools"] = req
			.tools
			.iter()
			.map(
				|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}),
			)
			.collect();
	}
	body
}

/// `schema` as structured outputs accept it, the SDKs' rewrite: unsupported constraints
/// dropped, `oneOf` read as `anyOf`, every object closed. `None` when an object lists no
/// `properties` — Claude could only return `{}` for it — or a keyword is outside the accepted
/// set, which could make the API reject the call. `Llm::complete` validates the original.
fn strict(schema: &Value) -> Option<Value> {
	let Value::Object(src) = schema else { return Some(schema.clone()) };
	let mut out = serde_json::Map::new();
	for (k, v) in src {
		let v = match k.as_str() {
			"minimum"
			| "maximum"
			| "exclusiveMinimum"
			| "exclusiveMaximum"
			| "multipleOf"
			| "minLength"
			| "maxLength"
			| "maxItems"
			| "minProperties"
			| "maxProperties"
			| "not"
			| "additionalProperties" => continue,
			"minItems" if v.as_u64().is_some_and(|n| n > 1) => continue,
			// Maps of name → schema: the names are not keywords.
			"properties" | "$defs" | "definitions" => {
				let Value::Object(m) = v else { continue };
				Value::Object(
					m.iter().map(|(n, s)| Some((n.clone(), strict(s)?))).collect::<Option<_>>()?,
				)
			}
			"items" if v.is_object() => strict(v)?,
			"anyOf" | "oneOf" | "allOf" => {
				let Value::Array(a) = v else { return None };
				Value::Array(a.iter().map(strict).collect::<Option<_>>()?)
			}
			// The SDKs drop a format outside the documented set rather than send it.
			"format" if !FORMATS.contains(&v.as_str().unwrap_or_default()) => continue,
			"type" | "required" | "enum" | "const" | "description" | "title" | "default"
			| "$ref" | "format" | "pattern" | "minItems" => v.clone(),
			_ => return None,
		};
		out.insert(if k == "oneOf" { "anyOf".into() } else { k.clone() }, v);
	}
	if out.contains_key("anyOf") && (out.contains_key("type") || out.contains_key("properties")) {
		return None;
	}
	let is_object = match src.get("type") {
		Some(Value::String(t)) => t == "object",
		Some(Value::Array(ts)) => ts.iter().any(|t| t == "object"),
		_ => src.contains_key("properties"),
	};
	if is_object {
		if out
			.get("properties")
			.and_then(Value::as_object)
			.is_none_or(serde_json::Map::is_empty)
		{
			return None;
		}
		out.insert("additionalProperties".into(), Value::Bool(false));
	}
	Some(Value::Object(out))
}

/// The string formats structured outputs accept.
const FORMATS: &[&str] = &[
	"date-time",
	"time",
	"date",
	"duration",
	"email",
	"hostname",
	"uri",
	"ipv4",
	"ipv6",
	"uuid",
];

/// One text block, or none for blank text: the API rejects empty text blocks.
fn text(s: &str) -> Vec<Value> {
	if s.trim().is_empty() { Vec::new() } else { vec![json!({"type": "text", "text": s})] }
}

/// One stream event; each `data:` payload carries its own `type`, so `event:` lines are moot.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
	MessageStart {
		message: Started,
	},
	ContentBlockStart {
		index: u32,
		content_block: Block,
	},
	ContentBlockDelta {
		index: u32,
		delta: Delta,
	},
	ContentBlockStop {
		index: u32,
	},
	MessageDelta {
		#[serde(default)]
		delta: Stop,
		#[serde(default)]
		usage: Option<RawUsage>,
	},
	MessageStop,
	Error {
		#[serde(default)]
		error: Value,
	},
	/// `ping`, and whatever Anthropic adds.
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
struct Started {
	#[serde(default)]
	usage: Option<RawUsage>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
	ToolUse {
		id: String,
		name: String,
	},
	/// `text`, `thinking`, `redacted_thinking`, …
	#[serde(other)]
	Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[expect(clippy::enum_variant_names, reason = "Anthropic's wire names")]
enum Delta {
	TextDelta {
		text: String,
	},
	InputJsonDelta {
		partial_json: String,
	},
	/// `thinking_delta`, `signature_delta`, …
	#[serde(other)]
	Other,
}

#[derive(Default, Deserialize)]
struct Stop {
	#[serde(default)]
	stop_reason: Option<String>,
}

/// `message_start` reports the input side, `message_delta` the output side (and may repeat
/// the input): the later value of each field wins.
#[derive(Clone, Copy, Default, Deserialize)]
#[expect(clippy::struct_field_names, reason = "Anthropic's wire names")]
struct RawUsage {
	input_tokens: Option<u64>,
	output_tokens: Option<u64>,
	cache_read_input_tokens: Option<u64>,
	cache_creation_input_tokens: Option<u64>,
}

impl RawUsage {
	fn merge(self, later: Self) -> Self {
		Self {
			input_tokens: later.input_tokens.or(self.input_tokens),
			output_tokens: later.output_tokens.or(self.output_tokens),
			cache_read_input_tokens: later.cache_read_input_tokens.or(self.cache_read_input_tokens),
			cache_creation_input_tokens: later
				.cache_creation_input_tokens
				.or(self.cache_creation_input_tokens),
		}
	}

	/// Anthropic's `input_tokens` excludes the cache; `Usage.input` includes it, with the reads
	/// as `cached` (billed at `price.cached`).
	fn usage(self) -> Usage {
		let read = self.cache_read_input_tokens.unwrap_or(0);
		// Cache writes are booked at the input rate though Anthropic bills them 1.25x,
		// a small under-count; a 4th `llm.price.` field is the upgrade.
		let write = self.cache_creation_input_tokens.unwrap_or(0);
		Usage {
			input: self.input_tokens.unwrap_or(0).saturating_add(read).saturating_add(write),
			output: self.output_tokens.unwrap_or(0),
			cached: read,
		}
	}
}

#[derive(Default)]
struct Parse {
	out: VecDeque<ChatEvent>,
	/// Tool calls under assembly, by content-block `index`.
	calls: BTreeMap<u32, ToolCall>,
	usage: Option<RawUsage>,
	stop_reason: Option<String>,
	stopped: bool,
}

impl Parse {
	fn event(&mut self, data: &str) -> ClResult<()> {
		let ev: Event = serde_json::from_str(data)
			.map_err(|e| broken(&format!("unparseable stream event: {e}")))?;
		match ev {
			Event::MessageStart { message } => self.add_usage(message.usage),
			Event::ContentBlockStart { index, content_block: Block::ToolUse { id, name } } => {
				self.calls.insert(index, ToolCall { id, name, arguments: String::new() });
			}
			Event::ContentBlockDelta { index, delta } => match delta {
				Delta::TextDelta { text } if !text.is_empty() => {
					self.out.push_back(ChatEvent::Text(text));
				}
				Delta::InputJsonDelta { partial_json } => {
					if let Some(call) = self.calls.get_mut(&index) {
						call.arguments.push_str(&partial_json);
					}
				}
				_ => {}
			},
			Event::ContentBlockStop { index } => {
				if let Some(call) = self.calls.remove(&index) {
					self.push_call(call);
				}
			}
			Event::MessageDelta { delta, usage } => {
				self.add_usage(usage);
				if delta.stop_reason.as_deref() == Some("refusal") {
					tracing::warn!("llm provider declined the request");
					return Err(Error::coded(
						StatusCode::BAD_GATEWAY,
						E_REFUSED,
						"LLM provider declined the request",
					));
				}
				if delta.stop_reason.is_some() {
					self.stop_reason = delta.stop_reason;
				}
			}
			Event::MessageStop => self.stopped = true,
			Event::Error { error } => {
				return Err(broken(&format!("provider error in stream: {error}")));
			}
			Event::ContentBlockStart { .. } | Event::Other => {}
		}
		Ok(())
	}

	/// The events in [`ChatEvent`] order; without a `stop_reason` the stream was cut.
	fn finish(mut self) -> ClResult<VecDeque<ChatEvent>> {
		let Some(reason) = self.stop_reason.take() else {
			return Err(broken("stream ended without stop_reason"));
		};
		for call in std::mem::take(&mut self.calls).into_values() {
			self.push_call(call);
		}
		let finish = match reason.as_str() {
			"end_turn" | "stop_sequence" => "stop".to_owned(),
			"tool_use" => "tool_calls".to_owned(),
			"max_tokens" => "length".to_owned(),
			_ => reason,
		};
		self.out.push_back(ChatEvent::Finish(finish));
		if let Some(u) = self.usage {
			self.out.push_back(ChatEvent::Usage(u.usage()));
		}
		Ok(self.out)
	}

	fn add_usage(&mut self, usage: Option<RawUsage>) {
		if let Some(u) = usage {
			self.usage = Some(self.usage.unwrap_or_default().merge(u));
		}
	}

	/// A tool without parameters streams no `input_json_delta` at all.
	fn push_call(&mut self, mut call: ToolCall) {
		if call.arguments.is_empty() {
			call.arguments = "{}".into();
		}
		self.out.push_back(ChatEvent::ToolCall(call));
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wire::{Effort, Tool};

	#[test]
	fn body_lifts_system_and_pads_the_turns() {
		let req = ChatRequest {
			messages: vec![
				Message::System { content: "be brief".into() },
				Message::User { content: " ".into() },
				Message::Assistant { content: Some("earlier".into()), tool_calls: vec![] },
				Message::System { content: "reply in JSON".into() },
			],
			temperature_milli: Some(700),
			..ChatRequest::default()
		};
		let b = body(&req, "claude", None, true);
		assert_eq!(
			b["system"],
			json!([{"type": "text", "text": "be brief\n\nreply in JSON",
				"cache_control": {"type": "ephemeral"}}])
		);
		assert_eq!(
			b["messages"],
			json!([
				{"role": "user", "content": [{"type": "text", "text": "Begin."}]},
				{"role": "assistant", "content": [{"type": "text", "text": "earlier"}]},
				{"role": "user", "content": [{"type": "text", "text": "Continue."}]},
			])
		);
		assert_eq!(b["max_tokens"], 8096);
		assert!(b.get("output_config").is_none(), "no effort: Anthropic's own default");
		assert!(b.get("temperature").is_none() && b.get("tools").is_none());

		let req = ChatRequest {
			max_tokens: Some(100),
			reasoning_effort: Some(Effort::High),
			..ChatRequest::default()
		};
		let b = body(&req, "claude", None, true);
		assert_eq!(
			(b["max_tokens"].as_u64(), b["output_config"]["effort"].as_str()),
			(Some(100), Some("high"))
		);
		assert!(b.get("system").is_none());
		assert!(body(&req, "claude", None, false).get("output_config").is_none());
		let req = ChatRequest { max_tokens: Some(u32::MAX), ..ChatRequest::default() };
		assert_eq!(body(&req, "claude", None, true)["max_tokens"], 64_000);
	}

	#[test]
	fn body_maps_tools_calls_and_merged_results() {
		let call = |id: &str, args: &str| ToolCall {
			id: id.into(),
			name: "f".into(),
			arguments: args.into(),
		};
		let req = ChatRequest {
			messages: vec![
				Message::User { content: "go".into() },
				Message::Assistant {
					content: None,
					tool_calls: vec![call("c1", r#"{"a":1}"#), call("c2", "not json")],
				},
				Message::Tool { tool_call_id: "c1".into(), content: "one".into() },
				Message::Tool { tool_call_id: "c2".into(), content: "two".into() },
			],
			tools: vec![Tool {
				name: "f".into(),
				description: "d".into(),
				parameters: json!({"type": "object"}),
			}],
			..ChatRequest::default()
		};
		let b = body(&req, "claude", None, true);
		assert_eq!(
			b["tools"],
			json!([{"name": "f", "description": "d", "input_schema": {"type": "object"}}])
		);
		assert_eq!(
			b["messages"][1],
			json!({"role": "assistant", "content": [
				{"type": "tool_use", "id": "c1", "name": "f", "input": {"a": 1}},
				{"type": "tool_use", "id": "c2", "name": "f", "input": {}},
			]})
		);
		assert_eq!(
			b["messages"][2],
			json!({"role": "user", "content": [
				{"type": "tool_result", "tool_use_id": "c1", "content": "one"},
				{"type": "tool_result", "tool_use_id": "c2", "content": "two"},
			]})
		);
		assert_eq!(
			b["messages"].as_array().map(Vec::len),
			Some(3),
			"ends on the results: no Continue."
		);
	}

	#[test]
	fn body_puts_tool_results_before_text_in_a_user_turn() {
		let req = ChatRequest {
			messages: vec![
				Message::User { content: "go".into() },
				Message::Assistant {
					content: None,
					tool_calls: vec![ToolCall {
						id: "c1".into(),
						name: "f".into(),
						arguments: "{}".into(),
					}],
				},
				Message::User { content: "x".into() },
				Message::Tool { tool_call_id: "c1".into(), content: "one".into() },
			],
			..ChatRequest::default()
		};
		assert_eq!(
			body(&req, "claude", None, true)["messages"][2],
			json!({"role": "user", "content": [
				{"type": "tool_result", "tool_use_id": "c1", "content": "one"},
				{"type": "text", "text": "x"},
			]})
		);
	}

	#[test]
	fn strict_rewrites_the_schema_like_the_sdks() {
		let schema = json!({"type": "object", "required": ["n"], "additionalProperties": true,
		"properties": {
			"n": {"type": "integer", "minimum": 1, "maximum": 5},
			"tags": {"type": "array", "minItems": 2,
				"items": {"oneOf": [{"type": "string", "maxLength": 3}, {"type": "null"}]}},
			"minimum": {"type": "string", "enum": ["a"]},
		}});
		assert_eq!(
			strict(&schema),
			Some(json!({"type": "object", "required": ["n"], "additionalProperties": false,
			"properties": {
				"n": {"type": "integer"},
				"tags": {"type": "array",
					"items": {"anyOf": [{"type": "string"}, {"type": "null"}]}},
				"minimum": {"type": "string", "enum": ["a"]},
			}}))
		);
		assert_eq!(strict(&json!({"type": "object"})), None);
		let nested =
			json!({"type": "object", "properties": {"meta": {"type": ["object", "null"]}}});
		assert_eq!(strict(&nested), None, "a free-form object anywhere skips the format");

		let req = ChatRequest::default();
		let b = body(&req, "claude", Some(&json!({"type": "object"})), true);
		assert!(b.get("output_config").is_none());
		let b =
			body(&req, "claude", Some(&json!({"type": "object", "properties": {}, "x": 1})), true);
		assert!(b.get("output_config").is_none());
		let b = body(&req, "claude", Some(&json!({"properties": {"a": {"type": "string"}}})), true);
		assert_eq!(
			b["output_config"]["format"],
			json!({"type": "json_schema", "schema":
				{"properties": {"a": {"type": "string"}}, "additionalProperties": false}})
		);
	}

	#[test]
	fn strict_refuses_keywords_it_cannot_vouch_for() {
		let obj = |extra: Value| {
			let mut s = json!({"type": "object", "properties": {"a": {"type": "string"}}});
			s.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
			s
		};
		assert_eq!(strict(&obj(json!({"patternProperties": {"^x": {}}}))), None);
		assert_eq!(strict(&obj(json!({"if": {}, "then": {}}))), None);
		assert_eq!(strict(&json!({"prefixItems": [{"type": "string"}]})), None, "undocumented");
		assert_eq!(strict(&json!({"type": "string", "anyOf": [{"const": "a"}]})), None);
		let kept = json!({
			"$defs": {"s": {"type": "string", "format": "date"}},
			"allOf": [{"$ref": "#/$defs/s"}],
			"items": {"type": "integer"},
			"minItems": 1,
		});
		assert_eq!(strict(&kept), Some(kept));
		assert_eq!(
			strict(&json!({"type": "string", "format": "semver"})),
			Some(json!({"type": "string"}))
		);
	}
}

// vim: ts=4
