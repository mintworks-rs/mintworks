// SPDX-License-Identifier: MPL-2.0
//! `time::now()` — unix seconds, pinnable by `test::set_now` — and the IANA zone conversions
//! `time::to_local`/`time::from_local`. Calendar math otherwise stays in SQL.

use mintworks_core::{
	error::{ClResult, Error},
	types::Timestamp,
};
use rune::{ContextError, Module};

use crate::value::ScriptError;

/// `time::now() -> i64`: the pinned instant under `mintworks test` after `test::set_now`, else
/// the wall clock.
#[rune::function]
fn now() -> i64 {
	crate::testing::now_override().unwrap_or_else(|| Timestamp::now().0)
}

fn bad(e: impl std::fmt::Display) -> Error {
	Error::validation(e.to_string())
}

/// The wall-clock time in IANA zone `tz` at unix second `ts`, as `YYYY-MM-DDTHH:MM:SS`.
///
/// # Errors
/// `E-CORE-VALIDATION` for an unknown zone or an out-of-range `ts`.
pub fn to_local(ts: i64, tz: &str) -> ClResult<String> {
	let zoned = jiff::Timestamp::from_second(ts).map_err(bad)?.in_tz(tz).map_err(bad)?;
	Ok(zoned.datetime().to_string())
}

/// The unix second of the wall-clock time `local` (`YYYY-MM-DDTHH:MM:SS`) in IANA zone `tz`.
/// A time skipped by a DST gap resolves forward, one repeated by a fold to its first instant.
///
/// # Errors
/// `E-CORE-VALIDATION` for an unknown zone or an unparsable `local`.
pub fn from_local(local: &str, tz: &str) -> ClResult<i64> {
	let dt: jiff::civil::DateTime = local.parse().map_err(bad)?;
	Ok(dt.in_tz(tz).map_err(bad)?.timestamp().as_second())
}

/// `time::to_local(ts, tz) -> String`; see [`to_local`].
#[rune::function(path = to_local)]
fn rn_to_local(ts: i64, tz: &str) -> Result<String, ScriptError> {
	to_local(ts, tz).map_err(ScriptError)
}

/// `time::from_local(local, tz) -> i64`; see [`from_local`].
#[rune::function(path = from_local)]
fn rn_from_local(local: &str, tz: &str) -> Result<i64, ScriptError> {
	from_local(local, tz).map_err(ScriptError)
}

/// # Errors
/// Whatever Rune raises registering the function.
pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["time"])?;
	m.function_meta(now)?;
	m.function_meta(rn_to_local)?;
	m.function_meta(rn_from_local)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn budapest_crosses_dst() {
		assert_eq!(to_local(1_782_907_200, "Europe/Budapest").unwrap(), "2026-07-01T14:00:00");
		assert_eq!(from_local("2026-03-29T06:00:00", "Europe/Budapest").unwrap(), 1_774_756_800);
		assert_eq!(from_local("2026-03-28T06:00:00", "Europe/Budapest").unwrap(), 1_774_674_000);
		assert!(to_local(0, "Mars/Olympus").is_err());
	}
}

// vim: ts=4
