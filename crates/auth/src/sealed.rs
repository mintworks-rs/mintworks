// SPDX-License-Identifier: MPL-2.0
//! `base64url(json).hmac_hex` blobs: the OAuth state cookie and the WebAuthn challenge.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use mintworks_core::crypto::{ct_eq, hmac_hex};
use mintworks_core::error::{ClResult, Error};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub(crate) fn seal<T: Serialize>(key: &[u8], v: &T) -> ClResult<String> {
	let json = serde_json::to_vec(v).map_err(|e| Error::internal(format!("sealed blob: {e}")))?;
	let body = B64.encode(json);
	let sig = hmac_hex(key, &body)?;
	Ok(format!("{body}.{sig}"))
}

/// `None` for anything but an intact blob signed with `key`; expiry is the caller's.
pub(crate) fn open<T: DeserializeOwned>(key: &[u8], raw: &str) -> Option<T> {
	let (body, sig) = raw.split_once('.')?;
	if !ct_eq(hmac_hex(key, body).ok()?.as_bytes(), sig.as_bytes()) {
		return None;
	}
	serde_json::from_slice(&B64.decode(body).ok()?).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_flipped_signature_byte_does_not_open() {
		let sealed = seal(b"k", &42u32).unwrap();
		assert_eq!(open::<u32>(b"k", &sealed), Some(42));
		let mut bytes = sealed.into_bytes();
		let last = bytes.len() - 1;
		bytes[last] = if bytes[last] == b'0' { b'1' } else { b'0' };
		assert_eq!(open::<u32>(b"k", &String::from_utf8(bytes).unwrap()), None);
	}
}

// vim: ts=4
