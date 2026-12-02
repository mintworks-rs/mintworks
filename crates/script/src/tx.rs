// SPDX-License-Identifier: MPL-2.0
//! `tx::run(ctx, |ctx| { … })` — one transaction spanning both databases, service calls included.
//!
//! The body runs inside the core-DB transaction the consumer's `TxHook` opened and, when an
//! [`crate::AppDb`] is registered, inside an app-DB transaction nested in it. Everything it calls
//! joins both **by task** — so the closure's `ctx` is the outer `ctx`, and there is nothing to
//! rebind. `mintworks-script` never names the store adapter: reaching `SqliteStore::begin()` here
//! would make the script runtime SQLite-only, which the adapter contract exists to prevent.
//!
//! Both are opened eagerly, core first: every path holding both writers takes them in that order
//! (`in_hook_tx` too), so the two single-writer SQLite pools cannot deadlock (ABBA). Nesting makes
//! the commit order app DB first, then core DB; a core commit failing after the app commit leaves
//! the app writes in place — the window `claude-docs/script-api.md` §11 documents.
//!
//! A block holds the writer connections, so it carries its own deadline, far shorter than the
//! per-call budget, and `fs`/`http`/`nav::` are refused inside it — a remote round trip in here
//! stalls every write in the application.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

use mintworks_core::error::{Error, StatusCode};
use rune::{
	ContextError, Module, Value,
	runtime::{FromValue, Function, Ref, RuntimeError},
};

use crate::{
	ScriptRuntime,
	ctx::ScriptCtx,
	error::{self, R},
	value::{ScriptError, from_json, to_json},
};

/// The block outran `script.tx_timeout_ms` and was rolled back.
pub const E_TX_TIMEOUT: &str = "E-SCRIPT-TX-TIMEOUT";
/// A remote call — `nav::`, `fs`, `http` — was made inside the block.
pub const E_TX_REMOTE: &str = "E-SCRIPT-TX-REMOTE";

tokio::task_local! {
	/// One invocation is one VM on one task, so a task-local *is* the block's scope. This is
	/// what lets [`crate::io`] refuse `fs` and `http` inside a transaction without every host
	/// module having to be handed the state.
	static OPEN: ();

	/// Set by `tx::run` alone (not by [`in_hook_tx`]), so a nested `tx::run` joins the open one.
	static RUN: ();

	/// Set while a block's commit is under way, so the invocation deadline in `vm.rs` waits for
	/// it instead of cancelling it and reporting a timeout for a write that landed.
	pub(crate) static COMMITTING: Arc<AtomicBool>;
}

/// Sets [`COMMITTING`] for this invocation; a no-op outside `Script::invoke`.
pub(crate) fn committing(flag: bool) {
	let _ = COMMITTING.try_with(|c| c.store(flag, Ordering::SeqCst));
}

/// Whether the calling task is inside a `tx::run` block or an in-tx hook.
#[must_use]
pub fn in_block() -> bool {
	OPEN.try_with(|()| ()).is_ok()
}

/// Runs `f` with the block flag set. `without_remote` covers the calls a host function makes on
/// the script's behalf (VIES, MNB).
pub(crate) async fn scope_open<F: Future>(f: F) -> F::Output {
	OPEN.scope((), mintworks_core::http::without_remote(f)).await
}

/// Runs `f` — an in-tx hook point's implementations plus the write they guard — as a block: no
/// remote calls, core-DB writes join. For the composition root's transaction runner; it holds the
/// core writer, so a `db::` write in here takes the app writer second, the `tx::run` order.
pub async fn in_hook_tx<F: Future>(f: F) -> F::Output {
	scope_open(f).await
}

/// A block holds a single-writer connection, so a remote round trip inside one stalls every
/// write behind it.
pub(crate) fn outside_tx(what: &str) -> R<()> {
	if in_block() {
		return Err(coded(E_TX_REMOTE, format!("a {what} call is not allowed inside a tx block")));
	}
	Ok(())
}

pub(crate) fn coded(code: &'static str, msg: impl Into<String>) -> ScriptError {
	ScriptError(Error::coded(StatusCode::INTERNAL_SERVER_ERROR, code, msg))
}

/// The block's return value, bridged to JSON **inside** `FromValue`.
///
/// `Function::async_send_call` needs a `Send` output and `rune::Value` is not `Send`, so the
/// conversion cannot happen after the call. A failure travels in the payload rather than as a
/// `RuntimeError`, which this crate has no constructor for.
pub(crate) struct Bridged(pub(crate) mintworks_core::error::ClResult<serde_json::Value>);

impl FromValue for Bridged {
	fn from_value(value: Value) -> Result<Self, RuntimeError> {
		// A `?` inside the block makes the closure **return** `Err(e)` rather than unwind, so the
		// `Result` is unwrapped here as `Vm::invoke` does, never serialized as the block's value.
		let value = match rune::from_value::<Result<Value, Value>>(value.clone()) {
			Ok(Ok(inner)) => inner,
			Ok(Err(raised)) => return Ok(Self(Err(crate::vm::raised(raised)))),
			Err(_) => value,
		};
		Ok(Self(to_json(&value)))
	}
}

/// `tx::run(ctx, closure)` — commits on success (app DB, then core DB), rolls both back on any
/// error or on its deadline. Inside an open `tx::run` it joins that block: no savepoint on either
/// side, so an inner error the script catches leaves the inner writes to the outer outcome.
#[rune::function]
pub async fn run(c: Ref<ScriptCtx>, body: Function) -> R<Value> {
	let app = c.app()?.clone();
	let inner = (*c).clone();
	drop(c);

	if RUN.try_with(|()| ()).is_ok() {
		let out = match body.async_send_call::<_, Bridged>((inner,)).await.into_result() {
			Err(e) => Err(error::runtime(e.to_string())),
			Ok(Bridged(v)) => v,
		};
		return from_json(&out.map_err(ScriptError)?).map_err(ScriptError);
	}

	let rt =
		app.extensions.get::<ScriptRuntime>().cloned().ok_or_else(|| {
			ScriptError(error::runtime("no ScriptRuntime extension is registered"))
		})?;
	// Not a panic: an application that registered no hook is a misconfiguration, and the
	// envelope names the missing piece.
	let hook = rt.tx.clone().ok_or_else(|| {
		ScriptError(error::compile("tx::run needs a TxHook and the application registered none"))
	})?;

	let ms = app.settings.int("script.tx_timeout_ms").await.map_err(ScriptError)?;
	let deadline = Duration::from_millis(u64::try_from(ms).unwrap_or(DEFAULT_TX_TIMEOUT_MS));

	// The deadline goes on the body, never around a commit: a timeout outside would cancel it.
	// Elapsed, the body resolves to an error and both transactions roll back. The `rune::Value`
	// is converted inside the call, so nothing non-`Send` is alive across either commit.
	let called = body.async_send_call::<_, Bridged>((inner,));
	let fut: crate::TxBody<'_> = Box::pin(async move {
		let out = match tokio::time::timeout(deadline, RUN.scope((), scope_open(called))).await {
			Err(_) => Err(coded(E_TX_TIMEOUT, "the tx::run block outran script.tx_timeout_ms").0),
			Ok(vm) => match vm.into_result() {
				Err(e) => Err(error::runtime(e.to_string())),
				Ok(Bridged(v)) => v,
			},
		};
		committing(out.is_ok());
		out
	});
	// App DB inner, core outer: the inner commits first (the invariant), and core is acquired
	// first (the lock order in the module doc).
	let fut = match rt.db.as_deref() {
		Some(db) => db.transaction(fut),
		None => fut,
	};

	let json = hook.run(&app, fut).await;
	committing(false);
	let json = json.map_err(ScriptError)?;
	from_json(&json).map_err(ScriptError)
}

/// What `script.tx_timeout_ms` falls back to if its value will not fit a `u64`.
pub(crate) const DEFAULT_TX_TIMEOUT_MS: u64 = 2_000;

/// Registers `tx::`.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["tx"])?;
	m.function_meta(run)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn the_block_flag_is_scoped_to_the_block() {
		assert!(!in_block());
		OPEN.scope((), async {
			assert!(in_block());
		})
		.await;
		assert!(!in_block());
	}

	#[tokio::test]
	async fn a_remote_call_is_refused_inside_a_block() {
		assert!(outside_tx("billing::").is_ok());
		let Err(ScriptError(Error::Coded { code, .. })) =
			scope_open(async { outside_tx("billing::") }).await
		else {
			panic!("a remote call inside a block was allowed");
		};
		assert_eq!(code, E_TX_REMOTE);
		// And a host function's own call (VIES, MNB) meets `E-CORE-REMOTE-IN-TX`.
		assert!(scope_open(async { mintworks_core::http::remote_forbidden() }).await);
	}
}

// vim: ts=4
