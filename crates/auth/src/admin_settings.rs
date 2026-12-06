// SPDX-License-Identifier: MPL-2.0
//! `GET /api/admin/settings`, `GET`/`PUT /api/admin/settings/{key}`: each handler is one call
//! into [`mintworks_core::settings_admin`], which owns the gates and the audit.

use axum::extract::{Path, State};
use mintworks_core::app::App;
use mintworks_core::ctx::Ctx;
use mintworks_core::prelude::*;
use mintworks_core::settings_admin::{self, SettingItem};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutBody {
	/// `null` deletes the row, so the environment or a default applies again; absent is refused.
	#[serde(default)]
	value: Patch<Value>,
}

/// `GET /api/admin/settings`
pub async fn list(State(app): State<App>, ctx: Ctx) -> ClResult<Json<Value>> {
	Ok(Json(json!({ "items": settings_admin::list(&app, &ctx).await? })))
}

/// `GET /api/admin/settings/{key}`
pub async fn get_one(
	State(app): State<App>,
	Path(key): Path<String>,
	ctx: Ctx,
) -> ClResult<Json<SettingItem>> {
	Ok(Json(settings_admin::get(&app, &ctx, &key).await?))
}

/// `PUT /api/admin/settings/{key}`
pub async fn put(
	State(app): State<App>,
	Path(key): Path<String>,
	ctx: Ctx,
	Json(body): Json<PutBody>,
) -> ClResult<Json<SettingItem>> {
	Ok(Json(settings_admin::put(&app, &ctx, &key, body.value.as_option()).await?))
}

// vim: ts=4
