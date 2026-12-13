// SPDX-License-Identifier: MPL-2.0
//! The invoice handlers, and the opt-in route bundles this crate exposes.
//!
//! A bundle is the unit of exposure and its membership is a contract: nothing is served that
//! the application did not merge, and a later phase may not move a route between bundles
//! without a `## Revisions` entry. Most consumers mount [`org_read`] and [`org_parties`]
//! and leave [`org_invoices`] unmounted, billing through the [`Invoices`] service instead.
//!
//! **Handlers decide nothing.** Org scoping, authorization and the audit trail are all in
//! [`Invoices`], and each handler makes exactly one call into it; a body whose amounts need
//! the currency's decimals goes in whole (`Invoices::draft_body` and its siblings).
//!
//! Each bundle layers `mintworks_core::auth_mw::require_auth` itself, so a consumer mounts it
//! as-is; all it owes is the `App` request extension `AppBuilder::run` supplies.

use std::collections::HashMap;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use mintworks_core::app::App;
use mintworks_core::auth_mw::{ClientIp, RouteGate};
use mintworks_core::ctx::Ctx;
use mintworks_core::prelude::*;
use serde::{Deserialize, Serialize};

use crate::catalog;
use crate::ids::{InvoiceId, PartyId};
use crate::issue::IssuePlan;
use crate::manage::{Correction, IssueOpts, Timeline};
use crate::party;
use crate::service_api::{FullInvoice, Invoices};
use crate::store::{
	DiscountKind, Invoice, InvoiceDocument, InvoiceFilter, InvoiceKind, InvoiceLine, InvoiceStatus,
	InvoiceVatGroup, MailProblem, NavState, OrgCurrency, PartyKind, PaymentMethod, RateSource,
	SellerSeries, SeriesPatch,
};
use crate::storno::StornoCheck;
use crate::taxrule::vat_notes;
use crate::vat::VatCode;

// ---------------------------------------------------------------- pagination

/// A collection response. Every list is shaped this way, so `nextCursor` is present and null
/// on a collection the store returns whole rather than being absent.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page<T> {
	pub items: Vec<T>,
	/// Opaque; send it back as `?cursor=`. `None` when this was the last page.
	pub next_cursor: Option<String>,
	/// Rows the filter matches across every page; only the invoice list counts.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub total: Option<u64>,
}

impl<T> Page<T> {
	pub fn all(items: Vec<T>) -> Self {
		Self { items, next_cursor: None, total: None }
	}
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
	#[serde(default)]
	pub cursor: Option<String>,
	#[serde(default)]
	pub limit: Option<i64>,
	/// Comma-separated, e.g. `status=DRAFT,ISSUED`. An unknown name is `E-CORE-VALIDATION`,
	/// not a silently empty page.
	#[serde(default)]
	pub status: Option<String>,
	#[serde(default)]
	pub q: Option<String>,
	/// `issueDate`, `gross`, `dueDate` or `partner`, `-` first for descending. Set, the page is
	/// addressed by `offset` and `cursor` is refused.
	#[serde(default)]
	pub sort: Option<String>,
	#[serde(default)]
	pub offset: Option<i64>,
	/// Inclusive `YYYY-MM-DD` issue dates; either one excludes drafts.
	#[serde(default)]
	pub from: Option<String>,
	#[serde(default)]
	pub to: Option<String>,
	/// A `prt_` uid in the caller's org.
	#[serde(default)]
	pub party: Option<String>,
	/// `NORMAL` or `STORNO`.
	#[serde(default)]
	pub kind: Option<String>,
	#[serde(default)]
	pub series: Option<String>,
	#[serde(default)]
	pub currency: Option<String>,
	/// `test` or `live`.
	#[serde(default)]
	pub test: Option<String>,
	/// `true`: unpaid live invoices past their due date.
	#[serde(default)]
	pub overdue: Option<String>,
	/// `problem`: a missing or failed invoice email in the last `invoice.mail.problem_days`.
	#[serde(default)]
	pub email: Option<String>,
}

// ---------------------------------------------------------------- wire types

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BuyerView {
	pub kind: Option<PartyKind>,
	pub name: Option<String>,
	pub country: Option<String>,
	pub tax_number: Option<String>,
	pub eu_vat_id: Option<String>,
	pub group_tax_no: Option<String>,
	pub postcode: Option<String>,
	pub city: Option<String>,
	pub street: Option<String>,
}

/// One `invoice_lines` row. `vat` and `gross` are display values apportioned back out of the group
/// figure; `vatSummary` is the authoritative VAT.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineView {
	pub line_no: i64,
	pub description: String,
	pub unit: String,
	pub qty: Qty,
	pub unit_price: MoneyWire,
	pub discount_kind: Option<DiscountKind>,
	pub discount_value: Option<i64>,
	pub discount_amount: MoneyWire,
	pub discount_description: Option<String>,
	pub net: MoneyWire,
	pub vat_code: VatCode,
	pub vat_rate_bp: i64,
	pub vat: MoneyWire,
	pub gross: MoneyWire,
	pub note: Option<String>,
	pub product: bool,
	/// A catalogue line whose price is the seller's override, not the catalogue's.
	pub caller_priced: bool,
	/// A catalogue line (it has a service, coded or not); `false` is an ad-hoc line.
	pub has_service: bool,
	/// The catalogue service's code; absent on a free-text line or a service without one.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub service_code: Option<String>,
	/// The catalogue service's uid; absent on a free-text line.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub service_uid: Option<String>,
}

impl LineView {
	fn of(
		l: InvoiceLine,
		cur: &CurrencyCode,
		refs: &HashMap<i64, (String, Option<String>)>,
	) -> Self {
		let svc = l.service_id.and_then(|id| refs.get(&id));
		Self {
			service_code: svc.and_then(|(_, code)| code.clone()),
			service_uid: svc.map(|(uid, _)| uid.clone()),
			has_service: l.service_id.is_some(),
			line_no: l.line_no,
			description: l.description,
			unit: l.unit,
			qty: l.qty,
			unit_price: l.unit_price.to_wire(cur),
			discount_kind: l.discount_kind,
			discount_value: l.discount_value,
			discount_amount: l.discount_amount.to_wire(cur),
			discount_description: l.discount_description,
			net: l.net.to_wire(cur),
			vat_code: l.vat_code,
			vat_rate_bp: l.vat_rate_bp,
			vat: l.vat.to_wire(cur),
			gross: l.gross.to_wire(cur),
			note: l.note,
			product: l.product,
			caller_priced: l.caller_priced,
		}
	}
}

/// One `invoice_vat_groups` row. The `*Huf` trio is present only on a foreign-currency
/// invoice, where Áfa tv. 172. § requires the HUF VAT figure.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VatGroupView {
	pub vat_code: VatCode,
	pub vat_rate_bp: i64,
	pub net: MoneyWire,
	pub vat: MoneyWire,
	pub gross: MoneyWire,
	pub net_huf: Option<MoneyWire>,
	pub vat_huf: Option<MoneyWire>,
	pub gross_huf: Option<MoneyWire>,
}

impl VatGroupView {
	fn of(g: &InvoiceVatGroup, cur: &CurrencyCode) -> Self {
		let huf_code = CurrencyCode::huf();
		let huf = |m: Option<Money>| m.map(|m| m.to_wire(&huf_code));
		Self {
			vat_code: g.vat_code,
			vat_rate_bp: g.vat_rate_bp,
			net: g.net.to_wire(cur),
			vat: g.vat.to_wire(cur),
			gross: g.gross.to_wire(cur),
			net_huf: huf(g.net_huf),
			vat_huf: huf(g.vat_huf),
			gross_huf: huf(g.gross_huf),
		}
	}
}

/// The rendered PDF's metadata. Present once `RENDER_PDF` has run; absent on a draft and on an
/// issued invoice whose render is still queued.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentView {
	pub kind: String,
	pub sha256: String,
	pub bytes: i64,
	pub template_version: String,
	pub rendered_at: Timestamp,
}

impl DocumentView {
	fn of(d: InvoiceDocument) -> Self {
		Self {
			kind: d.kind,
			sha256: d.sha256,
			bytes: d.bytes,
			template_version: d.template_version,
			rendered_at: d.rendered_at,
		}
	}
}

/// An `invoices` row. `lines` and `vatSummary` are present on a single read and absent from a
/// listing; `hufRate` is set only when `currency` is not HUF.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvoiceView {
	pub uid: InvoiceId,
	/// The draft's idempotency key: the caller's, or one the framework mints (`correct:`,
	/// `plans:`, `sub:`); `null` when none. The minted keys' format is informative, not a
	/// stable contract.
	pub request_id: Option<String>,
	/// Caller-owned reference to what made the draft; the framework never reads it.
	pub source_ref: Option<String>,
	pub number: Option<String>,
	pub kind: InvoiceKind,
	pub status: InvoiceStatus,
	pub billing_party_uid: Option<PartyId>,
	/// Set on a `STORNO` (what it cancels) and on a `STORNOED` invoice (what cancelled it)
	/// respectively — `notes` carries only the free-text reason, so without these nothing pairs
	/// the two documents. `null` rather than absent on every other invoice, which is how every
	/// other optional field of this view behaves.
	pub original_invoice_uid: Option<InvoiceId>,
	pub storno_invoice_uid: Option<InvoiceId>,
	pub series_code: Option<String>,
	pub test_mode: bool,
	pub doc_lang: Option<String>,
	pub issued_at: Option<Timestamp>,
	pub fulfilment_date: Option<String>,
	pub due_date: Option<String>,
	pub period_start: Option<String>,
	pub period_end: Option<String>,
	pub payment_method: PaymentMethod,
	pub currency: CurrencyCode,
	pub huf_rate: Option<String>,
	pub rate_date: Option<String>,
	pub rate_source: Option<RateSource>,
	pub net: MoneyWire,
	pub vat: MoneyWire,
	pub gross: MoneyWire,
	pub paid_amount: MoneyWire,
	pub paid_at: Option<Timestamp>,
	/// Every applicable Áfa tv. 169. § note key, in the order `issue::prepare` froze them.
	/// A list because a mixed exempt invoice owes a reference per exempt supply — the PDF
	/// prints exactly this.
	pub vat_notes: Vec<String>,
	pub notes: Option<String>,
	/// Exempt from the `invoice.draft_ttl_days` sweep while `DRAFT`.
	pub keep_draft: bool,
	/// Public-link downloads; see [`Invoice::downloaded_at`].
	pub downloaded_at: Option<Timestamp>,
	pub last_downloaded_at: Option<Timestamp>,
	pub download_count: i64,
	/// The invoice-level discount as asked for. The resolved figure is apportioned into each
	/// line's `discountAmount`.
	pub discount_kind: Option<DiscountKind>,
	/// Basis points, on `PERCENT` only.
	pub discount_value: Option<i64>,
	/// On `AMOUNT` only: an amount crosses the wire as a string, never as bare minor units.
	pub discount_fixed: Option<MoneyWire>,
	pub buyer: Option<BuyerView>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub lines: Option<Vec<LineView>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub vat_summary: Option<Vec<VatGroupView>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub document: Option<DocumentView>,
	/// On a listing only: a `NavState` tag, absent where NAV has no part.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub nav_state: Option<&'static str>,
	/// On a listing filtered by `email=problem` only: `{status, at}` of the newest matching row.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub mail_problem: Option<MailProblem>,
	/// On a single read only: `{ok, reason}`, `reason` a storno block code or null.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub can_storno: Option<StornoCheck>,
	pub created_at: Timestamp,
	pub updated_at: Timestamp,
}

impl InvoiceView {
	/// Public because a consumer that mounts none of these bundles still serves this shape:
	/// [`Invoices::hydrate`] plus this is the whole of `GET /api/invoices/{uid}`'s body.
	pub fn of(full: FullInvoice) -> Self {
		let FullInvoice {
			invoice: i,
			party_uid,
			original_invoice_uid,
			storno_invoice_uid,
			lines,
			groups,
			document,
			nav_state,
			mail_problem,
			service_refs,
			can_storno,
		} = full;
		let cur = i.currency.clone();
		let money = |m: Money| m.to_wire(&cur);
		// The snapshot is written at ISSUE; a draft has no buyer to show yet.
		let buyer = i.buyer_name.is_some().then(|| BuyerView {
			kind: i.buyer_kind,
			name: i.buyer_name.clone(),
			country: i.buyer_country.clone(),
			tax_number: i.buyer_tax_number.clone(),
			eu_vat_id: i.buyer_eu_vat_id.clone(),
			group_tax_no: i.buyer_group_tax_no.clone(),
			postcode: i.buyer_postcode.clone(),
			city: i.buyer_city.clone(),
			street: i.buyer_street.clone(),
		});
		Self {
			uid: i.uid,
			request_id: i.request_id,
			source_ref: i.source_ref,
			number: i.number,
			kind: i.kind,
			status: i.status,
			billing_party_uid: party_uid,
			original_invoice_uid,
			storno_invoice_uid,
			series_code: i.series_code,
			test_mode: i.test_mode,
			doc_lang: i.doc_lang,
			issued_at: i.issued_at,
			fulfilment_date: i.fulfilment_date,
			due_date: i.due_date,
			period_start: i.period_start,
			period_end: i.period_end,
			payment_method: i.payment_method,
			// A rate is scaled 1e6 and is not money.
			huf_rate: i.huf_rate_e6.map(|r| format_scaled(r, 6)),
			rate_date: i.rate_date,
			rate_source: i.rate_source,
			net: money(i.net),
			vat: money(i.vat),
			gross: money(i.gross),
			paid_amount: money(i.paid_amount),
			paid_at: i.paid_at,
			vat_notes: vat_notes(i.vat_note.as_deref()).into_iter().map(str::to_owned).collect(),
			notes: i.notes,
			keep_draft: i.keep_draft,
			downloaded_at: i.downloaded_at,
			last_downloaded_at: i.last_downloaded_at,
			download_count: i.download_count,
			discount_kind: i.discount_kind,
			discount_value: i
				.discount_value
				.filter(|_| i.discount_kind == Some(DiscountKind::Percent)),
			discount_fixed: i
				.discount_value
				.filter(|_| i.discount_kind == Some(DiscountKind::Amount))
				.map(|v| money(Money(v))),
			buyer,
			lines: lines.map(|ls| {
				let mut views: Vec<LineView> =
					ls.into_iter().map(|l| LineView::of(l, &cur, &service_refs)).collect();
				// `draft.rs` stores each draft line's *product* code so a buyer change can
				// re-derive the verdict — but `vatCode` is the join key to `vatSummary`.
				// `Verdict::Override` collapses every line onto one code, which is exactly the
				// one-group case; `Verdict::Product` with one group means every line already
				// carries it, so the assignment is a no-op there.
				if let Some([only]) = groups.as_deref() {
					for v in &mut views {
						v.vat_code = only.vat_code;
					}
				}
				views
			}),
			vat_summary: groups.map(|gs| gs.iter().map(|g| VatGroupView::of(g, &cur)).collect()),
			document: document.map(DocumentView::of),
			nav_state: nav_state.map(NavState::as_str),
			mail_problem,
			can_storno,
			currency: cur,
			created_at: i.created_at,
			updated_at: i.updated_at,
		}
	}
}

/// One line of a draft.
///
/// A catalogue line names its service by `serviceCode` (the identity `sync_services` upserts
/// on) or by `serviceUid` (which a service without a code still has), never both.
/// Mirrored by `LineBody` in `js/client/src/types.ts`; change both together.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineBody {
	#[serde(default)]
	pub service_code: Option<String>,
	#[serde(default)]
	pub service_uid: Option<String>,
	#[serde(default)]
	pub description: Option<String>,
	#[serde(default)]
	pub unit: Option<String>,
	pub qty: Qty,
	#[serde(default)]
	pub unit_price: Option<MoneyWire>,
	#[serde(default)]
	pub vat_code: Option<VatCode>,
	#[serde(default)]
	pub discount_kind: Option<DiscountKind>,
	#[serde(default)]
	pub discount_value: Option<i64>,
	#[serde(default)]
	pub discount_description: Option<String>,
	#[serde(default)]
	pub note: Option<String>,
	/// Ad-hoc only; `draft::resolve` refuses it on a catalogue line.
	#[serde(default)]
	pub product: Option<bool>,
}

/// Mirrored by `NewDraftBody` in `js/client/src/types.ts`; change both together.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewDraftBody {
	#[serde(default)]
	pub request_id: Option<String>,
	/// Opaque, caller-owned: stored as is and returned on reads.
	#[serde(default)]
	pub source_ref: Option<String>,
	#[serde(default)]
	pub billing_party_uid: Option<String>,
	#[serde(default)]
	pub currency: Option<CurrencyCode>,
	#[serde(default)]
	pub payment_method: Option<PaymentMethod>,
	#[serde(default)]
	pub fulfilment_date: Option<String>,
	#[serde(default)]
	pub due_date: Option<String>,
	#[serde(default)]
	pub period_start: Option<String>,
	#[serde(default)]
	pub period_end: Option<String>,
	#[serde(default)]
	pub notes: Option<String>,
	#[serde(default)]
	pub discount_kind: Option<DiscountKind>,
	#[serde(default)]
	pub discount_value: Option<i64>,
	#[serde(default)]
	pub lines: Vec<LineBody>,
	/// One of `GET /api/seller/series`; absent takes the default series.
	#[serde(default)]
	pub series_code: Option<String>,
	/// `hu`, `en` or `hu-en`; absent takes the billing party's.
	#[serde(default)]
	pub doc_lang: Option<String>,
	/// Exempts the draft from the `invoice.draft_ttl_days` sweep.
	#[serde(default)]
	pub keep_draft: bool,
}

/// Three-state on the nullable columns; `billingPartyUid` and `currency` are resolved
/// into the internal `billing_party_id` and `rate_e6` by [`Invoices::patch_by_uid`].
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvoicePatchBody {
	#[serde(default)]
	pub billing_party_uid: Option<String>,
	#[serde(default)]
	pub currency: Option<CurrencyCode>,
	#[serde(default)]
	pub payment_method: Option<PaymentMethod>,
	#[serde(default)]
	pub fulfilment_date: Patch<String>,
	#[serde(default)]
	pub due_date: Patch<String>,
	#[serde(default)]
	pub period_start: Patch<String>,
	#[serde(default)]
	pub period_end: Patch<String>,
	#[serde(default)]
	pub notes: Patch<String>,
	/// `null` returns the draft to the seller's default series.
	#[serde(default)]
	pub series_code: Patch<String>,
	/// `null` returns to the billing party's language (resolved again at issue). Lines already on
	/// the draft keep the catalogue names they were resolved with.
	#[serde(default)]
	pub doc_lang: Patch<String>,
	/// Draft-only, like every field but `notes`.
	#[serde(default)]
	pub keep_draft: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinePatchBody {
	#[serde(default)]
	pub description: Option<String>,
	#[serde(default)]
	pub qty: Option<Qty>,
	#[serde(default)]
	pub unit_price: Patch<MoneyWire>,
	#[serde(default)]
	pub vat_code: Option<VatCode>,
	#[serde(default)]
	pub discount_kind: Patch<DiscountKind>,
	#[serde(default)]
	pub discount_value: Patch<i64>,
	#[serde(default)]
	pub discount_description: Patch<String>,
	#[serde(default)]
	pub note: Patch<String>,
	#[serde(default)]
	pub product: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct StornoBody {
	#[serde(default)]
	pub reason: Option<String>,
	/// `false` cancels without mailing the storno; absent follows `invoice.mail.auto`.
	#[serde(default)]
	pub send: Option<bool>,
}

/// The optional `POST /api/invoices/{uid}/issue` body.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueBody {
	/// `false` issues without mailing the invoice (or, later, its storno); absent follows
	/// `invoice.mail.auto`.
	#[serde(default)]
	pub send: Option<bool>,
	/// `YYYY-MM-DD` the client showed; a different planned date is 409 `E-INV-DATES-CHANGED`.
	#[serde(default)]
	pub expected_fulfilment_date: Option<String>,
	#[serde(default)]
	pub expected_due_date: Option<String>,
}

/// `POST /api/invoices/{uid}/correct`
#[derive(Debug, Deserialize)]
pub struct CorrectBody {
	#[serde(default)]
	pub reason: String,
}

/// `POST /api/payments/manual` — `amount` absent pays the outstanding rest.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualPaymentBody {
	pub invoice_uid: InvoiceId,
	#[serde(default)]
	pub amount: Option<MoneyWire>,
	/// `YYYY-MM-DD`
	pub paid_on: String,
	/// Idempotency key: a retry under it answers with the payment already made.
	#[serde(default)]
	pub request_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OptoutBody {
	pub on: bool,
}

// ---------------------------------------------------------------- handlers

/// The [`ListQuery`] as a filter, and its clamped limit. `party`/`email` are passed apart: the
/// operator list over every org takes neither.
fn invoice_filter(
	q: &ListQuery,
	party: Option<&str>,
	email: Option<&str>,
) -> ClResult<(InvoiceFilter, i64)> {
	let filter = InvoiceFilter::parse(q.status.as_deref(), q.q.as_deref())?
		.narrow(q.sort.as_deref(), q.offset, q.from.as_deref(), q.to.as_deref(), party)?
		.refine(
			q.kind.as_deref(),
			q.series.as_deref(),
			q.currency.as_deref(),
			q.test.as_deref(),
			q.overdue.as_deref(),
			email,
		)?;
	Ok((filter, q.limit.unwrap_or(50).clamp(1, crate::service_api::MAX_PAGE_LIMIT)))
}

/// `GET /api/invoices`
pub async fn list(
	State(app): State<App>,
	ctx: Ctx,
	Query(q): Query<ListQuery>,
) -> ClResult<Json<Page<InvoiceView>>> {
	let (filter, limit) = invoice_filter(&q, q.party.as_deref(), q.email.as_deref())?;
	let (rows, total, next_cursor) = Invoices::from_app(&app)?
		.list_page(&ctx, &filter, q.cursor.as_deref(), limit)
		.await?;
	Ok(Json(Page {
		items: rows.into_iter().map(InvoiceView::of).collect(),
		next_cursor,
		total: Some(total),
	}))
}

#[derive(Debug, Deserialize)]
pub struct TaxLimitsQuery {
	pub year: Option<i32>,
}

/// `GET /api/invoices/tax-limits?year=`
pub async fn tax_limits(
	State(app): State<App>,
	ctx: Ctx,
	Query(q): Query<TaxLimitsQuery>,
) -> ClResult<Json<serde_json::Value>> {
	Ok(Json(Invoices::from_app(&app)?.tax_limits(&ctx, q.year).await?))
}

/// `GET /api/invoices/{uid}`
pub async fn get_invoice(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<InvoiceView>> {
	Ok(Json(InvoiceView::of(Invoices::from_app(&app)?.full(&ctx, &uid).await?)))
}

/// `GET /api/invoices/{uid}/pdf` — the stored evidence, streamed from the content-addressed
/// path its sha256 puts it at. Immutable once issued, hence the year-long cache directive.
pub async fn pdf(State(app): State<App>, ctx: Ctx, Path(uid): Path<String>) -> ClResult<Response> {
	let found = Invoices::from_app(&app)?.download(&ctx, &uid).await?;
	Ok(pdf_response(found, "private, max-age=31536000, immutable"))
}

/// `GET /api/public/invoices/{code}/pdf` — the link an invoice email carries
/// ([`crate::download`]). Same bytes as [`pdf`]; every hit is audited with its IP. `no-store`,
/// or a browser keeps serving the file after the link is revoked and no hit reaches the audit.
pub async fn public_pdf(
	State(app): State<App>,
	ip: Option<axum::Extension<ClientIp>>,
	method: axum::http::Method,
	Path(code): Path<String>,
) -> ClResult<Response> {
	let mut ctx = Ctx::public("invoice-download");
	if let Some(axum::Extension(ClientIp(ip))) = ip {
		ctx = ctx.with_ip(ip);
	}
	let found = Invoices::from_app(&app)?
		.download_by_link(&ctx, &code, method != axum::http::Method::HEAD)
		.await?;
	Ok(pdf_response(found, "private, no-store"))
}

fn pdf_response(
	(invoice, doc, bytes): (Invoice, InvoiceDocument, Vec<u8>),
	cache: &'static str,
) -> Response {
	let name =
		crate::store::pdf_filename(invoice.number.as_deref(), invoice.uid.as_str(), &doc.sha256);
	(
		[
			(header::CONTENT_TYPE, "application/pdf".to_owned()),
			(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
			(header::ETAG, format!("\"{}\"", doc.sha256)),
			(header::CACHE_CONTROL, cache.to_owned()),
		],
		bytes,
	)
		.into_response()
}

/// `POST /api/invoices`
pub async fn create(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<NewDraftBody>,
) -> ClResult<(StatusCode, Json<InvoiceView>)> {
	let full = Invoices::from_app(&app)?.draft_body(&ctx, body).await?;
	Ok((StatusCode::CREATED, Json(InvoiceView::of(full))))
}

/// `PATCH /api/invoices/{uid}`
pub async fn patch_invoice(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	Json(body): Json<InvoicePatchBody>,
) -> ClResult<Json<InvoiceView>> {
	Ok(Json(InvoiceView::of(Invoices::from_app(&app)?.patch_body(&ctx, &uid, body).await?)))
}

/// `POST /api/invoices/preview` body: a stored draft by uid, or a whole draft body that is
/// never persisted. `Uid` first: every `NewDraftBody` field defaults, so `{"uid": ..}` would
/// otherwise parse as an empty draft.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum PreviewBody {
	Uid { uid: String },
	Draft(Box<NewDraftBody>),
}

/// `POST /api/invoices/preview` — what issuing would print now, watermarked `preview`,
/// rendered synchronously and stored nowhere. Never cached.
pub async fn preview(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<PreviewBody>,
) -> ClResult<Response> {
	let pdf = Invoices::from_app(&app)?.preview_body(&ctx, body).await?;
	Ok((
		[
			(header::CONTENT_TYPE, "application/pdf"),
			(header::CONTENT_DISPOSITION, "inline; filename=\"preview.pdf\""),
			(header::CACHE_CONTROL, "no-store"),
		],
		pdf,
	)
		.into_response())
}

/// `GET /api/invoices/{uid}/plan` — what issuing now would produce; the number is expected,
/// not reserved.
pub async fn issue_plan(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<IssuePlan>> {
	Ok(Json(Invoices::from_app(&app)?.issue_plan(&ctx, &uid).await?))
}

/// `GET /api/seller/series`
pub async fn list_series(State(app): State<App>, ctx: Ctx) -> ClResult<Json<Page<SellerSeries>>> {
	Ok(Json(Page::all(Invoices::from_app(&app)?.list_series(&ctx).await?)))
}

/// `GET /api/seller/currencies` — the seller org's conversion opt-ins.
pub async fn list_org_currencies(
	State(app): State<App>,
	ctx: Ctx,
) -> ClResult<Json<Page<OrgCurrency>>> {
	Ok(Json(Page::all(Invoices::from_app(&app)?.org_currencies(&ctx).await?)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgCurrencyBody {
	pub convert: bool,
	#[serde(default)]
	pub fee_bp: Option<i64>,
}

/// `PUT /api/seller/currencies/{code}` — `{convert, feeBp?}`; `feeBp` absent = the currency's own.
pub async fn set_org_currency(
	State(app): State<App>,
	ctx: Ctx,
	Path(code): Path<String>,
	Json(body): Json<OrgCurrencyBody>,
) -> ClResult<Json<OrgCurrency>> {
	Ok(Json(
		Invoices::from_app(&app)?
			.set_org_currency(&ctx, &code, body.convert, body.fee_bp)
			.await?,
	))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSeriesBody {
	pub code: String,
	#[serde(default)]
	pub logo_blob: Patch<String>,
	#[serde(default)]
	pub is_default: Option<bool>,
}

/// `POST /api/seller/series` — `{code, logoBlob?, isDefault?}`
pub async fn create_series(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<NewSeriesBody>,
) -> ClResult<(StatusCode, Json<SellerSeries>)> {
	let patch = SeriesPatch { logo_blob: body.logo_blob, is_default: body.is_default };
	let series = Invoices::from_app(&app)?.create_series(&ctx, &body.code, &patch).await?;
	Ok((StatusCode::CREATED, Json(series)))
}

/// `PATCH /api/seller/series/{code}` — `{logoBlob?, isDefault?}`
pub async fn update_series(
	State(app): State<App>,
	ctx: Ctx,
	Path(code): Path<String>,
	Json(patch): Json<SeriesPatch>,
) -> ClResult<Json<SellerSeries>> {
	Ok(Json(Invoices::from_app(&app)?.update_series(&ctx, &code, &patch).await?))
}

/// `DELETE /api/seller/series/{code}` — refused for the default and for a series in use.
pub async fn delete_series(
	State(app): State<App>,
	ctx: Ctx,
	Path(code): Path<String>,
) -> ClResult<StatusCode> {
	Invoices::from_app(&app)?.delete_series(&ctx, &code).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/invoices/{uid}` — drafts only; an issued invoice is `E-INV-NOT-DRAFT`.
pub async fn delete_invoice(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<StatusCode> {
	Invoices::from_app(&app)?.delete_draft(&ctx, &uid).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/invoices/{uid}/lines`
pub async fn add_line(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	Json(body): Json<LineBody>,
) -> ClResult<Json<InvoiceView>> {
	Ok(Json(InvoiceView::of(Invoices::from_app(&app)?.add_line_body(&ctx, &uid, body).await?)))
}

/// `PATCH /api/invoices/{uid}/lines/{lineNo}`
pub async fn edit_line(
	State(app): State<App>,
	ctx: Ctx,
	Path((uid, line_no)): Path<(String, u32)>,
	Json(body): Json<LinePatchBody>,
) -> ClResult<Json<InvoiceView>> {
	let full = Invoices::from_app(&app)?.edit_line_body(&ctx, &uid, line_no, body).await?;
	Ok(Json(InvoiceView::of(full)))
}

/// `DELETE /api/invoices/{uid}/lines/{lineNo}` — what follows is renumbered, because
/// `line_no` is NAV's `lineNumber` and NAV requires 1..n contiguous.
pub async fn remove_line(
	State(app): State<App>,
	ctx: Ctx,
	Path((uid, line_no)): Path<(String, u32)>,
) -> ClResult<Json<InvoiceView>> {
	let full = Invoices::from_app(&app)?.remove_line_full(&ctx, &uid, line_no).await?;
	Ok(Json(InvoiceView::of(full)))
}

/// `POST /api/invoices/{uid}/issue`
///
/// `202`, because issuing enqueues the PDF render and the NAV report. Idempotent: an invoice
/// already ISSUED comes back unchanged, still as `202`.
pub async fn issue(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	body: Option<Json<IssueBody>>,
) -> ClResult<(StatusCode, Json<InvoiceView>)> {
	let body = body.map(|Json(b)| b).unwrap_or_default();
	let opts = IssueOpts {
		send: body.send,
		expected_fulfilment: body.expected_fulfilment_date,
		expected_due: body.expected_due_date,
	};
	let full = Invoices::from_app(&app)?.issue_full(&ctx, &uid, &opts).await?;
	Ok((StatusCode::ACCEPTED, Json(InvoiceView::of(full))))
}

/// `POST /api/invoices/{uid}/storno` — **step-up**, enforced by `Invoices::storno`. Returns the STORNO counter-invoice, not
/// the cancelled one. The body is optional, so `POST` with no body is a storno with no reason.
pub async fn storno(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	body: Option<Json<StornoBody>>,
) -> ClResult<(StatusCode, Json<InvoiceView>)> {
	let body = body.map(|Json(b)| b).unwrap_or_default();
	let reason = body.reason.unwrap_or_default();
	let full = Invoices::from_app(&app)?.storno_full(&ctx, &uid, &reason, body.send).await?;
	Ok((StatusCode::CREATED, Json(InvoiceView::of(full))))
}

// ---------------------------------------------------------------- bundles

/// An invoice in the operator's cross-org list, with the org it was billed to.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OperatorInvoiceView {
	#[serde(flatten)]
	pub invoice: InvoiceView,
	pub buyer_org: Option<crate::store::Buyer>,
	/// The NAV filing, on the detail read only; absent in test mode, before issue, or unfiled.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub nav_filing: Option<crate::FilingSummary>,
}

impl OperatorInvoiceView {
	fn of(o: crate::service_api::OperatorInvoice) -> Self {
		Self { invoice: InvoiceView::of(o.full), buyer_org: o.buyer_org, nav_filing: o.nav_filing }
	}
}

/// `GET /api/admin/invoices`: [`list`] over every org. The org-only filters (`party`, `email`)
/// are not taken.
async fn operator_list(
	State(app): State<App>,
	ctx: Ctx,
	Query(q): Query<ListQuery>,
) -> ClResult<Json<Page<OperatorInvoiceView>>> {
	let (filter, limit) = invoice_filter(&q, None, None)?;
	let (rows, total, next_cursor) = Invoices::from_app(&app)?
		.operator_list_page(&ctx, &filter, q.cursor.as_deref(), limit)
		.await?;
	let items = rows.into_iter().map(OperatorInvoiceView::of).collect();
	Ok(Json(Page { items, next_cursor, total: Some(total) }))
}

/// `GET /api/admin/invoices/{uid}`: any org's invoice, without lines.
async fn operator_get(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<OperatorInvoiceView>> {
	Ok(Json(OperatorInvoiceView::of(Invoices::from_app(&app)?.operator_detail(&ctx, &uid).await?)))
}

/// `GET /api/admin/invoices/{uid}/pdf`
async fn operator_pdf(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Response> {
	let found = Invoices::from_app(&app)?.operator_download(&ctx, &uid).await?;
	Ok(pdf_response(found, "private, max-age=31536000, immutable"))
}

/// The operator's seller-side view of every org's invoices: a plans checkout bills the buyer's
/// own org, so the seller's org lists none of them. `require_operator` is in each service call.
pub fn operator(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/admin/invoices", get(operator_list))
		.route("/api/admin/invoices/{uid}", get(operator_get))
		.route("/api/admin/invoices/{uid}/pdf", get(operator_pdf))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// The nine reads an org member may make: reference data, its own billing parties, and its
/// own invoices including the stored PDF. Mounting this alone gives a consumer a read-only
/// billing view with no way to create or issue anything.
///
/// Authenticated by its own `mintworks_core::auth_mw::require_auth` layer, and rate-limited inside
/// it by `mintworks_core::ratelimit::AUTHENTICATED`. Consent-gated by the `gate` it is handed —
/// `mintworks_auth::routes::consent_gate()`, or `RouteGate::none()` for a deployment that publishes
/// no legal documents. It is an argument rather than a wrap at the composition root because a
/// forgotten wrap let an account owing a new ToS issue a numbered legal invoice.
///
/// `/api/seller` and the two `/api/services` reads resolve through the acting org's seller, so
/// they are org-scoped like the rest of the bundle; only `/api/currencies` is deployment-wide.
pub fn org_read(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/currencies", get(catalog::currencies))
		.route("/api/seller", get(catalog::seller))
		.route("/api/services", get(catalog::list))
		.route("/api/services/{uid}", get(catalog::get))
		.route("/api/billing-parties", get(party::list))
		.route("/api/billing-parties/{uid}", get(party::get))
		.route("/api/invoices", get(list))
		.route("/api/invoices/{uid}", get(get_invoice))
		.route("/api/invoices/{uid}/pdf", get(pdf))
		.route("/api/invoices/{uid}/plan", get(issue_plan))
		// A synchronous typst render per call, so its own budget well under `authenticated`'s.
		.route(
			"/api/invoices/preview",
			post(preview).layer(axum::middleware::from_fn_with_state(
				"invoice.preview",
				mintworks_core::ratelimit::scoped_account_mw,
			)),
		)
		.route("/api/seller/series", get(list_series))
		.route("/api/seller/currencies", get(list_org_currencies))
		.route("/api/invoices/tax-limits", get(tax_limits))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// The invoice-PDF link ([`public_pdf`]). Unauthenticated by design: the ref code is the
/// credential, and it is IP-rate-limited.
pub fn public() -> Router<App> {
	Router::new().route(
		"/api/public/invoices/{code}/pdf",
		get(public_pdf).layer(axum::middleware::from_fn_with_state(
			"invoice.download",
			mintworks_core::ratelimit::scoped_ip_mw,
		)),
	)
}

/// Writing the org's own billing parties. Separate from [`org_read`] because a consumer
/// that manages parties from its own admin screens serves the reads and not these.
///
/// Authenticated, and consent-gated by the `gate` it is handed — `mintworks_auth::routes::consent_gate()`,
/// or `RouteGate::none()` for a deployment that publishes no legal documents. It is an argument
/// rather than a wrap at the composition root because a forgotten wrap let an account owing a
/// new ToS issue a numbered legal invoice, and nothing at boot noticed.
///
/// Every call charges the account-keyed `mintworks_core::ratelimit::AUTHENTICATED` tier; no route
/// here carries a named limit of its own.
pub fn org_parties(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/billing-parties", post(party::create))
		.route("/api/billing-parties/bulk", post(bulk_parties))
		.route("/api/billing-parties/{uid}", patch(party::patch).delete(party::delete))
		.route("/api/invoices/lookup/vies/{euVatId}", get(vies))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// `GET /api/invoices/lookup/vies/{euVatId}` — `{name, address}` (each a string or null; `address` is VIES's free
/// text) for a valid id, `204` for an invalid, malformed or unanswered one: a partner form's
/// prefill is best-effort. Any member; a caller with no org gets the error.
async fn vies(State(app): State<App>, ctx: Ctx, Path(id): Path<String>) -> ClResult<Response> {
	Ok(match Invoices::from_app(&app)?.vies_prefill(&ctx, &id).await? {
		Some(v) => {
			Json(serde_json::json!({ "name": v.name, "address": v.address })).into_response()
		}
		None => StatusCode::NO_CONTENT.into_response(),
	})
}

/// `POST /api/billing-parties/bulk` — see [`crate::bulk`]. Admin; no timeout of its own.
async fn bulk_parties(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<serde_json::Value>,
) -> ClResult<Json<serde_json::Value>> {
	Invoices::from_app(&app)?.bulk_parties(&ctx, &body).await.map(Json)
}

/// `POST /api/services/bulk` — see [`crate::bulk`]. Admin; no timeout of its own.
async fn bulk_services(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<serde_json::Value>,
) -> ClResult<Json<serde_json::Value>> {
	Invoices::from_app(&app)?.bulk_services(&ctx, &body).await.map(Json)
}

/// The seven routes that create, edit and issue invoices over HTTP. Storno is in
/// [`org_manage`].
///
/// Most consumers leave this unmounted: the framework originates invoices itself through
/// [`Invoices::issue_now`], and a customer-facing HTTP surface that can issue a numbered legal
/// document is rarely what an application wants.
///
/// Authenticated, and consent-gated by the `gate` it is handed — `mintworks_auth::routes::consent_gate()`,
/// or `RouteGate::none()` for a deployment that publishes no legal documents. It is an argument
/// rather than a wrap at the composition root because a forgotten wrap let an account owing a
/// new ToS issue a numbered legal invoice, and nothing at boot noticed.
///
/// Every call charges the account-keyed `mintworks_core::ratelimit::AUTHENTICATED` tier. No route
/// here carries a named limit of its own — in particular not `issue`, which the framework also
/// originates from Rust where no layer runs.
pub fn org_invoices(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/invoices", post(create))
		.route("/api/invoices/{uid}", patch(patch_invoice).delete(delete_invoice))
		.route("/api/invoices/{uid}/lines", post(add_line))
		.route("/api/invoices/{uid}/lines/{lineNo}", patch(edit_line).delete(remove_line))
		.route("/api/invoices/{uid}/issue", post(issue))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// `POST /api/invoices/{uid}/send` — emails an issued invoice or storno again.
pub async fn send_mail(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<crate::mail::MailSent>> {
	Ok(Json(Invoices::from_app(&app)?.mail_resend(&ctx, &uid).await?))
}

/// `PUT /api/invoices/{uid}/mail-optout` — `{on}`: with it set, neither the invoice nor its
/// storno is mailed automatically.
pub async fn put_mail_optout(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	Json(body): Json<OptoutBody>,
) -> ClResult<StatusCode> {
	Invoices::from_app(&app)?.set_mail_optout(&ctx, &uid, body.on).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/invoices/{uid}/mails` — the invoice's mail rows, newest first.
pub async fn list_mails(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<Vec<crate::mail::MailView>>> {
	let rows = Invoices::from_app(&app)?.mails(&ctx, &uid).await?;
	Ok(Json(rows.iter().map(crate::mail::MailView::of).collect()))
}

/// `GET /api/invoices/mail/intro`
pub async fn get_mail_intro(State(app): State<App>, ctx: Ctx) -> ClResult<Json<serde_json::Value>> {
	Ok(Json(Invoices::from_app(&app)?.mail_intro(&ctx).await?))
}

/// `PUT /api/invoices/mail/intro` — the full `{invoice:{hu,en}, storno:{hu,en}}`.
pub async fn put_mail_intro(
	State(app): State<App>,
	ctx: Ctx,
	Json(body): Json<serde_json::Value>,
) -> ClResult<StatusCode> {
	Invoices::from_app(&app)?.set_mail_intro(&ctx, &body).await?;
	Ok(StatusCode::NO_CONTENT)
}

/// Invoice email: resend, the opt-out, the mail rows, and the org's intro text. The guards are in
/// [`Invoices`]: Seller Admin to send, Org Admin to change the intro, any member to read.
/// Gated, rate-limited and authenticated like [`org_invoices`].
pub fn org_mail(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/invoices/{uid}/send", post(send_mail))
		.route("/api/invoices/{uid}/mails", get(list_mails))
		.route("/api/invoices/{uid}/mail-optout", put(put_mail_optout))
		.route("/api/invoices/mail/intro", get(get_mail_intro).put(put_mail_intro))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// `POST /api/invoices/{uid}/correct` — Javítás: storno plus a prefilled replacement draft.
/// **Step-up** and the storno gate, both in [`Invoices::correct`]. `201`.
pub async fn correct(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
	Json(body): Json<CorrectBody>,
) -> ClResult<(StatusCode, Json<Correction>)> {
	let done = Invoices::from_app(&app)?.correct(&ctx, &uid, &body.reason).await?;
	Ok((StatusCode::CREATED, Json(done)))
}

/// `GET /api/invoices/{uid}/timeline`
pub async fn timeline(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Json<Timeline>> {
	Ok(Json(Invoices::from_app(&app)?.timeline(&ctx, &uid).await?))
}

/// `GET /api/invoices/counts` — the acting org's seller's "needs attention" counts.
pub async fn counts(
	State(app): State<App>,
	ctx: Ctx,
) -> ClResult<Json<crate::store::InvoiceCounts>> {
	Ok(Json(Invoices::from_app(&app)?.counts(&ctx).await?))
}

/// Managing issued invoices: storno (refused until NAV confirmed it), Javítás, the timeline and the org's counts. The guards are in [`Invoices`]: Seller Admin to change,
/// any member to read. Gated, rate-limited and authenticated like [`org_invoices`]. Axum ranks
/// the fixed `counts` segment above `{uid}`, as with `/api/invoices/preview`.
pub fn org_manage(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/invoices/{uid}/storno", post(storno))
		.route("/api/invoices/{uid}/correct", post(correct))
		.route("/api/invoices/{uid}/timeline", get(timeline))
		.route("/api/invoices/counts", get(counts))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// Service master data — the catalogue of the acting org's seller. The guard is `Admin` on that
/// seller's org, and it is in [`Invoices`], not here.
///
/// Authenticated, and consent-gated by the `gate` it is handed — `mintworks_auth::routes::consent_gate()`,
/// or `RouteGate::none()` for a deployment that publishes no legal documents. It is an argument
/// rather than a wrap at the composition root because a forgotten wrap let an account owing a
/// new ToS issue a numbered legal invoice, and nothing at boot noticed.
///
/// Every call charges the account-keyed `mintworks_core::ratelimit::AUTHENTICATED` tier; no route
/// here carries a named limit of its own.
pub fn org_services(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/services", post(catalog::create))
		.route("/api/services/bulk", post(bulk_services))
		.route("/api/services/{uid}", patch(catalog::patch).delete(catalog::deactivate))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// The acting org's own seller: mint it (`POST`, Admin on a SHARED org) and publish an edit
/// (`PUT`). Gated, rate-limited and authenticated like [`org_services`]. The logo upload is
/// Admin on the acting org; its `GET` is any member of the blob's org.
pub fn org_seller(gate: &RouteGate) -> Router<App> {
	let bundle = Router::new()
		.route("/api/seller", post(catalog::create_seller).put(catalog::sync_seller))
		.route("/api/seller/closed", put(catalog::set_seller_closed))
		.route("/api/seller/payment-days", put(catalog::set_seller_payment_days))
		.route("/api/seller/currencies/{code}", put(set_org_currency))
		.route("/api/seller/series", post(create_series))
		.route("/api/seller/series/{code}", patch(update_series).delete(delete_series))
		.route(
			"/api/seller/logo",
			post(upload_logo).layer(axum::extract::DefaultBodyLimit::max(LOGO_MAX_BYTES)),
		)
		.route("/api/seller/logo/{uid}", get(logo_file))
		.layer(axum::middleware::from_fn_with_state(
			mintworks_core::ratelimit::AUTHENTICATED,
			mintworks_core::ratelimit::scoped_account_mw,
		))
		.layer(axum::middleware::from_fn(mintworks_core::auth_mw::require_auth));
	gate.apply(bundle)
}

/// The logo upload's body cap (PNG, JPEG or SVG); a larger body is `413` before the handler runs.
const LOGO_MAX_BYTES: usize = 1 << 20;

/// `POST /api/seller/logo` — a raw PNG, JPEG or SVG body (≤ [`LOGO_MAX_BYTES`]) → `{blobUid}`, an
/// unclaimed blob of the acting org; setting it as the seller's or a series' `logoBlob` claims
/// it, an unused one is collected. Admin on the acting org, checked first. The `Content-Type` must
/// be `image/png`, `image/jpeg` or `image/svg+xml` and agree with the bytes
/// ([`mintworks_core::blob::sniff_image`], `pdf::is_svg`), else 400.
async fn upload_logo(
	State(app): State<App>,
	ctx: Ctx,
	headers: axum::http::HeaderMap,
	body: axum::body::Bytes,
) -> ClResult<Json<serde_json::Value>> {
	let claimed = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
	let uid = Invoices::from_app(&app)?.upload_logo(&ctx, claimed, body).await?;
	Ok(Json(serde_json::json!({ "blobUid": uid.to_string() })))
}

/// `GET /api/seller/logo/{uid}` — a claimed seller logo of the acting org ([`Invoices::logo`]),
/// for any of its members. The uid changes with the logo, so it caches for good.
async fn logo_file(
	State(app): State<App>,
	ctx: Ctx,
	Path(uid): Path<String>,
) -> ClResult<Response> {
	let (blob, bytes) = Invoices::from_app(&app)?.logo(&ctx, &uid).await?;
	Ok(logo_response(blob.mime, bytes))
}

/// An SVG is served sandboxed and as an attachment: an `<img>` still renders it, but opening
/// the URL directly downloads it instead of running it as a document of this origin.
fn logo_response(mime: String, bytes: Vec<u8>) -> Response {
	let svg = mime == crate::pdf::SVG_MIME;
	let mut res = (
		[
			(header::CONTENT_TYPE, mime),
			(header::CACHE_CONTROL, "private, max-age=31536000, immutable".to_owned()),
			(header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
		],
		bytes,
	)
		.into_response();
	if svg {
		let h = res.headers_mut();
		h.insert(
			header::CONTENT_SECURITY_POLICY,
			header::HeaderValue::from_static(
				"default-src 'none'; style-src 'unsafe-inline'; sandbox",
			),
		);
		h.insert(header::CONTENT_DISPOSITION, header::HeaderValue::from_static("attachment"));
	}
	res
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::currency::Currency;
	use crate::draft::Line;
	use crate::money::Discount;

	fn huf() -> Currency {
		Currency {
			code: CurrencyCode::huf(),
			price_round_step: 1,
			cash_round_step: None,
			mode: crate::currency::RateMode::Official,
			fixed_rate_e6: None,
			fee_bp: 0,
			enabled: true,
		}
	}

	fn body(json: serde_json::Value) -> ClResult<Line> {
		serde_json::from_value::<LineBody>(json)
			.expect("the body itself parses")
			.into_line(&huf())
	}

	#[test]
	fn an_svg_logo_is_sandboxed_and_a_png_is_not() {
		let svg = logo_response("image/svg+xml".into(), b"<svg/>".to_vec());
		let csp = svg.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
		assert!(csp.contains("sandbox"), "{csp}");
		assert_eq!(svg.headers()[header::CONTENT_DISPOSITION], "attachment");
		let png = logo_response("image/png".into(), vec![0x89]);
		assert!(png.headers().get(header::CONTENT_SECURITY_POLICY).is_none());
		assert!(png.headers().get(header::CONTENT_DISPOSITION).is_none());
	}

	/// `qty`, `unit_price` and an `AMOUNT` discount's sign and magnitude are `vat::compute`'s
	/// alone and tested there — `qty: "-1"` with `discountValue: i64::MAX` is refused one call
	/// later, as `E-INV-LINE`. What `into_line` owes is the conversion itself.
	#[test]
	fn an_ordinary_line_body_converts() {
		let ok = body(serde_json::json!({
			"qty": "2",
			"description": "Tanácsadás",
			"unit": "óra",
			"unitPrice": { "amount": "100.00", "currency": "HUF" },
			"discountKind": "AMOUNT",
			"discountValue": 500,
		}))
		.unwrap();
		assert_eq!(ok.qty, Qty(2_000_000));
		assert_eq!(ok.discount, Some(Discount::Amount(Money(500))));
	}

	/// `description` and `unit` used to fall through as `String::default()`, and
	/// `invoice_lines` only makes them `NOT NULL` — so the empty strings persisted and NAV
	/// rejected the filing against `SimpleText512NotBlankType`, forever.
	#[test]
	fn an_adhoc_line_needs_a_description_and_a_unit() {
		let money = serde_json::json!({ "amount": "100.00", "currency": "HUF" });
		for line in [
			serde_json::json!({ "qty": "1", "unitPrice": money, "unit": "óra" }),
			serde_json::json!({ "qty": "1", "unitPrice": money, "unit": "óra",
				"description": "   " }),
			serde_json::json!({ "qty": "1", "unitPrice": money, "description": "Tanácsadás" }),
			serde_json::json!({ "qty": "1", "unitPrice": money, "description": "Tanácsadás",
				"unit": "\t" }),
		] {
			assert_eq!(body(line).unwrap_err().parts().1, "E-INV-LINE");
		}

		// A catalogue line has neither, and must stay acceptable: `draft::resolve` fills
		// both from the `services` row.
		let ok = body(serde_json::json!({ "qty": "1", "serviceCode": "SVC-1" })).unwrap();
		assert_eq!(ok.code.as_deref(), Some("SVC-1"));
		assert!(ok.description.is_empty());
	}

	/// An ad-hoc line with no `unitPrice` fell through as `Money::ZERO` and every later
	/// check passed it, so the line was billed at nothing with a `201`.
	#[test]
	fn an_adhoc_line_needs_a_unit_price() {
		let line = serde_json::json!({
			"qty": "1", "description": "Tanácsadás", "unit": "óra",
		});
		assert_eq!(body(line).unwrap_err().parts().1, "E-INV-LINE");

		// A genuinely free line is a real thing — only *absence* is the error.
		let free = serde_json::json!({
			"qty": "1", "description": "Tanácsadás", "unit": "óra",
			"unitPrice": { "amount": "0.00", "currency": "HUF" },
		});
		assert_eq!(body(free).unwrap().unit_price, Some(Money::ZERO));
	}

	/// The refusal itself is `draft::resolve`'s — see `invoice_units.rs`. What this pins is
	/// that the body reaches it *unset*, so the sentinels cannot make an assertion
	/// indistinguishable from an absence again.
	#[test]
	fn a_catalogue_line_carries_its_price_and_tax_through_unset() {
		let ok = body(serde_json::json!({ "qty": "1", "serviceCode": "SVC-1" })).unwrap();
		assert_eq!(ok.unit_price, None);
		assert_eq!(ok.vat_code, None);

		let asserted = body(serde_json::json!({ "qty": "1", "serviceCode": "SVC-1",
			"unitPrice": { "amount": "1.00", "currency": "HUF" }, "vatCode": "AAM" }))
		.unwrap();
		assert_eq!(asserted.unit_price, Some(Money(100)));
		assert_eq!(asserted.vat_code, Some(VatCode::Aam));
	}

	/// A uid line is a catalogue line like a coded one: no description, unit or price needed.
	/// Both set is refused later, by `draft::resolve` (see `invoice_units.rs`).
	#[test]
	fn a_uid_line_is_a_catalogue_line() {
		let ok = body(serde_json::json!({ "qty": "1", "serviceUid": "svc_X" })).unwrap();
		assert_eq!(ok.service_uid.as_deref(), Some("svc_X"));
		assert!(ok.is_catalogue());
		assert_eq!(ok.vat_code, None);
	}
}

// vim: ts=4
