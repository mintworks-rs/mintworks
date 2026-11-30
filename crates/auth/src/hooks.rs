// SPDX-License-Identifier: MPL-2.0
//! This crate's hook points, declared by [`crate::install`]: personal data a feature or the
//! application keeps outside the framework's own tables — the app DB, files on disk — reached by
//! account export, erasure and org deletion. See `mintworks_core::hooks`.

use std::sync::{Arc, Mutex};

use mintworks_core::error::{ClResult, Error};
use mintworks_core::hooks::HookPoint;
use mintworks_core::ids::{AccountId, OrgId};
use serde::Serialize;
use serde_json::{Map, Value};

/// [`crate::Auth::export_account`], after the framework sections are read; not in-tx. An
/// implementation adds its data with [`ExportInput::section`]; an `Err` fails the export.
pub struct AccountExport;

impl HookPoint for AccountExport {
	const NAME: &'static str = "auth.account_export";
	type Input = ExportInput;
}

/// The account being exported plus the document under construction, shared by every
/// implementation. Serializes as `{"account": "acc_…"}`.
#[derive(Clone, Serialize)]
pub struct ExportInput {
	pub account: AccountId,
	#[serde(skip)]
	sections: Arc<Mutex<Map<String, Value>>>,
}

impl ExportInput {
	pub(crate) fn new(account: AccountId, doc: Map<String, Value>) -> Self {
		Self { account, sections: Arc::new(Mutex::new(doc)) }
	}

	/// Places `value` under `name` in the export document. A name already taken — a framework
	/// section or another implementation's — is an error: shadowing would silently drop rows.
	pub fn section(&self, name: &str, value: Value) -> ClResult<()> {
		let mut doc = self.sections.lock().map_err(|_| Error::internal("export lock poisoned"))?;
		if doc.contains_key(name) {
			return Err(Error::internal(format!("export section '{name}' is already taken")));
		}
		doc.insert(name.to_owned(), value);
		Ok(())
	}

	pub(crate) fn into_document(self) -> ClResult<Value> {
		let doc = self.sections.lock().map_err(|_| Error::internal("export lock poisoned"))?;
		Ok(Value::Object(doc.clone()))
	}
}

/// [`crate::Auth::erase_account`], **before** the account is anonymised; not in-tx. An `Err`
/// aborts the erasure, which is then retried from the top, so an implementation must be
/// idempotent: one that already succeeded runs again.
pub struct AccountErase;

impl HookPoint for AccountErase {
	const NAME: &'static str = "auth.account_erase";
	type Input = AccountId;
}

/// [`crate::Auth::delete_org`], **after** the org row is deleted, for data keyed by the org's
/// uid. The org is gone, so nothing retries: an implementation logs its own failure and
/// returns `Ok` — an `Err` is only logged, and skips the implementations after it.
pub struct OrgDeleted;

impl HookPoint for OrgDeleted {
	const NAME: &'static str = "auth.org_deleted";
	type Input = OrgId;
}

// vim: ts=4
