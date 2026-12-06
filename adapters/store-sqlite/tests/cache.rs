// SPDX-License-Identifier: MPL-2.0
//! `cache_entries` conformance, run from the shared conformance suite
//! (`mintworks_store_conformance::cache`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

mintworks_store_conformance::cache_tests!(common::SqliteHarness);

// vim: ts=4
