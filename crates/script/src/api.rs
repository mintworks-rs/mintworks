// SPDX-License-Identifier: MPL-2.0
//! The v1 dispatch table's shared plumbing — argument decoders, wire builders and guards — and
//! [`modules`], which lists one Rune module per service handle (`invoice.rs`, `nav.rs`,
//! `billing.rs`, `auth.rs`, `err.rs`), one function per exposed method.
//!
//! The table is an allowlist by intent, not a projection of the handles: `nav::` is reads plus
//! the org's `retry`, because submission is the framework's own job chain, and nothing
//! credential-shaped is bound at all.
//!
//! A Rune host function is a free `fn` that captures nothing, so every binding builds its own
//! handle from the `App` the [`ScriptCtx`] carries.

pub(crate) use std::{
	collections::BTreeSet,
	sync::{Mutex, OnceLock},
};

pub(crate) use mintworks_core::{
	Ctx,
	error::{Error, StatusCode},
	ids::{AccountId, OrgId},
};
pub(crate) use rune::{
	ContextError, Module, Value,
	runtime::{Object, Ref},
};
pub(crate) use serde::de::DeserializeOwned;
pub(crate) use serde_json::{Value as Json, json};

pub(crate) use crate::{
	ctx::ScriptCtx,
	error::{self, R, bad},
	tx,
	value::{ScriptError, de, out},
};

// ----------------------------------------------------------------- argument plumbing

/// `()` is both an absent optional and an explicit "clear it".
/// `into_unit` is the public test rune's own `FromValue for ()` uses; `Value` is refcounted,
/// so the clone is a bump, not a copy.
pub(crate) fn is_unit(v: &Value) -> bool {
	v.clone().into_unit().is_ok()
}

pub(crate) fn object<'a>(v: &'a Value, what: &str) -> R<rune::runtime::BorrowRef<'a, Object>> {
	v.borrow_ref::<Object>().map_err(|_| bad(format!("{what} must be an object")))
}

/// A present, non-`()` field. An absent key and an explicit `()` are the same "no value" here;
/// only `invoice::tri` and `invoice::patch_of` tell them apart, which is what three-state patches need.
pub(crate) fn get<'a>(o: &'a Object, k: &str) -> Option<&'a Value> {
	o.get(k).filter(|v| !is_unit(v))
}

pub(crate) fn need<'a>(o: &'a Object, k: &str) -> R<&'a Value> {
	get(o, k).ok_or_else(|| bad(format!("{k} is required")))
}

pub(crate) fn str_of(o: &Object, k: &str) -> R<Option<String>> {
	get(o, k).map(|v| de(v, k)).transpose()
}

pub(crate) fn req_str(o: &Object, k: &str) -> R<String> {
	de(need(o, k)?, k)
}

/// Every module of the v1 dispatch table, for installation into the compile `Context`.
///
/// # Errors
/// Whatever Rune raises registering a module, a type or a function.
pub fn modules() -> Result<Vec<Module>, ContextError> {
	Ok(vec![
		crate::invoice::module()?,
		crate::nav::module()?,
		crate::billing::module()?,
		crate::auth::module()?,
		crate::err::module()?,
	])
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The decoders below are where a silent wrong answer becomes a wrong invoice; the
	/// service-shaped bindings above them are covered by `examples/*/app*/tests.rn`, which
	/// `cargo test` never runs.
	fn obj(pairs: &[(&str, Value)]) -> Object {
		let mut o = Object::new();
		for (k, v) in pairs {
			o.insert(rune::alloc::String::try_from(*k).unwrap(), v.clone()).unwrap();
		}
		o
	}

	fn unit() -> Value {
		Value::from(())
	}

	fn text(s: &str) -> Value {
		rune::to_value(s.to_owned()).unwrap()
	}

	/// An explicit `()` reads as absent everywhere but the two three-state decoders above.
	#[test]
	fn str_of_reads_an_explicit_unit_as_absent() {
		let o = obj(&[("a", unit()), ("b", text("y"))]);
		assert_eq!(str_of(&o, "a").unwrap(), None);
		assert_eq!(str_of(&o, "missing").unwrap(), None);
		assert_eq!(str_of(&o, "b").unwrap(), Some("y".to_owned()));
	}

	#[test]
	fn a_missing_required_key_is_a_validation_error_not_a_vm_trap() {
		let o = obj(&[("present", text("v"))]);
		let ScriptError(err) = req_str(&o, "absent").unwrap_err();
		assert_eq!(err.parts(), (StatusCode::BAD_REQUEST, "E-CORE-VALIDATION"));
		// An explicit `()` is absent too, so clearing a required field is refused, not silently
		// decoded as an empty string.
		let ScriptError(err) = req_str(&obj(&[("present", unit())]), "present").unwrap_err();
		assert_eq!(err.parts().1, "E-CORE-VALIDATION");
		assert_eq!(req_str(&o, "present").unwrap(), "v");
	}

	#[test]
	fn a_non_object_argument_is_a_validation_error() {
		let ScriptError(err) = object(&text("not an object"), "request").unwrap_err();
		assert_eq!(err.parts(), (StatusCode::BAD_REQUEST, "E-CORE-VALIDATION"));
	}
}

// vim: ts=4
