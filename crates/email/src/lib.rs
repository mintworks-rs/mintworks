// SPDX-License-Identifier: MPL-2.0
//! Transactional email: handlebars templates compiled in (an app dir overrides them per file),
//! SMTP delivery through a retrying
//! `SEND_EMAIL` job.
//!
//! Producers never render and never talk to SMTP. They enqueue a [`SendEmail`] with
//! [`Email::send`]; the handler renders and delivers at fire time, so a template fix or
//! an SMTP credential change reaches jobs that are already queued, and every transient
//! delivery failure is retried by `mintworks-core`'s job runner rather than lost inline.
//!
//! An application calls [`install`], which registers the `SEND_EMAIL` handler and
//! [`check_email_settings`] as a boot step.

#![forbid(unsafe_code)]

mod job;
pub(crate) mod sender;
pub(crate) mod template;

pub use job::{MAX_CC, register};

use mintworks_core::app::{App, AppBuilder};
use mintworks_core::ctx::Ctx;
use mintworks_core::prelude::*;
use serde::{Deserialize, Serialize};

/// Registers [`SETTINGS`], [`SECRETS`], the `SEND_EMAIL` handler and [`check_email_settings`]
/// as a boot step, so a bad `email.app_template_dir` fails the boot rather than a send. Takes
/// `()`, as `mintworks_auth::install` does: the framework templates are embedded, and the app's
/// override dir is a setting.
#[allow(clippy::needless_pass_by_value)] // the uniform `install(builder, cfg)` shape
pub fn install(builder: AppBuilder, _cfg: ()) -> AppBuilder {
	builder
		.settings(SETTINGS)
		.secrets(SECRETS)
		.jobs(job::register)
		.on_init(|app: App| async move { check_email_settings(&app).await })
}

/// The email service handle. Holds only the [`App`]: delivery reads settings and secrets at
/// send time, so there is no store to resolve and `from_app` cannot fail.
#[derive(Clone)]
pub struct Email {
	app: App,
}

impl Email {
	/// # Errors
	/// Never; `ClResult` for the uniform handle shape.
	pub fn from_app(app: &App) -> ClResult<Self> {
		Ok(Self { app: app.clone() })
	}

	/// Queues one `SEND_EMAIL` job, un-deduplicated; the job id when one was written. Outside
	/// framework code, every attachment must be a blob of `ctx`'s org.
	///
	/// # Errors
	/// `Error::NotFound` for an attachment outside `ctx`'s org; `Error::Validation` for a bad
	/// `reply_to` or too many `cc`; propagates the job write.
	pub async fn send(&self, ctx: &Ctx, req: &SendEmail) -> ClResult<Option<i64>> {
		if !req.attachments.is_empty() && mintworks_core::auth_mw::require_framework(ctx).is_err() {
			let org = ctx.org()?;
			for a in &req.attachments {
				if !self.app.store.blob_sha_in_org(&a.sha256, org).await? {
					return Err(Error::NotFound);
				}
			}
		}
		job::enqueue(&self.app.store, req).await
	}

	/// Renders and delivers one mail now, bypassing the queue — for a producer whose payload
	/// must not sit in `jobs.payload` (a live single-use link).
	///
	/// # Errors
	/// Template, setting and SMTP failures, classified for the job runner's retry.
	pub async fn deliver(&self, _ctx: &Ctx, req: SendEmail) -> ClResult<()> {
		job::deliver(&self.app, req).await
	}
}

/// Namespaced like the `email.*` settings beside it, so one `EMAIL_SMTP_*` family covers the
/// username and the password. Declared for the registry in [`SECRETS`].
pub(crate) const PASSWORD_SECRET: &str = "email.smtp.password";

/// Refuse to start without the settings a delivery needs. Call it from
/// `AppBuilder::on_init`, alongside `AppBuilder::jobs(mintworks_email::register)`.
///
/// `sender::send` used to answer `Ok(())` with no SMTP host, so the job reached `DONE`, its
/// payload was blanked and the activation link was gone — a deployment could drop every mail
/// it sent and no alert would say so.
///
/// Only the two conditions a declaration cannot express: a directory's existence is not a
/// property of a string, and the SMTP password lives in `secrets`, which carries names but no
/// values to validate. Everything else is [`SETTINGS`], which `AppBuilder::build` checks itself.
///
/// # Errors
/// `E-CORE-SETTING` for a missing app template directory or an unusable password secret.
pub async fn check_email_settings(app: &mintworks_core::app::App) -> ClResult<()> {
	let dir = app.settings.text("email.app_template_dir").await?;
	if !dir.trim().is_empty() && !std::path::Path::new(dir.trim()).is_dir() {
		return Err(Error::Setting(format!(
			"setting 'email.app_template_dir': '{dir}' is not a directory"
		)));
	}

	// The same condition `sender::checked_credentials` tests at send time, moved to boot: a
	// `MASTER_KEY` rotation that lost the row is caught before any mail queues behind it.
	if !app.settings.text("email.smtp.username").await?.is_empty() {
		let password = app.secrets.get(PASSWORD_SECRET).await?;
		if !password.is_some_and(|p| !p.is_empty() && std::str::from_utf8(&p).is_ok()) {
			return Err(Error::Setting(format!(
				"secret '{PASSWORD_SECRET}' is unset, empty or not UTF-8, but \
				 'email.smtp.username' is configured"
			)));
		}
	}
	Ok(())
}

/// One queued email. This is the `jobs.payload` shape for kind `SEND_EMAIL`.
///
/// Every field added after the first four is `#[serde(default)]`: rows already queued, and
/// `mintworks_core::alert::sweep`'s hand-built payload, carry only `to/template/lang/vars`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SendEmail {
	pub to: String,
	/// Template base name: `activation` resolves to `activation.{html,txt}.hbs` in
	/// `email.app_template_dir`, else among the embedded framework templates.
	pub template: String,
	/// Locale infix. `hu` picks `activation.hu.html.hbs`; anything without its own file
	/// falls back to the un-infixed English template.
	pub lang: String,
	/// Template variables, normally a JSON object. The handler sets `base_url` from the
	/// config, overwriting any the producer passed.
	pub vars: serde_json::Value,
	/// Files read from the blob store when the job fires, not copied into `jobs.payload`.
	#[serde(default)]
	pub attachments: Vec<Attachment>,
	/// A bare address, validated by [`Email::send`].
	#[serde(default)]
	pub reply_to: Option<String>,
	/// Bare addresses, at most [`job::MAX_CC`], validated by [`Email::send`].
	#[serde(default)]
	pub cc: Vec<String>,
	/// Overrides `email.from.name` for this one mail; the From *address* stays `email.from`
	/// (SPF/DKIM). Trimmed, stripped of CR/LF and capped at 100 chars when the mail is built.
	#[serde(default)]
	pub from_name: Option<String>,
}

/// One attachment, by the sha256 of its blob (`mintworks_core::blob::blob_path`).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Attachment {
	pub sha256: String,
	pub filename: String,
	pub mime: String,
}

use mintworks_core::settings::{SettingDef, check_address};

/// This crate's declared settings, registered with
/// `AppBuilder::settings(mintworks_email::SETTINGS)`.
pub static SETTINGS: &[SettingDef] = &[
	SettingDef::text("email.from", "", "Sender address on every transactional mail.")
		.required()
		.check(check_address),
	SettingDef::text("email.from.name", "", "Display name beside email.from."),
	SettingDef::text("email.smtp.host", "", "SMTP host.").required(),
	SettingDef::int("email.smtp.port", "587", "SMTP port.").range(1, 65535),
	SettingDef::text("email.smtp.username", "", "SMTP username; blank means no authentication."),
	SettingDef::choice(
		"email.smtp.tls_mode",
		&["none", "starttls", "tls"],
		"starttls",
		"How the SMTP connection is secured.",
	),
	SettingDef::int("email.smtp.timeout_seconds", "30", "Seconds a delivery attempt may take.")
		.range(1, 600),
	SettingDef::int(
		"email.max_attachment_bytes",
		"10485760",
		"Total attachment bytes one mail may carry; a larger mail fails permanently.",
	)
	.range(0, 1 << 30),
	SettingDef::text(
		"email.app_template_dir",
		"",
		"Application template directory searched per file before the embedded ones; blank means none.",
	),
	// A mail waits out a misconfiguration rather than dying on attempt one: nothing re-drives a
	// `SEND_EMAIL` row, so a terminal failure here loses an activation link for good. 14 attempts
	// under the 3600 s cap is roughly half a day.
	SettingDef::int("jobs.max_attempts.SEND_EMAIL", "14", "Attempts before a queued mail is lost.")
		.range(0, 1_000),
];

/// Declared so the unprefixed environment namespace cannot collide with a setting's variable.
pub static SECRETS: &[&str] = &[PASSWORD_SECRET];

// vim: ts=4
