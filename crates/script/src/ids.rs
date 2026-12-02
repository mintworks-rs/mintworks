// SPDX-License-Identifier: MPL-2.0
//! `ids::new(prefix)` — the core ULID minter (`mintworks_core::ids::new`) for an app table's uid.

use rune::{ContextError, Module};

use crate::value::ScriptError;

/// `ids::new(prefix) -> String`: `<prefix><ULID>`; a core or malformed prefix is
/// `E-CORE-VALIDATION`.
#[rune::function]
fn new(prefix: &str) -> Result<String, ScriptError> {
	mintworks_core::ids::new(prefix).map_err(ScriptError)
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["ids"])?;
	m.function_meta(new)?;
	Ok(m)
}

// vim: ts=4
