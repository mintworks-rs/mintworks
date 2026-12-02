// SPDX-License-Identifier: MPL-2.0
//! Public identifiers: a short type prefix followed by a ULID.
//!
//! Rows carry `INTEGER PRIMARY KEY id` internally and `uid TEXT UNIQUE` publicly. Only the
//! `uid` ever appears in a URL or a response body — a sequential integer leaks row volume and
//! invites enumeration.
//!
//! Core declares five prefixes, the ones its own traits name: `acc_` `org_` `key_` `ref_` `blb_`.
//! Every other table with a `uid` gets its type from the feature crate that owns the table, through
//! [`prefixed_id!`](crate::prefixed_id). Tables without one are addressed by their natural key
//! instead: `settings` by `key`, `jobs` and `nav_submissions` by their integer `id`
//! (operator-only).

#[doc(hidden)]
pub mod __private {
	pub use ::serde;
	pub use ::ulid;
}

/// Declare a prefixed public id type. A feature crate declares its own and registers the prefix
/// with `AppBuilder::id_prefix(T::PREFIX, "<crate>")`, so `build()` refuses a clash.
#[macro_export]
macro_rules! prefixed_id {
	($(#[$meta:meta])* $name:ident, $prefix:literal) => {
		$(#[$meta])*
		#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
		pub struct $name(String);

		impl $name {
			pub const PREFIX: &'static str = $prefix;

			/// Mint a fresh id.
			pub fn generate() -> Self {
				Self(format!(concat!($prefix, "{}"), $crate::ids::__private::ulid::Ulid::generate()))
			}

			/// Parse untrusted input, checking both the prefix and the ULID body, and
			/// rebuilding the value from the canonical rendering of what it parsed.
			///
			/// Crockford base32 is case-insensitive and aliases `I`/`L`/`O`, so keeping the
			/// input verbatim let two unequal values denote one row — and every `WHERE uid = ?`
			/// on the non-canonical one answered `E-CORE-NOTFOUND` with no signal.
			pub fn parse(s: &str) -> $crate::error::ClResult<Self> {
				let body = s.strip_prefix($prefix).ok_or_else(|| {
					$crate::error::Error::Validation(format!("expected an id starting with '{}'", $prefix))
				})?;
				let ulid = $crate::ids::__private::ulid::Ulid::from_string(body).map_err(|_| {
					$crate::error::Error::Validation(format!("malformed ULID in '{}' id", $prefix))
				})?;
				Ok(Self(format!(concat!($prefix, "{}"), ulid)))
			}

			pub fn as_str(&self) -> &str {
				&self.0
			}

			pub fn into_string(self) -> String {
				self.0
			}

			/// Wrap a value already read from the database, skipping validation. The DB is a
			/// trusted source; use [`Self::parse`] for anything that came off the wire.
			pub fn from_trusted(s: String) -> Self {
				Self(s)
			}
		}

		impl ::std::fmt::Display for $name {
			fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
				f.write_str(&self.0)
			}
		}

		impl ::std::str::FromStr for $name {
			type Err = $crate::error::Error;

			fn from_str(s: &str) -> $crate::error::ClResult<Self> {
				Self::parse(s)
			}
		}

		impl $crate::ids::__private::serde::Serialize for $name {
			fn serialize<S: $crate::ids::__private::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
				serializer.serialize_str(&self.0)
			}
		}

		impl<'de> $crate::ids::__private::serde::Deserialize<'de> for $name {
			fn deserialize<D: $crate::ids::__private::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
				let s = <String as $crate::ids::__private::serde::Deserialize>::deserialize(deserializer)?;
				Self::parse(&s).map_err(<D::Error as $crate::ids::__private::serde::de::Error>::custom)
			}
		}
	};
}

prefixed_id!(
	/// `accounts.uid`
	AccountId, "acc_"
);
prefixed_id!(
	/// `orgs.uid`
	OrgId, "org_"
);
prefixed_id!(
	/// `api_keys.uid`. Not to be confused with `api_keys.prefix`, which is the first eight
	/// characters of the key material and serves as a lookup handle.
	ApiKeyId, "key_"
);
prefixed_id!(
	/// `refs.uid`: one redeemable code.
	RefId, "ref_"
);
prefixed_id!(
	/// `blobs.uid`: one uploaded blob.
	BlobId, "blb_"
);

/// The prefixes core itself declares; `AppBuilder::build` refuses an `id_prefix` that repeats one.
pub(crate) const CORE_PREFIXES: &[&str] = &[
	AccountId::PREFIX,
	OrgId::PREFIX,
	ApiKeyId::PREFIX,
	RefId::PREFIX,
	BlobId::PREFIX,
];

/// Mint `<prefix><ULID>` for an id type no crate declares — an application's own table.
///
/// The prefix is 1–8 lowercase ASCII letters or digits, starting with a letter, then `_`, and
/// not one of core's own. `App` keeps no prefix registry after `build`, so a clash with a feature
/// crate's prefix is not detected here.
///
/// # Errors
/// `E-CORE-VALIDATION` for a prefix outside that rule.
pub fn new(prefix: &str) -> Result<String, crate::error::Error> {
	let body = prefix.strip_suffix('_').unwrap_or_default();
	let well_formed = (1..=8).contains(&body.len())
		&& body.starts_with(|c: char| c.is_ascii_lowercase())
		&& body.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
	if !well_formed || CORE_PREFIXES.contains(&prefix) {
		return Err(crate::error::Error::validation(format!(
			"'{prefix}' is not an application id prefix (1-8 lowercase letters or digits, then '_')"
		)));
	}
	Ok(format!("{prefix}{}", __private::ulid::Ulid::generate()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn new_mints_an_app_prefix_and_refuses_core_and_malformed_ones() {
		let id = new("sub_").unwrap();
		assert!(id.starts_with("sub_") && id.len() == 4 + 26);
		for bad in ["org_", "sub", "_", "Sub_", "1x_", "toolongpfx_", "a-b_"] {
			assert!(new(bad).is_err(), "{bad}");
		}
	}

	#[test]
	fn parse_checks_prefix_and_body() {
		let id = AccountId::generate();
		assert!(id.as_str().starts_with("acc_"));
		assert_eq!(AccountId::parse(id.as_str()).unwrap(), id);

		// A well-formed ULID under the wrong prefix must not parse as an AccountId.
		assert!(AccountId::parse(OrgId::generate().as_str()).is_err());
		assert!(AccountId::parse("acc_not-a-ulid").is_err());
		assert!(AccountId::parse("01JQ9F0000000000000000000A").is_err());
	}

	/// Crockford base32 is case-insensitive and aliases `I`/`L`/`O`, and `parse` kept the raw
	/// input: the lowercase spelling never `==`'d the stored uid, so every `WHERE uid = ?`
	/// answered `E-CORE-NOTFOUND` and two unequal values denoted one row.
	#[test]
	fn parse_normalizes_a_lowercase_ulid_to_the_form_generate_writes() {
		let id = OrgId::generate();
		let lowered = id.as_str().to_lowercase();
		assert_ne!(lowered, id.as_str());
		assert_eq!(OrgId::parse(&lowered).unwrap(), id);
	}
}

// vim: ts=4
