// SPDX-License-Identifier: MPL-2.0
//! `SpendStore` conformance: the ledger's sums by subject and by time, the budget upsert and the
//! rolling and calendar windows.

use mintworks_core::prelude::Timestamp;
use mintworks_spend::{
	CalendarStarts, CalendarUnit, SpendStore, UsageDim, UsageQuery, UsageRow, Window,
};

use crate::{Harness, fresh};

fn row(at: i64, subject: Option<&str>, cost: i64) -> UsageRow {
	UsageRow {
		at: Timestamp(at),
		ref_uid: None,
		account_id: Some(7),
		org_id: None,
		subject: subject.map(str::to_owned),
		step: "draft".into(),
		kind: "llm".into(),
		provider: "p".into(),
		model: Some("m".into()),
		units_in: 10,
		units_out: 20,
		cost_micro_eur: cost,
		retry: false,
	}
}

pub async fn usage_sums_by_subject_and_since<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-sums");
	let store = h.store();
	assert_eq!(store.usage_cost_for_subject("s1").await.unwrap(), 0);
	assert_eq!(store.usage_cost_since(Timestamp(0)).await.unwrap(), 0);

	store.usage_insert(&row(100, Some("s1"), 5)).await.unwrap();
	store.usage_insert(&row(200, Some("s1"), 7)).await.unwrap();
	store.usage_insert(&row(300, Some("s2"), 11)).await.unwrap();
	store
		.usage_insert(&UsageRow { kind: "search".into(), retry: true, ..row(400, None, 13) })
		.await
		.unwrap();

	assert_eq!(store.usage_cost_for_subject("s1").await.unwrap(), 12);
	assert_eq!(store.usage_cost_for_subject("s2").await.unwrap(), 11);
	assert_eq!(store.usage_cost_since(Timestamp(200)).await.unwrap(), 31, "`since` is inclusive");
}

pub async fn usage_grouped_buckets_by_dimension_and_utc_day<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-grouped");
	let store = h.store();
	let q = |by: Vec<UsageDim>, until| UsageQuery {
		since: Timestamp(0),
		until,
		by,
		org_id: None,
		subject: None,
		kind: None,
		account_id: None,
	};
	assert!(store.usage_grouped(&q(vec![], None)).await.unwrap().is_empty());

	// 86_399 is 1970-01-01T23:59:59Z, 86_400 the next UTC day.
	store.usage_insert(&row(86_399, None, 5)).await.unwrap();
	store
		.usage_insert(&UsageRow { step: "chat".into(), ..row(86_400, None, 7) })
		.await
		.unwrap();
	store
		.usage_insert(&UsageRow { step: "chat".into(), ..row(90_000, None, 11) })
		.await
		.unwrap();

	let total = store.usage_grouped(&q(vec![], None)).await.unwrap();
	assert_eq!(total.len(), 1);
	assert_eq!(
		(total[0].calls, total[0].input, total[0].output, total[0].micro_eur),
		(3, 30, 60, 23)
	);
	assert_eq!(total[0].step, None);

	let by = store
		.usage_grouped(&q(vec![UsageDim::Step, UsageDim::Day], None))
		.await
		.unwrap();
	let keys: Vec<_> = by
		.iter()
		.map(|g| (g.step.as_deref(), g.day.as_deref(), g.calls, g.micro_eur))
		.collect();
	assert_eq!(
		keys,
		vec![
			(Some("chat"), Some("1970-01-02"), 2, 18),
			(Some("draft"), Some("1970-01-01"), 1, 5)
		]
	);
	assert_eq!(by[0].provider, None);

	let bounded = store
		.usage_grouped(&q(vec![UsageDim::Day], Some(Timestamp(86_400))))
		.await
		.unwrap();
	assert_eq!(bounded.len(), 1, "`until` is exclusive");
	assert_eq!(bounded[0].day.as_deref(), Some("1970-01-01"));

	store
		.usage_insert(&UsageRow { org_id: Some(1), ..row(100, None, 100) })
		.await
		.unwrap();
	store
		.usage_insert(&UsageRow { org_id: Some(2), ..row(100, None, 1000) })
		.await
		.unwrap();
	let org = store
		.usage_grouped(&UsageQuery { org_id: Some(1), ..q(vec![], None) })
		.await
		.unwrap();
	assert_eq!((org.len(), org[0].calls, org[0].micro_eur), (1, 1, 100), "one org's rows only");
}

pub async fn usage_grouped_filters_by_subject_kind_and_account<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-filters");
	let store = h.store();
	store.usage_insert(&row(100, Some("acc_a"), 5)).await.unwrap();
	store
		.usage_insert(&UsageRow { kind: "api".into(), ..row(200, Some("acc_a"), 7) })
		.await
		.unwrap();
	store
		.usage_insert(&UsageRow { account_id: Some(8), ..row(300, Some("platform"), 11) })
		.await
		.unwrap();
	let q = |by: Vec<UsageDim>| UsageQuery {
		since: Timestamp(0),
		until: None,
		by,
		org_id: None,
		subject: None,
		kind: None,
		account_id: None,
	};

	let payer = store
		.usage_grouped(&UsageQuery {
			since: Timestamp(150),
			subject: Some("acc_a".into()),
			..q(vec![])
		})
		.await
		.unwrap();
	assert_eq!((payer.len(), payer[0].micro_eur), (1, 7), "subject and since together");
	let api = store
		.usage_grouped(&UsageQuery { kind: Some("api".into()), ..q(vec![]) })
		.await
		.unwrap();
	assert_eq!((api[0].calls, api[0].micro_eur), (1, 7));
	let acct = store
		.usage_grouped(&UsageQuery { account_id: Some(8), ..q(vec![]) })
		.await
		.unwrap();
	assert_eq!(acct[0].micro_eur, 11);

	let by: Vec<_> = store
		.usage_grouped(&q(vec![UsageDim::Subject, UsageDim::Account]))
		.await
		.unwrap()
		.into_iter()
		.map(|g| (g.subject, g.account_id, g.micro_eur, g.step))
		.collect();
	assert_eq!(
		by,
		vec![
			(Some("acc_a".into()), Some(7), 12, None),
			(Some("platform".into()), Some(8), 11, None)
		]
	);
}

/// A `NULL` group sorts first on every engine.
pub async fn usage_grouped_sorts_a_null_group_first<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-null-first");
	let store = h.store();
	store.usage_insert(&row(100, None, 5)).await.unwrap();
	store
		.usage_insert(&UsageRow { account_id: None, ..row(200, None, 7) })
		.await
		.unwrap();
	let q = UsageQuery {
		since: Timestamp(0),
		until: None,
		by: vec![UsageDim::Account],
		org_id: None,
		subject: None,
		kind: None,
		account_id: None,
	};
	let by: Vec<_> = store
		.usage_grouped(&q)
		.await
		.unwrap()
		.into_iter()
		.map(|g| g.account_id)
		.collect();
	assert_eq!(by, [None, Some(7)]);
}

pub async fn budget_is_absent_until_set_and_upserts<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-budget");
	let store = h.store();
	assert_eq!(store.budget_get("s1").await.unwrap(), None);
	store.budget_set("s1", 50_000).await.unwrap();
	store.budget_set("s1", 500_000).await.unwrap();
	assert_eq!(store.budget_get("s1").await.unwrap(), Some(500_000));
	assert_eq!(store.budget_get("s2").await.unwrap(), None);
}

/// The calendar periods the store tests pass: the month from 400, the week from 700, the day
/// from 1 000.
const STARTS: CalendarStarts =
	CalendarStarts { day: Timestamp(1_000), week: Timestamp(700), month: Timestamp(400) };

const fn secs(s: i64) -> Window {
	Window::Secs(s)
}

/// `(window, cap)` of each of the subject's windows.
async fn caps<S: SpendStore>(store: &S, subject: &str) -> Vec<(Window, i64)> {
	let rows = store.budget_windows(subject, Timestamp(0), &STARTS).await.unwrap();
	rows.into_iter().map(|(w, cap, _, _)| (w, cap)).collect()
}

pub async fn budget_windows_replace_as_a_set_and_clear<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-windows");
	let store = h.store();
	let day = Window::Calendar(CalendarUnit::Day);
	assert!(caps(store, "s1").await.is_empty());
	store
		.budget_windows_set("s1", &[(day, 50), (secs(86_400), 900), (secs(3_600), 100)])
		.await
		.unwrap();
	store.budget_windows_set("s2", &[(secs(60), 5)]).await.unwrap();
	assert_eq!(
		caps(store, "s1").await,
		[(secs(3_600), 100), (secs(86_400), 900), (day, 50)],
		"a rolling day and a calendar day are two windows"
	);
	store.budget_windows_set("s1", &[(secs(18_000), 0)]).await.unwrap();
	assert_eq!(caps(store, "s1").await, [(secs(18_000), 0)], "replaced, not merged");
	store.budget_windows_set("s1", &[]).await.unwrap();
	assert!(caps(store, "s1").await.is_empty());
	assert_eq!(caps(store, "s2").await, [(secs(60), 5)]);
}

pub async fn budget_windows_sum_one_subject_since_and_report_the_oldest<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-usage-window");
	let store = h.store();
	store
		.budget_windows_set("s1", &[(secs(1_000), 9), (secs(100), 8), (secs(300), 7)])
		.await
		.unwrap();
	let empty = [(secs(100), 8, 0, None), (secs(300), 7, 0, None), (secs(1_000), 9, 0, None)];
	assert_eq!(store.budget_windows("s1", Timestamp(300), &STARTS).await.unwrap(), empty);

	store.usage_insert(&row(100, Some("s1"), 5)).await.unwrap();
	store.usage_insert(&row(200, Some("s1"), 7)).await.unwrap();
	store.usage_insert(&row(300, Some("s1"), 11)).await.unwrap();
	store.usage_insert(&row(250, Some("s2"), 13)).await.unwrap();
	store.usage_insert(&row(260, None, 17)).await.unwrap();

	assert_eq!(
		store.budget_windows("s1", Timestamp(300), &STARTS).await.unwrap(),
		[
			(secs(100), 8, 18, Some(Timestamp(200))),
			(secs(300), 7, 23, Some(Timestamp(100))),
			(secs(1_000), 9, 23, Some(Timestamp(100))),
		],
		"`now - window_secs` is inclusive"
	);
	let late = store.budget_windows("s1", Timestamp(1_301), &STARTS).await.unwrap();
	assert_eq!(late, empty);
}

pub async fn usage_since_orders_one_subjects_rows<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-usage-since");
	let store = h.store();
	assert!(store.usage_since("s1", Timestamp(0)).await.unwrap().is_empty());
	store.usage_insert(&row(300, Some("s1"), 11)).await.unwrap();
	store.usage_insert(&row(100, Some("s1"), 5)).await.unwrap();
	store.usage_insert(&row(200, Some("s1"), 7)).await.unwrap();
	store.usage_insert(&row(200, Some("s1"), 3)).await.unwrap();
	store.usage_insert(&row(250, Some("s2"), 13)).await.unwrap();
	store.usage_insert(&row(260, None, 17)).await.unwrap();
	assert_eq!(
		store.usage_since("s1", Timestamp(200)).await.unwrap(),
		[(Timestamp(200), 7), (Timestamp(200), 3), (Timestamp(300), 11)],
		"`since` is inclusive; a tie keeps insertion order"
	);
}

pub async fn budget_windows_sum_calendar_windows_from_their_period_start<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-calendar-window");
	let store = h.store();
	let (day, week, month) = (
		Window::Calendar(CalendarUnit::Day),
		Window::Calendar(CalendarUnit::Week),
		Window::Calendar(CalendarUnit::Month),
	);
	store
		.budget_windows_set("s1", &[(month, 30), (secs(50), 5), (day, 10), (week, 20)])
		.await
		.unwrap();
	store.usage_insert(&row(399, Some("s1"), 1)).await.unwrap();
	store.usage_insert(&row(400, Some("s1"), 2)).await.unwrap();
	store.usage_insert(&row(700, Some("s1"), 4)).await.unwrap();
	store.usage_insert(&row(1_000, Some("s1"), 8)).await.unwrap();
	store.usage_insert(&row(1_020, Some("s2"), 16)).await.unwrap();

	assert_eq!(
		store.budget_windows("s1", Timestamp(1_040), &STARTS).await.unwrap(),
		[
			(secs(50), 5, 8, Some(Timestamp(1_000))),
			(day, 10, 8, Some(Timestamp(1_000))),
			(week, 20, 12, Some(Timestamp(700))),
			(month, 30, 14, Some(Timestamp(400))),
		],
		"rolling first, then day, week, month, each summed from its own start, inclusive"
	);
}

pub async fn subject_forget_drops_budgets_and_keeps_the_spend<H: Harness>()
where
	H::Store: SpendStore,
{
	let h = fresh!(H, "spend-forget");
	let store = h.store();
	store.budget_set("s1", 50).await.unwrap();
	store.budget_set("s2", 60).await.unwrap();
	store.budget_windows_set("s1", &[(secs(3_600), 100)]).await.unwrap();
	store.usage_insert(&row(100, Some("s1"), 5)).await.unwrap();
	store.usage_insert(&row(200, Some("s2"), 7)).await.unwrap();

	store.subject_forget("s1").await.unwrap();
	assert_eq!(store.budget_get("s1").await.unwrap(), None);
	assert!(caps(store, "s1").await.is_empty());
	assert_eq!(store.usage_cost_for_subject("s1").await.unwrap(), 0);
	assert_eq!(store.usage_cost_since(Timestamp(0)).await.unwrap(), 12, "the spend stays");
	assert_eq!(store.budget_get("s2").await.unwrap(), Some(60), "another subject is untouched");
	assert_eq!(store.usage_cost_for_subject("s2").await.unwrap(), 7);
}

// vim: ts=4
