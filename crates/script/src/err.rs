// SPDX-License-Identifier: MPL-2.0
//! The constructors only. `value::module()` already registers [`ScriptError`] itself, and
//! registering a type twice is a `ContextError`.
//!
//! One shape: `err::<kind>(code?, msg, #{field?})` returns the error value — never a `Result` —
//! so a script raises it with `return Err(…)`. Rune has no optional parameters, hence raw
//! functions. A malformed call returns the error it would have raised (400), not a trap.

use rune::{
	runtime::{InstAddress, Memory, Output, VmResult},
	vm_try,
};

use crate::api::*;

/// `Error::Coded` needs a `&'static str`, so a code minted from script input would leak on
/// every request — the same reason `Actor::System { source }` takes `&'static str`. Interned
/// into a bounded set; past the cap is an internal error, never a silent truncation.
const MAX_APP_CODES: usize = 1024;

fn interned() -> &'static Mutex<BTreeSet<&'static str>> {
	static CODES: OnceLock<Mutex<BTreeSet<&'static str>>> = OnceLock::new();
	CODES.get_or_init(|| Mutex::new(BTreeSet::new()))
}

fn intern(code: &str) -> Result<&'static str, ScriptError> {
	let mut set = interned()
		.lock()
		.map_err(|_| ScriptError(error::runtime("the app error code table is poisoned")))?;
	if let Some(found) = set.get(code) {
		return Ok(found);
	}
	if set.len() >= MAX_APP_CODES {
		return Err(ScriptError(error::runtime(format!(
			"more than {MAX_APP_CODES} distinct E-APP-* codes were minted"
		))));
	}
	let leaked: &'static str = String::leak(code.to_string());
	set.insert(leaked);
	Ok(leaked)
}

fn well_formed(code: &str) -> bool {
	code.starts_with("E-APP-")
		&& code.len() > "E-APP-".len()
		&& code[6..]
			.bytes()
			.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
}

fn app_code(code: &str) -> R<&'static str> {
	if !well_formed(code) {
		return Err(bad(format!("'{code}' is not an E-APP-* error code")));
	}
	intern(code)
}

/// `(code?, msg?, #{field?}?)` — a trailing object is the options; one string is the message.
fn parse(kind: &str, args: &[Value]) -> R<(Option<String>, Option<String>, Option<String>)> {
	let (strs, field) = match args.split_last() {
		Some((last, rest)) if last.borrow_ref::<Object>().is_ok() => {
			let o = object(last, kind)?;
			(rest, str_of(&o, "field")?)
		}
		_ => (args, None),
	};
	let s = |v: &Value| {
		v.borrow_string_ref()
			.map(|s| s.to_string())
			.map_err(|_| bad(format!("err::{kind}: code and msg must be strings")))
	};
	match strs {
		[] => Ok((None, None, field)),
		[msg] => Ok((None, Some(s(msg)?), field)),
		[code, msg] => Ok((Some(s(code)?), Some(s(msg)?), field)),
		_ => Err(bad(format!("err::{kind} takes (code?, msg, #{{field?}})"))),
	}
}

fn build(kind: &str, args: &[Value]) -> R<ScriptError> {
	let (code, msg, field) = parse(kind, args)?;
	let (status, core_code, plain) = match kind {
		"not_found" => (StatusCode::NOT_FOUND, "E-CORE-NOTFOUND", Error::NotFound),
		"validation" => {
			let m = msg.clone().ok_or_else(|| bad("err::validation needs a msg"))?;
			(StatusCode::BAD_REQUEST, "E-CORE-VALIDATION", Error::validation(m))
		}
		_ => {
			let m = msg.clone().ok_or_else(|| bad("err::conflict needs a msg"))?;
			(StatusCode::CONFLICT, "E-CORE-CONFLICT", Error::conflict(m))
		}
	};
	if code.is_none() && field.is_none() && (msg.is_none() || kind != "not_found") {
		return Ok(ScriptError(plain));
	}
	let code = match code {
		Some(c) => app_code(&c)?,
		None => core_code,
	};
	let msg = msg.unwrap_or_else(|| plain.to_string());
	Ok(ScriptError(Error::Coded {
		status,
		code,
		msg,
		retry: mintworks_core::error::Retry::Never,
		field,
	}))
}

fn raw(
	kind: &'static str,
) -> impl Fn(&mut dyn Memory, InstAddress, usize, Output) -> VmResult<()> + Send + Sync + 'static {
	move |stack, addr, args, out| {
		let built = build(kind, vm_try!(stack.slice_at(addr, args))).unwrap_or_else(|e| e);
		vm_try!(out.store(stack, vm_try!(rune::to_value(built))));
		VmResult::Ok(())
	}
}

/// `err::app(status, code, msg, #{field?}?)` — the one constructor taking an HTTP status. Its
/// optional fourth argument also needs a raw function.
fn app(args: &[Value]) -> R<ScriptError> {
	let (status, rest) = args.split_first().ok_or_else(|| bad("err::app needs a status"))?;
	let status = status
		.as_integer::<i64>()
		.ok()
		.and_then(|s| u16::try_from(s).ok())
		.and_then(|s| StatusCode::from_u16(s).ok())
		.ok_or_else(|| bad("err::app: the first argument is not an HTTP status code"))?;
	// A 2xx would ship an error body as success, and a 401 makes the JS client refresh and retry.
	if !(status.is_client_error() || status.is_server_error()) || status == StatusCode::UNAUTHORIZED
	{
		return Err(bad("err::app: status must be 4xx/5xx and not 401"));
	}
	let (code, msg, field) = parse("app", rest)?;
	let (Some(code), Some(msg)) = (code, msg) else {
		return Err(bad("err::app takes (status, code, msg, #{field?})"));
	};
	Ok(ScriptError(Error::Coded {
		status,
		code: app_code(&code)?,
		msg,
		retry: mintworks_core::error::Retry::Never,
		field,
	}))
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["err"])?;
	for kind in ["not_found", "validation", "conflict"] {
		m.raw_function(kind, raw(kind)).build()?;
	}
	m.raw_function("app", |stack, addr, args, out| {
		let built = app(vm_try!(stack.slice_at(addr, args))).unwrap_or_else(|e| e);
		vm_try!(out.store(stack, vm_try!(rune::to_value(built))));
		VmResult::Ok(())
	})
	.build()?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn s(v: &str) -> Value {
		rune::to_value(v.to_string()).unwrap()
	}

	#[test]
	fn every_kind_carries_code_and_field() {
		let mut o = Object::new();
		o.insert(rune::alloc::String::try_from("field").unwrap(), s("email")).unwrap();
		let opts = rune::to_value(o).unwrap();
		let e = build("validation", &[s("E-APP-EMAIL"), s("bad"), opts]).unwrap().0;
		assert!(matches!(
			e,
			Error::Coded { code: "E-APP-EMAIL", field: Some(ref f), .. } if f == "email"
		));
		assert_eq!(e.parts().0, StatusCode::BAD_REQUEST);
		assert!(matches!(build("not_found", &[]).unwrap().0, Error::NotFound));
		assert!(matches!(build("conflict", &[s("taken")]).unwrap().0, Error::Conflict(_)));
		assert!(build("conflict", &[s("NOPE"), s("x")]).is_err());
		let a = app(&[rune::to_value(403i64).unwrap(), s("E-APP-NO"), s("no")]).unwrap().0;
		assert_eq!(a.parts(), (StatusCode::FORBIDDEN, "E-APP-NO"));
		for refused in [200i64, 302, 401] {
			assert!(app(&[rune::to_value(refused).unwrap(), s("E-APP-NO"), s("no")]).is_err());
		}
	}
}

// vim: ts=4
