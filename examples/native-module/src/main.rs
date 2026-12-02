// SPDX-License-Identifier: MIT-0
//! `cargo run -p native-module -- examples/native-module/app` (or `-- test …`): the stock
//! `mintworks` CLI plus a native `greet::` module, one piece of per-App state and one host
//! command, `greet-count`. It depends on `mintworks` and `rune` only.

use mintworks::{App, ClResult, Host, ScriptCtx, ScriptError};
use rune::{ContextError, Module, runtime::Ref};

/// Per-App state from `Host::state`, read back by `greet::hello`.
#[derive(Clone)]
pub struct Greeting(pub String);

/// `greet::hello(ctx, name)` — `"<greeting>, <name>!"`, with the greeting from the state.
// Rune hands arguments over by value.
#[allow(clippy::needless_pass_by_value)]
#[rune::function]
fn hello(c: Ref<ScriptCtx>, name: String) -> Result<String, ScriptError> {
	let greeting = c.app()?.extensions.get::<Greeting>().map_or("hello", |g| g.0.as_str());
	Ok(format!("{greeting}, {name}!"))
}

/// `greet::nap(ms)` — awaits `ms` milliseconds, so a suite case can outlast a deadline.
#[rune::function]
async fn nap(ms: u64) {
	tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
}

/// Registers `greet::`.
///
/// # Errors
/// Whatever Rune raises registering a function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["greet"])?;
	m.function_meta(hello)?;
	m.function_meta(nap)?;
	Ok(m)
}

#[must_use]
pub fn host() -> Host {
	Host::new()
		.module(module)
		.state(|| Greeting("szia".to_owned()))
		.command("greet-count", |app, names| Box::pin(greet_count(app, names)))
}

/// `native-module greet-count <app-dir> <name>…`: greets each name with the per-App greeting,
/// then prints how many it greeted, counted by the app DB.
///
/// # Errors
/// Whatever resolving a handle or the app DB query raised.
pub async fn greet_count(app: App, names: Vec<String>) -> ClResult<()> {
	// A feature handle resolves from the `App` the same way; nothing here needs a `Ctx`.
	mintworks::auth::Auth::from_app(&app)?;
	let greeting = app.extensions.get::<Greeting>().map_or("hello", |g| g.0.as_str());
	for name in &names {
		println!("{greeting}, {name}!");
	}
	let rows = mintworks::app_db(&app)?
		.query("SELECT ? AS n", &[names.len().into()], 1)
		.await?;
	let n = rows.first().and_then(|r| r.get("n")?.as_u64()).unwrap_or(0);
	println!("{n} greeted");
	Ok(())
}

fn main() -> std::process::ExitCode {
	host().main()
}

// vim: ts=4
