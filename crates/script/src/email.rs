// SPDX-License-Identifier: MPL-2.0
//! `email::send(ctx, #{to, template, lang?, vars?, attachments?, replyTo?, fromName?})` — queues one `SEND_EMAIL`. A row write, so
//! allowed inside `tx::run` and sent only on commit. No dedup and no rate limit: trusted code.

use mintworks_core::ids::AccountId;
use mintworks_email::{Attachment, SendEmail};
use rune::{ContextError, Module, Value, runtime::Ref};
use serde_json::Value as Json;

use crate::{
	ScriptCtx, error,
	value::{ScriptError, to_json},
};

fn bad(msg: impl Into<String>) -> ScriptError {
	ScriptError(error::runtime(format!("email::send: {}", msg.into())))
}

/// `to` is an `acc_` uid — resolved to its address, its locale the default `lang` — or a raw
/// address. Answers the queued job id. Templates resolve per file under `email.app_template_dir`
/// before the embedded framework ones. `attachments` reference blobs by sha256; `replyTo` must be
/// a bare address; `fromName` overrides only the From display name, never the address. `cc` is
/// an array of at most 10 bare addresses (validated by `enqueue`).
/// Init and job handlers (the framework, per `auth_mw::require_framework`: not escalated) may
/// attach any org's blob; request handlers only their own org's. An invoice PDF lives in the
/// seller's org (possibly an ancestor), so pass `invoice::download_link(ctx, uid)` in `vars`
/// instead, as the built-in invoice mail does.
#[rune::function]
async fn send(c: Ref<ScriptCtx>, arg: Value) -> Result<Option<i64>, ScriptError> {
	let app = c.app()?.clone();
	let ctx = c.ctx().clone();
	drop(c);
	let arg = to_json(&arg)?;
	let to = arg["to"].as_str().ok_or_else(|| bad("`to` is required"))?;
	let template = arg["template"].as_str().ok_or_else(|| bad("`template` is required"))?;
	// Single-use links in the first four are minted only by `mintworks_auth`, and the invoice
	// mails' download link only by `mintworks_invoice::mail`; a script must not forge one.
	if matches!(
		template,
		"activation"
			| "password_reset"
			| "org_invite"
			| "role_invite"
			| "invoice_mail"
			| "storno_mail"
	) {
		return Err(bad(format!("template `{template}` is reserved for the framework")));
	}
	let lang = arg["lang"].as_str().map(str::to_owned);
	let (to, lang) = if to.starts_with("acc_") {
		let uid = AccountId::parse(to).map_err(ScriptError)?;
		let account = mintworks_auth::service_api::Auth::from_app(&app)
			.map_err(ScriptError)?
			.identity_by_uid(&ctx, &uid)
			.await
			.map_err(ScriptError)?
			.ok_or_else(|| bad(format!("no account {to}")))?;
		(account.email, lang.unwrap_or(account.locale))
	} else if to.contains('@') {
		(to.to_owned(), lang.unwrap_or_else(|| "en".to_owned()))
	} else {
		return Err(bad("`to` is neither an acc_ uid nor an address"));
	};
	let vars = match &arg["vars"] {
		Json::Null => Json::Object(serde_json::Map::new()),
		v => v.clone(),
	};
	// `[#{sha256, filename, mime}]`, read from the blob store at send time.
	let attachments: Vec<Attachment> = match &arg["attachments"] {
		Json::Null => Vec::new(),
		v => serde_json::from_value(v.clone()).map_err(|e| {
			bad(format!("`attachments` must be [#{{sha256, filename, mime}}]: {e}"))
		})?,
	};
	let opt_str = |key: &str| -> Result<Option<String>, ScriptError> {
		match &arg[key] {
			Json::Null => Ok(None),
			Json::String(s) => Ok(Some(s.clone())),
			_ => Err(bad(format!("`{key}` must be a string"))),
		}
	};
	// `replyTo` is validated by `enqueue`; `fromName` is sanitized when the mail is built.
	let req = SendEmail {
		to,
		template: template.to_owned(),
		lang,
		vars,
		attachments,
		reply_to: opt_str("replyTo")?,
		cc: match &arg["cc"] {
			Json::Null => Vec::new(),
			v => serde_json::from_value(v.clone())
				.map_err(|e| bad(format!("`cc` must be an array of addresses: {e}")))?,
		},
		from_name: opt_str("fromName")?,
	};
	mintworks_email::Email::from_app(&app)
		.map_err(ScriptError)?
		.send(&ctx, &req)
		.await
		.map_err(ScriptError)
}

/// # Errors
/// Whatever Rune raises registering the function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["email"])?;
	m.function_meta(send)?;
	Ok(m)
}

// vim: ts=4
