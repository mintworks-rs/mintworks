// SPDX-License-Identifier: MPL-2.0
//! The public id types this crate owns; `install` registers each prefix with
//! `AppBuilder::id_prefix`.

use mintworks_core::prefixed_id;

prefixed_id!(
	/// `agent_runs.uid`
	RunId, "run_"
);

prefixed_id!(
	/// `agent_threads.uid`, in the app DB.
	ThreadId, "thr_"
);

// vim: ts=4
