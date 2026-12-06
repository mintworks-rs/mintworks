// SPDX-License-Identifier: MPL-2.0
//! The operator's view of the global settings level (`api-surface.md` §9.6), behind
//! `mintworks_auth`'s `/api/admin/settings` routes. Every function gates on `require_operator`
//! itself, and [`put`] on step-up too. A secret name is never a setting here; an unknown key, a
//! secret or a value that does not parse is `E-CORE-SETTING`.
//!
//! No Rune binding: `settings::get` already reads every key, and `settings::set` deliberately
//! writes only `app.*`/`script_writable` keys.

use serde::Serialize;
use serde_json::Value;

use crate::app::App;
use crate::auth_mw::{require_operator, require_stepup};
use crate::ctx::Ctx;
use crate::error::{ClResult, Error};
use crate::settings::{SettingDef, SettingType, SettingValue, parse, raw_value};

/// One key as the operator sees it.
#[derive(Debug, Serialize)]
pub struct SettingItem {
	pub key: String,
	/// `None` (`null`) when the value comes from the environment: an operator-scoped API key
	/// must not read deployment material back that nobody stored through this API.
	pub value: Option<SettingValue>,
	#[serde(rename = "type")]
	pub ty: &'static str,
	pub default: &'static str,
	/// The layer the value resolved from: `db`, `env`, `app` (an application default) or `default`.
	pub source: &'static str,
	pub description: &'static str,
}

fn type_name(ty: SettingType) -> &'static str {
	match ty {
		SettingType::Text => "text",
		SettingType::Int => "int",
		SettingType::Flag => "flag",
		SettingType::Choice(_) => "choice",
		SettingType::Json => "json",
	}
}

/// `key`'s declaration (a family member resolves to its family's); a secret name is refused.
fn definition(app: &App, key: &str) -> ClResult<&'static SettingDef> {
	// Not redundant: `Registry::build` allows an exact secret under a setting family.
	if app.settings.registry().is_secret(key) {
		return Err(Error::Setting(format!("'{key}' is a secret, not a setting")));
	}
	app.settings.registry().definition(key)
}

async fn item(app: &App, key: &str, def: &'static SettingDef) -> ClResult<SettingItem> {
	let source = app.settings.source(key).await?;
	let value = if source == "env" { None } else { Some(app.settings.get(key).await?) };
	Ok(SettingItem {
		key: key.to_owned(),
		value,
		ty: type_name(def.ty),
		default: def.default,
		source,
		description: def.description,
	})
}

/// Every exact (non-family) key, sorted by name.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` for a non-operator; whatever the store raises.
pub async fn list(app: &App, ctx: &Ctx) -> ClResult<Vec<SettingItem>> {
	require_operator(app, ctx).await?;
	let mut defs: Vec<_> = app.settings.registry().exact_defs().collect();
	defs.sort_by_key(|d| d.key);
	let mut items = Vec::with_capacity(defs.len());
	for d in defs {
		items.push(item(app, d.key, d).await?);
	}
	Ok(items)
}

/// One key, family members included.
///
/// # Errors
/// `E-AUTH-FORBIDDEN` for a non-operator; `E-CORE-SETTING` for an unknown key or a secret.
pub async fn get(app: &App, ctx: &Ctx, key: &str) -> ClResult<SettingItem> {
	require_operator(app, ctx).await?;
	item(app, key, definition(app, key)?).await
}

/// Writes `value` at the global level, validated by the key's declaration: `Some(Some(v))` sets
/// it, `Some(None)` (a JSON `null`) deletes the row so the environment or a default applies
/// again, and `None` (the field absent, [`crate::types::Patch::as_option`]) is refused.
/// Operator-only and step-up; audited by key and `SET`/`CLEAR` alone.
///
/// # Errors
/// As [`get`], plus the step-up errors, `E-CORE-VALIDATION` for an absent value and
/// `E-CORE-SETTING` for a value that does not parse or a blank required one.
pub async fn put(
	app: &App,
	ctx: &Ctx,
	key: &str,
	value: Option<Option<&Value>>,
) -> ClResult<SettingItem> {
	require_operator(app, ctx).await?;
	require_stepup(app, ctx).await?;
	let value =
		value.ok_or_else(|| Error::validation("value is required; null clears the setting"))?;
	let def = definition(app, key)?;
	let raw = value.map(|v| raw_value(def.ty, v)).transpose()?;
	if let Some(raw) = &raw {
		parse(def, raw)?;
	}
	app.settings.set_at(0, 0, key, raw.as_deref(), ctx.actor.account_id()).await?;
	let action = if raw.is_some() { "SET" } else { "CLEAR" };
	// No value: a non-secret setting may still embed credentials, and `audit_logs` is append-only.
	crate::audit::log(&app.store, ctx, "setting", Some(key), action, None).await;
	item(app, key, def).await
}

// vim: ts=4
