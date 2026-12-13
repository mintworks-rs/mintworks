// SPDX-License-Identifier: MPL-2.0
//! The store-adapter conformance suite: the tests a store adapter must pass, written once and
//! generic over [`Harness`] so every backend runs the same assertions.
//!
//! Each module is a set of `pub async fn <test>::<H: Harness>()` whose bounds name only the store
//! traits that module uses, so a backend opts in module by module. Its `<module>_tests!` macro
//! expands to one `#[tokio::test]` per test; an adapter invokes it from its own `tests/` with its
//! harness type: `mintworks_store_conformance::tx_tests!(SqliteHarness);`. The caller supplies
//! `tokio`.
//!
//! Raw SQL here uses `?` placeholders and portable SQL; a backend whose driver wants `$n`
//! rewrites them in its harness. Anything only one backend can say stays in that adapter's tests.
//!
//! The app DB has its own harness, [`AppDbHarness`], and its own modules (`appdb`, and under
//! `ai` `memory` and `thread`), run by every `AppDb` adapter the same way.

#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// The suite is driven from `#[tokio::test]` on one task; nothing here needs `Send` futures.
#![allow(async_fn_in_trait)]

use mintworks_core::ClResult;
use serde_json::Value;

#[cfg(feature = "ai")]
pub mod agent;
pub mod appdb;
pub mod auth;
pub mod billing;
pub mod blob;
pub mod cache;
pub mod entitle;
pub mod invoice;
pub mod job_claim;
#[cfg(feature = "ai")]
pub mod memory;
pub mod nav_fsm;
pub mod pdf;
pub mod plans;
pub mod refs;
#[cfg(feature = "ai")]
pub mod search;
pub mod settings;
pub mod spend;
#[cfg(feature = "ai")]
pub mod thread;
pub mod tx;

/// One backend under test: a freshly migrated database and the handles the suite needs.
pub trait Harness: Sized + 'static {
	/// The store handle; implements whichever store traits the backend supports.
	type Store: Clone + Send + Sync + 'static;
	/// A write transaction, as returned by [`Harness::begin`] / [`Harness::write_tx`].
	type Tx: Send + 'static;

	/// A new, migrated (framework module) database private to the test `name`. `None` means the
	/// backend is unavailable here (no server configured) and the test returns early.
	async fn fresh(name: &str) -> Option<Self>;
	/// The store over the fresh database.
	fn store(&self) -> &Self::Store;
	/// A second, independent store over the same database, for the contention tests.
	async fn reopen(&self) -> Self::Store;

	/// Runs a statement outside any transaction; returns the rows affected. Args bind in order:
	/// a JSON integer as an integer, a string as text, `null` as NULL.
	async fn exec(&self, sql: &str, args: &[Value]) -> u64 {
		self.try_exec(sql, args).await.unwrap()
	}
	/// [`Harness::exec`] for a statement the test expects the database to refuse; the error is
	/// the driver's message.
	async fn try_exec(&self, sql: &str, args: &[Value]) -> Result<u64, String>;
	/// Runs a query outside any transaction; each row is its columns in order, integers as JSON
	/// numbers, text as strings, NULL as `null`.
	async fn rows(&self, sql: &str, args: &[Value]) -> Vec<Vec<Value>>;

	/// A write transaction plus a clone of `store` bound to it; nests when `store` is bound.
	async fn begin(store: &Self::Store) -> ClResult<(Self::Tx, Self::Store)>;
	/// A write transaction on `store` (a savepoint when `store` is bound).
	async fn write_tx(store: &Self::Store) -> ClResult<Self::Tx>;
	async fn commit(tx: Self::Tx) -> ClResult<()>;
	async fn rollback(tx: Self::Tx) -> ClResult<()>;
	/// Runs a statement on the connection `tx` holds, inside it.
	async fn tx_exec(tx: &Self::Tx, sql: &str, args: &[Value]) -> u64;
	/// Runs `fut` with every pooled handle on this task joined to `tx`.
	async fn scope_writes<T>(tx: &Self::Tx, fut: impl Future<Output = T>) -> T;

	/// The single integer the query answers.
	async fn scalar_i64(&self, sql: &str, args: &[Value]) -> i64 {
		self.opt_i64(sql, args).await.expect("the query answered NULL")
	}
	/// The single text value the query answers.
	async fn scalar_text(&self, sql: &str, args: &[Value]) -> String {
		self.opt_text(sql, args).await.expect("the query answered NULL")
	}
	/// The first column of the first row, `None` for no row or NULL.
	async fn opt_i64(&self, sql: &str, args: &[Value]) -> Option<i64> {
		first(self.rows(sql, args).await).map(|v| v.as_i64().expect("not an integer"))
	}
	/// The first column of the first row, `None` for no row or NULL.
	async fn opt_text(&self, sql: &str, args: &[Value]) -> Option<String> {
		first(self.rows(sql, args).await).map(|v| v.as_str().expect("not text").to_owned())
	}
}

/// A migration module the app-DB suite asks for; each harness maps it onto its adapter's own
/// `Module`, since a module's `apply` takes the adapter's connection type.
#[derive(Clone, Copy, Debug)]
pub enum TestModule {
	/// `notes`: creates `notes (id <auto-assigned integer key>, body TEXT)`; not idempotent.
	Notes { version: i64 },
	/// `seed` version 1: inserts one `notes` row with body `'seed'`, so it fails unless `notes`
	/// already exists.
	Seed,
	/// The adapter's `MEMORY` content module.
	#[cfg(feature = "ai")]
	Memory,
	/// The adapter's `AGENT` content module.
	#[cfg(feature = "ai")]
	Agent,
}

/// One app-DB backend under test: a fresh, empty database (no module applied).
pub trait AppDbHarness: Sized + 'static {
	/// The app-DB handle; implements `AppDb` and, under `ai`, `MemoryStore` + `ThreadStore`.
	type Db: Send + Sync + 'static;

	/// A new, empty database private to the test `name`. `None` means the backend is
	/// unavailable here and the test returns early.
	async fn fresh(name: &str) -> Option<Self>;
	/// The handle over the fresh database.
	fn db(&self) -> &Self::Db;
	/// A second handle over the same database, as a reboot would open it.
	fn open(&self) -> Self::Db;
	/// `sql` in the adapter's dialect: the `?` placeholders rewritten where the driver wants `$n`.
	fn sql(sql: &str) -> String;
	/// The adapter's module runner over `modules`, in list order.
	async fn migrate(db: &Self::Db, modules: &[TestModule]) -> ClResult<()>;
	/// The names of the `ix:` indexes `reconcile` created, sorted.
	async fn index_names(db: &Self::Db) -> Vec<String>;
}

fn first(rows: Vec<Vec<Value>>) -> Option<Value> {
	rows.into_iter().next()?.into_iter().next().filter(|v| !v.is_null())
}

/// The `SWEEP_DRAFTS` loop without its hooks: every listed draft through `sweep_draft`.
async fn sweep<S: mintworks_invoice::store::InvoiceStore + ?Sized>(
	store: &S,
	cutoff: mintworks_core::types::Timestamp,
) -> u64 {
	let mut gone = 0;
	for id in store.sweepable_drafts(cutoff).await.unwrap() {
		gone += u64::from(store.sweep_draft(id, cutoff).await.unwrap());
	}
	gone
}

/// Waits for work a `Drop` handed to the runtime. Nothing signals it, so the choice is a poll or
/// a fixed sleep long enough to be slower than the test.
pub async fn eventually(mut done: impl AsyncFnMut() -> bool) {
	for _ in 0..200 {
		if done().await {
			return;
		}
		tokio::time::sleep(std::time::Duration::from_millis(10)).await;
	}
	panic!("the spawned work never finished");
}

/// Opens the harness for test `$name`, or returns from the test when the backend is unavailable.
#[macro_export]
#[doc(hidden)]
macro_rules! fresh {
	($h:ty, $name:expr) => {
		match <$h as $crate::Harness>::fresh($name).await {
			Some(h) => h,
			None => return,
		}
	};
}

/// [`fresh!`] for an [`AppDbHarness`].
#[macro_export]
#[doc(hidden)]
macro_rules! fresh_db {
	($h:ty, $name:expr) => {
		match <$h as $crate::AppDbHarness>::fresh($name).await {
			Some(h) => h,
			None => return,
		}
	};
}

/// Expands to one `#[tokio::test]` per listed test fn of `$module`, on the default runtime or on
/// a 4-worker multi-thread one (the contention tests).
#[macro_export]
#[doc(hidden)]
macro_rules! __tests {
	($h:ty, $module:ident, [$($name:ident),* $(,)?], multi_thread: [$($mt:ident),* $(,)?]) => {
		$(
			#[tokio::test]
			async fn $name() {
				$crate::$module::$name::<$h>().await;
			}
		)*
		$(
			#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
			async fn $mt() {
				$crate::$module::$mt::<$h>().await;
			}
		)*
	};
}

/// The [`tx`] module's tests; the store needs `CoreStore`.
#[macro_export]
macro_rules! tx_tests {
	($h:ty) => {
		$crate::__tests!($h, tx, [
			a_write_through_a_bound_handle_joins_the_transaction,
			two_writes_joined_on_one_task_do_not_share_a_transaction,
			an_audit_row_raised_on_a_bound_handle_survives_a_rollback,
			an_audit_row_written_on_a_bound_handle_rolls_back_with_it,
			a_write_through_a_bound_handle_after_commit_is_an_error,
			a_write_through_a_bound_handle_after_drop_is_an_error,
			a_second_nested_write_tx_is_rejected_not_stacked,
			bound_handle_reads_its_own_writes,
			commit_returns_the_writer_connection,
			nested_bound_handle_errors_after_release,
			dropped_nested_tx_does_not_poison_a_later_statement,
			nested_scopes_reopen_in_sequence,
			an_ancestor_commit_ends_the_scopes_inside_it,
			commit_flushes_buffered_audit,
			dropped_tx_flushes_buffered_audit,
			a_pooled_handle_inside_scope_writes_joins_the_transaction,
			a_bound_handle_wins_over_the_ambient_scope,
			a_spawned_task_does_not_inherit_the_ambient_scope,
			the_ambient_scope_ends_with_the_future,
		], multi_thread: []);
	};
}

/// The [`job_claim`] module's tests; the store needs `CoreStore`.
#[macro_export]
macro_rules! job_claim_tests {
	($h:ty) => {
		$crate::__tests!($h, job_claim, [
			a_reclaim_leaves_a_freshly_claimed_row_to_its_owner,
			a_reclaim_leaves_a_skipped_kind_running,
			job_wake_moves_only_pending_rows_forward,
			job_defer_is_running_guarded_and_clears_the_failure,
			job_complete_fail_and_terminate_are_running_guarded,
			job_revive_moves_only_a_finished_row,
			a_job_origin_round_trips_and_a_confined_row_is_never_revived,
			job_key_live_ignores_other_kinds_and_confined_rows,
			a_confined_row_does_not_block_a_periodic_seed,
			job_statuses_by_keys_answers_only_for_the_keys_asked_for,
			job_statuses_by_keys_spans_more_keys_than_sqlite_binds_in_one_statement,
			job_counts_group_by_kind_and_status,
		], multi_thread: [
			a_job_is_claimed_by_exactly_one_worker,
			two_stores_seeding_the_same_periodic_kind_insert_one_row,
		]);
	};
}

/// The [`auth`] module's tests; the store needs `AuthStore + CoreStore`.
#[macro_export]
macro_rules! auth_tests {
	($h:ty) => {
		$crate::__tests!($h, auth, [
			anonymize_account_refuses_an_account_that_still_owns_an_organisation,
			erasure_revokes_the_subjects_organisation_keys,
			erasure_revokes_the_personal_orgs_refs,
			removing_a_membership_revokes_the_member_at_once,
			the_owner_membership_survives_a_concurrent_remove,
			set_app_role_writes_both_columns_and_spares_the_owner,
			join_membership_upserts_accepted_and_spares_the_owner,
			create_org_as_labels_the_owner,
			a_recovery_code_set_can_only_be_swapped_once,
			an_enrolment_cannot_wipe_a_confirmed_credential,
			a_totp_code_cannot_be_spent_twice,
			activation_sets_an_invited_accounts_first_password,
			a_new_accounts_own_org_is_already_accepted,
			accounts_by_uid_returns_the_known_and_drops_the_unknown,
			a_handle_is_unique_in_any_case_and_clears_to_free,
			set_profile_overwrites_only_the_given_columns,
			handles_returns_only_accounts_with_one,
			an_app_consent_kind_round_trips_through_docs_and_consents,
			a_missing_legal_locale_falls_back_to_en_before_a_newer_translation,
			confirming_a_factor_arms_it_and_stores_its_recovery_codes_together,
			erasure_reaches_every_table_in_one_transaction,
			erasure_blanks_email_jobs_addressed_to_or_copying_the_account,
			erasure_blanks_email_jobs_to_a_partys_secondary_addresses,
			erasure_keeps_mail_to_an_address_another_org_holds,
			a_failed_login_counts_and_an_unknown_account_costs_the_same_write,
			one_org_cannot_revoke_another_orgs_api_key,
			api_key_liveness_carries_membership_account_and_org,
			an_erased_account_cannot_be_brought_back,
			suspending_an_account_bumps_its_token_epoch_atomically,
			latest_consent_and_list_consents_agree_across_a_clock_step_back,
			a_role_on_an_ancestor_resolves_on_every_descendant,
			the_ancestor_walk_terminates_on_a_cycle,
			my_orgs_reaches_the_class_below_an_administered_school,
			member_uids_spans_the_administered_tree,
			an_account_role_grant_and_revoke_report_only_a_real_change,
			accounts_with_role_lists_the_holders_and_refuses_past_the_cap,
			the_root_org_is_never_deletable,
			the_root_org_cannot_be_suspended,
			the_root_is_found_by_kind_not_by_being_parentless,
			a_key_on_a_child_org_is_live_through_an_ancestor_membership,
			a_suspended_org_darkens_its_subtree,
			a_non_inheriting_membership_stays_on_its_own_org,
			ownership_transfer_makes_the_new_owner_inherit,
			org_reach_role_counts_only_inheriting_rows,
			my_orgs_agrees_with_org_role,
			org_depth_counts_parent_steps,
			is_root_admin_agrees_with_org_role_on_root,
			a_webauthn_credential_round_trips_and_a_duplicate_id_conflicts,
			put_webauthn_credential_refuses_past_the_cap,
			an_oauth_identity_round_trips_and_a_second_link_is_refused,
			an_expired_api_key_does_not_count_against_the_live_cap,
			deleting_an_org_takes_its_settings_and_secrets,
			an_org_is_found_by_its_slug_in_any_case,
			active_org_uids_skips_root_and_suspended,
		], multi_thread: []);
	};
}

/// The [`auth`] tests that also reach refs; the store needs `AuthStore + CoreStore + RefStore`.
#[macro_export]
macro_rules! auth_ext_tests {
	($h:ty) => {
		$crate::__tests!($h, auth, [
			a_non_cascading_reference_keeps_an_org_undeletable,
			an_org_that_sent_an_invite_is_deletable,
		], multi_thread: []);
	};
}

/// The [`invoice`] and [`nav_fsm`] modules' tests; the store needs `InvoiceStore + NavStore`.
#[macro_export]
macro_rules! invoice_tests {
	($h:ty) => {
		$crate::__tests!($h, invoice, [
			invoice_counts_cover_only_the_listed_org,
			invoice_counts_follow_the_list_filters,
			rolled_back_issue_consumes_no_number,
			issued_invoice_cannot_be_mutated,
			a_caller_priced_line_round_trips,
			no_trait_path_leads_out_of_a_terminal_status,
			a_pending_invoice_is_frozen_but_still_issues,
			the_sweep_spares_a_draft_that_is_still_being_edited,
			the_sweep_collects_a_dead_lock_and_spares_a_live_one,
			storno_negates_and_happens_once,
			a_stale_email_list_refuses_the_party_update,
			a_person_party_keeps_no_tax_number,
			vies_cache_keeps_the_requester,
			a_conflict_without_a_request_id_does_not_name_one,
			two_orgs_can_hold_the_same_request_id,
			a_custom_series_format_survives_the_year_boundary,
			the_pdf_sweep_returns_the_least_recently_attempted_first,
			invoice_document_is_written_once_over_its_blob,
			blob_sweep_keeps_a_held_invoice_document,
			blob_sweep_skips_a_released_invoice_document,
			a_currency_refuses_a_markup_or_a_step_that_would_misprice,
			a_storno_always_has_a_numbered_original_to_name,
			a_seller_version_keeps_its_cash_accounting_flag,
			repeated_draft_saves_rewrite_one_row_and_publish_nothing,
			publishing_archives_the_live_version_and_promotes_the_draft,
			sync_seller_version_never_publishes_a_concurrent_draft,
			publishing_with_no_draft_changes_nothing,
			discarding_a_draft_leaves_the_live_version_untouched,
			two_racing_publishes_cannot_leave_two_live_versions,
			an_issued_invoice_resolves_the_version_it_froze,
			awaiting_operator_none_spans_every_seller,
			set_status_refuses_any_pair_but_the_gateway_lock,
			two_sellers_number_independently,
			create_seller_only_mints_on_an_active_shared_org,
			create_seller_never_overwrites_an_existing_row,
			put_seller_cannot_move_a_seller_to_another_org,
			put_seller_refuses_a_changed_uid_on_the_same_id,
			put_seller_refuses_a_reused_uid,
			summary_groups_by_status_and_currency,
			summary_months_use_fulfilment_date,
			summary_excludes_drafts_from_months,
			summary_storno_nets_out,
			summary_overdue_ignores_paid_and_future,
			summary_paid_this_month_is_by_payment_date,
			summary_empty_org_is_empty,
			list_filters_by_status,
			list_filters_by_number_and_buyer_name,
			list_finds_draft_by_party_name,
			list_q_escapes_like_wildcards,
			list_filter_pages_with_cursor,
			list_sorts_by_gross_both_ways,
			list_sorts_by_date_and_partner_with_the_draft_last,
			search_folds_unicode_case_and_keeps_wildcards_literal,
			parties_page_q_matches_every_address_by_element,
			parties_page_sorts_by_tax_number_and_created_at,
			list_offset_pages_and_counts_the_filter,
			list_filters_by_nav_state,
			issue_enqueues_nav_report_at_the_requested_time,
			list_filters_by_issue_date_range,
			list_filters_by_party,
			list_filters_by_kind,
			list_filters_by_series,
			list_filters_by_currency,
			list_filters_by_test_mode,
			list_overdue_keeps_only_unpaid_live_invoices_past_due,
			list_filters_by_mail_problem,
			mail_problems_reports_the_newest_unresolved_row,
			mail_queue_dedups_and_caps_in_one_transaction,
			mail_queue_counts_cc_recipients_against_the_daily_cap,
			mail_queue_caps_per_seller_and_mode,
			erasure_blanks_the_mail_addresses_of_a_persons_invoices,
			mail_queue_holds_the_resend_gap_and_maximum,
			mail_mark_settles_a_queued_row_once,
			record_download_keeps_first_moves_last,
			list_q_matches_tax_numbers_by_form_and_stem,
			parties_page_q_matches_tax_numbers_by_form_and_stem,
			parties_page_sorts_by_name_desc_and_counts_past_the_offset,
			parties_page_sorts_names_in_byte_order,
			open_receivables_sum_unpaid_live_issued_per_currency,
			seller_has_issued_ignores_drafts,
			closing_is_refused_while_a_payment_is_pending,
			payment_terms_round_trip_and_put_seller_keeps_them,
			put_seller_does_not_reopen,
			series_crud_keeps_one_default,
			delete_series_refuses_the_default_and_a_used_one,
			a_draft_cannot_pick_a_deleted_series,
			peek_number_does_not_allocate,
			test_numbering_runs_apart_from_live,
			test_mode_invoices_are_never_unfiled,
			test_mode_invoices_stay_out_of_the_audit_export,
			test_mode_invoices_are_no_revenue,
			put_seller_never_writes_test_mode,
			doc_lang_round_trips,
			party_emails_and_currency_round_trip,
			service_prices_and_name_en_round_trip,
			a_service_price_is_optional,
			org_currency_upsert_round_trips,
			org_currency_convert_off_keeps_the_fee,
			org_currency_list_is_in_code_order,
			currency_enable_inserts_or_reenables,
			seller_by_uid_finds_a_seller_and_answers_none_for_a_stranger,
		], multi_thread: [
			concurrent_issue_is_unique_and_gapless,
		]);
		$crate::__tests!($h, nav_fsm, [
			transition_matrix,
			begin_post_writes_archive_and_idx_together,
			a_second_begin_post_overwrites_the_archive,
			a_fault_keeps_ageing_across_attempts,
			mark_in_doubt_with_no_fault_clears_the_old_one,
			set_sent_clears_a_parked_fault,
			set_sent_refuses_a_transaction_another_batch_carries,
			claim_batch_skips_a_cancelled_invoice,
			cancel_filing_is_refused_against_a_posting_batch,
			cancelling_one_row_leaves_its_batch_for_the_others,
			release_row_keeps_a_batch_with_rows_left,
			spend_batch_moves_every_row_and_holds_the_seller,
			spend_batch_leaves_an_earlier_hold_standing,
			a_refused_spend_holds_nobody,
			finish_closes_the_batch_with_its_last_active_row,
			refile_moves_held_rows_into_one_new_batch,
			refile_leaves_a_held_batch_open_for_its_other_rows,
			refile_keeps_what_nav_said_on_a_held_row,
			a_retry_admits_one_row,
			refile_refuses_a_set_that_is_not_one_batch,
			attach_keeps_a_verdict_row_and_inserts_a_new_one,
			attach_leaves_the_rows_it_did_not_name,
			attach_leaves_a_sent_batch_to_its_poll,
			attach_refuses_what_it_cannot_bind,
			adoptable_lists_a_held_row_whatever_the_batch_state,
			stamp_adopt_checked_leaves_a_moved_row_alone,
			the_adopt_result_stamps_clears_and_survives_attach,
			clearing_the_adopt_check_refuses_beside_another_live_row,
			supervised_pages_by_keyset,
			orphaned_invoices_spans_every_seller,
			awaiting_operator_counts_each_state_and_the_grace,
			backlog_counts_what_has_not_reached_the_wire,
			a_seller_hold_round_trips,
			filings_by_invoice_lists_every_row_newest_first,
			list_filings_filters_on_the_filing_state,
			list_filings_pages_by_keyset,
			oldest_open_fault_reads_this_sellers_open_batches,
			open_batch_keys_lists_this_sellers_claimed_batches,
			batch_by_uid_finds_a_batch_and_answers_none_for_a_stranger,
			archive_response_keeps_the_latest_reply_of_a_known_batch,
		], multi_thread: [
			concurrent_claims_of_one_invoice_leave_one_live_row,
		]);
	};
}

/// The [`billing`] module's tests; the store needs `BillingStore + InvoiceStore`.
#[macro_export]
macro_rules! billing_tests {
	($h:ty) => {
		$crate::__tests!($h, billing, [
			create_payment_writes_the_zero_link_row,
			a_spent_request_id_conflicts,
			the_allocation_ceiling_holds_under_two_writers,
			the_invoice_ceiling_holds_under_two_writers,
			a_refused_settled_create_leaves_no_payment,
			overdue_invoices_page_past_the_first_batch,
			advance_status_is_guarded_by_the_current_status,
			settle_against_a_draft_rolls_everything_back,
			a_second_allocation_sums_onto_the_same_row,
			set_started_records_the_gateway_reference_and_its_redirect,
			a_draft_with_an_abandoned_payment_is_still_deletable,
			payments_by_invoice_finds_the_unsettled_one,
			org_id_by_uid_resolves_the_public_id,
			org_uid_by_id_resolves_the_internal_id,
			list_payments_is_org_scoped_and_newest_first,
			live_payments_finds_stale_gateway_backed_rows_at_any_age,
			a_canceled_payment_is_never_selected,
			record_refund_is_guarded_by_the_current_status,
			a_refund_past_the_payment_is_refused,
			a_refund_reverses_the_allocation_and_the_invoice_cache,
			a_refund_against_a_stornoed_invoice_still_records,
			overdue_invoices_is_the_aging_list,
			payment_by_uid_none_crosses_orgs,
			an_empty_from_moves_nothing,
			a_partially_refunded_payment_is_not_unallocated,
			a_retried_refund_clears_its_discrepancy,
			allocations_for_reads_a_page_at_once,
			sweep_drafts_leaves_a_draft_with_a_live_payment,
			sweep_drafts_leaves_an_unissued_invoice_that_was_paid,
			a_provider_reference_is_claimed_once,
			a_partial_that_settles_nothing_is_unallocated_money,
		], multi_thread: []);
	};
}

/// The [`pdf`] module's tests; the store needs `DocumentStore + CoreStore`.
#[macro_export]
macro_rules! pdf_tests {
	($h:ty) => {
		$crate::__tests!($h, pdf, [
			a_document_is_pending_until_rendered_and_confined_to_its_org,
			deleting_the_org_or_the_blob_deletes_the_document,
			account_erasure_takes_only_the_personal_orgs_documents,
			a_job_result_is_read_back_by_its_dedup_key,
		], multi_thread: []);
	};
}

/// The [`plans`] module's tests; the store needs `PlanStore + CoreStore` (three also `InvoiceStore`).
#[macro_export]
macro_rules! plans_tests {
	($h:ty) => {
		$crate::__tests!($h, plans, [
			reconcile_upserts_and_deactivates,
			an_undeclared_entitlement_or_service_fails_before_any_write,
			one_live_subscription_per_family,
			a_conflict_leaves_the_outer_transaction_usable,
			a_deleted_sub_was_never_in_the_family,
			sub_save_persists_the_billing_anchor,
			plan_invoice_links_an_invoice_to_its_subscription,
			oldest_unpaid_skips_paid_and_draft_links,
			sweep_drafts_keeps_a_live_subscriptions_renewal,
		], multi_thread: []);
	};
}

/// The [`blob`] module's tests; the store needs `CoreStore`.
#[macro_export]
macro_rules! blob_tests {
	($h:ty) => {
		$crate::__tests!($h, blob, [
			a_claim_is_idempotent_per_holder,
			release_then_reclaim_survives_the_sweep,
			a_two_holder_release_waits_for_the_last,
			releasing_a_holder_except_one_keeps_only_that,
			claiming_a_swept_blob_is_not_found,
			a_release_by_another_account_keeps_the_hold,
			org_bytes_counts_the_orgs_own,
			blob_insert_refuses_past_the_org_cap,
			a_second_claim_reports_the_first_claimer,
			erasure_deletes_personal_blobs_and_forgets_names,
			a_deleted_blob_is_gone,
			adopt_moves_a_blob_out_of_its_org,
			adopt_is_idempotent_and_refuses_a_second_owner,
			adopt_drops_other_holds,
			adopt_refuses_a_blob_a_pin_holder_holds,
			readopting_after_release_revives_the_owner_hold,
			blobs_erase_keeps_an_adopted_blob,
			releasing_the_owner_hold_lets_the_sweep_remove_it,
			deleting_the_org_keeps_an_adopted_blob,
			claiming_an_adopted_blob_is_not_found,
			release_except_keeps_an_adopted_blobs_owner_hold,
		], multi_thread: []);
	};
}

/// The [`cache`] module's tests; the store needs `CoreStore`.
#[macro_export]
macro_rules! cache_tests {
	($h:ty) => {
		$crate::__tests!($h, cache, [
			the_first_writer_wins,
			a_dropped_entry_frees_its_key,
			a_key_is_scoped_by_its_org,
			an_expired_entry_is_a_miss_and_swept,
			eviction_takes_the_least_recently_used_first,
			eviction_takes_expired_entries_first,
			the_total_budget_spans_every_scope,
			an_orgs_entries_go_with_the_org,
		], multi_thread: []);
	};
}

/// The [`settings`] module's tests; the store needs `CoreStore`.
#[macro_export]
macro_rules! settings_tests {
	($h:ty) => {
		$crate::__tests!($h, settings, [
			each_level_is_its_own_row,
			the_chain_returns_every_candidate_with_its_depth,
		], multi_thread: []);
	};
}

/// The [`refs`] module's tests; the store needs `RefStore + CoreStore`.
#[macro_export]
macro_rules! refs_tests {
	($h:ty) => {
		$crate::__tests!($h, refs, [
			insert_and_read_back_case_insensitively,
			redeem_decrements_once_and_repeat_is_idempotent,
			expired_and_revoked_refuse,
			concurrent_redeem_of_a_single_use_succeeds_once,
			concurrent_redeem_by_one_org_succeeds_once,
			a_hold_whose_draft_is_gone_is_reclaimed,
		], multi_thread: []);
	};
}

/// The [`entitle`] module's tests; the store needs `EntitleStore + CoreStore`.
#[macro_export]
macro_rules! entitle_tests {
	($h:ty) => {
		$crate::__tests!($h, entitle, [
			debit_drains_the_soonest_expiring_grant_first,
			a_retried_idem_key_debits_once,
			a_reused_idem_key_with_another_debit_is_refused,
			charge_overdraws_onto_the_last_grant_drained,
			charge_with_no_grant_goes_negative_and_a_later_grant_nets_it,
			an_overdraft_is_forgiven_when_its_grant_expires,
			concurrent_consumes_never_overdraw,
			cut_ends_the_grant_and_keeps_its_usage,
			grant_insert_is_idempotent_on_its_source_ref,
			seats_fill_to_max_then_refuse_and_a_reassign_is_already_seated,
			a_released_seat_frees_its_place,
			seats_of_account_lists_only_active_seats,
			deleting_an_org_drops_its_seats,
			a_seat_stops_counting_once_its_holder_leaves,
			seats_release_stale_walks_down_the_org_tree,
			seat_qualification_spans_active_descendants_only,
			a_seat_under_a_suspended_ancestor_does_not_qualify_and_is_kept,
			seats_release_stale_spans_orgs,
			stale_seat_does_not_revive_on_rejoin,
		], multi_thread: []);
	};
}

/// The `agent` module's tests (feature `ai`); the store needs `AgentRunStore`.
#[cfg(feature = "ai")]
#[macro_export]
macro_rules! agent_tests {
	($h:ty) => {
		$crate::__tests!($h, agent, [
			one_live_run_per_thread,
			status_stamps_start_and_finish,
			events_are_sequenced_per_run,
			sweep_interrupts_only_live_runs,
			sweep_takes_only_expired_leases,
		], multi_thread: []);
	};
}

/// The `spend` module's tests; the store needs `SpendStore`.
#[macro_export]
macro_rules! spend_tests {
	($h:ty) => {
		$crate::__tests!($h, spend, [
			usage_sums_by_subject_and_since,
			usage_grouped_buckets_by_dimension_and_utc_day,
			usage_grouped_filters_by_subject_kind_and_account,
			usage_grouped_sorts_a_null_group_first,
			budget_is_absent_until_set_and_upserts,
			budget_windows_replace_as_a_set_and_clear,
			budget_windows_sum_one_subject_since_and_report_the_oldest,
			budget_windows_sum_calendar_windows_from_their_period_start,
			usage_since_orders_one_subjects_rows,
			subject_forget_drops_budgets_and_keeps_the_spend,
		], multi_thread: []);
	};
}

/// The `search` module's tests (feature `ai`); the store needs `SearchStore`.
#[cfg(feature = "ai")]
#[macro_export]
macro_rules! search_tests {
	($h:ty) => {
		$crate::__tests!($h, search, [
			source_fresh_returns_the_newest_row_inside_the_cutoff,
			search_cache_upserts_per_full_key,
		], multi_thread: []);
	};
}

/// The [`appdb`] module's tests; the harness's `Db` needs `AppDb`.
#[macro_export]
macro_rules! appdb_tests {
	($h:ty) => {
		$crate::__tests!($h, appdb, [
			reconcile_creates_then_adds_a_column,
			a_column_type_change_is_a_hard_error,
			a_committed_block_lands_and_a_failed_one_does_not,
			a_read_inside_a_block_sees_its_own_writes,
			a_duplicate_key_is_a_conflict,
			a_nested_block_is_refused,
			index_names_do_not_collide,
			reserved_words_declare,
			a_cancelled_tx_does_not_poison_the_writer,
			a_query_over_max_rows_is_refused,
			migrate_stamps_the_version_on_a_fresh_file,
			migrate_again_at_the_same_version_is_a_no_op,
			migrate_refuses_a_version_newer_than_the_build,
			migrate_applies_modules_in_list_order,
			a_float_round_trips,
			app_migrations_apply_once,
			an_app_version_above_the_declared_fails,
			a_returning_write_through_query_needs_a_tx,
		], multi_thread: []);
	};
}

/// The `memory` module's tests (feature `ai`); the harness's `Db` needs `MemoryStore`.
#[cfg(feature = "ai")]
#[macro_export]
macro_rules! memory_tests {
	($h:ty) => {
		$crate::__tests!($h, memory, [
			spaces_and_docs_are_unique_per_owner,
			versions_are_immutable_and_append_concatenates,
			search_sees_only_current_bodies_in_scope,
			org_erase_removes_only_that_org,
			doc_and_space_delete_remove_versions_and_index,
		], multi_thread: []);
	};
}

/// The `thread` module's tests (feature `ai`); the harness's `Db` needs `ThreadStore`.
#[cfg(feature = "ai")]
#[macro_export]
macro_rules! thread_tests {
	($h:ty) => {
		$crate::__tests!($h, thread, [
			a_title_round_trips,
			threads_are_created_read_and_listed_per_org,
			append_updates_the_thread_and_keeps_order,
			compact_hides_old_messages_but_keeps_them,
			org_erase_removes_only_that_org,
		], multi_thread: []);
	};
}

// vim: ts=4
