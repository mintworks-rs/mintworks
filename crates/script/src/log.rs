// SPDX-License-Identifier: MPL-2.0
//! `log::` — a script line in the host's own log, under target `script`: for a failure a job
//! skips on purpose and nobody would otherwise see. The message is `escape_debug`ged, so a
//! newline in it cannot forge a log line.

use rune::{ContextError, Module, runtime::Ref};

/// `log::warn(msg)`.
#[rune::function]
fn warn(msg: Ref<str>) {
	tracing::warn!(target: "script", "{}", msg.escape_debug());
}

/// `log::info(msg)`.
#[rune::function]
fn info(msg: Ref<str>) {
	tracing::info!(target: "script", "{}", msg.escape_debug());
}

/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["log"])?;
	m.function_meta(warn)?;
	m.function_meta(info)?;
	Ok(m)
}

// vim: ts=4
