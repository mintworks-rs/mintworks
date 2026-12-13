// SPDX-License-Identifier: MPL-2.0
//! `invoice::` — the `Invoices` handle for script: catalogue, parties, drafts, issue/storno,
//! payments, currencies and the seller.

use crate::api::*;
use crate::money::{Money, Qty};
use mintworks_core::{
	money::{CurrencyCode, Money as CoreMoney, Qty as CoreQty},
	types::{Patch, Timestamp},
};
use mintworks_invoice::ids::{PartyId, ServiceId};

/// A uid is a known prefix plus a 26-character Crockford ULID, which an external id is not by
/// accident. A party `idOrCode` resolves uids only — `billing_parties.code` does not exist yet.
fn looks_like_uid(s: &str) -> bool {
	matches!(s.split_once('_'), Some((_, tail)) if tail.len() == 26
		&& tail.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()))
}

/// One spelling for every paged binding; the cursor is decided on the clamped limit.
fn clamp(limit: i64) -> i64 {
	limit.clamp(1, mintworks_invoice::service_api::MAX_PAGE_LIMIT)
}

fn patch_of<T: DeserializeOwned>(o: &Object, k: &str) -> R<Patch<T>> {
	match o.get(k) {
		None => Ok(Patch::Undefined),
		Some(v) if is_unit(v) => Ok(Patch::Null),
		Some(v) => Ok(Patch::Value(de(v, k)?)),
	}
}

/// `LinePatch` spells its three states as `Option<Option<T>>` rather than [`Patch`].
#[allow(clippy::option_option)]
fn tri<T>(o: &Object, k: &str, f: impl Fn(&Value) -> R<T>) -> R<Option<Option<T>>> {
	match o.get(k) {
		None => Ok(None),
		Some(v) if is_unit(v) => Ok(Some(None)),
		Some(v) => Ok(Some(Some(f(v)?))),
	}
}

/// [`tri`] for the [`Patch`] fields, parsing a present value with `f`. `o.get`, not `get`: that
/// one reads `()` as absent.
fn patch_by<T>(o: &Object, k: &str, f: impl Fn(&Value) -> R<T>) -> R<Patch<T>> {
	match o.get(k) {
		None => Ok(Patch::Undefined),
		Some(v) if is_unit(v) => Ok(Patch::Null),
		Some(v) => Ok(Patch::Value(f(v)?)),
	}
}

/// A script `Money` carries minor units and a currency already, so no scale-aware parse of a
/// decimal string is needed on the way in — unlike the route layer's `*Body` types.
fn money_of(v: &Value) -> R<(CoreMoney, CurrencyCode)> {
	let wire = v.borrow_ref::<Money>().map_err(|_| bad("expected a Money"))?.to_wire();
	let amount = CoreMoney::parse(&wire.amount).map_err(ScriptError)?;
	Ok((amount, wire.currency))
}

/// Mirrors `mintworks_invoice::catalog::money_in`, which is `pub(crate)`: a EUR amount on a HUF
/// invoice is refused rather than taken at face value.
fn money_in(v: &Value, cur: &CurrencyCode) -> R<CoreMoney> {
	let (m, c) = money_of(v)?;
	if &c != cur {
		return Err(bad(format!("amount is in {c}, but this value is priced in {cur}")));
	}
	Ok(m)
}

fn qty_of(v: &Value) -> R<CoreQty> {
	Ok(v.borrow_ref::<Qty>().map_err(|_| bad("expected a Qty"))?.inner())
}

fn string_of(v: &Value) -> R<String> {
	de(v, "string")
}

fn page(items: Vec<Json>, next: Option<String>) -> Json {
	json!({ "items": items, "nextCursor": next })
}

/// The org's catalogue items; at most `MAX_PAGE_LIMIT` (200).
#[rune::function]
pub async fn list_services(c: Ref<ScriptCtx>, active_only: bool) -> R<Value> {
	services(c, active_only, None).await
}

/// [`list_services`] filtered: `q` matches name or code, case-insensitively (trimmed, `""` = all).
#[rune::function]
pub async fn search_services(c: Ref<ScriptCtx>, active_only: bool, q: String) -> R<Value> {
	services(c, active_only, Some(&q)).await
}

async fn services(c: Ref<ScriptCtx>, active_only: bool, q: Option<&str>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = catalogue_currency(&inv, &ctx).await?;
	let rows = inv.list_services(&ctx, active_only, q).await.map_err(ScriptError)?;
	out(&rows.iter().map(|s| service_json(s, &cur)).collect::<Vec<_>>())
}

#[rune::function]
pub async fn service(c: Ref<ScriptCtx>, id_or_code: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = catalogue_currency(&inv, &ctx).await?;
	let row = if looks_like_uid(&id_or_code) {
		inv.service(&ctx, &id_or_code).await
	} else {
		inv.service_by_code(&ctx, &id_or_code).await
	};
	out(&service_json(&row.map_err(ScriptError)?, &cur))
}

#[rune::function]
pub async fn create_service(c: Ref<ScriptCtx>, def: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = catalogue_currency(&inv, &ctx).await?;
	let def = service_def_of(&def, &cur)?;
	let row = inv.create_service(&ctx, &def).await.map_err(ScriptError)?;
	out(&service_json(&row, &cur))
}

#[rune::function]
pub async fn update_service(c: Ref<ScriptCtx>, id_or_code: String, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = catalogue_currency(&inv, &ctx).await?;
	let patch = service_patch_of(&patch, &cur)?;
	let uid = resolve_service(&inv, &ctx, &id_or_code).await?;
	let row = inv.update_service(&ctx, &uid, &patch).await.map_err(ScriptError)?;
	out(&service_json(&row, &cur))
}

#[rune::function]
pub async fn sync_services(c: Ref<ScriptCtx>, defs: Value) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = catalogue_currency(&inv, &ctx).await?;
	let list = defs
		.borrow_ref::<rune::runtime::Vec>()
		.map_err(|_| bad("defs must be a list"))?;
	let defs = list.iter().map(|d| service_def_of(d, &cur)).collect::<R<Vec<_>>>()?;
	drop(list);
	inv.sync_services(&ctx, &defs).await.map_err(ScriptError)
}

/// `filter` is `()` or `#{ q: "12345678", sort: "-name", offset: 0, limit: 50 }`. Returns
/// `#{ items, total }`; each item is the party map plus
/// `openReceivable: [#{amount, currency}]`.
#[rune::function]
pub async fn list_parties_page(c: Ref<ScriptCtx>, filter: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let filter = party_filter(&filter)?;
	drop(c);
	let (items, total) = inv.list_parties_page(&ctx, &filter).await.map_err(ScriptError)?;
	out(&serde_json::json!({ "items": items, "total": total }))
}

#[rune::function]
pub async fn party(c: Ref<ScriptCtx>, id_or_code: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.party(&ctx, &party_uid(&id_or_code)?).await.map_err(ScriptError)?)
}

/// The party map, as `update_party` takes it, includes `emails: [..]` (primary first, <= 10)
/// and `currency` (an enabled code or `()`, the default for its new drafts).
#[rune::function]
pub async fn create_party(c: Ref<ScriptCtx>, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let patch = de(&patch, "party")?;
	drop(c);
	out(&inv.create_party(&ctx, &patch).await.map_err(ScriptError)?)
}

#[rune::function]
pub async fn update_party(c: Ref<ScriptCtx>, id_or_code: String, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let patch = de(&patch, "party")?;
	drop(c);
	let uid = party_uid(&id_or_code)?;
	out(&inv.update_party(&ctx, &uid, &patch).await.map_err(ScriptError)?)
}

#[rune::function]
pub async fn delete_party(c: Ref<ScriptCtx>, id_or_code: String) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	inv.delete_party(&ctx, &party_uid(&id_or_code)?).await.map_err(ScriptError)
}

#[rune::function]
pub async fn draft(c: Ref<ScriptCtx>, req: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let asked = asked_currency(&req)?;
	let cur = inv.currency(&ctx, asked.as_ref()).await.map_err(ScriptError)?.code;
	let req = new_draft_of(&req, &cur)?;
	let row = inv.draft(&ctx, &req).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn issue_now(c: Ref<ScriptCtx>, req: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let asked = asked_currency(&req)?;
	let cur = inv.currency(&ctx, asked.as_ref()).await.map_err(ScriptError)?.code;
	let req = new_draft_of(&req, &cur)?;
	let row = inv.issue_now(&ctx, &req).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn add_line(c: Ref<ScriptCtx>, uid: String, line: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = inv.invoice_currency(&ctx, &uid).await.map_err(ScriptError)?.code;
	let line = line_of(&line, &cur)?;
	let row = inv.add_line(&ctx, &uid, line).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn edit_line(c: Ref<ScriptCtx>, uid: String, line_no: i64, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let cur = inv.invoice_currency(&ctx, &uid).await.map_err(ScriptError)?.code;
	let patch = line_patch_of(&patch, &cur)?;
	let line_no = u32::try_from(line_no).map_err(|_| bad("lineNo is out of range"))?;
	let row = inv.edit_line(&ctx, &uid, line_no, patch).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn remove_line(c: Ref<ScriptCtx>, uid: String, line_no: i64) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let line_no = u32::try_from(line_no).map_err(|_| bad("lineNo is out of range"))?;
	let row = inv.remove_line(&ctx, &uid, line_no).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn patch(c: Ref<ScriptCtx>, uid: String, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let (party, currency, patch) = invoice_patch_of(&patch)?;
	drop(c);
	let row = inv
		.patch_by_uid(&ctx, &uid, party.as_deref(), currency.as_ref(), &patch)
		.await
		.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn delete_draft(c: Ref<ScriptCtx>, uid: String) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	inv.delete_draft(&ctx, &uid).await.map_err(ScriptError)
}

#[rune::function]
pub async fn issue(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let row = inv.issue(&ctx, &uid).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

/// `issue` with `#{send?, expectedFulfilmentDate?, expectedDueDate?}`, the HTTP issue body.
/// A separate name because Rune functions have fixed arity.
#[rune::function]
pub async fn issue_opts(c: Ref<ScriptCtx>, uid: String, opts: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let opts = {
		let o = object(&opts, "opts")?;
		mintworks_invoice::IssueOpts {
			send: get(&o, "send").map(|v| de(v, "send")).transpose()?,
			expected_fulfilment: str_of(&o, "expectedFulfilmentDate")?,
			expected_due: str_of(&o, "expectedDueDate")?,
		}
	};
	let row = inv.issue_opts(&ctx, &uid, &opts).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn set_mail_optout(c: Ref<ScriptCtx>, uid: String, on: bool) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	inv.set_mail_optout(&ctx, &uid, on).await.map_err(ScriptError)
}

/// The invoice's mail rows, newest first, as `GET /api/invoices/{uid}/mails` answers them.
#[rune::function]
pub async fn mails(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let rows = inv.mails(&ctx, &uid).await.map_err(ScriptError)?;
	out(&rows.iter().map(mintworks_invoice::mail::MailView::of).collect::<Vec<_>>())
}

/// Queue the automatic mail once (`Invoices::mail_auto`): `()` when nothing was queued
/// (opt-out, already sent, no address), else the row as `mails` shows it.
#[rune::function]
pub async fn mail_auto(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let row = inv.mail_auto(&ctx, &uid).await.map_err(ScriptError)?;
	out(&row.as_ref().map(mintworks_invoice::mail::MailView::of))
}

#[rune::function]
pub async fn storno(c: Ref<ScriptCtx>, uid: String, reason: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let row = inv.storno(&ctx, &uid, &reason).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

/// Javítás: `#{stornoUid, draftUid}`. Step-up and the storno gate, like `storno`.
#[rune::function]
pub async fn correct(c: Ref<ScriptCtx>, uid: String, reason: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.correct(&ctx, &uid, &reason).await.map_err(ScriptError)?)
}

/// `#{amount?, paidOn, requestId?}`: a transfer payment, partial or (no `amount`) the
/// outstanding rest. A retry under the same `requestId` answers without paying twice.
#[rune::function]
pub async fn record_payment(c: Ref<ScriptCtx>, uid: String, payment: Value) -> R<Value> {
	let app = c.app()?.clone();
	let ctx = c.ctx().clone();
	drop(c);
	let (amount, paid_on, request_id) = {
		let o = object(&payment, "payment")?;
		let amount = match get(&o, "amount") {
			Some(v) => {
				Some(v.borrow_ref::<Money>().map_err(|_| bad("expected a Money"))?.to_wire())
			}
			None => None,
		};
		(amount, req_str(&o, "paidOn")?, str_of(&o, "requestId")?)
	};
	let iid = mintworks_invoice::ids::InvoiceId::parse(&uid).map_err(ScriptError)?;
	let full = mintworks_billing::Billing::from_app(&app)
		.map_err(ScriptError)?
		.record_transfer_view(&ctx, &iid, amount.as_ref(), &paid_on, request_id.as_deref())
		.await
		.map_err(ScriptError)?;
	out(&mintworks_invoice::routes::InvoiceView::of(full))
}

/// The invoice's timeline object; a caller pushes its own items into `items`.
#[rune::function]
pub async fn timeline(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.timeline(&ctx, &uid).await.map_err(ScriptError)?)
}

/// `#{drafts, navError, navAttention, emailProblem, overdue}` for the acting org's seller.
#[rune::function]
pub async fn counts(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.counts(&ctx).await.map_err(ScriptError)?)
}

/// `invoice::mark_paid(ctx, uid, amount, paidAt)` — `amount` `()` flips `ISSUED -> PAID`
/// (`Invoices::mark_paid`); a money value records that much paid (`Invoices::set_paid`), with
/// `paidAt` `()` or an ISO-8601 UTC timestamp.
#[rune::function]
pub async fn mark_paid(c: Ref<ScriptCtx>, uid: String, amount: Value, paid_at: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let row = if is_unit(&amount) {
		inv.mark_paid(&ctx, &uid).await.map_err(ScriptError)?
	} else {
		let cur = inv.invoice_currency(&ctx, &uid).await.map_err(ScriptError)?.code;
		let amount = money_in(&amount, &cur)?;
		let paid_at = if is_unit(&paid_at) {
			None
		} else {
			let s: String = de(&paid_at, "paidAt")?;
			Some(
				Timestamp::parse_rfc3339(&s)
					.ok_or_else(|| bad("paidAt is not an ISO-8601 UTC timestamp"))?,
			)
		};
		inv.set_paid(&ctx, &uid, amount, paid_at).await.map_err(ScriptError)?
	};
	out(&invoice_json(&inv, &ctx, row, true).await?)
}

#[rune::function]
pub async fn invoice(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let row = inv.invoice(&ctx, &uid).await.map_err(ScriptError)?;
	out(&invoice_json(&inv, &ctx, row, false).await?)
}

#[rune::function]
pub async fn full(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let full = inv.full(&ctx, &uid).await.map_err(ScriptError)?;
	out(&mintworks_invoice::routes::InvoiceView::of(full))
}

/// `filter` is `()` or `#{ status: "DRAFT,ISSUED,NAV_ERROR", q: "Kovács", sort: "-gross",
/// offset: 50, from: "2026-01-01", to: "2026-01-31", party: "prt_…" }`. Returns
/// `#{ items, nextCursor, total }`; a sorted or offset page has no `nextCursor`.
#[rune::function]
pub async fn list_full(c: Ref<ScriptCtx>, cursor: Value, limit: i64, filter: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let cursor = opt_cursor(&cursor)?;
	let filter = invoice_filter(&filter)?;
	drop(c);
	let limit = clamp(limit);
	let (rows, total, next) = inv
		.list_page(&ctx, &filter, cursor.as_deref(), limit)
		.await
		.map_err(ScriptError)?;
	let items = rows
		.into_iter()
		.map(|f| serde_json::to_value(mintworks_invoice::routes::InvoiceView::of(f)))
		.collect::<Result<Vec<_>, _>>()
		.map_err(|e| ScriptError(error::runtime(format!("invoice is not representable: {e}"))))?;
	let mut res = page(items, next);
	res["total"] = total.into();
	out(&res)
}

/// `months` is an integer or `()` for the default 12; the service clamps it.
#[rune::function]
pub async fn summary(c: Ref<ScriptCtx>, months: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let months: i64 = if is_unit(&months) { 12 } else { de(&months, "months")? };
	drop(c);
	let s = inv.summary(&ctx, months).await.map_err(ScriptError)?;
	out(&summary_json(&s))
}

/// `#{year, today, months: [#{month, invoiced, received}]}`: twelve HUF months of `year`,
/// `()` for the current local one. `today` is here because a script has no clock of its own.
#[rune::function]
pub async fn revenue(c: Ref<ScriptCtx>, year: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let today = mintworks_invoice::date_of(Timestamp::now()).map_err(ScriptError)?;
	let year: i64 = if is_unit(&year) {
		today.get(..4).and_then(|y| y.parse().ok()).unwrap_or_default()
	} else {
		de(&year, "year")?
	};
	drop(c);
	let year = i32::try_from(year).map_err(|_| bad("year is out of range"))?;
	let months = inv.revenue(&ctx, year).await.map_err(ScriptError)?;
	out(&revenue_json(year, &today, &months))
}

/// `#{results: [#{row, status, uid?, error?}]}` for the `POST /api/billing-parties/bulk` body
/// `#{rows, onDuplicate?, dryRun?, decimalDot?}`. Admin.
#[rune::function]
pub async fn bulk_parties(c: Ref<ScriptCtx>, body: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let body: serde_json::Value = de(&body, "body")?;
	drop(c);
	out(&inv.bulk_parties(&ctx, &body).await.map_err(ScriptError)?)
}

/// As [`bulk_parties`], for `POST /api/services/bulk`.
#[rune::function]
pub async fn bulk_services(c: Ref<ScriptCtx>, body: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let body: serde_json::Value = de(&body, "body")?;
	drop(c);
	out(&inv.bulk_services(&ctx, &body).await.map_err(ScriptError)?)
}

/// `#{year, today, months, limits}` — the `GET /api/invoices/tax-limits` body. `()` is
/// this local year.
#[rune::function]
pub async fn tax_limits(c: Ref<ScriptCtx>, year: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let year: Option<i64> = if is_unit(&year) { None } else { Some(de(&year, "year")?) };
	drop(c);
	let year = year.map(i32::try_from).transpose().map_err(|_| bad("year is out of range"))?;
	out(&inv.tax_limits(&ctx, year).await.map_err(ScriptError)?)
}

/// `#{invoice, document}` — the `PathBuf` the Rust method also returns is dropped: serving
/// the PDF is `mount("invoice.org_invoices")`'s job and a script has no `fs` by default.
#[rune::function]
pub async fn document(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let (invoice, doc, _path) = inv.document(&ctx, &uid).await.map_err(ScriptError)?;
	let invoice = invoice_json(&inv, &ctx, invoice, false).await?;
	let document = serde_json::to_value(&doc)
		.map_err(|e| ScriptError(error::runtime(format!("document is not representable: {e}"))))?;
	out(&json!({ "invoice": invoice, "document": document }))
}

/// `invoice::download_link(ctx, uid)` — a new public link (`mount("invoice.public")`) as a
/// URL string. Org Admin. Each call writes a `refs` row, so mint one per email, not per read.
#[rune::function]
pub async fn download_link(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let (_, _, url) = inv.document_link(&ctx, &uid).await.map_err(ScriptError)?;
	out(&url)
}

#[rune::function]
pub async fn list_currencies(c: Ref<ScriptCtx>, all: bool) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let rows = inv.list_currencies(&ctx, all).await.map_err(ScriptError)?;
	out(&rows.iter().map(|(c, rate)| currency_json(c, *rate)).collect::<Vec<_>>())
}

#[rune::function]
pub async fn currency(c: Ref<ScriptCtx>, code: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let asked: Option<CurrencyCode> =
		if is_unit(&code) { None } else { Some(de(&code, "currency")?) };
	drop(c);
	let row = inv.currency(&ctx, asked.as_ref()).await.map_err(ScriptError)?;
	out(&currency_json(&row, None))
}

fn org_currency_json(r: &mintworks_invoice::store::OrgCurrency) -> Json {
	json!({ "code": r.code, "convert": r.convert, "feeBp": r.fee_bp })
}

/// `invoice::org_currencies(ctx) -> [#{code, convert, feeBp}]` — the seller org's opt-ins.
#[rune::function]
pub async fn org_currencies(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	let rows = inv.org_currencies(&ctx).await.map_err(ScriptError)?;
	out(&rows.iter().map(org_currency_json).collect::<Vec<_>>())
}

/// `invoice::vies(ctx, euVatId) -> #{valid, name, address}` — `vies::check` without a
/// requester id. A caller with no org (Public included) is refused: each call reaches VIES.
#[rune::function]
pub async fn vies(c: Ref<ScriptCtx>, eu_vat_id: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	tx::outside_tx("invoice::vies")?;
	let r = inv.vies(&ctx, &eu_vat_id).await.map_err(ScriptError)?;
	out(&json!({ "valid": r.valid, "name": r.name, "address": r.address }))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OrgCurrencyOpts {
	convert: bool,
	#[serde(default)]
	fee_bp: Option<i64>,
}

/// `invoice::set_org_currency(ctx, code, #{convert, feeBp?})` -> `#{code, convert, feeBp}`;
/// `feeBp` absent or `()` = the currency's own fee.
#[rune::function]
pub async fn set_org_currency(c: Ref<ScriptCtx>, code: String, opts: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let o: OrgCurrencyOpts = de(&opts, "invoice::set_org_currency")?;
	drop(c);
	let row = inv
		.set_org_currency(&ctx, &code, o.convert, o.fee_bp)
		.await
		.map_err(ScriptError)?;
	out(&org_currency_json(&row))
}

#[rune::function]
pub async fn invoice_currency(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&currency_json(&inv.invoice_currency(&ctx, &uid).await.map_err(ScriptError)?, None))
}

#[rune::function]
pub async fn base_currency(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&currency_json(&inv.base_currency(&ctx).await.map_err(ScriptError)?, None))
}

#[rune::function]
pub async fn seller(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.seller(&ctx).await.map_err(ScriptError)?)
}

/// `invoice::require_seller_admin(ctx)` — refuses a caller who is not Admin on the org that
/// owns the seller, which for a child org is its parent. System passes, as everywhere.
#[rune::function]
pub async fn require_seller_admin(c: Ref<ScriptCtx>) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	inv.seller_admin(&ctx).await.map_err(ScriptError)?;
	Ok(())
}

/// `invoice::series(ctx)` — the seller's numbering series, default first.
#[rune::function]
pub async fn series(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.list_series(&ctx).await.map_err(ScriptError)?)
}

/// `invoice::issue_plan(ctx, uid)` — the expected number and dates; nothing is reserved.
#[rune::function]
pub async fn issue_plan(c: Ref<ScriptCtx>, uid: String) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.issue_plan(&ctx, &uid).await.map_err(ScriptError)?)
}

/// `invoice::fulfilment_58(periodEnd, issueDate, dueDate)` — pure, Áfa tv. 58. §.
#[rune::function]
pub fn fulfilment_58(period_end: String, issue_date: String, due_date: String) -> R<String> {
	mintworks_invoice::numbering::fulfilment_58(&period_end, &issue_date, &due_date)
		.map_err(ScriptError)
}

/// `invoice::doc_lang(docLang, country)` — pure; the document language the PDF uses
/// (`draft::doc_lang`): `docLang`, else "hu" for a HU buyer, else "en". `()`/"" = absent.
#[rune::function]
pub fn doc_lang(doc_lang: Value, country: Value) -> R<String> {
	let opt = |v: &Value| -> R<Option<String>> {
		if is_unit(v) {
			return Ok(None);
		}
		Ok(Some(string_of(v)?).filter(|s| !s.is_empty()))
	};
	let (lang, country) = (opt(&doc_lang)?, opt(&country)?);
	Ok(mintworks_invoice::draft::doc_lang(lang.as_deref(), country.as_deref()).to_string())
}

/// `invoice::check_period(start, end)` — pure; the settlement-period rules, `()` on success.
#[rune::function]
pub fn check_period(start: Value, end: Value) -> R<()> {
	let opt = |v: &Value| if is_unit(v) { Ok(None) } else { string_of(v).map(Some) };
	let (start, end) = (opt(&start)?, opt(&end)?);
	mintworks_invoice::numbering::check_period(start.as_deref(), end.as_deref(), None)
		.map_err(ScriptError)
}

#[rune::function]
pub async fn seller_draft(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.seller_draft(&ctx).await.map_err(ScriptError)?)
}

/// Mints or refreshes the acting org's `sellers` row — `Invoices::put_seller`, init and job
/// handlers only (`require_framework`); idempotent, so `on_init` may call it on every boot.
#[rune::function]
pub async fn put_seller(c: Ref<ScriptCtx>, def: Value) -> R<()> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let o = object(&def, "seller")?;
	let series_code = req_str(&o, "seriesCode")?;
	let nav_base_url = str_of(&o, "navBaseUrl")?.unwrap_or_default();
	// Refused rather than ignored: a silently dropped key would leave a seed believing it
	// configures NAV while every filing fails on a missing login.
	if o.get("navLogin").is_some() {
		return Err(bad(
			"navLogin is gone: the deployment seller's login is the nav.login setting \
			 (NAV_LOGIN); an org connects through PUT /api/nav/credentials",
		));
	}
	drop(o);
	drop(c);
	inv.put_seller(&ctx, series_code, nav_base_url).await.map_err(ScriptError)
}

#[rune::function]
pub async fn save_seller_draft(c: Ref<ScriptCtx>, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let patch: mintworks_invoice::store::SellerVersionPatch = de(&patch, "patch")?;
	drop(c);
	out(&inv.save_seller_draft(&ctx, &patch).await.map_err(ScriptError)?)
}

#[rune::function]
pub async fn publish_seller(c: Ref<ScriptCtx>) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	drop(c);
	out(&inv.publish_seller(&ctx).await.map_err(ScriptError)?)
}

#[rune::function]
pub async fn sync_seller(c: Ref<ScriptCtx>, patch: Value) -> R<Value> {
	let (inv, ctx) = c.handle(mintworks_invoice::service_api::Invoices::from_app)?;
	let patch: mintworks_invoice::store::SellerVersionPatch = de(&patch, "patch")?;
	drop(c);
	out(&inv.sync_seller(&ctx, &patch).await.map_err(ScriptError)?)
}

/// The strings go to `InvoiceFilter::parse` and `narrow`, which `routes::list` also calls — a
/// second comma-splitter here is where the two spellings would drift apart.
fn invoice_filter(v: &Value) -> R<mintworks_invoice::store::InvoiceFilter> {
	if is_unit(v) {
		return Ok(mintworks_invoice::store::InvoiceFilter::default());
	}
	let o = object(v, "filter")?;
	let (status, q) = (str_of(&o, "status")?, str_of(&o, "q")?);
	let (sort, from, to) = (str_of(&o, "sort")?, str_of(&o, "from")?, str_of(&o, "to")?);
	let party = str_of(&o, "party")?;
	let (kind, series, currency) =
		(str_of(&o, "kind")?, str_of(&o, "series")?, str_of(&o, "currency")?);
	let (test, email) = (str_of(&o, "test")?, str_of(&o, "email")?);
	// A script writes `overdue: true`; the wire's string spelling is accepted too.
	let overdue = match get(&o, "overdue") {
		Some(v) => match de::<bool>(v, "overdue") {
			Ok(b) => Some(b.to_string()),
			Err(_) => Some(de::<String>(v, "overdue")?),
		},
		None => None,
	};
	let offset: Option<i64> = get(&o, "offset").map(|v| de(v, "offset")).transpose()?;
	mintworks_invoice::store::InvoiceFilter::parse(status.as_deref(), q.as_deref())
		.and_then(|f| {
			f.narrow(sort.as_deref(), offset, from.as_deref(), to.as_deref(), party.as_deref())
		})
		.and_then(|f| {
			f.refine(
				kind.as_deref(),
				series.as_deref(),
				currency.as_deref(),
				test.as_deref(),
				overdue.as_deref(),
				email.as_deref(),
			)
		})
		.map_err(ScriptError)
}

fn party_filter(v: &Value) -> R<mintworks_invoice::store::PartyFilter> {
	let (mut q, mut sort, mut offset, mut limit) = (None, None, None, None);
	if !is_unit(v) {
		let o = object(v, "filter")?;
		(q, sort) = (str_of(&o, "q")?, str_of(&o, "sort")?);
		offset = get(&o, "offset").map(|v| de(v, "offset")).transpose()?;
		limit = get(&o, "limit").map(|v| de(v, "limit")).transpose()?;
	}
	mintworks_invoice::store::PartyFilter::parse(q.as_deref(), sort.as_deref(), offset, limit)
		.map_err(ScriptError)
}

fn opt_cursor(v: &Value) -> R<Option<String>> {
	if is_unit(v) { Ok(None) } else { Ok(Some(de(v, "cursor")?)) }
}

fn party_uid(id_or_code: &str) -> R<String> {
	// `billing_parties.code` is separate framework work; until it lands an
	// `idOrCode` naming a party resolves uids only.
	PartyId::parse(id_or_code).map_err(ScriptError)?;
	Ok(id_or_code.to_string())
}

fn discount_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::money::Discount> {
	use mintworks_invoice::money::Discount;
	let o = object(v, "discount")?;
	let value = need(&o, "value")?;
	match req_str(&o, "kind")?.as_str() {
		"PERCENT" => {
			let bp: i64 = de(value, "discount.value")?;
			let bp = u32::try_from(bp).map_err(|_| bad("discount.value is out of range"))?;
			Ok(Discount::Percent(bp))
		}
		"AMOUNT" => Ok(Discount::Amount(money_in(value, cur)?)),
		other => Err(bad(format!("discount.kind '{other}' is neither AMOUNT nor PERCENT"))),
	}
}

fn line_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::draft::Line> {
	use mintworks_invoice::draft::Line;
	let o = object(v, "a line")?;
	let qty = qty_of(need(&o, "qty")?)?;
	let unit_price = get(&o, "unitPrice").map(|v| money_in(v, cur)).transpose()?;
	let vat_code = get(&o, "vatCode").map(|v| de(v, "vatCode")).transpose()?;
	let service_uid = str_of(&o, "serviceUid")?;
	let mut line = match str_of(&o, "serviceCode")? {
		// `unitPrice` overrides the catalogue price for any ctx that may draft, so an app forwarding
		// customer lines strips it itself (script-api.md); `vatCode`/`product` are forwarded for
		// `resolve` to refuse, and so is `serviceUid` beside a `serviceCode`.
		Some(code) => Line { unit_price, vat_code, service_uid, ..Line::code(code, qty) },
		None if service_uid.is_some() => {
			Line { unit_price, vat_code, service_uid, code: None, ..Line::code("", qty) }
		}
		None => Line::adhoc(
			req_str(&o, "description")?,
			req_str(&o, "unit")?,
			qty,
			unit_price.ok_or_else(|| bad("unitPrice is required"))?,
			vat_code.ok_or_else(|| bad("vatCode is required"))?,
		),
	};
	line.discount = get(&o, "discount").map(|v| discount_of(v, cur)).transpose()?;
	line.discount_description = str_of(&o, "discountDescription")?;
	line.note = str_of(&o, "note")?;
	line.product = get(&o, "product").map(|v| de(v, "product")).transpose()?;
	Ok(line)
}

fn new_draft_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::draft::NewDraft> {
	use mintworks_invoice::draft::{NewDraft, Party};
	let o = object(v, "a draft")?;
	let mut d = NewDraft {
		request_id: str_of(&o, "requestId")?,
		source_ref: str_of(&o, "sourceRef")?,
		..Default::default()
	};
	if let Some(uid) = str_of(&o, "partyUid")? {
		d.billing_party = Party::Uid(PartyId::parse(&uid).map_err(ScriptError)?);
	}
	if let Some(lines) = get(&o, "lines") {
		let lines = lines
			.borrow_ref::<rune::runtime::Vec>()
			.map_err(|_| bad("lines must be a list"))?;
		for line in lines.iter() {
			d.lines.push(line_of(line, cur)?);
		}
	}
	d.discount = get(&o, "discount").map(|v| discount_of(v, cur)).transpose()?;
	d.payment_method = get(&o, "paymentMethod").map(|v| de(v, "paymentMethod")).transpose()?;
	d.currency = get(&o, "currency").map(|v| de(v, "currency")).transpose()?;
	d.fulfilment_date = str_of(&o, "fulfilmentDate")?;
	d.due_date = str_of(&o, "dueDate")?;
	d.period_start = str_of(&o, "periodStart")?;
	d.period_end = str_of(&o, "periodEnd")?;
	d.notes = str_of(&o, "notes")?;
	d.series_code = str_of(&o, "seriesCode")?;
	d.doc_lang = str_of(&o, "docLang")?;
	d.keep_draft = get(&o, "keepDraft").map(|v| de(v, "keepDraft")).transpose()?.unwrap_or(false);
	Ok(d)
}

/// A draft's own `currency` field, read ahead of the full parse because its amounts are checked
/// against the currency it resolves to.
fn asked_currency(v: &Value) -> R<Option<CurrencyCode>> {
	let o = object(v, "a draft")?;
	get(&o, "currency").map(|v| de(v, "currency")).transpose()
}

fn service_def_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::store::ServiceDef> {
	let o = object(v, "a service")?;
	Ok(mintworks_invoice::store::ServiceDef {
		code: req_str(&o, "code")?,
		name: req_str(&o, "name")?,
		description: str_of(&o, "description")?,
		unit: req_str(&o, "unit")?,
		unit_price: get(&o, "unitPrice")
			.filter(|v| !is_unit(v))
			.map(|v| money_in(v, cur))
			.transpose()?,
		vat_code: de(need(&o, "vatCode")?, "vatCode")?,
		name_en: str_of(&o, "nameEn")?,
		prices: prices_of(&o)?,
		product: get(&o, "product").map(|v| de(v, "product")).transpose()?,
	})
}

/// `prices: [#{currency, unitPrice}]`, replace-all; absent or `()` keeps the stored ones.
fn prices_of(o: &Object) -> R<Option<Vec<mintworks_invoice::store::ServicePrice>>> {
	let Some(v) = get(o, "prices") else {
		return Ok(None);
	};
	let list = v.borrow_ref::<rune::runtime::Vec>().map_err(|_| bad("prices must be a list"))?;
	list.iter()
		.map(|p| {
			let p = object(p, "a price")?;
			let currency: CurrencyCode = de(need(&p, "currency")?, "currency")?;
			let unit_price = money_in(need(&p, "unitPrice")?, &currency)?;
			Ok(mintworks_invoice::store::ServicePrice { currency, unit_price })
		})
		.collect::<R<Vec<_>>>()
		.map(Some)
}

fn service_patch_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::store::ServicePatch> {
	let o = object(v, "a service patch")?;
	Ok(mintworks_invoice::store::ServicePatch {
		code: patch_of(&o, "code")?,
		name: str_of(&o, "name")?,
		description: patch_of(&o, "description")?,
		unit: str_of(&o, "unit")?,
		// Absent keeps the price, `()` clears it (a priceless item).
		unit_price: patch_by(&o, "unitPrice", |v| money_in(v, cur))?,
		vat_code: get(&o, "vatCode").map(|v| de(v, "vatCode")).transpose()?,
		active: get(&o, "active").map(|v| de(v, "active")).transpose()?,
		name_en: patch_of(&o, "nameEn")?,
		prices: prices_of(&o)?,
		product: get(&o, "product").map(|v| de(v, "product")).transpose()?,
	})
}

fn line_patch_of(v: &Value, cur: &CurrencyCode) -> R<mintworks_invoice::service_api::LinePatch> {
	let o = object(v, "a line patch")?;
	Ok(mintworks_invoice::service_api::LinePatch {
		description: str_of(&o, "description")?,
		qty: get(&o, "qty").map(qty_of).transpose()?,
		unit_price: patch_by(&o, "unitPrice", |v| money_in(v, cur))?,
		vat_code: get(&o, "vatCode").map(|v| de(v, "vatCode")).transpose()?,
		discount: tri(&o, "discount", |v| discount_of(v, cur))?,
		discount_description: tri(&o, "discountDescription", string_of)?,
		note: tri(&o, "note", string_of)?,
		product: get(&o, "product").map(|v| de(v, "product")).transpose()?,
	})
}

/// `InvoicePatch` is the one patch type that is **not** `rename_all = "camelCase"`, and its
/// `billing_party_id` is an internal key, so it is built by hand rather than deserialized.
/// The party and the currency ride beside it, which is what `patch_by_uid` takes.
fn invoice_patch_of(
	v: &Value,
) -> R<(Option<String>, Option<CurrencyCode>, mintworks_invoice::store::InvoicePatch)> {
	let o = object(v, "an invoice patch")?;
	let patch = mintworks_invoice::store::InvoicePatch {
		billing_party_id: None,
		payment_method: get(&o, "paymentMethod").map(|v| de(v, "paymentMethod")).transpose()?,
		fulfilment_date: patch_of(&o, "fulfilmentDate")?,
		due_date: patch_of(&o, "dueDate")?,
		period_start: patch_of(&o, "periodStart")?,
		period_end: patch_of(&o, "periodEnd")?,
		notes: patch_of(&o, "notes")?,
		keep_draft: get(&o, "keepDraft").map(|v| de(v, "keepDraft")).transpose()?,
		// `()` falls back to the seller's default series.
		series_code: patch_of(&o, "seriesCode")?,
		// `()` returns to the party's language; absent and a new party re-derive it.
		doc_lang: patch_of(&o, "docLang")?,
		currency: None,
		rate_e6: None,
		discount_value: None,
	};
	let party = str_of(&o, "partyUid")?;
	let currency = get(&o, "currency").map(|v| de(v, "currency")).transpose()?;
	Ok((party, currency, patch))
}

// ----------------------------------------------------------------- result plumbing

/// `ServiceView::of` and `CurrencyView::of` are private in a `pub(crate)` module, so these two
/// shapes are written out here. A `pub use` cannot widen a function's visibility.
fn service_json(s: &mintworks_invoice::store::Service, cur: &CurrencyCode) -> Json {
	json!({
		"uid": s.uid.as_str(),
		"code": s.code,
		"name": s.name,
		"description": s.description,
		"unit": s.unit,
		"unitPrice": s.unit_price.map(|m| m.to_wire(cur)),
		"currency": cur,
		"vatCode": s.vat_code,
		"active": s.active,
		"product": s.product,
		"createdAt": s.created_at,
		"updatedAt": s.updated_at,
		"nameEn": s.name_en,
		"prices": s.prices.iter().map(|p| json!({
			"currency": p.currency.as_str(),
			"unitPrice": p.unit_price.to_wire(&p.currency),
		})).collect::<Vec<_>>(),
	})
}

/// Every amount carries its own bucket's currency: nothing in the aggregate converts, so a
/// bucket rendered with any other currency would be a wrong number, not a wrong label.
fn summary_json(s: &mintworks_invoice::store::InvoiceSummary) -> Json {
	json!({
		"statuses": s.statuses.iter().map(|b| json!({
			"status": b.status.as_str(),
			"currency": b.currency.as_str(),
			"count": b.count,
			"net": b.net.to_wire(&b.currency),
			"vat": b.vat.to_wire(&b.currency),
			"gross": b.gross.to_wire(&b.currency),
			"paid": b.paid.to_wire(&b.currency),
		})).collect::<Vec<_>>(),
		"months": s.months.iter().map(|b| json!({
			"month": b.month,
			"currency": b.currency.as_str(),
			"count": b.count,
			"gross": b.gross.to_wire(&b.currency),
			"paid": b.paid.to_wire(&b.currency),
		})).collect::<Vec<_>>(),
		"overdue": s.overdue.iter().map(|b| json!({
			"currency": b.currency.as_str(),
			"count": b.count,
			"outstanding": b.outstanding.to_wire(&b.currency),
		})).collect::<Vec<_>>(),
		"paidThisMonth": s.paid_this_month.iter().map(|(cur, paid)| paid.to_wire(cur))
			.collect::<Vec<_>>(),
	})
}

fn revenue_json(year: i32, today: &str, months: &[mintworks_invoice::store::RevenueMonth]) -> Json {
	let huf = CurrencyCode::from_trusted("HUF".to_owned());
	json!({
		"year": year,
		"today": today,
		"months": months.iter().map(|m| json!({
			"month": m.month,
			"invoiced": m.invoiced_huf.to_wire(&huf),
			"received": m.received_huf.to_wire(&huf),
			"outstanding": m.outstanding_huf.to_wire(&huf),
		})).collect::<Vec<_>>(),
	})
}

fn currency_json(c: &mintworks_invoice::currency::Currency, rate_e6: Option<i64>) -> Json {
	json!({
		"code": c.code,
		"priceRoundStep": c.price_round_step,
		"cashRoundStep": c.cash_round_step,
		"mode": match c.mode {
			mintworks_invoice::currency::RateMode::Fixed => "FIXED",
			mintworks_invoice::currency::RateMode::Official => "OFFICIAL",
		},
		"fixedRateE6": c.fixed_rate_e6,
		"feeBp": c.fee_bp,
		"enabled": c.enabled,
		"rateE6": rate_e6,
	})
}

/// The org's base currency, which is the scale a catalogue price is rendered at — a `services`
/// row carries no currency of its own.
async fn catalogue_currency(
	inv: &mintworks_invoice::service_api::Invoices,
	ctx: &Ctx,
) -> R<CurrencyCode> {
	Ok(inv.base_currency(ctx).await.map_err(ScriptError)?.code)
}

/// Every invoice result crosses as the same `InvoiceView` the HTTP surface serves.
async fn invoice_json(
	inv: &mintworks_invoice::service_api::Invoices,
	ctx: &Ctx,
	invoice: mintworks_invoice::store::Invoice,
	with_lines: bool,
) -> R<Json> {
	let full = inv.hydrate(ctx, invoice, with_lines).await.map_err(ScriptError)?;
	let view = mintworks_invoice::routes::InvoiceView::of(full);
	serde_json::to_value(view)
		.map_err(|e| ScriptError(error::runtime(format!("invoice is not representable: {e}"))))
}

async fn resolve_service(
	inv: &mintworks_invoice::service_api::Invoices,
	ctx: &Ctx,
	id_or_code: &str,
) -> R<String> {
	if looks_like_uid(id_or_code) {
		ServiceId::parse(id_or_code).map_err(ScriptError)?;
		return Ok(id_or_code.to_string());
	}
	let svc = inv.service_by_code(ctx, id_or_code).await.map_err(ScriptError)?;
	Ok(svc.uid.as_str().to_string())
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["invoice"])?;
	m.function_meta(download_link)?;
	m.function_meta(set_mail_optout)?;
	m.function_meta(mails)?;
	m.function_meta(mail_auto)?;
	m.function_meta(list_services)?;
	m.function_meta(search_services)?;
	m.function_meta(service)?;
	m.function_meta(create_service)?;
	m.function_meta(update_service)?;
	m.function_meta(sync_services)?;
	m.function_meta(bulk_services)?;
	m.function_meta(list_parties_page)?;
	m.function_meta(party)?;
	m.function_meta(create_party)?;
	m.function_meta(update_party)?;
	m.function_meta(bulk_parties)?;
	m.function_meta(delete_party)?;
	m.function_meta(draft)?;
	m.function_meta(issue_now)?;
	m.function_meta(add_line)?;
	m.function_meta(edit_line)?;
	m.function_meta(remove_line)?;
	m.function_meta(patch)?;
	m.function_meta(delete_draft)?;
	m.function_meta(issue)?;
	m.function_meta(issue_opts)?;
	m.function_meta(storno)?;
	m.function_meta(correct)?;
	m.function_meta(record_payment)?;
	m.function_meta(timeline)?;
	m.function_meta(counts)?;
	m.function_meta(mark_paid)?;
	m.function_meta(invoice)?;
	m.function_meta(full)?;
	m.function_meta(list_full)?;
	m.function_meta(summary)?;
	m.function_meta(revenue)?;
	m.function_meta(tax_limits)?;
	m.function_meta(document)?;
	m.function_meta(list_currencies)?;
	m.function_meta(currency)?;
	m.function_meta(org_currencies)?;
	m.function_meta(set_org_currency)?;
	m.function_meta(vies)?;
	m.function_meta(invoice_currency)?;
	m.function_meta(base_currency)?;
	m.function_meta(seller)?;
	m.function_meta(require_seller_admin)?;
	m.function_meta(series)?;
	m.function_meta(issue_plan)?;
	m.function_meta(fulfilment_58)?;
	m.function_meta(doc_lang)?;
	m.function_meta(check_period)?;
	m.function_meta(seller_draft)?;
	m.function_meta(put_seller)?;
	m.function_meta(save_seller_draft)?;
	m.function_meta(publish_seller)?;
	m.function_meta(sync_seller)?;
	Ok(m)
}

#[cfg(test)]
mod tests {
	use super::*;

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

	#[test]
	fn patch_of_tells_absent_null_and_value_apart() {
		let o = obj(&[("cleared", unit()), ("set", text("x"))]);
		assert!(matches!(patch_of::<String>(&o, "missing").unwrap(), Patch::Undefined));
		assert!(matches!(patch_of::<String>(&o, "cleared").unwrap(), Patch::Null));
		let Patch::Value(v) = patch_of::<String>(&o, "set").unwrap() else {
			panic!("a present value did not decode as one");
		};
		assert_eq!(v, "x");
	}

	#[test]
	fn tri_tells_absent_null_and_value_apart() {
		let o = obj(&[("cleared", unit()), ("set", text("x"))]);
		assert_eq!(tri(&o, "missing", string_of).unwrap(), None);
		assert_eq!(tri(&o, "cleared", string_of).unwrap(), Some(None));
		assert_eq!(tri(&o, "set", string_of).unwrap(), Some(Some("x".to_owned())));
	}

	#[test]
	fn patch_by_tells_absent_null_and_value_apart() {
		let o = obj(&[("cleared", unit()), ("set", text("x"))]);
		assert_eq!(patch_by(&o, "missing", string_of).unwrap(), Patch::Undefined);
		assert_eq!(patch_by(&o, "cleared", string_of).unwrap(), Patch::Null);
		assert_eq!(patch_by(&o, "set", string_of).unwrap(), Patch::Value("x".to_owned()));
	}

	/// `money(…)` is the only door: a Rune float can never become an amount, and a currency that
	/// is not three ASCII letters never reaches a row.
	#[test]
	fn an_amount_is_never_a_float_and_never_an_unparsed_currency() {
		assert!(money_of(&rune::to_value(1.5f64).unwrap()).is_err());
		assert!(money_of(&text("12500.00")).is_err());
		assert!(Money::new("12500.00", "EURO").is_err());
		assert!(Money::new("12.500", "HUF").is_err());

		let ok = rune::to_value(Money::new("12500.00", "HUF").unwrap()).unwrap();
		let (amount, currency) = money_of(&ok).unwrap();
		assert_eq!(amount.0, 1_250_000);
		assert_eq!(currency.as_str(), "HUF");

		let eur = CurrencyCode::from_trusted("EUR".to_owned());
		assert!(money_in(&ok, &eur).is_err());
		assert_eq!(money_in(&ok, &currency).unwrap().0, 1_250_000);
	}

	#[test]
	fn a_qty_is_never_a_float_either() {
		assert!(qty_of(&rune::to_value(2.5f64).unwrap()).is_err());
		assert_eq!(
			qty_of(&rune::to_value(Qty::new("2.5").unwrap()).unwrap()).unwrap().0,
			2_500_000
		);
	}

	#[test]
	fn only_a_prefixed_ulid_looks_like_a_uid() {
		assert!(looks_like_uid("inv_01JCZ5X8K9N7QW3M6R2T4V8Y0A"));
		// An external id is not one by accident: lowercase, the wrong length and no prefix all
		// resolve as a `code` instead.
		assert!(!looks_like_uid("inv_01jcz5x8k9n7qw3m6r2t4v8y0a"));
		assert!(!looks_like_uid("inv_01JCZ5X8K9N7QW3M6R2T4V8Y0"));
		assert!(!looks_like_uid("01JCZ5X8K9N7QW3M6R2T4V8Y0A"));
		assert!(!looks_like_uid("ACME-2024"));
	}
}

// vim: ts=4
