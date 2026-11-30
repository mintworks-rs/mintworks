// SPDX-License-Identifier: MPL-2.0
//! `SpendStore` conformance, run from the shared conformance suite
//! (`mintworks_store_conformance::spend`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

mintworks_store_conformance::spend_tests!(common::SqliteHarness);

// vim: ts=4
