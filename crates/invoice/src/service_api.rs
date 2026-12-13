// SPDX-License-Identifier: MPL-2.0
//! `Invoices` — the service handle a consumer application bills its users through.
//!
//! Every method takes `&Ctx` first and derives its permission from `ctx.actor`, never from how it
//! was reached, so a consumer route that forgets a middleware cannot leak data. A `User` is
//! confined to `ctx.org_id` and another org's row reads as [`Error::NotFound`], never `403` —
//! the API does not confirm that it exists.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use mintworks_core::alert::{Alert, Severity};
use mintworks_core::app::App;
use mintworks_core::audit;
use mintworks_core::ctx::Ctx;
use mintworks_core::prelude::*;
use mintworks_core::refs::{CreateRef, Refs};
use mintworks_core::store::Role;

use crate::catalog;
use crate::currency::{self, Currency};
use crate::draft::{self, Line, NewDraft, Party};
use crate::filing::{FilingProbe, FilingSummary};
use crate::ids::{InvoiceId, PartyId, ServiceId};
use crate::issue;
use crate::mail;
use crate::money::{Discount, discount_of};
use crate::numbering::{
	self, check_dates, check_patch_dates, check_period, check_range, resolved_today,
};
use crate::pricing;
use crate::routes::{InvoicePatchBody, LineBody, LinePatchBody, NewDraftBody, PreviewBody};
use crate::store::{
	BillingParty, Buyer, Invoice, InvoiceDocument, InvoiceFilter, InvoiceKind, InvoiceLine,
	InvoiceMail, InvoicePatch, InvoiceStatus, InvoiceStore, InvoiceSummary, InvoiceVatGroup,
	ListedParty, MailCaps, MailKind, MailProblem, MailQueued, MailStatus, NavState, NewInvoice,
	NewMail, OrgCurrency, PartyFilter, PartyPatch, PaymentMethod, ResendCaps, RevenueMonth, Seller,
	SellerSeries, SellerVersion, SellerVersionPatch, SeriesPatch, Service, ServiceDef,
	ServicePatch,
};
use crate::storno;
use crate::taxrule::determine;
use crate::vat::VatCode;

/// Reaches the application's store.
///
/// The application registers it with
/// `AppBuilder::extension(Arc::new(store) as Arc<dyn InvoiceStore>)`; this crate goes
/// through here rather than being generic over the store.
pub fn store(app: &App) -> ClResult<Arc<dyn InvoiceStore>> {
	app.extensions.get::<Arc<dyn InvoiceStore>>().cloned().ok_or_else(no_store)
}

/// The [`Buyer`] of each org in `org_ids`, keyed by org id; duplicates are fine.
pub async fn buyers_by_org(
	app: &App,
	org_ids: impl IntoIterator<Item = i64>,
) -> ClResult<HashMap<i64, Buyer>> {
	let mut ids: Vec<i64> = org_ids.into_iter().collect();
	ids.sort_unstable();
	ids.dedup();
	Ok(store(app)?.buyers(&ids).await?.into_iter().collect())
}

fn no_store() -> Error {
	Error::internal("mintworks-invoice: no InvoiceStore was registered on the app")
}

/// The party write paths' one validation gate: an ISO-3166 alpha-2 country and a
/// NAV-filable `customerName`.
///
/// The country is *rewritten* to the normalised form rather than only checked, so the stored
/// column is always uppercase alpha-2 — `taxrule::BuyerZone::of` and `mintworks-nav`'s
/// `base:countryCode` both depend on that, and the store is the last place either can be
/// fixed. The store trait takes a `&PartyPatch`, so this returns an owned corrected copy.
fn checked_party(patch: &PartyPatch) -> ClResult<PartyPatch> {
	check_terms(patch.payment_days.value().copied(), patch.payment_method.value().copied())?;
	let mut patch = patch.clone();
	checked_emails(&mut patch)?;
	if patch.kind == Some(crate::store::PartyKind::Person) {
		clear_tax_fields(&mut patch);
	}
	if let Some(country) = &patch.country {
		patch.country = Some(crate::party::normalise_country(country)?);
	}
	if let Some(name) = &patch.name {
		crate::store::bounded_text("name", name, crate::store::MAX_PARTY_NAME)?;
	}
	// The address reaches NAV through the frozen buyer snapshot. `MAX_ADDRESS_TEXT`, not
	// `MAX_PARTY_NAME`: these are NAV's `SimpleText255NotBlankType`, so an over-long street
	// failed the schema on a numbered, immutable invoice. The postcode is a pattern.
	for (field, value) in [("city", &patch.city), ("street", &patch.street)] {
		if let Patch::Value(v) = value {
			crate::store::bounded_text(field, v, crate::store::MAX_ADDRESS_TEXT)?;
		}
	}
	if let Patch::Value(v) = &patch.postcode {
		patch.postcode = Patch::Value(crate::store::checked_postcode(v)?);
	}
	// Normalised, not merely bounded: `communityVatNumber` is `[A-Z]{2}[0-9A-Z]{2,13}`, so a
	// spaced `"DE 811569869"` cleared a length check and was then rejected on every filing
	// attempt — against a frozen buyer snapshot on an invoice that already has a number.
	if let Patch::Value(v) = &patch.eu_vat_id {
		let (full, _, _) = crate::vies::normalise(v)?;
		patch.eu_vat_id = Patch::Value(full);
	}
	if let Patch::Value(v) = &patch.tax_number {
		crate::store::bounded_text("taxNumber", v, crate::store::MAX_THIRD_STATE_TAX_ID)?;
	}
	// A length bound is the wrong rule: `base:TaxNumberType` takes the first 8 *digits* as
	// `base:taxpayerId`, so filing-time's check runs here too, where the party is still
	// correctable. Filed as `groupMemberTaxNumber`, so it carries `vat_code_ok` as well.
	if let Patch::Value(v) = &patch.group_tax_no {
		crate::store::bounded_text("groupTaxNo", v, crate::store::MAX_THIRD_STATE_TAX_ID)?;
		let digits = issue::tax_digits(v);
		if digits.len() < crate::store::MIN_TAX_NUMBER_DIGITS {
			return Err(bad_text(format!(
				"groupTaxNo has fewer than {} digits",
				crate::store::MIN_TAX_NUMBER_DIGITS
			)));
		}
		if !issue::vat_code_ok(&digits) {
			return Err(bad_text("the 9th digit of groupTaxNo must be 1-5".into()));
		}
	}
	if let Patch::Value(v) = &patch.doc_lang {
		check_doc_lang(v)?;
	}
	Ok(patch)
}

/// A private person (kind P) carries no tax identifiers: ones sent anyway (hidden fields, a stale
/// column) are stored as `NULL`, not refused. The store does the same for a kind-less patch on a
/// stored person (`InvoiceStore::update_party`); both halves are needed.
fn clear_tax_fields(patch: &mut PartyPatch) {
	patch.tax_number = Patch::Null;
	patch.eu_vat_id = Patch::Null;
	patch.group_tax_no = Patch::Null;
}

/// The document languages a party, a draft or a draft patch may name.
fn check_doc_lang(v: &str) -> ClResult<()> {
	if matches!(v, "hu" | "en" | "hu-en") {
		Ok(())
	} else {
		Err(bad_text(format!("docLang must be 'hu', 'en' or 'hu-en', not '{v}'")))
	}
}

fn bad_text(msg: String) -> Error {
	Error::coded(StatusCode::BAD_REQUEST, "E-INV-BAD-TEXT", msg)
}

/// The I/O-free checks of a draft body, shared by `draft` and `prepare_draft`.
fn check_draft_fields(req: &NewDraft) -> ClResult<()> {
	check_dates([req.fulfilment_date.as_deref(), req.due_date.as_deref()])?;
	check_range(req.fulfilment_date.as_deref())?;
	check_period(
		req.period_start.as_deref(),
		req.period_end.as_deref(),
		req.fulfilment_date.as_deref(),
	)?;
	check_notes(req.notes.as_deref())?;
	if let Some(v) = &req.request_id {
		crate::store::bounded_text("requestId", v, crate::store::MAX_REQUEST_REF)?;
	}
	if let Some(v) = &req.source_ref {
		crate::store::bounded_text("sourceRef", v, crate::store::MAX_REQUEST_REF)?;
	}
	if let Some(lang) = &req.doc_lang {
		check_doc_lang(lang)?;
	}
	check_method(req.payment_method)
}

fn bad_seller(code: &'static str, msg: String) -> Error {
	Error::coded(StatusCode::BAD_REQUEST, code, msg)
}

/// The seller-version write paths' validation gate — the buyer side's own rules, run on the
/// seller's fields so the two cannot drift, plus the normalisation `checked_party` applies.
///
/// Run on **save**, not only on publish: `mintworks_nav::auth::check_seller` used to be the first
/// thing that ever looked at these, and by then a bad value had already booted, issued
/// numbered invoices and faulted every filing against a refusal that can never change. What is
/// still absent is allowed here — a half-filled draft is savable; [`complete_seller_version`]
/// is what refuses to make one live.
fn checked_seller_version(patch: &SellerVersionPatch) -> ClResult<SellerVersionPatch> {
	let mut patch = patch.clone();
	if let Some(country) = &patch.country {
		patch.country = Some(crate::party::normalise_country(country)?);
	}
	if let Some(name) = &patch.name {
		crate::store::bounded_text("name", name, crate::store::MAX_PARTY_NAME)?;
	}
	// `supplierAddress`'s `city` and the street are `SimpleText255NotBlankType`, the same
	// bound the buyer's address carries, and the postcode is a pattern.
	for (field, value) in [("city", &patch.city), ("street", &patch.street)] {
		if let Some(v) = value {
			crate::store::bounded_text(field, v, crate::store::MAX_ADDRESS_TEXT)
				.map_err(|e| bad_seller("E-INV-SELLER-ADDRESS", e.to_string()))?;
		}
	}
	if let Some(v) = &patch.postcode {
		patch.postcode = Some(
			crate::store::checked_postcode(v)
				.map_err(|e| bad_seller("E-INV-SELLER-ADDRESS", e.to_string()))?,
		);
	}
	// Normalised, not merely bounded: `communityVatNumber` is `[A-Z]{2}[0-9A-Z]{2,13}`, so a
	// spaced `"DE 811569869"` clears a length check and is then rejected on every filing.
	if let Patch::Value(v) = &patch.eu_vat_id {
		let (full, _, _) = crate::vies::normalise(v)?;
		patch.eu_vat_id = Patch::Value(full);
	}
	// `base:TaxNumberType` takes the first 8 *digits* as `base:taxpayerId` and digit 9 as
	// `base:vatCode`, which `common.xsd` restricts to `[1-5]` — a length bound is the wrong
	// rule. Both figures reach `mintworks_nav::xml::Xml::tax_number`, so both carry it.
	for (field, value) in [
		("taxNumber", patch.tax_number.as_ref()),
		("groupMemberTaxNo", patch.group_member_tax_no.value()),
	] {
		let Some(value) = value else { continue };
		crate::store::bounded_text(field, value, crate::store::MAX_THIRD_STATE_TAX_ID)
			.map_err(|e| bad_seller("E-INV-SELLER-TAXNUMBER", e.to_string()))?;
		let digits = issue::tax_digits(value);
		if digits.len() < crate::store::MIN_TAX_NUMBER_DIGITS {
			return Err(bad_seller(
				"E-INV-SELLER-TAXNUMBER",
				format!("{field} has fewer than {} digits", crate::store::MIN_TAX_NUMBER_DIGITS),
			));
		}
		if !issue::vat_code_ok(&digits) {
			return Err(bad_seller(
				"E-INV-SELLER-TAXNUMBER",
				format!("the 9th digit of {field} must be 1-5"),
			));
		}
	}
	if let Some(scheme) = &patch.vat_scheme
		&& !matches!(scheme.as_str(), "NORMAL" | "ALANYI_MENTES")
	{
		return Err(bad_text(format!("unknown vatScheme '{scheme}'")));
	}
	if let Some(regime) = &patch.income_regime
		&& !matches!(regime.as_str(), "NONE" | "KATA" | "ATALANY")
	{
		return Err(bad_text(format!("unknown incomeRegime '{regime}'")));
	}
	if let Patch::Value(pct) = patch.expense_ratio_pct
		&& !matches!(pct, 40 | 45 | 50 | 80 | 90)
	{
		return Err(bad_text(format!("expenseRatioPct must be 40, 45, 50, 80 or 90, not {pct}")));
	}
	numbering::check_dates([patch.regime_since.value().map(String::as_str)])?;
	if let Patch::Value(y) = patch.prior_revenue_year
		&& !(2000..=2100).contains(&y)
	{
		return Err(bad_text(format!("priorRevenueYear {y} is out of range")));
	}
	if let Patch::Value(huf) = patch.prior_revenue_huf {
		if huf < 0 {
			return Err(bad_text("priorRevenue must not be negative".into()));
		}
		bounded(huf)?;
	}
	// Branding (rendered by the PDF template): lowercase `#rrggbb` only, so the template can
	// splice it in unescaped. `logo_blob` is checked by [`Invoices::hold_logo`], which needs I/O.
	if let Patch::Value(v) = &patch.accent
		&& !(v.len() == 7
			&& v.starts_with('#')
			&& v[1..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
	{
		return Err(bad_text(format!("accent must be '#rrggbb' in lowercase hex, not '{v}'")));
	}
	if let Patch::Value(v) = &patch.email {
		checked_email(v)?;
	}
	Ok(patch)
}

fn draft_has_amounts(req: &NewDraft) -> bool {
	matches!(req.discount, Some(Discount::Amount(_)))
		|| req
			.lines
			.iter()
			.any(|l| l.unit_price.is_some() || matches!(l.discount, Some(Discount::Amount(_))))
}

fn checked_email(v: &str) -> ClResult<()> {
	crate::store::bounded_text("email", v, MAX_EMAIL)?;
	// `check_address` passes "" and whitespace; clearing is `Patch::Null`, not "".
	let bad = || bad_text(format!("'{v}' is not an email address"));
	if v.is_empty() || v.chars().any(char::is_whitespace) {
		return Err(bad());
	}
	mintworks_core::settings::check_address(v).map_err(|_| bad())
}

/// The most addresses one party (or one mail's Cc) carries.
pub const MAX_PARTY_EMAILS: usize = 10;

/// An `email`-only patch as `emails`: `null` clears the list, a value replaces the head and keeps
/// `tail` — the stored list past its head on update, `None` on create.
fn expand_email(patch: &mut PartyPatch, tail: Option<&[String]>) {
	if !patch.emails.is_undefined() || patch.email.is_undefined() {
		return;
	}
	// A blank `email` is a clear: the forms send `""` for an emptied field.
	let head = patch.email.value().filter(|e| !e.trim().is_empty());
	patch.emails = head.map_or(Patch::Null, |head| {
		Patch::Value(std::iter::once(head).chain(tail.unwrap_or_default()).cloned().collect())
	});
	patch.email = Patch::Undefined;
}

/// Normalises `emails` (trimmed, validated, case-insensitively deduplicated, at most
/// [`MAX_PARTY_EMAILS`]) and pins `email` to its head. The caller has already expanded an
/// `email`-only patch into `emails`, so here `email` set means it was sent alongside.
fn checked_emails(patch: &mut PartyPatch) -> ClResult<()> {
	let list = match &patch.emails {
		Patch::Undefined => return Ok(()),
		Patch::Null => Vec::new(),
		Patch::Value(v) => v.clone(),
	};
	let mut out: Vec<String> = Vec::with_capacity(list.len());
	for raw in &list {
		let e = raw.trim();
		checked_email(e)?;
		if !out.iter().any(|o| o.eq_ignore_ascii_case(e)) {
			out.push(e.to_owned());
		}
	}
	if out.len() > MAX_PARTY_EMAILS {
		return Err(bad_text(format!("at most {MAX_PARTY_EMAILS} emails")));
	}
	let head = out.first().cloned();
	if let Some(e) = patch.email.as_option()
		&& e.map(|e| e.trim()).filter(|e| !e.is_empty()) != head.as_deref()
	{
		return Err(bad_text("email must equal emails[0]".into()));
	}
	patch.email = head.map_or(Patch::Null, Patch::Value);
	patch.emails = Patch::Value(out);
	Ok(())
}

/// A stored blob's bytes (an issued PDF, read before its `DOWNLOAD` audit so a missing
/// file records no download; a seller logo).
async fn read_document(path: &std::path::Path) -> ClResult<Vec<u8>> {
	tokio::fs::read(path).await.map_err(|e| {
		Error::Unavailable(format!("mintworks-invoice: reading {}: {e}", path.display()))
	})
}

/// RFC 5321's path limit.
const MAX_EMAIL: usize = 254;

/// The `blob_refs` holder every seller logo (version or series) is claimed under; a pin.
pub const LOGO_HOLDER_PREFIX: &str = "invoice-logo:";

const LOGO_MIMES: [&str; 3] = ["image/png", "image/jpeg", crate::pdf::SVG_MIME];

/// Whether a logo's bytes are the `mime` it claims; the SVG parse runs off the async runtime.
async fn logo_bytes_match(mime: &str, bytes: axum::body::Bytes) -> ClResult<bool> {
	if mime == crate::pdf::SVG_MIME {
		return crate::pdf::svg_ok(bytes).await;
	}
	Ok(mintworks_core::blob::sniff_image(&bytes) == Some(mime))
}

/// Whether the blob at `path` is the logo `mime` claims: a raster by its magic bytes, an SVG
/// parsed whole off the runtime.
async fn logo_file_matches(path: &std::path::Path, mime: &str) -> ClResult<bool> {
	let io = |e: std::io::Error| Error::internal(format!("logo: {e}"));
	if mime == crate::pdf::SVG_MIME {
		return crate::pdf::svg_ok(tokio::fs::read(path).await.map_err(io)?.into()).await;
	}
	Ok(mintworks_core::blob::sniff_image(&read_head(path).await.map_err(io)?) == Some(mime))
}

fn logo_holder(org: i64) -> String {
	format!("{LOGO_HOLDER_PREFIX}{org}")
}

/// A ratio is judged against the regime it lands on, stored or patched: `merged` would
/// otherwise silently drop one sent without `ATALANY`. Cash accounting likewise: an alanyi
/// adómentes seller charges no VAT, so Áfa tv. 196/B. § has nothing to defer.
fn check_regime_fields(patch: &SellerVersionPatch, base: Option<&SellerVersion>) -> ClResult<()> {
	let merged = patch.merged(base);
	if patch.expense_ratio_pct.value().is_some() && merged.income_regime != "ATALANY" {
		return Err(bad_text("expenseRatioPct needs incomeRegime 'ATALANY'".into()));
	}
	if merged.cash_accounting && merged.vat_scheme != "NORMAL" {
		return Err(bad_text("cashAccounting needs vatScheme 'NORMAL'".into()));
	}
	Ok(())
}

/// The fields `mintworks_nav::xml::supplier_info` emits unconditionally. Checked at publish, which
/// is the last moment before an invoice can freeze the row: a version that reaches an invoice
/// with a blank `supplierName` fails the XSD on a document that is already immutable.
fn complete_seller_version(v: &SellerVersion) -> ClResult<()> {
	for (field, value) in [
		("name", &v.name),
		("taxNumber", &v.tax_number),
		("country", &v.country),
		("postcode", &v.postcode),
		("city", &v.city),
		("street", &v.street),
	] {
		if value.trim().is_empty() {
			return Err(bad_seller(
				"E-INV-SELLER-INCOMPLETE",
				format!("the seller has no {field}"),
			));
		}
	}
	Ok(())
}

/// Catalogue text becomes a line's `description` and `unit` on every invoice drawn from it,
/// so bound it where the row is written rather than only in `draft::price`.
///
/// `unit_price` is bounded here and not only in `catalog::money_in`: the handle is the trust
/// boundary, and a `Money` past [`mintworks_core::money::MAX_MINOR`] stored here makes `read_money`
/// reject the row, which fails every catalogue read rather than the one bad service.
fn check_service_fields(
	name: Option<&str>,
	name_en: Option<&str>,
	description: Option<&str>,
	unit: Option<&str>,
	unit_price: Option<Money>,
) -> ClResult<()> {
	use crate::store::{MAX_DESCRIPTION, MAX_UNIT, bounded_text};
	if let Some(v) = name {
		bounded_text("name", v, MAX_DESCRIPTION)?;
	}
	if let Some(v) = name_en {
		bounded_text("nameEn", v, MAX_DESCRIPTION)?;
	}
	if let Some(v) = description {
		bounded_text("description", v, MAX_DESCRIPTION)?;
	}
	if let Some(v) = unit {
		bounded_text("unit", v, MAX_UNIT)?;
	}
	if let Some(v) = unit_price {
		bounded(v.0)?;
	}
	Ok(())
}

fn check_service_def(def: &ServiceDef) -> ClResult<()> {
	check_service_fields(
		Some(&def.name),
		def.name_en.as_deref(),
		def.description.as_deref(),
		Some(&def.unit),
		def.unit_price,
	)
}

/// What to change on one line of a draft. Absent fields are left alone; `discount` is
/// `Some(None)` to clear it, and `unit_price` `Null` returns a service line to its catalogue price.
#[derive(Clone, Debug, Default)]
pub struct LinePatch {
	pub description: Option<String>,
	pub qty: Option<Qty>,
	pub unit_price: Patch<Money>,
	pub vat_code: Option<VatCode>,
	pub discount: Option<Option<Discount>>,
	pub discount_description: Option<Option<String>>,
	pub note: Option<Option<String>>,
	pub product: Option<bool>,
}

/// An invoice with the three things a renderer needs that the row does not carry. `lines`
/// and `groups` are `None` on a listing, which omits them, and `Some` on a single read.
#[derive(Clone, Debug)]
pub struct FullInvoice {
	pub invoice: Invoice,
	pub party_uid: Option<PartyId>,
	/// The invoice this `STORNO` cancels, and the `STORNO` that cancelled this one. `Invoice`
	/// holds the pairing as an internal key, and the wire shape wants both uids — without them
	/// nothing on the wire links a cancellation to what it cancelled.
	pub original_invoice_uid: Option<InvoiceId>,
	pub storno_invoice_uid: Option<InvoiceId>,
	pub lines: Option<Vec<InvoiceLine>>,
	pub groups: Option<Vec<InvoiceVatGroup>>,
	/// The rendered PDF's metadata, printed on the wire as `document` — without it a client
	/// learns whether one exists only by calling `GET …/pdf` and reading `E-INV-PDF-PENDING`.
	/// Loaded with `lines`, so a listing does not pay for it.
	pub document: Option<InvoiceDocument>,
	/// On a listing only: a single read shows the filing itself.
	pub nav_state: Option<NavState>,
	/// On a [`Invoices::list_page`] filtered by `mail_problem` only: the newest matching row.
	pub mail_problem: Option<MailProblem>,
	/// `(services.uid, services.code)` by `service_id` for the loaded lines' services.
	pub service_refs: HashMap<i64, (String, Option<String>)>,
	/// On a single read only ([`Invoices::hydrate`]): the storno gate's verdict.
	pub can_storno: Option<storno::StornoCheck>,
}

/// An invoice in the operator's cross-org view, with the org it was billed to.
#[derive(Clone, Debug)]
pub struct OperatorInvoice {
	pub full: FullInvoice,
	pub buyer_org: Option<Buyer>,
	/// On [`Invoices::operator_detail`] only.
	pub nav_filing: Option<FilingSummary>,
}

/// The draft write found a row that is no longer `DRAFT`.
pub const E_NOT_DRAFT: &str = "E-INV-NOT-DRAFT";
/// The draft has a `PENDING` gateway payment open; wait for it or abandon it.
pub const E_LOCKED: &str = "E-INV-LOCKED";

pub(crate) fn conflict(code: &'static str, msg: &'static str) -> Error {
	Error::coded(StatusCode::CONFLICT, code, msg)
}

/// The invoice-level discount off the stored column pair. Every re-price — at ISSUE and on
/// every line edit — must pass this, not `None`: `vat::compute` folds its apportioned share
/// into each `invoice_lines.discount_amount`, where it is indistinguishable from the line's
/// own discount and so cannot be recovered from the lines.
pub(crate) fn invoice_discount(invoice: &Invoice) -> ClResult<Option<Discount>> {
	crate::money::discount_of(invoice.discount_kind, invoice.discount_value)
}

/// The store reports a failed draft write as `None`/`false` without deciding why; this is where
/// that becomes an answer: the row exists, so it is no longer a draft.
fn not_draft() -> Error {
	conflict(E_NOT_DRAFT, "the invoice is no longer a draft")
}

/// A `PENDING` draft: a gateway is charging the total this invoice had when the payment opened,
/// so editing it would bill one figure and invoice another. Its own code rather than
/// `not_draft`, because the caller's move is to wait or abandon the payment, not to give up.
fn locked() -> Error {
	conflict(E_LOCKED, "a payment is open on this invoice")
}

/// A caller may choose `TRANSFER` or `CASH` (paid at issue). `CARD` means a gateway confirmed
/// the charge, so only [`Invoices::begin_card_payment`] sets it; `OTHER` has no defined flow.
fn check_method(method: Option<PaymentMethod>) -> ClResult<()> {
	match method {
		None | Some(PaymentMethod::Transfer | PaymentMethod::Cash) => Ok(()),
		Some(PaymentMethod::Card) => Err(Error::coded(
			StatusCode::BAD_REQUEST,
			"E-INV-METHOD-RESERVED",
			"CARD is set by the payment flow, not by a caller",
		)),
		Some(PaymentMethod::Other) => Err(Error::coded(
			StatusCode::BAD_REQUEST,
			"E-INV-METHOD-UNSUPPORTED",
			"only TRANSFER or CASH can be chosen as a payment method",
		)),
	}
}

/// A patched field over its stored value: the patch wins when present, null included.
fn merged<'a>(patch: &'a Patch<String>, stored: Option<&'a String>) -> Option<&'a str> {
	patch.as_option().unwrap_or(stored).map(String::as_str)
}

/// `mark_paid`/`set_paid` declare money received with no gateway behind it, which is only
/// true of a bank transfer; a card invoice is paid by `mintworks-billing`'s settle and nothing
/// else.
pub fn require_transfer(invoice: &Invoice) -> ClResult<()> {
	if invoice.payment_method == PaymentMethod::Transfer {
		return Ok(());
	}
	Err(conflict("E-INV-NOT-TRANSFER", "only a TRANSFER invoice can be marked paid by hand"))
}

/// Whether an [`InvoicePatch`] asks for anything beyond `notes`.
///
/// Destructured without `..` on purpose: a field added to [`InvoicePatch`] and missed here
/// would silently become writable on an issued invoice, and the compiler is what catches that.
fn patch_touches_more_than_notes(p: &InvoicePatch) -> bool {
	let InvoicePatch {
		billing_party_id,
		payment_method,
		fulfilment_date,
		due_date,
		notes: _,
		keep_draft,
		currency,
		rate_e6,
		discount_value,
		period_start,
		period_end,
		series_code,
		doc_lang,
	} = p;
	billing_party_id.is_some()
		|| payment_method.is_some()
		|| currency.is_some()
		|| rate_e6.is_some()
		|| discount_value.is_some()
		|| keep_draft.is_some()
		|| !fulfilment_date.is_undefined()
		|| !due_date.is_undefined()
		|| !period_start.is_undefined()
		|| !period_end.is_undefined()
		|| !series_code.is_undefined()
		|| !doc_lang.is_undefined()
}

/// The draft moved under a caller that had already re-priced it. A retry succeeds, which is
/// why this is a 409 and not a 500.
fn stale() -> Error {
	conflict("E-INV-STALE", "the draft changed while this edit was being priced")
}

/// The page ceiling, enforced in the handle: SQLite reads a negative `LIMIT` as unbounded, and
/// most consumers drive the handle from Rust without mounting a route that could clamp.
pub const MAX_PAGE_LIMIT: i64 = 200;

/// The month-series ceiling on [`Invoices::summary`]: three years of buckets, past which a
/// dashboard is asking for a report.
pub const MAX_SUMMARY_MONTHS: i64 = 36;

/// A [`NewDraft`] validated and priced, before anything is written or rendered.
struct PreparedDraft {
	party: BillingParty,
	cur: Currency,
	rate_e6: i64,
	priced_on: String,
	discount_kind: Option<crate::store::DiscountKind>,
	discount_value: Option<i64>,
	lines: Vec<crate::money::DraftLine>,
	method: PaymentMethod,
}

/// The enabled `code`. `E-CORE-VALIDATION`, not `currency::get`'s `E-INV-CURRENCY-DISABLED`: this
/// is a bad field in the request, not a draft that cannot be priced.
async fn enabled_currency(store: &dyn InvoiceStore, code: &str) -> ClResult<Currency> {
	let cur = store.currency_get(code).await?.filter(|c| c.enabled);
	cur.ok_or_else(|| Error::validation(format!("currency {code} is unknown or disabled")))
}

/// The row [`Invoices::draft`] inserts, shared with [`Invoices::preview_draft_pdf`].
fn new_invoice(org: i64, seller_id: i64, req: &NewDraft, p: &PreparedDraft) -> NewInvoice {
	NewInvoice {
		org_id: org,
		seller_id,
		billing_party_id: Some(p.party.id),
		request_id: req.request_id.clone(),
		source_ref: req.source_ref.clone(),
		kind: crate::store::InvoiceKind::Normal,
		original_invoice_id: None,
		currency: p.cur.code.clone(),
		rate_e6: p.rate_e6,
		payment_method: p.method,
		notes: req.notes.clone(),
		// Persisted so ISSUE and every later re-price apply the same discount the draft was
		// priced with.
		discount_kind: p.discount_kind,
		discount_value: p.discount_value,
		series_code: req.series_code.clone(),
		// The caller's, else the party's, refreshed on a party change; issue fills a gap.
		doc_lang: req.doc_lang.clone().or_else(|| p.party.doc_lang.clone()),
	}
}

#[derive(Clone)]
pub struct Invoices {
	pub(crate) app: App,
	store: Arc<dyn InvoiceStore>,
	/// `mintworks-nav`'s, when the nav feature registered one; `None` skips the NAV checks.
	pub(crate) probe: Option<Arc<dyn FilingProbe>>,
}

/// `409 E-INV-CARD-DATES` when a draft carries a fulfilment or due date other than today: a
/// CARD invoice is fulfilled and due on its issue date, and money taken before a later
/// fulfilment would be an advance (Áfa tv. 59. §). Must run before the gateway charge.
pub fn check_card_dates(invoice: &Invoice) -> ClResult<()> {
	check_today(
		"E-INV-CARD-DATES",
		[invoice.fulfilment_date.as_deref(), invoice.due_date.as_deref()],
	)
}

/// `409 E-INV-SELLER-CLOSED` when the draft's seller is closed. Must run before the gateway
/// charge: a charge against a draft that can never issue is money taken for nothing.
pub fn check_seller_open(seller: &Seller) -> ClResult<()> {
	issue::seller_open(seller)
}

/// `409 {code}` when any of `dates` is other than today: a CARD or CASH invoice is fulfilled,
/// due and paid on its issue date.
fn check_today(code: &'static str, dates: [Option<&str>; 2]) -> ClResult<()> {
	let today = resolved_today()?;
	if dates.into_iter().flatten().any(|d| d != today) {
		return Err(conflict(
			code,
			"a card- or cash-paid invoice is fulfilled and due on its issue date",
		));
	}
	Ok(())
}

/// A party's payment term and preferred method: 0..=36500 days, `TRANSFER` or `CASH`.
fn check_terms(days: Option<i64>, method: Option<PaymentMethod>) -> ClResult<()> {
	if days.is_some_and(|d| !(0..=36_500).contains(&d)) {
		return Err(Error::coded(
			StatusCode::BAD_REQUEST,
			"E-INV-PAYMENT-DAYS",
			"payment days must be between 0 and 36500",
		));
	}
	check_method(method)
}

impl Invoices {
	/// `E-CORE-INTERNAL` when the application registered no `Arc<dyn InvoiceStore>`; the
	/// `FilingProbe` stays optional.
	pub fn from_app(app: &App) -> ClResult<Self> {
		let probe = app.extensions.get::<Arc<dyn FilingProbe>>().cloned();
		Ok(Self { app: app.clone(), store: store(app)?, probe })
	}

	/// The filing of an issued invoice, live or stornoed. `None` when nothing is asked (no
	/// probe, test mode, not issued), `Some(Err)` when the probe failed.
	pub(crate) async fn probe_filing(
		&self,
		ctx: &Ctx,
		inv: &Invoice,
	) -> Option<ClResult<Option<FilingSummary>>> {
		Some(self.probe_for(inv)?.filing(ctx, inv.uid.as_str()).await)
	}

	/// The probe, when `inv` has a filing to ask about: issued, live or stornoed, not test mode.
	fn probe_for(&self, inv: &Invoice) -> Option<&Arc<dyn FilingProbe>> {
		let filed = !inv.test_mode
			&& matches!(
				inv.status,
				InvoiceStatus::Issued | InvoiceStatus::Paid | InvoiceStatus::Stornoed
			);
		self.probe.as_ref().filter(|_| filed)
	}

	/// The filing (`None` on a probe error, so a read never breaks) and the storno gate's
	/// verdict on it, where a probe error is `NAV_UNKNOWN`.
	pub(crate) async fn filing_and_gate(
		&self,
		ctx: &Ctx,
		inv: &Invoice,
	) -> (Option<FilingSummary>, storno::StornoCheck) {
		use storno::FilingState;
		let filing = match self.probe_filing(ctx, inv).await {
			None => return (None, storno::can_storno(inv, FilingState::NotFiling)),
			Some(Err(_)) => return (None, storno::can_storno(inv, FilingState::Unknown)),
			Some(Ok(f)) => f,
		};
		// Asked only when the answer can change the verdict: a live invoice, unconfirmed.
		let live = matches!(inv.status, InvoiceStatus::Issued | InvoiceStatus::Paid);
		let files = match (&self.probe, live && !filing.as_ref().is_some_and(storno::confirmed)) {
			(Some(probe), true) => probe.files(inv.seller_id).await.map_err(|e| {
				tracing::warn!(error = %e, invoice = %inv.uid.as_str(), "NAV connection probe failed");
			}),
			_ => Ok(true),
		};
		let check = match files {
			Ok(true) => storno::can_storno(inv, FilingState::Filing(filing.as_ref())),
			Ok(false) => storno::can_storno(inv, FilingState::NotFiling),
			Err(()) => storno::can_storno(inv, FilingState::Unknown),
		};
		(filing, check)
	}

	pub(crate) fn store(&self) -> Arc<dyn InvoiceStore> {
		Arc::clone(&self.store)
	}

	/// The invoice-currency -> HUF rate every VAT group of a non-HUF invoice has to carry
	/// (Áfa tv. 172. §). Held by construction rather than checked: `draft::price` fills each
	/// group's `vat_huf` from exactly the `Some` this returns, so a foreign-currency invoice
	/// cannot reach the store without one. `None` for HUF. Same source and dating as
	/// `issue::plan`.
	///
	/// Through [`currency::effective_rate_e6`] and not `rate_on` directly: `rate_on` demands a
	/// published `currency_rates` row, so a `mode = 'FIXED'` currency — the documented
	/// admin-set mode, and how the seeded HUF row is written — could never be invoiced, nor
	/// could anything on a deployment whose `currency.rate_source` is not `MNB`.
	///
	/// The HUF early return stays: `effective_rate_e6` would answer `1_000_000`, but a HUF
	/// invoice stores `NULL`, which is a different thing from a rate of one.
	async fn huf_rate_e6(&self, cur: &Currency, date: &str) -> ClResult<Option<i64>> {
		if cur.code == "HUF" {
			return Ok(None);
		}
		let source = self.app.settings.text("currency.rate_source").await?;
		let configured = CurrencyCode::parse(&self.app.settings.text("currency.base").await?)?;
		let max_age = self.app.settings.int("currency.max_rate_age_days").await?;
		Ok(Some(
			currency::effective_rate_e6(
				self.store().as_ref(),
				cur,
				&CurrencyCode::huf(),
				&configured,
				&source,
				date,
				max_age,
			)
			.await?,
		))
	}

	async fn audit(&self, ctx: &Ctx, entity: &str, id: Option<&str>, action: &str) {
		audit::log(&self.app.store, ctx, entity, id, action, None).await;
	}

	/// [`Self::audit`] for `ISSUE` and `STORNO`, whose rows are the Számv. tv. record of who
	/// numbered a document rather than a diagnostic. A lost one is unrecoverable — the write
	/// is past the commit — so the caller is told instead of only the log.
	async fn try_audit(
		&self,
		ctx: &Ctx,
		entity: &str,
		id: Option<&str>,
		action: &str,
	) -> ClResult<()> {
		audit::try_log(&self.app.store, ctx, entity, id, action, None).await
	}

	/// The one place in this crate a raw org id reaches
	/// [`mintworks_core::auth_mw::require_role_on`]. It takes the resolved [`Seller`] rather than
	/// an `i64` because `seller.org_id` and `ctx.org()?` are both `i64`: passing the acting org
	/// would let a customer org's admin issue under the platform's taxpayer id, with no compile
	/// error and no failing test.
	pub(crate) async fn require_seller_role(
		&self,
		ctx: &Ctx,
		seller: &Seller,
		min: Role,
	) -> ClResult<()> {
		mintworks_core::auth_mw::require_role_on(&self.app, ctx, seller.org_id, min).await
	}

	/// [`Self::require_seller_role`] for invoice documents (draft, lines, issue, pay, discard,
	/// storno, mail): an escalated ctx may also act on the seller its own org inherits. The
	/// invoice itself is still read org-scoped by the caller. Seller configuration
	/// stays on the strict gate — an escalated org request must not rewrite the parent's seller.
	pub(crate) async fn require_document_role(
		&self,
		ctx: &Ctx,
		seller: &Seller,
		min: Role,
	) -> ClResult<()> {
		if ctx.is_escalated() && self.seller_of_org(ctx).await.is_ok_and(|s| s.id == seller.id) {
			return Ok(());
		}
		self.require_seller_role(ctx, seller, min).await
	}

	/// The seller the acting org invoices under: its own `sellers` row, or the nearest
	/// ancestor's — a business unit inherits its parent company's. [`Error::NotFound`] means no
	/// org up to and including the root owns one.
	pub(crate) async fn seller_of_org(&self, ctx: &Ctx) -> ClResult<Seller> {
		self.store().seller_for_org(ctx.org()?).await?.ok_or(Error::NotFound)
	}

	/// [`Self::seller_of_org`] plus the gate, which is every seller and catalogue write.
	pub async fn seller_admin(&self, ctx: &Ctx) -> ClResult<Seller> {
		let seller = self.seller_of_org(ctx).await?;
		self.require_seller_role(ctx, &seller, Role::Admin).await?;
		Ok(seller)
	}

	/// The seller an existing invoice carries. **Not** `invoice.org_id`: that is the buyer's
	/// org, and the org allowed to mutate a document is the one whose taxpayer id is on it.
	pub(crate) async fn seller_of_invoice(&self, invoice: &Invoice) -> ClResult<Seller> {
		self.store().seller_by_id(invoice.seller_id).await?.ok_or(Error::NotFound)
	}

	// ------------------------------------------------------------ catalogue

	/// Idempotent upsert by `(org_id, services.code)` on the seller's own catalogue. Rows whose
	/// code is absent from `catalogue` are left alone — never deleted, because
	/// `invoice_lines.service_id` references them.
	pub async fn sync_services(&self, ctx: &Ctx, catalogue: &[ServiceDef]) -> ClResult<()> {
		let seller = self.seller_admin(ctx).await?;
		for def in catalogue {
			if def.code.trim().is_empty() {
				return Err(Error::validation("a synced service needs a code"));
			}
			check_service_def(def)?;
			self.check_service_prices(def.prices.as_deref()).await?;
		}
		self.store().sync_services(seller.org_id, catalogue).await?;
		self.audit(ctx, "service", None, "SYNC").await;
		Ok(())
	}

	pub async fn service_by_code(&self, ctx: &Ctx, code: &str) -> ClResult<Service> {
		let seller = self.seller_of_org(ctx).await?;
		self.store().service_by_code(seller.org_id, code).await?.ok_or(Error::NotFound)
	}

	pub async fn service(&self, ctx: &Ctx, uid: &str) -> ClResult<Service> {
		let seller = self.seller_of_org(ctx).await?;
		let uid = ServiceId::parse(uid)?;
		self.store().service_by_uid(seller.org_id, &uid).await?.ok_or(Error::NotFound)
	}

	pub async fn list_services(
		&self,
		ctx: &Ctx,
		active_only: bool,
		q: Option<&str>,
	) -> ClResult<Vec<Service>> {
		let seller = self.seller_of_org(ctx).await?;
		let q = q.map(str::trim).filter(|s| !s.is_empty());
		self.store().list_services(seller.org_id, active_only, q, MAX_PAGE_LIMIT).await
	}

	pub async fn create_service(&self, ctx: &Ctx, def: &ServiceDef) -> ClResult<Service> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		check_service_def(def)?;
		self.check_service_prices(def.prices.as_deref()).await?;
		let svc = self.store().create_service(seller.org_id, def).await?;
		self.audit(ctx, "service", Some(svc.uid.as_str()), "CREATE").await;
		Ok(svc)
	}

	pub async fn update_service(
		&self,
		ctx: &Ctx,
		uid: &str,
		patch: &ServicePatch,
	) -> ClResult<Service> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let uid = ServiceId::parse(uid)?;
		check_service_fields(
			patch.name.as_deref(),
			patch.name_en.value().map(String::as_str),
			patch.description.value().map(String::as_str),
			patch.unit.as_deref(),
			patch.unit_price.value().copied(),
		)?;
		self.check_service_prices(patch.prices.as_deref()).await?;
		let svc = self
			.store()
			.update_service(seller.org_id, &uid, patch)
			.await?
			.ok_or(Error::NotFound)?;
		self.audit(ctx, "service", Some(svc.uid.as_str()), "UPDATE").await;
		Ok(svc)
	}

	// ------------------------------------------------------------ reference data

	/// Every currency the deployment bills in. `all` also returns the disabled rows and needs
	/// `Admin` on the seller's org: a disabled currency is policy an org cannot act on.
	/// Each row carries the rate one of its units currently fetches in the base currency.
	/// A currency that has never had a rate published yields `None` rather than failing the
	/// whole listing — `E-INV-NO-RATE` is an answer about one invoice, not about a catalogue.
	pub async fn list_currencies(
		&self,
		ctx: &Ctx,
		all: bool,
	) -> ClResult<Vec<(Currency, Option<i64>)>> {
		if all {
			self.seller_admin(ctx).await?;
		}
		let base = CurrencyCode::parse(&self.app.settings.text("currency.base").await?)?;
		let source = self.app.settings.text("currency.rate_source").await?;
		let today = numbering::date_of(Timestamp::now())?;
		let mut out = Vec::new();
		let max_age = self.app.settings.int("currency.max_rate_age_days").await?;
		let store = self.store();
		for cur in currency::list(store.as_ref(), all).await? {
			let rate = currency::effective_rate_e6(
				store.as_ref(),
				&cur,
				&base,
				&base,
				&source,
				&today,
				max_age,
			)
			.await
			.ok();
			out.push((cur, rate));
		}
		Ok(out)
	}

	/// The seller org's conversion opt-ins (`org_currencies`), `code` order. Any member; a child
	/// org billing through an ancestor's seller sees `feeBp` blank.
	pub async fn org_currencies(&self, ctx: &Ctx) -> ClResult<Vec<OrgCurrency>> {
		let seller = self.seller_of_org(ctx).await?;
		let mut rows = self.store().org_currency_list(seller.org_id).await?;
		// `seller_of_org` climbs to an ancestor, whose markup a customer org must not read.
		if seller.org_id != ctx.org()? {
			for r in &mut rows {
				r.fee_bp = None;
			}
		}
		Ok(rows)
	}

	/// Check an EU VAT id with VIES, no requester id. A caller with no org (Public included) is
	/// refused: each call reaches VIES.
	pub async fn vies(&self, ctx: &Ctx, eu_vat_id: &str) -> ClResult<crate::vies::ViesResult> {
		crate::vies::check(&self.app, eu_vat_id, None, Some(ctx.org()?)).await
	}

	/// [`Self::vies`] for a form's prefill: `None` for an invalid, malformed or unanswered id.
	/// A caller with no org, or a rate-limited one, still gets the error.
	pub async fn vies_prefill(
		&self,
		ctx: &Ctx,
		eu_vat_id: &str,
	) -> ClResult<Option<crate::vies::ViesResult>> {
		ctx.org()?;
		match self.vies(ctx, eu_vat_id).await {
			Ok(v) => Ok(Some(v).filter(|v| v.valid)),
			Err(e @ Error::RateLimit(_)) => Err(e),
			Err(_) => Ok(None),
		}
	}

	/// Opt the seller org in to (or out of) converting base catalogue prices into `code`, at
	/// `fee_bp` (`None` = the currency's own; opting out with `None` keeps the stored fee). Admin,
	/// like every catalogue write. `code` must be an enabled non-base currency, else
	/// `E-CORE-VALIDATION`; it is parsed after the role check, so a non-admin learns nothing.
	pub async fn set_org_currency(
		&self,
		ctx: &Ctx,
		code: &str,
		convert: bool,
		fee_bp: Option<i64>,
	) -> ClResult<OrgCurrency> {
		let seller = self.seller_admin(ctx).await?;
		let code = CurrencyCode::parse(code)?;
		if code == currency::base(&self.app).await?.code {
			return Err(Error::validation(format!("{code} is the base currency")));
		}
		let store = self.store();
		enabled_currency(store.as_ref(), code.as_str()).await?;
		if fee_bp.is_some_and(|f| !(0..=1_000_000).contains(&f)) {
			return Err(Error::validation("feeBp must be 0..=1000000"));
		}
		let fee_bp = match fee_bp {
			None if !convert => store
				.org_currency_get(seller.org_id, code.as_str())
				.await?
				.and_then(|r| r.fee_bp),
			fee => fee,
		};
		let row = OrgCurrency { code, convert, fee_bp };
		store.org_currency_set(seller.org_id, &row).await?;
		self.audit(ctx, "org_currency", Some(row.code.as_str()), "SET").await;
		Ok(row)
	}

	/// The currency an amount in a *new* invoice's body is expressed in, resolved exactly as
	/// [`Invoices::draft`] will resolve it. A caller needs it before the draft exists, to
	/// know how many decimals the amounts it is about to send carry.
	pub async fn currency(&self, ctx: &Ctx, asked: Option<&CurrencyCode>) -> ClResult<Currency> {
		let org = ctx.org()?;
		// Not `currency_for`: its rate is resolved on *today*, while `draft` resolves on the
		// fulfilment date and freezes that one, so the rate read here was always discarded.
		draft::currency_only(&self.app, self.store().as_ref(), org, asked).await
	}

	/// The currency an existing invoice's amounts are expressed in — the same question for a
	/// draft that already has one frozen on it.
	pub async fn invoice_currency(&self, ctx: &Ctx, uid: &str) -> ClResult<Currency> {
		let invoice = self.invoice(ctx, uid).await?;
		currency::get(self.store().as_ref(), &invoice.currency).await
	}

	/// The base currency `services.unit_price` is quoted in, so a caller can render one.
	pub async fn base_currency(&self, ctx: &Ctx) -> ClResult<Currency> {
		ctx.org()?;
		currency::base(&self.app).await
	}

	/// The seller the acting org invoices under, with the `nav_*` credentials dropped here rather
	/// than by whatever renders it — the handle is the trust boundary, and a Rust consumer
	/// rendering this directly would otherwise publish the operator's NAV technical user. Code
	/// that genuinely needs them (`mintworks-nav`, `issue`, `pdf`) calls `store.seller_by_id`
	/// instead.
	pub async fn seller(&self, ctx: &Ctx) -> ClResult<catalog::SellerView> {
		// The handle is the trust boundary: `SellerView` carries the tax number and bank account,
		// and a consumer route that forgets `org_read`'s layer must not reach them.
		let seller = self.seller_of_org(ctx).await?;
		let store = self.store();
		let version = store.current_seller_version(seller.id).await?.ok_or(Error::NotFound)?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(catalog::SellerView::of(
			&seller,
			version,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		))
	}

	/// Mints or refreshes the acting org's `sellers` row — the operational half only; the
	/// statutory data is [`Self::save_seller_draft`] + [`Self::publish_seller`]. `System` only:
	/// a seller hands an org a taxpayer id, NAV credentials and a numbering counter, a boot-time
	/// grant. Idempotent; a blank `nav_base_url` falls back to `settings['nav.base_url']`.
	///
	/// # Errors
	/// `E-AUTH-FORBIDDEN` unless the framework (`require_framework`: an escalated ctx is refused);
	/// `E-CORE-CONFLICT` from the store.
	pub async fn put_seller(
		&self,
		ctx: &Ctx,
		series_code: String,
		nav_base_url: String,
	) -> ClResult<()> {
		mintworks_core::auth_mw::require_framework(ctx)?;
		let org_id = ctx.org()?;
		let store = self.store();
		// `seller_for_org` climbs to an ancestor's row, and reusing that id would ask
		// `put_seller` to move a seller between orgs, which it refuses as a conflict.
		let own = store.seller_for_org(org_id).await?.filter(|s| s.org_id == org_id);
		store
			.put_seller(&Seller {
				// `sellers.id` is not auto-assigned and there is no allocator; one seller per
				// org makes the org's own id the one choice that cannot collide.
				id: own.as_ref().map_or(org_id, |s| s.id),
				uid: own.as_ref().map_or_else(crate::ids::SellerId::generate, |s| s.uid.clone()),
				org_id,
				nav_base_url,
				// Kept: a boot refresh must not wipe the login an org stored through
				// `set_credentials`.
				nav_login: own.as_ref().and_then(|s| s.nav_login.clone()),
				series_code,
				// Insert-only in the store: a refresh never flips an existing row's mode.
				test_mode: false,
				closed_at: None,
				payment_days: None,
				created_at: own.as_ref().map_or_else(Timestamp::now, |s| s.created_at),
			})
			.await
	}

	/// The open seller edit, or `None` when there is none. `Admin` on the seller's own org, like
	/// every method below it: a draft is half-typed master data and is nobody else's business.
	pub async fn seller_draft(&self, ctx: &Ctx) -> ClResult<Option<catalog::SellerView>> {
		let seller = self.seller_admin(ctx).await?;
		let org = ctx.org()?;
		let store = self.store();
		let Some(draft) = store.draft_seller_version(seller.id).await? else {
			return Ok(None);
		};
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(Some(catalog::SellerView::of(
			&seller,
			draft,
			org,
			issued,
			self.default_payment_days().await?,
		)))
	}

	/// Write the seller edit. Opens the draft from the live version if there is none, and
	/// rewrites it in place otherwise — **an edit does not make a version**, only
	/// [`Self::publish_seller`] does, so an invoice issued mid-edit still freezes the live one.
	pub async fn save_seller_draft(
		&self,
		ctx: &Ctx,
		patch: &SellerVersionPatch,
	) -> ClResult<catalog::SellerView> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let checked = checked_seller_version(patch)?;
		self.check_tax_number_change(&seller, checked.tax_number.as_deref()).await?;
		self.hold_logo(ctx, seller.org_id, &checked.logo_blob).await?;
		let store = self.store();
		let base = match store.draft_seller_version(seller.id).await? {
			Some(v) => Some(v),
			None => store.current_seller_version(seller.id).await?,
		};
		check_regime_fields(&checked, base.as_ref())?;
		let draft = store.save_seller_version_draft(seller.id, &checked).await?;
		self.audit(ctx, "seller", Some(&draft.seller_ver.to_string()), "DRAFT").await;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(catalog::SellerView::of(
			&seller,
			draft,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		))
	}

	/// *Élesít*: the draft becomes the version every invoice issued from now on freezes, and
	/// the one it replaces is archived. One transaction, so there is never a moment with two
	/// live versions or none.
	///
	/// The whole merged row is re-validated here, not just what the last patch touched: a draft
	/// opened on a fresh install carries no `CURRENT` row's values behind it, and a version
	/// that reaches an invoice with a blank `supplierName` fails NAV's schema on a document
	/// that is already immutable.
	pub async fn publish_seller(&self, ctx: &Ctx) -> ClResult<catalog::SellerView> {
		let mut seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let store = self.store();
		let no_draft =
			|| bad_seller("E-INV-SELLER-NO-DRAFT", "there is no seller edit to publish".into());
		let draft = store.draft_seller_version(seller.id).await?.ok_or_else(no_draft)?;
		let new_taxpayer = self.check_tax_number_change(&seller, Some(&draft.tax_number)).await?;
		let ver = store
			.publish_seller_version(seller.id, Timestamp::now(), &complete_seller_version)
			.await?
			.ok_or_else(no_draft)?;
		self.audit(ctx, "seller", Some(&ver.to_string()), "PUBLISH").await;
		if new_taxpayer {
			self.drop_nav_login(&mut seller).await?;
		}
		let published = store.seller_version(ver).await?.ok_or(Error::NotFound)?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(catalog::SellerView::of(
			&seller,
			published,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		))
	}

	/// Publish `patch` as a new version **only when it changes the `CURRENT` row**, so a
	/// boot-time or `on_init` seed may run on every start without stacking an identical version
	/// per restart. `Ok(None)` is "nothing changed, no version was made".
	///
	/// The comparison runs on the *normalised* patch: [`checked_seller_version`] upper-cases the
	/// country and rewrites the EU VAT id, so comparing the raw input would see a change on every
	/// boot and publish one anyway.
	pub async fn sync_seller(
		&self,
		ctx: &Ctx,
		patch: &SellerVersionPatch,
	) -> ClResult<Option<catalog::SellerView>> {
		let mut seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let store = self.store();
		let draft_open = || {
			bad_seller(
				"E-INV-SELLER-DRAFT-OPEN",
				"a seller edit is open; publish or discard it before syncing".into(),
			)
		};
		// `save_seller_version_draft` rewrites an open draft in place, so syncing over one would
		// publish an operator's half-typed edit. Config gives way to a human, loudly. The cheap
		// refusal only: `sync_seller_version` re-probes inside the transaction, where the race
		// actually loses.
		if store.draft_seller_version(seller.id).await?.is_some() {
			return Err(draft_open());
		}
		let checked = checked_seller_version(patch)?;
		let new_taxpayer =
			self.check_tax_number_change(&seller, checked.tax_number.as_deref()).await?;
		self.hold_logo(ctx, seller.org_id, &checked.logo_blob).await?;
		let cur = store.current_seller_version(seller.id).await?;
		check_regime_fields(&checked, cur.as_ref())?;
		if let Some(cur) = cur {
			// `merged` always zeroes `seller_ver` and forces `Draft`, so the store's own
			// bookkeeping is restored before the compare; everything left is statutory.
			let mut want = checked.merged(Some(&cur));
			want.seller_ver = cur.seller_ver;
			want.status = cur.status;
			want.valid_from = cur.valid_from;
			want.superseded_at = cur.superseded_at;
			if want == cur {
				return Ok(None);
			}
		}
		let ver = store
			.sync_seller_version(seller.id, Timestamp::now(), &checked, &complete_seller_version)
			.await?
			.ok_or_else(draft_open)?;
		self.audit(ctx, "seller", Some(&ver.to_string()), "SYNC").await;
		if new_taxpayer {
			self.drop_nav_login(&mut seller).await?;
		}
		let published = store.seller_version(ver).await?.ok_or(Error::NotFound)?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(Some(catalog::SellerView::of(
			&seller,
			published,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		)))
	}

	/// Mint the acting org's own seller, once: the self-service counterpart of the operator's
	/// boot-time `put_seller`. Admin on the **acting** org, which must be `SHARED` — a ROOT
	/// seller is the deployment's, minted at boot, and a PERSONAL org has no members, cannot be
	/// transferred, and its GDPR erasure must never touch an 8-year statutory record.
	///
	/// Two writes with no transaction between them, so it is resumable instead: a row left
	/// without a `CURRENT` version is completed by the next call rather than refused.
	pub async fn create_seller(
		&self,
		ctx: &Ctx,
		series_code: Option<&str>,
		test_mode: bool,
		patch: &SellerVersionPatch,
	) -> ClResult<catalog::SellerView> {
		let org = ctx.org()?;
		mintworks_core::auth_mw::require_role_on(&self.app, ctx, org, Role::Admin).await?;

		// Everything validated before the first write, so a malformed request writes no row.
		let series = series_code.map_or("A", str::trim);
		crate::store::bounded_text("seriesCode", series, crate::store::MAX_SERIES_CODE)?;
		if series.is_empty() {
			return Err(bad_text("seriesCode must not be blank".into()));
		}
		let checked = checked_seller_version(patch)?;
		check_regime_fields(&checked, None)?;
		complete_seller_version(&checked.merged(None))?;
		self.hold_logo(ctx, org, &checked.logo_blob).await?;

		let store = self.store();
		let exists = || conflict("E-INV-SELLER-EXISTS", "this org already owns a seller");
		let own = store.seller_for_org(org).await?.filter(|s| s.org_id == org);
		let seller = match own {
			Some(s) if store.current_seller_version(s.id).await?.is_some() => {
				return Err(exists());
			}
			Some(mut s) => {
				s.series_code = series.to_owned();
				// The stored `test_mode` stands: only `Nav::go_live` may change it after the insert.
				store.put_seller(&s).await?;
				s
			}
			None => {
				let s = Seller {
					id: org,
					uid: crate::ids::SellerId::generate(),
					org_id: org,
					nav_base_url: String::new(),
					nav_login: None,
					series_code: series.to_owned(),
					test_mode,
					closed_at: None,
					payment_days: None,
					created_at: Timestamp::now(),
				};
				match store.create_seller(&s).await {
					Ok(true) => s,
					Ok(false) => {
						return Err(conflict(
							"E-INV-SELLER-ORG-KIND",
							"only an active shared org can own a seller",
						));
					}
					Err(Error::Conflict(_)) => return Err(exists()),
					Err(e) => return Err(e),
				}
			}
		};
		let ver = store
			.sync_seller_version(seller.id, Timestamp::now(), &checked, &complete_seller_version)
			.await?
			.ok_or_else(|| bad_seller("E-INV-SELLER-DRAFT-OPEN", "a seller edit is open".into()))?;
		self.audit(ctx, "seller", Some(seller.uid.as_str()), "CREATE").await;
		let published = store.seller_version(ver).await?.ok_or(Error::NotFound)?;
		Ok(catalog::SellerView::of(
			&seller,
			published,
			org,
			false,
			self.default_payment_days().await?,
		))
	}

	/// Throw the open edit away. The live version is untouched.
	pub async fn discard_seller_draft(&self, ctx: &Ctx) -> ClResult<()> {
		let seller = self.seller_admin(ctx).await?;
		if self.store().discard_seller_version_draft(seller.id).await? {
			self.audit(ctx, "seller", None, "DISCARD_DRAFT").await;
		}
		Ok(())
	}

	/// Every published version, newest first — which version an invoice was issued under is
	/// `invoices.seller_ver`, and this is what names it.
	pub async fn seller_history(&self, ctx: &Ctx) -> ClResult<Vec<catalog::SellerView>> {
		let seller = self.seller_admin(ctx).await?;
		let org = ctx.org()?;
		let store = self.store();
		let history = store.seller_version_history(seller.id).await?;
		let days = self.default_payment_days().await?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(history
			.into_iter()
			.map(|v| catalog::SellerView::of(&seller, v, org, issued, days))
			.collect())
	}

	/// Make the seller's company read-only (`closed`) or reopen it: only payments may be
	/// recorded while closed. `Owner` on the seller's own org, behind step-up.
	pub async fn set_seller_closed(
		&self,
		ctx: &Ctx,
		closed: bool,
	) -> ClResult<catalog::SellerView> {
		let mut seller = self.seller_of_org(ctx).await?;
		self.require_seller_role(ctx, &seller, Role::Owner).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		let store = self.store();
		if seller.org_id == self.app.store.root_org_id().await? {
			return Err(conflict(
				"E-INV-SELLER-DEPLOYMENT",
				"the deployment's own seller cannot be made read-only",
			));
		}
		let at = closed.then(Timestamp::now);
		if !store.set_seller_closed(seller.id, at).await? {
			return Err(conflict("E-INV-SELLER-PENDING", "a card payment is in progress"));
		}
		seller.closed_at = at;
		self.audit(
			ctx,
			"seller",
			Some(seller.uid.as_str()),
			if closed { "CLOSE" } else { "REOPEN" },
		)
		.await;
		let version = store.current_seller_version(seller.id).await?.ok_or(Error::NotFound)?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(catalog::SellerView::of(
			&seller,
			version,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		))
	}

	/// Set or clear (`None`) the org's own payment term, which a party's overrides and
	/// `settings['invoice.default_payment_days']` backs. `Admin` on the seller's own org.
	pub async fn set_seller_payment_days(
		&self,
		ctx: &Ctx,
		days: Option<i64>,
	) -> ClResult<catalog::SellerView> {
		check_terms(days, None)?;
		let mut seller = self.seller_admin(ctx).await?;
		let store = self.store();
		if !store.set_seller_payment_days(seller.id, days).await? {
			return Err(Error::NotFound);
		}
		seller.payment_days = days;
		self.audit(ctx, "seller", Some(seller.uid.as_str()), "PAYMENT-DAYS").await;
		let version = store.current_seller_version(seller.id).await?.ok_or(Error::NotFound)?;
		let issued = store.seller_has_issued(seller.id).await?;
		Ok(catalog::SellerView::of(
			&seller,
			version,
			ctx.org()?,
			issued,
			self.default_payment_days().await?,
		))
	}

	/// The deployment's fallback term, which [`catalog::SellerView`] carries so a client can
	/// name what an unset one inherits.
	async fn default_payment_days(&self) -> ClResult<i64> {
		self.app.settings.int("invoice.default_payment_days").await
	}

	/// `true` when `new` names another taxpayer than the `CURRENT` version and that is still
	/// allowed; `E-INV-SELLER-TAXNUMBER-LOCKED` once an invoice has a number — NAV
	/// authenticates with the current version's digits, so a later storno would file under
	/// the wrong taxpayer.
	async fn check_tax_number_change(&self, seller: &Seller, new: Option<&str>) -> ClResult<bool> {
		let Some(new) = new else { return Ok(false) };
		let store = self.store();
		let Some(cur) = store.current_seller_version(seller.id).await? else {
			return Ok(false);
		};
		if issue::tax_digits(new) == issue::tax_digits(&cur.tax_number) {
			return Ok(false);
		}
		// Checked outside the publish tx; an invoice issued in the same instant as the
		// edit slips through. Move into sync/publish_seller_version if that ever matters.
		if store.seller_has_issued(seller.id).await? {
			return Err(conflict(
				"E-INV-SELLER-TAXNUMBER-LOCKED",
				"the tax number is fixed once an invoice has a number; a new tax number is a new company",
			));
		}
		Ok(true)
	}

	/// The stored NAV technical user belongs to the previous taxpayer: NAV would answer
	/// `NOT_REGISTERED_CUSTOMER`, so a new tax number starts disconnected.
	async fn drop_nav_login(&self, seller: &mut Seller) -> ClResult<()> {
		seller.nav_login = None;
		self.store().put_seller(seller).await
	}

	// ------------------------------------------------------------ bulk upsert

	/// `POST /api/billing-parties/bulk`: the [`crate::bulk`] body in, `{results}` out. Admin on
	/// the acting org, though a single party write is any member's.
	pub async fn bulk_parties(
		&self,
		ctx: &Ctx,
		body: &serde_json::Value,
	) -> ClResult<serde_json::Value> {
		mintworks_core::auth_mw::require_role(&self.app, ctx, Role::Admin).await?;
		crate::bulk::parties(self, ctx, body).await
	}

	/// `POST /api/services/bulk`: the [`crate::bulk`] body in, `{results}` out. Admin on the
	/// acting org; each write also checks [`Self::seller_admin`].
	pub async fn bulk_services(
		&self,
		ctx: &Ctx,
		body: &serde_json::Value,
	) -> ClResult<serde_json::Value> {
		mintworks_core::auth_mw::require_role(&self.app, ctx, Role::Admin).await?;
		crate::bulk::services(self, ctx, body).await
	}

	// ------------------------------------------------------------ billing parties

	pub async fn create_party(&self, ctx: &Ctx, patch: &PartyPatch) -> ClResult<BillingParty> {
		let org = ctx.org()?;
		// `PartyPatch` makes every field optional so one type can drive PATCH, but `kind`, `name`
		// and `country` are `NOT NULL`: without this a missing field is a 500, not a 400.
		for (field, present) in [
			("kind", patch.kind.is_some()),
			("name", patch.name.is_some()),
			("country", patch.country.is_some()),
		] {
			if !present {
				return Err(bad_text(format!("{field} is required to create a billing party")));
			}
		}
		let mut patch = patch.clone();
		expand_email(&mut patch, None);
		let patch = checked_party(&patch)?;
		self.check_party_currency(&patch).await?;
		let party = self.store().create_party(org, &patch).await?;
		self.audit(ctx, "billing_party", Some(party.uid.as_str()), "CREATE").await;
		Ok(party)
	}

	pub async fn party(&self, ctx: &Ctx, uid: &str) -> ClResult<BillingParty> {
		let org = ctx.org()?;
		let uid = PartyId::parse(uid)?;
		self.store().party_by_uid(org, &uid).await?.ok_or(Error::NotFound)
	}

	pub async fn list_parties(&self, ctx: &Ctx) -> ClResult<Vec<BillingParty>> {
		self.store().list_parties(ctx.org()?, MAX_PAGE_LIMIT).await
	}

	/// One page of the org's parties under `filter`, each with its open receivable, and the
	/// number `filter` matches across every page. `limit` is clamped to `1..=MAX_PAGE_LIMIT`.
	pub async fn list_parties_page(
		&self,
		ctx: &Ctx,
		filter: &PartyFilter,
	) -> ClResult<(Vec<ListedParty>, u64)> {
		if filter.offset < 0 {
			return Err(Error::validation("offset must not be negative"));
		}
		let org = ctx.org()?;
		let store = self.store();
		let filter = PartyFilter { limit: filter.limit.clamp(1, MAX_PAGE_LIMIT), ..filter.clone() };
		let (parties, total) = store.list_parties_page(org, &filter).await?;
		let ids: Vec<i64> = parties.iter().map(|p| p.id).collect();
		let owed = store.open_receivables(org, &ids).await?;
		let items = parties
			.into_iter()
			.map(|party| ListedParty {
				open_receivable: owed
					.iter()
					.filter(|(id, ..)| *id == party.id)
					.map(|(_, cur, m)| m.to_wire(cur))
					.collect(),
				party,
			})
			.collect();
		Ok((items, total))
	}

	pub async fn update_party(
		&self,
		ctx: &Ctx,
		uid: &str,
		patch: &PartyPatch,
	) -> ClResult<BillingParty> {
		let org = ctx.org()?;
		let uid = PartyId::parse(uid)?;
		let store = self.store();
		let mut patch = patch.clone();
		let old = if patch.emails.value().is_some() || patch.email.value().is_some() {
			store.party_by_uid(org, &uid).await?.ok_or(Error::NotFound)?.emails
		} else {
			Vec::new()
		};
		// The tail below comes from a read outside the write, so the store re-checks it.
		let were =
			(patch.emails.is_undefined() && patch.email.value().is_some()).then(|| old.clone());
		expand_email(&mut patch, old.get(1..));
		let patch = checked_party(&patch)?;
		self.check_party_currency(&patch).await?;
		let party = store
			.update_party(org, &uid, &patch, were.as_deref())
			.await?
			.ok_or(Error::NotFound)?;
		self.audit(ctx, "billing_party", Some(party.uid.as_str()), "UPDATE").await;
		Ok(party)
	}

	/// Per-currency service prices: an enabled, non-base currency, each at most once, on that
	/// currency's step. The base price is `unit_price`. `E-CORE-VALIDATION`, as
	/// [`enabled_currency`].
	async fn check_service_prices(
		&self,
		prices: Option<&[crate::store::ServicePrice]>,
	) -> ClResult<()> {
		let Some(prices) = prices else {
			return Ok(());
		};
		let base = currency::base(&self.app).await?.code;
		let store = self.store();
		for (i, p) in prices.iter().enumerate() {
			let code = p.currency.as_str();
			bounded(p.unit_price.0)?;
			if p.currency == base {
				return Err(Error::validation(format!(
					"{code} is the base currency: its price is unitPrice"
				)));
			}
			if prices[..i].iter().any(|q| q.currency == p.currency) {
				return Err(Error::validation(format!("currency {code} is priced twice")));
			}
			let cur = enabled_currency(store.as_ref(), code).await?;
			if currency::ensure_price_on_step(p.unit_price, cur.price_round_step).is_err() {
				return Err(Error::validation(format!(
					"the {code} price must be a multiple of {} minor units",
					cur.price_round_step
				)));
			}
		}
		Ok(())
	}

	async fn check_party_currency(&self, patch: &PartyPatch) -> ClResult<()> {
		if let Patch::Value(code) = &patch.currency {
			enabled_currency(self.store().as_ref(), code.as_str()).await?;
		}
		Ok(())
	}

	pub async fn delete_party(&self, ctx: &Ctx, uid: &str) -> ClResult<()> {
		let org = ctx.org()?;
		let uid = PartyId::parse(uid)?;
		if !self.store().delete_party(org, &uid).await? {
			return Err(Error::NotFound);
		}
		self.audit(ctx, "billing_party", Some(uid.as_str()), "DELETE").await;
		Ok(())
	}

	// ------------------------------------------------------------ reads

	/// Org-scoped, so an `inv_` id from another org reads as absent.
	pub async fn invoice(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		let org = ctx.org()?;
		let uid = InvoiceId::parse(uid)?;
		self.store().invoice_by_uid(Some(org), &uid).await?.ok_or(Error::NotFound)
	}

	pub async fn list_invoices(
		&self,
		ctx: &Ctx,
		before_id: Option<i64>,
		limit: i64,
	) -> ClResult<Vec<Invoice>> {
		self.store()
			.list_invoices(ctx.org()?, before_id, limit.clamp(1, MAX_PAGE_LIMIT))
			.await
	}

	/// The stored PDF of an issued invoice: the `invoice_documents` row, the invoice it
	/// belongs to (for the filename) and the file the content hash puts it at.
	///
	/// Nothing here reads the file — [`Self::download`] does — but deciding *why* there is no PDF
	/// is a service question: a draft has none by definition, while an issued invoice whose
	/// `RENDER_PDF` job has not finished will have one shortly.
	pub async fn document(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(Invoice, InvoiceDocument, PathBuf)> {
		self.document_of(self.invoice(ctx, uid).await?).await
	}

	/// [`Self::document`] plus a new public link to the file ([`crate::download`]), good for
	/// `invoice.download_ttl_days`. Writes a `refs` row on every call. Org Admin, like
	/// [`Refs::create`]; the role is checked after the read, so a foreign uid stays `NotFound`.
	pub async fn document_link(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(Invoice, InvoiceDocument, String)> {
		let (invoice, doc, url, _) = self.mint_link(ctx, uid).await?;
		Ok((invoice, doc, url))
	}

	/// [`Self::document_link`] plus the ref's uid, so a caller that fails to hand the link on
	/// can revoke it.
	pub(crate) async fn mint_link(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(Invoice, InvoiceDocument, String, mintworks_core::ids::RefId)> {
		let (invoice, doc, _path) = self.document(ctx, uid).await?;
		mintworks_core::auth_mw::require_role(&self.app, ctx, Role::Admin).await?;
		let req = CreateRef {
			ref_type: crate::download::REF_TYPE.to_owned(),
			target: Some(invoice.uid.as_str().to_owned()),
			params: Some(serde_json::json!({ "sha256": doc.sha256 })),
			expires_at: Some(Timestamp(crate::download::expiry(&self.app).await?)),
			..CreateRef::default()
		};
		// `document` read the invoice in `ctx.org()`, so that is the invoice's own org.
		let link = Refs::from_app(&self.app)?.mint(ctx, &req).await?;
		let url = crate::download::url(&self.app, &link.code);
		Ok((invoice, doc, url, link.uid))
	}

	// ------------------------------------------------------------ invoice email

	/// The mail of an issued invoice or storno to its billing party, queued once: `None` when
	/// the invoice already has a mail row, was issued without sending, or is the storno of one
	/// that was. Seller Admin, like issuing. [`Self::issue`] and [`Self::storno`] call it.
	pub async fn mail_auto(&self, ctx: &Ctx, uid: &str) -> ClResult<Option<InvoiceMail>> {
		let inv = self.mailable(ctx, uid).await?;
		let store = self.store();
		let follows = inv.original_invoice_id.filter(|_| inv.kind == InvoiceKind::Storno);
		if store.mail_optout(inv.id).await?
			|| match follows {
				Some(orig) => store.mail_optout(orig).await?,
				None => false,
			} {
			return Ok(None);
		}
		match self.queue_mail(&inv, false).await? {
			MailQueued::Written(row) => Ok(Some(row)),
			_ => Ok(None),
		}
	}

	/// After a committed issue or storno: queue its mail, or opt it out; `send: None` follows
	/// the seller org's `invoice.mail.auto`, and an explicit `Some(true)` clears the opt-out. The
	/// issue stands either way, so a failure here is logged, not raised.
	async fn after_issue(&self, ctx: &Ctx, inv: &Invoice, send: Option<bool>) {
		let done = async {
			let explicit = send.is_some();
			let send = match send {
				Some(s) => s,
				None => self.mail_auto_on(inv).await?,
			};
			if send {
				if explicit {
					self.store().set_mail_optout(inv.id, false).await?;
				}
				self.mail_auto(ctx, inv.uid.as_str()).await.map(drop)
			} else {
				self.store().set_mail_optout(inv.id, true).await
			}
		}
		.await;
		if let Err(e) = done {
			tracing::error!(invoice = %inv.uid.as_str(), error = %e, "invoice mail not queued");
		}
	}

	/// The seller org's `invoice.mail.auto`.
	async fn mail_auto_on(&self, inv: &Invoice) -> ClResult<bool> {
		let org = self.seller_of_invoice(inv).await?.org_id;
		match self.app.settings.get_for(org, 0, "invoice.mail.auto").await? {
			mintworks_core::settings::SettingValue::Flag(b) => Ok(b),
			_ => Err(Error::internal("invoice.mail.auto is not a flag")),
		}
	}

	/// Mails an issued invoice or storno again, opt-out or not; a queued send clears the
	/// opt-out, so its storno is mailed too. With no address it answers `NoEmail` and writes
	/// nothing. `E-INV-MAIL-DAILY-LIMIT` / `E-INV-RESEND-LIMIT` (429) past the caps.
	pub async fn mail_resend(&self, ctx: &Ctx, uid: &str) -> ClResult<mail::MailSent> {
		let inv = self.mailable(ctx, uid).await?;
		if self.recipients_of(&inv).await?.to.is_empty() {
			let status = MailStatus::NoEmail;
			return Ok(mail::MailSent { uid: String::new(), status, recipient: String::new() });
		}
		let row = match self.queue_mail(&inv, true).await? {
			MailQueued::Written(row) => row,
			MailQueued::DailyLimit => {
				return Err(Error::coded(
					StatusCode::TOO_MANY_REQUESTS,
					"E-INV-MAIL-DAILY-LIMIT",
					"the daily invoice email limit is reached",
				));
			}
			MailQueued::ResendLimit | MailQueued::Exists => {
				return Err(Error::coded(
					StatusCode::TOO_MANY_REQUESTS,
					"E-INV-RESEND-LIMIT",
					"this invoice was just emailed or has reached its email limit",
				));
			}
		};
		// The row and its job are committed, so a failure here must not report the send failed.
		if row.status == MailStatus::Queued
			&& let Err(e) = self.store().set_mail_optout(inv.id, false).await
		{
			tracing::error!(invoice = %inv.uid.as_str(), error = %e, "mail opt-out not cleared");
		}
		let detail = serde_json::json!({ "to": row.recipient, "cc": row.cc });
		audit::log(&self.app.store, ctx, "invoice", Some(inv.uid.as_str()), "MAIL", Some(detail))
			.await;
		Ok(mail::MailSent {
			uid: row.uid.as_str().to_owned(),
			status: row.status,
			recipient: row.recipient,
		})
	}

	/// Marks an issued invoice as issued without sending (or clears it): with it set, neither
	/// the invoice nor its storno is mailed automatically. Seller Admin.
	pub async fn set_mail_optout(&self, ctx: &Ctx, uid: &str, on: bool) -> ClResult<()> {
		let inv = self.mailable(ctx, uid).await?;
		self.store().set_mail_optout(inv.id, on).await
	}

	/// The invoice's mail rows, newest first. Any member, like the invoice itself.
	pub async fn mails(&self, ctx: &Ctx, uid: &str) -> ClResult<Vec<InvoiceMail>> {
		let inv = self.invoice(ctx, uid).await?;
		self.store().mail_rows(inv.org_id, inv.id).await
	}

	/// The `invoice.mail.intro` of the seller the acting org invoices under: the mail of every
	/// invoice of that seller reads it there.
	pub async fn mail_intro(&self, ctx: &Ctx) -> ClResult<serde_json::Value> {
		let org = self.seller_of_org(ctx).await?.org_id;
		match self.app.settings.get_for(org, 0, "invoice.mail.intro").await? {
			mintworks_core::settings::SettingValue::Json(v) => Ok(v),
			_ => Err(Error::internal("invoice.mail.intro is not a JSON setting")),
		}
	}

	/// Replaces the seller's `invoice.mail.intro` ([`Self::mail_intro`]); the setting's own
	/// check ([`mail::check_intro_raw`]) validates it. Seller Admin.
	pub async fn set_mail_intro(&self, ctx: &Ctx, v: &serde_json::Value) -> ClResult<()> {
		let org = self.seller_admin(ctx).await?.org_id;
		let raw = v.to_string();
		let key = "invoice.mail.intro";
		mintworks_core::settings::write_scoped(&self.app, ctx, key, Some(&raw), Some(org), None)
			.await?;
		self.audit(ctx, "setting", Some("invoice.mail.intro"), "UPDATE").await;
		Ok(())
	}

	/// An issued invoice of the acting org, behind its seller's Admin gate.
	async fn mailable(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		let inv = self.invoice(ctx, uid).await?;
		self.require_document_role(ctx, &self.seller_of_invoice(&inv).await?, Role::Admin)
			.await?;
		if matches!(inv.status, InvoiceStatus::Draft | InvoiceStatus::Pending) {
			return Err(conflict("E-INV-NOT-ISSUED", "a draft cannot be emailed"));
		}
		Ok(inv)
	}

	async fn recipients_of(&self, inv: &Invoice) -> ClResult<mail::Recipients> {
		let party = match inv.billing_party_id {
			Some(id) => self.store().party_by_id(id).await?,
			None => None,
		};
		Ok(party.map_or(mail::Recipients { to: String::new(), cc: Vec::new() }, |p| {
			mail::recipients(&p)
		}))
	}

	/// The caps are the seller org's settings, as the cap counts the seller's mail.
	async fn queue_mail(&self, inv: &Invoice, manual: bool) -> ClResult<MailQueued> {
		let org = self.seller_of_invoice(inv).await?.org_id;
		let now = Timestamp::now();
		let cap =
			if inv.test_mode { "invoice.mail.daily_max_test" } else { "invoice.mail.daily_max" };
		let resend = if manual {
			let gap = mail::org_int(&self.app, org, "invoice.mail.resend_gap_secs").await?;
			let max = mail::org_int(&self.app, org, "invoice.mail.resend_max").await?;
			Some(ResendCaps { gap_start: Timestamp(now.0 - gap), max })
		} else {
			None
		};
		let caps = MailCaps {
			day_start: Timestamp(now.0 - 86_400),
			daily_max: mail::org_int(&self.app, org, cap).await?,
			resend,
		};
		let to = self.recipients_of(inv).await?;
		let new = NewMail {
			uid: crate::ids::MailId::generate(),
			org_id: inv.org_id,
			invoice_id: inv.id,
			kind: if inv.kind == InvoiceKind::Storno {
				MailKind::Storno
			} else {
				MailKind::Invoice
			},
			recipient: to.to,
			cc: to.cc,
			manual,
			at: now,
		};
		self.store().mail_queue(&new, &caps).await
	}

	/// `filter` with its mail-problem window from `invoice.mail.problem_days`, when it asks for
	/// one and has none.
	async fn mail_window(&self, ctx: &Ctx, filter: &InvoiceFilter) -> ClResult<InvoiceFilter> {
		let mut f = filter.clone();
		if f.mail_problem && f.mail_since.is_none() {
			let days = mail::org_int(&self.app, ctx.org()?, "invoice.mail.problem_days").await?;
			f.mail_since = Some(Timestamp(Timestamp::now().0 - days * 86_400));
		}
		Ok(f)
	}

	/// [`Self::document`] for a person downloading it in the app: the file's bytes, plus a
	/// `DOWNLOAD` audit row once they are read. Not inside `document` — Rune and `docmail` read it
	/// for other reasons.
	pub async fn download(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(Invoice, InvoiceDocument, Vec<u8>)> {
		let (invoice, doc, path) = self.document(ctx, uid).await?;
		let bytes = read_document(&path).await?;
		self.audit_download(ctx, &invoice, &doc, "app").await;
		Ok((invoice, doc, bytes))
	}

	/// The emailed link ([`crate::download`]): no org, no session — the code is the credential.
	/// Every failure, expiry, revocation and a missing file included, is `NotFound`, so a probe
	/// cannot tell a dead link from a missing invoice. No `ref_redeem`: `ref_uses.account_id` is
	/// NOT NULL, and a public download has no account. `count` false (a HEAD) audits the hit
	/// without bumping the download counters.
	pub async fn download_by_link(
		&self,
		ctx: &Ctx,
		code: &str,
		count: bool,
	) -> ClResult<(Invoice, InvoiceDocument, Vec<u8>)> {
		let link = Refs::from_app(&self.app)?.by_code(code).await?.ok_or(Error::NotFound)?;
		if link.ref_type != crate::download::REF_TYPE
			|| !link.is_redeemable(Timestamp::now())
			|| link.org_status != "ACTIVE"
		{
			return Err(Error::NotFound);
		}
		let target = link.target.as_deref().ok_or(Error::NotFound)?;
		let uid = InvoiceId::parse(target).map_err(|_| Error::NotFound)?;
		let invoice = self.store().invoice_by_uid(None, &uid).await?.ok_or(Error::NotFound)?;
		if invoice.org_id != link.org_id {
			return Err(Error::NotFound);
		}
		let (mut invoice, doc, path) =
			self.document_of(invoice).await.map_err(|_| Error::NotFound)?;
		if link.params["sha256"].as_str() != Some(doc.sha256.as_str()) {
			return Err(Error::NotFound);
		}
		let bytes = read_document(&path).await.map_err(|e| {
			tracing::warn!(invoice = invoice.uid.as_str(), error = ?e, "public download failed");
			Error::NotFound
		})?;
		self.audit_download(&ctx.clone().with_org(link.org_id), &invoice, &doc, "link")
			.await;
		if count {
			// A counter failure never fails the download.
			let now = Timestamp::now();
			match self.store().record_download(invoice.id, now).await {
				Ok(()) => {
					invoice.downloaded_at.get_or_insert(now);
					invoice.last_downloaded_at = Some(now);
					invoice.download_count += 1;
				}
				Err(e) => {
					tracing::warn!(invoice = invoice.uid.as_str(), error = ?e, "download counter failed");
				}
			}
		}
		Ok((invoice, doc, bytes))
	}

	async fn audit_download(&self, ctx: &Ctx, invoice: &Invoice, doc: &InvoiceDocument, via: &str) {
		let detail = serde_json::json!({ "via": via, "sha256": doc.sha256 });
		audit::log(
			&self.app.store,
			ctx,
			"invoice",
			Some(invoice.uid.as_str()),
			"DOWNLOAD",
			Some(detail),
		)
		.await;
	}

	async fn document_of(&self, invoice: Invoice) -> ClResult<(Invoice, InvoiceDocument, PathBuf)> {
		if invoice.status == InvoiceStatus::Draft {
			return Err(conflict("E-INV-NOT-ISSUED", "a draft has no invoice document"));
		}
		let doc =
			self.store().invoice_document(invoice.id).await?.ok_or_else(|| {
				conflict("E-INV-PDF-PENDING", "the document is still being rendered")
			})?;
		let path = mintworks_core::blob::blob_path(&self.app.config.data_dir, &doc.sha256)?;
		Ok((invoice, doc, path))
	}

	/// An invoice plus what a renderer needs that the row itself does not carry.
	///
	/// `Money` has no currency of its own, `Invoice` holds the billing party as an internal
	/// key, and the wire shape wants the party's public uid — so a view of an invoice needs
	/// three things beyond the row. Collecting them is a projection, not a decision, which is
	/// why it is one call and not three from a handler.
	pub async fn hydrate(
		&self,
		ctx: &Ctx,
		invoice: Invoice,
		with_lines: bool,
	) -> ClResult<FullInvoice> {
		let store = self.store();
		let org_id = ctx.org()?;
		// `party_by_id` and `invoice_by_id` are not org-scoped (unlike `party_by_uid`), and
		// this is `pub`, so the confinement check has to happen here. Another org's row
		// reads as absent, never 403.
		let party_uid = match invoice.billing_party_id {
			Some(id) => store.party_by_id(id).await?.filter(|p| p.org_id == org_id).map(|p| p.uid),
			None => None,
		};
		// Both are one read on the rows that have one and none on the rest:
		// `original_invoice_id` is set only on a `STORNO`, and a counter-invoice exists only
		// once the original is `STORNOED`.
		let original_invoice_uid = match invoice.original_invoice_id {
			Some(id) => {
				store.invoice_by_id(id).await?.filter(|i| i.org_id == org_id).map(|i| i.uid)
			}
			None => None,
		};
		// `storno_of` is keyed on an invoice the caller already passed the check for.
		let storno_invoice_uid = match invoice.status {
			InvoiceStatus::Stornoed => store.storno_of(invoice.id).await?.map(|i| i.uid),
			_ => None,
		};
		let (lines, groups, document) = if with_lines {
			(
				Some(store.invoice_lines(invoice.id).await?),
				Some(store.invoice_vat_groups(invoice.id).await?),
				// On `with_lines` for the same reason they are: a listing must not pay a
				// per-row read. A draft has none and `invoice_document` already answers `None`.
				store.invoice_document(invoice.id).await?,
			)
		} else {
			(None, None, None)
		};
		let ids: Vec<i64> = lines.iter().flatten().filter_map(|l| l.service_id).collect();
		// The services are the seller's, which need not be the caller's org (a buyer reads it).
		let service_refs = match store.seller_by_id(invoice.seller_id).await? {
			Some(seller) if !ids.is_empty() => store
				.services_by_ids(seller.org_id, &ids)
				.await?
				.into_iter()
				.map(|s| (s.id, (s.uid.as_str().to_owned(), s.code)))
				.collect(),
			_ => HashMap::new(),
		};
		let (_, can_storno) = self.filing_and_gate(ctx, &invoice).await;
		Ok(FullInvoice {
			invoice,
			party_uid,
			original_invoice_uid,
			storno_invoice_uid,
			lines,
			groups,
			document,
			nav_state: None,
			mail_problem: None,
			service_refs,
			can_storno: Some(can_storno),
		})
	}

	/// One invoice with its lines and VAT groups.
	pub async fn full(&self, ctx: &Ctx, uid: &str) -> ClResult<FullInvoice> {
		let invoice = self.invoice(ctx, uid).await?;
		self.hydrate(ctx, invoice, true).await
	}

	/// A page of invoices without lines or VAT groups.
	///
	/// `cursor` is the previous page's last `inv_` uid. The store still pages on `(id DESC)`,
	/// but the *token* is public: a decimal row id on the wire told a client with three
	/// invoices what the deployment's global id sequence was doing, and only a `uid` belongs
	/// in a response. Resolved under the caller's org, so a cursor from another org is
	/// simply not a cursor rather than an oracle.
	pub async fn list_full(
		&self,
		ctx: &Ctx,
		filter: &InvoiceFilter,
		cursor: Option<&str>,
		limit: i64,
	) -> ClResult<Vec<FullInvoice>> {
		self.list_in(ctx, Some(ctx.org()?), filter, cursor, limit).await
	}

	/// [`Self::list_full`] in `scope`, `None` being every org (the operator's view only).
	async fn list_in(
		&self,
		ctx: &Ctx,
		scope: Option<i64>,
		filter: &InvoiceFilter,
		cursor: Option<&str>,
		limit: i64,
	) -> ClResult<Vec<FullInvoice>> {
		// Offset paging belongs to a sorted view; the uid cursor only means something under the
		// default `id DESC`, so the two never mix.
		if cursor.is_some() && (filter.sort.is_some() || filter.offset.is_some()) {
			return Err(Error::validation("cursor cannot be combined with sort or offset"));
		}
		if filter.offset.is_some_and(|o| o < 0) {
			return Err(Error::validation("offset must not be negative"));
		}
		let filter = &self.mail_window(ctx, filter).await?;
		if let (Some(party), Some(org)) = (&filter.party, scope) {
			self.store().party_by_uid(org, party).await?.ok_or(Error::NotFound)?;
		}
		let before_id = match cursor {
			Some(c) => {
				let bad = || Error::validation("cursor is not a page cursor");
				let uid = InvoiceId::parse(c).map_err(|_| bad())?;
				let row = self.store().invoice_by_uid(scope, &uid).await?;
				Some(row.ok_or_else(bad)?.id)
			}
			None => None,
		};
		Ok(self
			.store()
			.list_invoices_page(scope, filter, before_id, limit.clamp(1, MAX_PAGE_LIMIT))
			.await?
			.into_iter()
			.map(|r| FullInvoice {
				invoice: r.invoice,
				party_uid: r.party_uid,
				original_invoice_uid: r.original_invoice_uid,
				storno_invoice_uid: r.storno_invoice_uid,
				lines: None,
				groups: None,
				document: None,
				nav_state: r.nav_state,
				mail_problem: None,
				service_refs: HashMap::new(),
				can_storno: None,
			})
			.collect())
	}

	/// [`Invoices::list_full`] plus the number of invoices `filter` matches, ignoring the
	/// cursor, `offset` and `limit` -- what a paged table shows as its row count -- and the next
	/// page's cursor: `None` on a short page, and on a sorted or offset one, which `offset`
	/// addresses.
	pub async fn list_page(
		&self,
		ctx: &Ctx,
		filter: &InvoiceFilter,
		cursor: Option<&str>,
		limit: i64,
	) -> ClResult<(Vec<FullInvoice>, u64, Option<String>)> {
		self.page_in(ctx, Some(ctx.org()?), filter, cursor, limit).await
	}

	/// The operator's seller-side list: [`Self::list_page`] over every org. A plans checkout
	/// writes the invoice in the *buyer's* org, so the seller's own org lists none of them.
	pub async fn operator_list_page(
		&self,
		ctx: &Ctx,
		filter: &InvoiceFilter,
		cursor: Option<&str>,
		limit: i64,
	) -> ClResult<(Vec<OperatorInvoice>, u64, Option<String>)> {
		mintworks_core::auth_mw::require_operator(&self.app, ctx).await?;
		// Both are per org: a party uid and the mail window resolve in one.
		if filter.party.is_some() || filter.mail_problem {
			return Err(Error::validation("party and mailProblem need an org scope"));
		}
		let (rows, total, next) = self.page_in(ctx, None, filter, cursor, limit).await?;
		let buyers = buyers_by_org(&self.app, rows.iter().map(|f| f.invoice.org_id)).await?;
		let items = rows
			.into_iter()
			.map(|full| OperatorInvoice {
				buyer_org: buyers.get(&full.invoice.org_id).cloned(),
				full,
				nav_filing: None,
			})
			.collect();
		Ok((items, total, next))
	}

	/// Any org's invoice with its buyer and NAV filing, without lines: operator only.
	pub async fn operator_detail(&self, ctx: &Ctx, uid: &str) -> ClResult<OperatorInvoice> {
		let invoice = self.operator_invoice(ctx, uid).await?;
		let owner = ctx.clone().with_org(invoice.org_id);
		self.audit(&owner, "invoice", Some(invoice.uid.as_str()), "OPERATOR_VIEW").await;
		// An error reads as no filing, as on every other reader.
		let nav_filing = match self.probe_for(&invoice) {
			Some(p) => p.operator_filing(ctx, invoice.uid.as_str()).await.ok().flatten(),
			None => None,
		};
		let mut buyers = buyers_by_org(&self.app, [invoice.org_id]).await?;
		let buyer_org = buyers.remove(&invoice.org_id);
		let full = FullInvoice {
			invoice,
			party_uid: None,
			original_invoice_uid: None,
			storno_invoice_uid: None,
			lines: None,
			groups: None,
			document: None,
			nav_state: None,
			mail_problem: None,
			service_refs: HashMap::new(),
			can_storno: None,
		};
		Ok(OperatorInvoice { full, buyer_org, nav_filing })
	}

	/// Any org's invoice, for the operator.
	pub async fn operator_invoice(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		mintworks_core::auth_mw::require_operator(&self.app, ctx).await?;
		let uid = InvoiceId::parse(uid)?;
		self.store().invoice_by_uid(None, &uid).await?.ok_or(Error::NotFound)
	}

	/// [`Self::download`] of any org's invoice, for the operator.
	pub async fn operator_download(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(Invoice, InvoiceDocument, Vec<u8>)> {
		let (invoice, doc, path) = self.document_of(self.operator_invoice(ctx, uid).await?).await?;
		let bytes = read_document(&path).await?;
		// Logged in the owning org, so it shows in that org's audit trail.
		let owner = ctx.clone().with_org(invoice.org_id);
		self.audit_download(&owner, &invoice, &doc, "operator").await;
		Ok((invoice, doc, bytes))
	}

	async fn page_in(
		&self,
		ctx: &Ctx,
		scope: Option<i64>,
		filter: &InvoiceFilter,
		cursor: Option<&str>,
		limit: i64,
	) -> ClResult<(Vec<FullInvoice>, u64, Option<String>)> {
		let filter = &self.mail_window(ctx, filter).await?;
		let mut items = self.list_in(ctx, scope, filter, cursor, limit).await?;
		if let Some(org) = scope.filter(|_| filter.mail_problem && !items.is_empty()) {
			let ids: Vec<i64> = items.iter().map(|f| f.invoice.id).collect();
			let since = filter.mail_since.unwrap_or(Timestamp(0));
			let rows = self.store().mail_problems(org, &ids, since).await?;
			// Newest first, so the first row seen per invoice wins.
			for (id, p) in rows {
				if let Some(f) =
					items.iter_mut().find(|f| f.invoice.id == id && f.mail_problem.is_none())
				{
					f.mail_problem = Some(p);
				}
			}
		}
		let total = self.store().count_invoices(scope, filter).await?;
		let full_page = filter.sort.is_none()
			&& filter.offset.is_none()
			&& i64::try_from(items.len()).unwrap_or(i64::MAX) == limit.clamp(1, MAX_PAGE_LIMIT);
		// The last row's public uid, not its `invoices.id`: only a uid goes on the wire.
		let next = full_page.then(|| items.last().map(|f| f.invoice.uid.to_string())).flatten();
		Ok((items, u64::try_from(total).unwrap_or_default(), next))
	}

	/// Dashboard aggregates for the acting org: `months` calendar months of series counting the
	/// current one, clamped to `1..=MAX_SUMMARY_MONTHS`.
	///
	/// A read — it aggregates exactly the rows [`Invoices::list_full`] already returns to the
	/// same actor — so there is no audit row and no check beyond `ctx.org()?`.
	pub async fn summary(&self, ctx: &Ctx, months: i64) -> ClResult<InvoiceSummary> {
		let now = Timestamp::now();
		// The local calendar day, never `now()` directly: a UTC day boundary marks a Budapest
		// invoice overdue up to an hour early.
		let today = numbering::date_of(now)?;
		let date = numbering::local(now)?.date();
		let months = months.clamp(1, MAX_SUMMARY_MONTHS);
		let first =
			i64::from(date.year()) * 12 + i64::from(u8::from(date.month())) - 1 - (months - 1);
		let from_month = format!("{:04}-{:02}", first.div_euclid(12), first.rem_euclid(12) + 1);
		let (y, m) = (date.year(), date.month());
		let this_month = numbering::utc_span(
			&format!("{y:04}-{:02}-01", u8::from(m)),
			&format!("{y:04}-{:02}-{:02}", u8::from(m), m.length(y)),
		)?;
		self.store().invoice_summary(ctx.org()?, &from_month, &today, this_month).await
	}

	/// The acting org's HUF revenue for the local `year`, month by month, on both the invoiced
	/// and the received basis. Facts only: which limit applies is the caller's. A read, like
	/// [`Self::summary`].
	pub async fn revenue(&self, ctx: &Ctx, year: i32) -> ClResult<Vec<RevenueMonth>> {
		if !(2000..=2100).contains(&year) {
			return Err(Error::validation(format!("year {year} is out of range")));
		}
		let (start, end) = numbering::utc_span(&format!("{year}-01-01"), &format!("{year}-12-31"))?;
		self.store().invoice_revenue(ctx.org()?, year, start, end).await
	}

	/// The seller's tax-regime revenue limits for the local `year` (default: this one) and how
	/// much of each is used — the JSON shape [`crate::taxlimits::tax_limits`] documents. A read.
	pub async fn tax_limits(&self, ctx: &Ctx, year: Option<i32>) -> ClResult<serde_json::Value> {
		let today = numbering::date_of(Timestamp::now())?;
		let year = match year {
			Some(y) => y,
			None => today.get(..4).and_then(|y| y.parse().ok()).unwrap_or_default(),
		};
		let months = self.revenue(ctx, year).await?;
		// No seller yet (or no version): a normal-regime seller, so months only and no limits.
		let store = self.store();
		let version = match store.seller_for_org(ctx.org()?).await? {
			Some(seller) => store.current_seller_version(seller.id).await?,
			None => None,
		}
		.unwrap_or_else(|| SellerVersionPatch::default().merged(None));
		Ok(crate::taxlimits::tax_limits(year, &today, &version, &months))
	}

	// ------------------------------------------------------------ drafts

	/// Create a draft, priced and grouped. A `request_id` that already exists returns the
	/// invoice it made rather than a second one — this matters far more in Rust than over
	/// HTTP, because a checkout handler is retried by machines.
	pub async fn draft(&self, ctx: &Ctx, req: &NewDraft) -> ClResult<Invoice> {
		let org = ctx.org()?;
		let store = self.store();
		// The gate is the org that owns the *seller*, never the drafting org: `invoices.org_id`
		// is the buyer, and the taxpayer id the document carries is the seller's.
		let seller_row = self.seller_of_org(ctx).await?;
		self.require_document_role(ctx, &seller_row, Role::Admin).await?;
		issue::seller_open(&seller_row)?;

		// Before the replay return: a replay with an invalid body must fail, not succeed.
		check_draft_fields(req)?;
		// Scoped to the org: `request_id` is unique per org, so another org holding
		// the same key is simply a different invoice, not a reason to refuse this one. The
		// read-then-insert race that remains is closed inside `create_draft_full`.
		if let Some(request_id) = &req.request_id
			&& let Some(existing) = store.invoice_by_request_id(org, request_id).await?
		{
			return Ok(existing);
		}

		// Everything fallible resolves *before* anything is written. Done after the insert, any
		// of these left a row with the `request_id` consumed and no lines, which the retry read
		// back and could never issue.
		let prepared = self.prepare_draft(ctx, req, &seller_row).await?;
		let new = new_invoice(org, seller_row.id, req, &prepared);
		let PreparedDraft { party, cur, priced_on, lines, .. } = prepared;
		// The **live** version: a draft prices against what would be frozen if it were issued
		// now, and `issue::run` decides again from the version current at that moment.
		let seller = store.current_seller_version(seller_row.id).await?.ok_or_else(|| {
			conflict("E-INV-SELLER-INCOMPLETE", "the seller has no published version")
		})?;
		// `.0`: the verdict only. `issue::run` calls `profile` again for the consultation number
		// to freeze, and `vies::check` caches before returning — so that second call is a
		// `vies_checks` read, not a second 15 s lookup.
		let verdict = determine(&seller, &issue::profile(&self.app, &seller, &party).await?.0);
		let huf_rate_e6 = self.huf_rate_e6(&cur, &priced_on).await?;
		// The invoice id is a placeholder: `create_draft_full` writes the lines and groups
		// against the id it allocates, so nothing reads this one.
		let priced = draft::price(
			0,
			&lines,
			req.discount,
			&verdict,
			huf_rate_e6,
			false,
			cur.price_round_step,
		)?;

		let patched = req.fulfilment_date.is_some()
			|| req.due_date.is_some()
			|| req.period_start.is_some()
			|| req.period_end.is_some()
			|| req.keep_draft;
		let patch = patched.then(|| InvoicePatch {
			fulfilment_date: to_patch(req.fulfilment_date.clone()),
			due_date: to_patch(req.due_date.clone()),
			period_start: to_patch(req.period_start.clone()),
			period_end: to_patch(req.period_end.clone()),
			keep_draft: req.keep_draft.then_some(true),
			..Default::default()
		});

		let invoice = store.create_draft_full(&new, &priced, patch.as_ref()).await?;

		self.audit(ctx, "invoice", Some(invoice.uid.as_str()), "DRAFT").await;
		Ok(invoice)
	}

	/// The validation and pricing [`Self::draft`] and [`Self::preview_draft_pdf`] share; the
	/// caller has already passed the seller gate. Writes nothing.
	async fn prepare_draft(
		&self,
		ctx: &Ctx,
		req: &NewDraft,
		seller_row: &Seller,
	) -> ClResult<PreparedDraft> {
		check_draft_fields(req)?;
		if let Some(code) = &req.series_code {
			self.check_series(seller_row.id, code).await?;
		}
		let org = ctx.org()?;
		let store = self.store();
		let party = match &req.billing_party {
			Party::OrgDefault => store.default_party(org).await?,
			Party::Uid(uid) => store.party_by_uid(org, uid).await?,
		}
		.ok_or_else(|| conflict("E-INV-NO-BUYER", "the org has no billing party"))?;

		let method = req.payment_method.or(party.payment_method).unwrap_or(PaymentMethod::Transfer);
		if method == PaymentMethod::Cash {
			check_today(
				"E-INV-CASH-DATES",
				[req.fulfilment_date.as_deref(), req.due_date.as_deref()],
			)?;
		}

		// **The fulfilment date prices the draft, not today** — `issue::plan` resolves on it, so
		// pricing on today stored `rate_e6` and every `*_huf` figure at the wrong day's rate.
		let priced_on = match &req.fulfilment_date {
			Some(d) => d.clone(),
			None => numbering::date_of(Timestamp::now())?,
		};
		// A party currency disabled since it was set falls back to the org's default rather than
		// blocking every draft for that party; an explicitly requested one still errors.
		let party_cur = match &party.currency {
			Some(pc) if req.currency.is_none() => {
				store.currency_get(pc.as_str()).await?.filter(|c| c.enabled).map(|_| pc)
			}
			pc => pc.as_ref(),
		};
		// Callers parse amounts against `Invoices::currency(ctx, None)`, which cannot see the
		// party: with no explicit currency, an amount would be relabelled in the party's.
		if req.currency.is_none()
			&& let Some(pc) = party_cur
			&& draft_has_amounts(req)
			&& *pc != draft::currency_only(&self.app, store.as_ref(), org, None).await?.code
		{
			return Err(Error::validation(format!(
				"the party bills in {pc}: send `currency` with amounts in it"
			)));
		}
		let asked = req.currency.as_ref().or(party_cur);
		let (cur, rate_e6) =
			draft::currency_for(&self.app, store.as_ref(), org, asked, &priced_on).await?;
		let (discount_kind, discount_value) = crate::money::discount_parts(req.discount);
		let lang = draft::doc_lang(
			req.doc_lang.as_deref().or(party.doc_lang.as_deref()),
			Some(&party.country),
		);
		let base = currency::base(&self.app).await?.code;
		let mut lines = draft::resolve(
			store.as_ref(),
			seller_row.org_id,
			&cur,
			&base,
			rate_e6,
			lang,
			&req.lines,
		)
		.await?;
		pricing::apply(&self.app, ctx, &mut lines).await?;
		Ok(PreparedDraft {
			party,
			cur,
			rate_e6,
			priced_on,
			discount_kind,
			discount_value,
			lines,
			method,
		})
	}

	/// Re-price the whole line set of a draft from what is stored, after `edit` has changed
	/// it. Every mutation returns the recomputed invoice, so no caller re-fetches for totals.
	///
	/// The seller gate is the caller's: every path in here has just resolved the seller, so
	/// gating again paid for the ancestor walk twice on each edit.
	///
	/// **Takes the caller's own `invoice`, and never re-reads it.** `invoice.version` is the
	/// optimistic guard on `replace_draft_lines`, and the row it guards has to be the row every
	/// captured value was derived from: `change_currency` reads the invoice to capture
	/// `old_cur` and `old_rate_e6`, so a second re-read here left a concurrent currency change
	/// landing between the two reads invisible to the guard, and its lines were converted a
	/// second time as if still in the old currency. `add_line` has the same shape — it prices
	/// against the currency and rate it read.
	async fn rewrite(
		&self,
		ctx: &Ctx,
		invoice: Invoice,
		patch: Option<&InvoicePatch>,
		edit: impl FnOnce(&mut Vec<crate::money::DraftLine>) -> ClResult<()>,
	) -> ClResult<Invoice> {
		let store = self.store();
		let stored = store.invoice_lines(invoice.id).await?;
		let mut lines: Vec<crate::money::DraftLine> =
			stored.iter().map(draft::to_draft).collect::<ClResult<_>>()?;
		edit(&mut lines)?;

		// The patch is not applied yet, so the buyer comes from it when it carries one: the
		// buyer is what decides the VAT verdict, and re-pricing against the *previous* party
		// is how a draft ends up with groups that describe someone else.
		let party_id = patch
			.and_then(|p| p.billing_party_id)
			.or(invoice.billing_party_id)
			.ok_or_else(|| conflict("E-INV-NO-BUYER", "the draft has no billing party"))?;
		// `party_by_id` is not org-scoped (unlike `party_by_uid`), and `InvoicePatch` is
		// `Deserialize` over this raw id — so the confinement check has to happen here.
		// Another org's party reads as absent, never 403.
		let org_id = ctx.org()?;
		let party = store
			.party_by_id(party_id)
			.await?
			.filter(|p| p.org_id == org_id)
			.ok_or(Error::NotFound)?;
		// `seller_id` is read off the invoice row the caller already passed the org check
		// for, so it needs no scoping of its own. The live version, not `invoice.seller_ver`:
		// this path only ever re-prices a DRAFT, which has frozen nothing yet.
		let seller = store.current_seller_version(invoice.seller_id).await?.ok_or_else(|| {
			conflict("E-INV-SELLER-INCOMPLETE", "the seller has no published version")
		})?;
		let verdict = determine(&seller, &issue::profile(&self.app, &seller, &party).await?.0);

		// The patch is not applied yet, so a rescaled invoice-level discount has to be taken
		// from it rather than from the row.
		let discount = match patch.and_then(|p| p.discount_value) {
			Some(v) => crate::money::discount_of(invoice.discount_kind, Some(v))?,
			None => invoice_discount(&invoice)?,
		};
		let currency = patch.and_then(|p| p.currency.as_ref()).unwrap_or(&invoice.currency);
		let cur = currency::get(self.store().as_ref(), currency).await?;
		// `edit_line` writes a caller-supplied `unit_price` straight into the set, which is
		// the one path that does not pass through `draft::resolve`'s step check. Vacuous for
		// every other caller of `rewrite`, whose prices are already stepped.
		for line in &lines {
			currency::ensure_price_on_step(line.unit_price, cur.price_round_step)?;
		}
		// The patch is not applied yet, so the date the HUF figures resolve on comes from it when
		// it carries one: `replace_draft_lines` writes the new `fulfilment_date` and the groups
		// in one statement, and the stale date stored `*_huf` at the wrong day's rate.
		let dated = match patch.map(|p| p.fulfilment_date.as_option()) {
			// The patch sets the date, or clears it back to "today".
			Some(Some(d)) => d.cloned(),
			// Absent from the patch, or no patch at all: the row's own date stands.
			_ => invoice.fulfilment_date.clone(),
		};
		let date = match dated {
			Some(d) => d,
			None => numbering::date_of(Timestamp::now())?,
		};
		// `rate_e6` is deliberately *not* touched: a rate move must convert every line, not
		// re-stamp the row, so `Invoices::patch` routes that to `change_currency`. Re-stamping
		// here as well priced the lines at the old rate and labelled them with the new one.
		let huf_rate_e6 = self.huf_rate_e6(&cur, &date).await?;
		let priced = draft::price(
			invoice.id,
			&lines,
			discount,
			&verdict,
			huf_rate_e6,
			false,
			cur.price_round_step,
		)?;
		// `invoice.version` is the snapshot every line above was priced against, read on
		// the reader pool. Without it two concurrent `POST /lines` both read N lines and both
		// write N+1, and the second commit drops the first caller's line.
		if !store.replace_draft_lines(invoice.id, patch, &priced, invoice.version).await? {
			// The store cannot say which of the two guards refused. Re-read: still a draft
			// means someone else edited it and a retry will work; anything else means it is
			// no longer a draft.
			return Err(match store.invoice_by_id(invoice.id).await?.map(|r| r.status) {
				Some(InvoiceStatus::Draft) => stale(),
				Some(InvoiceStatus::Pending) => locked(),
				_ => not_draft(),
			});
		}
		self.audit(ctx, "invoice", Some(invoice.uid.as_str()), "EDIT").await;
		store.invoice_by_id(invoice.id).await?.ok_or(Error::NotFound)
	}

	pub async fn add_line(&self, ctx: &Ctx, uid: &str, line: Line) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		let store = self.store();
		// The line resolves against the *seller's* catalogue — the org the price and the VAT
		// code belong to — not `invoice.org_id`, which is the buyer's.
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		let cur = crate::currency::get(store.as_ref(), &invoice.currency).await?;
		// A draft's `buyer_country` is only snapshotted at issue: read the party's.
		let country = match (&invoice.doc_lang, &invoice.buyer_country, invoice.billing_party_id) {
			(None, None, Some(id)) => store.party_by_id(id).await?.map(|p| p.country),
			_ => invoice.buyer_country.clone(),
		};
		let lang = draft::doc_lang(invoice.doc_lang.as_deref(), country.as_deref());
		let base = currency::base(&self.app).await?.code;
		let mut new_lines = draft::resolve(
			store.as_ref(),
			seller.org_id,
			&cur,
			&base,
			invoice.rate_e6,
			lang,
			std::slice::from_ref(&line),
		)
		.await?;
		self.rewrite(ctx, invoice, None, move |lines| {
			lines.append(&mut new_lines);
			Ok(())
		})
		.await
	}

	pub async fn edit_line(
		&self,
		ctx: &Ctx,
		uid: &str,
		line_no: u32,
		patch: LinePatch,
	) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		let line_err = |msg| Error::coded(StatusCode::BAD_REQUEST, "E-INV-LINE", msg);
		// Priced here, not in the closure: `rewrite` runs it synchronously.
		let reset_price = if patch.unit_price.is_null() {
			let store = self.store();
			let stored = store
				.invoice_lines(invoice.id)
				.await?
				.into_iter()
				.find(|l| l.line_no == i64::from(line_no))
				.ok_or(Error::NotFound)?;
			let Some(id) = stored.service_id else {
				return Err(line_err("a line without a service has no catalogue price"));
			};
			// A pricing hook ran at draft and cannot be re-applied, so hook apps cannot reset;
			// storing the hook's adjustment per line would lift this.
			if self.app.extensions.get::<Arc<dyn pricing::PricingHook>>().is_some() {
				return Err(line_err("a pricing hook prices this line: give it a unit price"));
			}
			let svc = store
				.services_by_ids(seller.org_id, &[id])
				.await?
				.into_iter()
				.next()
				.ok_or(Error::NotFound)?;
			let cur = currency::get(store.as_ref(), &invoice.currency).await?;
			let base = currency::base(&self.app).await?.code;
			let (conv, may_convert) =
				draft::org_conversion(store.as_ref(), seller.org_id, &cur, &base).await?;
			let price = draft::catalogue_price(&svc, &conv, may_convert, invoice.rate_e6)?;
			Some((id, price))
		} else {
			None
		};
		self.rewrite(ctx, invoice, None, move |lines| {
			let index = usize::try_from(line_no)
				.ok()
				.and_then(|n| n.checked_sub(1))
				.filter(|n| *n < lines.len())
				.ok_or(Error::NotFound)?;
			let line = &mut lines[index];
			if line.service_id.is_some() && (patch.vat_code.is_some() || patch.product.is_some()) {
				return Err(line_err(draft::SERVICE_LINE_MSG));
			}
			if let Some(v) = patch.description {
				line.description = v;
			}
			if let Some(v) = patch.qty {
				line.qty = v;
			}
			if let Patch::Value(v) = patch.unit_price {
				line.caller_priced |= line.service_id.is_some() && v != line.unit_price;
				line.unit_price = v;
			}
			if let Some((id, p)) = reset_price {
				// The line was read before `rewrite`: a concurrent edit may have moved it.
				if line.service_id != Some(id) {
					return Err(stale());
				}
				line.unit_price = p;
				line.caller_priced = false;
			}
			if let Some(v) = patch.vat_code {
				line.vat_code = v;
			}
			if let Some(v) = patch.discount {
				line.discount = v;
			}
			if let Some(v) = patch.discount_description {
				line.discount_description = v;
			}
			if let Some(v) = patch.note {
				line.note = v;
			}
			if let Some(v) = patch.product {
				line.product = v;
			}
			Ok(())
		})
		.await
	}

	/// Renumbers what follows, because `line_no` is NAV's `lineNumber` and NAV requires
	/// 1..n contiguous — which the store does for free, assigning numbers from slice order.
	pub async fn remove_line(&self, ctx: &Ctx, uid: &str, line_no: u32) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		self.rewrite(ctx, invoice, None, move |lines| {
			let index = usize::try_from(line_no)
				.ok()
				.and_then(|n| n.checked_sub(1))
				.filter(|n| *n < lines.len())
				.ok_or(Error::NotFound)?;
			lines.remove(index);
			Ok(())
		})
		.await
	}

	pub async fn patch(&self, ctx: &Ctx, uid: &str, patch: &InvoicePatch) -> ClResult<Invoice> {
		check_notes(patch.notes.value().map(String::as_str))?;
		// Read here, not per branch: a non-owning org must get `NotFound` before any of the
		// answers below say anything about the invoice.
		let stored = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&stored).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		check_patch_dates(patch)?;
		if stored.status != InvoiceStatus::Draft {
			// §5.5: an issued invoice still takes a note; everything else is frozen, and
			// `E-INV-IMMUTABLE` says so. `E-INV-NOT-DRAFT` is the draft-only-route answer.
			// A `PENDING` draft is frozen for a different reason and says which: the edit is
			// legal again once the payment settles or dies.
			if patch_touches_more_than_notes(patch) {
				return Err(if stored.status == InvoiceStatus::Pending {
					locked()
				} else {
					conflict("E-INV-IMMUTABLE", "an issued invoice takes only a note")
				});
			}
			// `as_option`, not `value()`: `update_notes` is guard-free, so an all-absent body
			// collapsed to `None` and cleared a STORNO row's cancellation reason.
			let Some(notes) = patch.notes.as_option() else { return Ok(stored) };
			// A STORNO's `notes` is the statutory justification `storno::run` wrote there, not a
			// caller's memo. Clearing it is the one note edit an issued invoice does not take.
			if notes.is_none() && stored.kind == crate::store::InvoiceKind::Storno {
				return Err(conflict(
					"E-INV-IMMUTABLE",
					"a storno's cancellation reason cannot be cleared",
				));
			}
			// `pdf::run` short-circuits on an existing `invoice_documents` row and the PDF is
			// served `immutable, max-age=31536000`, so a note edit after rendering leaves the
			// statutory document disagreeing with the API forever.
			if self.store().invoice_document(stored.id).await?.is_some() {
				return Err(conflict(
					"E-INV-IMMUTABLE",
					"this invoice's document is rendered; its note is frozen",
				));
			}
			let updated = self
				.store()
				.update_notes(stored.id, notes.map(String::as_str))
				.await?
				.ok_or(Error::NotFound)?;
			self.audit(ctx, "invoice", Some(updated.uid.as_str()), "PATCH").await;
			return Ok(updated);
		}
		// After the frozen-status answers: a non-draft says LOCKED/IMMUTABLE whatever the field.
		check_method(patch.payment_method)?;
		if let Patch::Value(code) = &patch.series_code {
			self.check_series(seller.id, code).await?;
		}
		// A changed docLang does not re-resolve the catalogue lines' names already on the draft.
		if let Patch::Value(lang) = &patch.doc_lang {
			check_doc_lang(lang)?;
		}
		// A new billing party brings its own document language, unless the caller set one.
		let mut patch = patch.clone();
		if let Some(party_id) = patch.billing_party_id
			&& patch.doc_lang.is_undefined()
			&& Some(party_id) != stored.billing_party_id
		{
			let party = self.store().party_by_id(party_id).await?.ok_or(Error::NotFound)?;
			patch.doc_lang = party.doc_lang.map_or(Patch::Null, Patch::Value);
		}
		let patch = &patch;
		if patch.payment_method.unwrap_or(stored.payment_method) == PaymentMethod::Cash {
			check_today(
				"E-INV-CASH-DATES",
				[
					merged(&patch.fulfilment_date, stored.fulfilment_date.as_ref()),
					merged(&patch.due_date, stored.due_date.as_ref()),
				],
			)?;
		}
		// Over the resolved state: a period patched onto a draft that already carries a
		// fulfilment date conflicts just as one sent together with it.
		check_period(
			merged(&patch.period_start, stored.period_start.as_ref()),
			merged(&patch.period_end, stored.period_end.as_ref()),
			merged(&patch.fulfilment_date, stored.fulfilment_date.as_ref()),
		)?;
		// `rate_e6` is the draft's monetary basis and nothing downstream re-derives it:
		// `issue::freeze` copies whatever is on the row. Changing the rate means changing the
		// currency, which re-prices. (Unreachable over HTTP — the patch body has no such field.)
		if patch.rate_e6.is_some() && patch.currency.is_none() {
			return Err(Error::coded(
				StatusCode::BAD_REQUEST,
				"E-INV-RATE",
				"rate_e6 cannot be patched on its own; change the currency to re-price the draft",
			));
		}
		// Same shape, same reason: a discount is apportioned into each line's `discount_amount`
		// at pricing time, so moving it alone leaves `{net,vat,gross}` contradicting the row and
		// a value with no `discount_kind` makes the draft permanently unissuable.
		if patch.discount_value.is_some() && patch.currency.is_none() {
			return Err(Error::coded(
				StatusCode::BAD_REQUEST,
				"E-INV-DISCOUNT",
				"a discount cannot be patched on its own; it is re-priced with the draft",
			));
		}
		// A currency change moves every stored magnitude, so it goes through the conversion
		// rather than the plain update — `update_draft`'s bare `currency = COALESCE(...)`
		// would relabel an HUF draft as EUR with its lines still in fillér.
		if let Some(code) = patch.currency.clone() {
			return self.change_currency(ctx, uid, &code, patch).await;
		}
		// A moved fulfilment date is a new `rate_e6`, and a new rate re-prices every line, so
		// this routes through the conversion with the invoice's own code: re-stamping without
		// converting leaves the row claiming a rate its lines were never priced at.
		// Compared by code, not by `rate_e6 == 1_000_000`: a non-base currency published at
		// exactly 1.000000 took the `rewrite` branch, which leaves `rate_e6` stale by design.
		let base = CurrencyCode::parse(&self.app.settings.text("currency.base").await?)?;
		if !patch.fulfilment_date.is_undefined() && stored.currency != base {
			let code = stored.currency.clone();
			return self.change_currency(ctx, uid, &code, patch).await;
		}
		// A new billing party is a new VAT verdict and a new fulfilment date is a new HUF rate,
		// so both re-price the whole set. `update_draft` would leave the HUF trio on the old
		// day's rate, and a date with no rate at all would only fail at issue.
		if patch.billing_party_id.is_some() || !patch.fulfilment_date.is_undefined() {
			return self.rewrite(ctx, stored, Some(patch), |_| Ok(())).await;
		}
		let updated = self.store().update_draft(stored.id, patch).await?.ok_or_else(not_draft)?;
		self.audit(ctx, "invoice", Some(updated.uid.as_str()), "PATCH").await;
		Ok(updated)
	}

	/// The HTTP form of [`Invoices::patch`]: the wire sends a `billingPartyUid`, while
	/// [`InvoicePatch`] carries the internal `billing_party_id`. Resolving that is a
	/// org-scoped lookup, so it belongs here and not in a handler.
	///
	/// Translation only — it folds both arguments into the patch and hands it to
	/// [`Invoices::patch`], so there is one guard order and not two.
	pub async fn patch_by_uid(
		&self,
		ctx: &Ctx,
		uid: &str,
		party_uid: Option<&str>,
		currency: Option<&CurrencyCode>,
		patch: &InvoicePatch,
	) -> ClResult<Invoice> {
		let mut patch = patch.clone();
		if let Some(party_uid) = party_uid {
			let org = ctx.org()?;
			let party_uid = PartyId::parse(party_uid)?;
			let party = self.store().party_by_uid(org, &party_uid).await?.ok_or(Error::NotFound)?;
			patch.billing_party_id = Some(party.id);
		}
		if let Some(code) = currency {
			patch.currency = Some(code.clone());
		}
		self.patch(ctx, uid, &patch).await
	}

	/// Re-denominate a draft into `code`. Shared by [`Invoices::patch`] and
	/// [`Invoices::patch_by_uid`]: reaching it through either must give the same draft.
	async fn change_currency(
		&self,
		ctx: &Ctx,
		uid: &str,
		code: &CurrencyCode,
		patch: &InvoicePatch,
	) -> ClResult<Invoice> {
		let mut patch = patch.clone();
		// `invoice_lines.unit_price` and an `AMOUNT` discount are denominated in the *invoice*
		// currency, so a currency change is not a relabelling: every stored magnitude moves with
		// it, or the draft claims fillér figures are cents. Patch and re-price go together.
		let org = ctx.org()?;
		let invoice = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		// **The fulfilment date prices the change, not today** — as in `draft` and `rewrite`.
		// Resolving on today wrote a `rate_e6` that `invoices.rate_date` does not describe, and
		// left the lines priced at one rate with `exchangeRate` filed at another.
		let dated = match patch.fulfilment_date.as_option() {
			Some(d) => d.cloned(),
			None => invoice.fulfilment_date.clone(),
		};
		let priced_on = match dated {
			Some(d) => d,
			None => numbering::date_of(Timestamp::now())?,
		};
		let (cur, rate_e6) =
			draft::currency_for(&self.app, self.store().as_ref(), org, Some(code), &priced_on)
				.await?;
		let old_rate_e6 = invoice.rate_e6;
		patch.currency = Some(cur.code.clone());
		patch.rate_e6 = Some(rate_e6);

		// A **catalogue** line's stored magnitude carries the old currency's `fee_bp`, so
		// re-pricing without `to_base_unfeed` stacked a second markup and compounded on every
		// change. An **ad-hoc** line is the mirror image — stored verbatim with no markup, so
		// unfeeding it lost `fee_bp` each time. Ad-hoc lines and both discounts take the
		// fee-free pair: money in the invoice currency, never catalogue-priced.
		let old_cur = currency::get(self.store().as_ref(), &invoice.currency).await?;
		// Both sides at the seller org's fee: the old one unfeeds what that fee marked up.
		let base = currency::base(&self.app).await?.code;
		let (cur, may_convert) =
			draft::org_conversion(self.store().as_ref(), seller.org_id, &cur, &base).await?;
		let (old_cur, _) =
			draft::org_conversion(self.store().as_ref(), seller.org_id, &old_cur, &base).await?;
		let store = self.store();
		let mut ids: Vec<i64> = store
			.invoice_lines_for(&[invoice.id])
			.await?
			.iter()
			.filter_map(|l| l.service_id)
			.collect();
		ids.sort_unstable();
		ids.dedup();
		let catalogue: std::collections::HashMap<i64, Service> = store
			.services_by_ids(seller.org_id, &ids)
			.await?
			.into_iter()
			.map(|s| (s.id, s))
			.collect();
		// The hook ran once, at draft; only `m` carries what it did, and it must not run again.
		let hooked = self.app.extensions.get::<Arc<dyn pricing::PricingHook>>().is_some();
		let reprice = draft::LineReprice {
			catalogue,
			cur,
			old_cur,
			old_rate_e6,
			rate_e6,
			may_convert,
			hooked,
		};
		if let Some(Discount::Amount(m)) = invoice_discount(&invoice)? {
			patch.discount_value = Some(reprice.convert(m, None)?.0);
		}
		self.rewrite(ctx, invoice, Some(&patch), move |lines| {
			for line in lines.iter_mut() {
				line.unit_price = match line.service_id {
					Some(id) if line.caller_priced => reprice.convert_own(line.unit_price, id)?,
					id => reprice.convert(line.unit_price, id)?,
				};
				if let Some(Discount::Amount(m)) = line.discount {
					line.discount = Some(Discount::Amount(reprice.convert(m, None)?));
				}
			}
			Ok(())
		})
		.await
	}

	/// Throw an unissued draft away. A `PENDING` one is refused with `E-INV-LOCKED`: the delete
	/// takes the zero `payment_allocations` link row with it, so a payment that then succeeded
	/// would land in `settle_full`'s "no invoice to settle" branch — charged and unallocated.
	pub async fn delete_draft(&self, ctx: &Ctx, uid: &str) -> ClResult<()> {
		let invoice = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		if invoice.status == InvoiceStatus::Pending {
			return Err(locked());
		}
		let store = self.store();
		// Inside the hook's transaction, so a hook's writes roll back when nothing was deleted.
		let delete =
			async { if store.delete_draft(invoice.id).await? { Ok(()) } else { Err(not_draft()) } };
		crate::hooks::in_tx::<crate::hooks::OnDelete, _, _>(
			&self.app,
			ctx,
			store.as_ref(),
			&invoice,
			delete,
		)
		.await?;
		self.audit(ctx, "invoice", Some(invoice.uid.as_str()), "DELETE").await;
		Ok(())
	}

	// ------------------------------------------------------------ lifecycle

	/// `DRAFT -> PENDING`: freeze a draft while a gateway holds a charge against its total.
	///
	/// `Ok(false)` when the invoice was not a `DRAFT` — an `ISSUED` invoice paid by card is
	/// already frozen and must keep its status, so that is a no-op and not an error. Called by
	/// the billing crate once the gateway has accepted the payment; locking before that would
	/// freeze a draft for a gateway that then refused.
	pub async fn lock(&self, ctx: &Ctx, uid: &str) -> ClResult<bool> {
		self.set_status(ctx, uid, InvoiceStatus::Draft, InvoiceStatus::Pending).await
	}

	/// [`Invoices::lock`] plus the `CARD` stamp: the gateway has accepted a charge for this
	/// draft's total. The only way `payment_method = CARD` is written — `draft`/`patch` refuse
	/// it — and deliberately not in the script bridge. `Ok(false)` exactly as `lock`: not a
	/// `DRAFT`, so nothing is stamped.
	///
	/// `409 E-INV-CARD-DATES` when the draft carries a fulfilment or due date other than
	/// today ([`check_card_dates`]). `mintworks_billing::allocate::start` refuses it before the
	/// gateway is called; this repeats it for a PATCH that raced the charge.
	pub async fn begin_card_payment(&self, ctx: &Ctx, uid: &str) -> ClResult<bool> {
		let invoice = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		issue::seller_open(&seller)?;
		if invoice.status != InvoiceStatus::Draft {
			return Ok(false);
		}
		check_card_dates(&invoice)?;
		let store = self.store();
		let card = InvoicePatch { payment_method: Some(PaymentMethod::Card), ..Default::default() };
		// Two writes, not one transaction — a crash between them leaves an unlocked CARD draft,
		// which `issue` refuses until re-paid or patched to TRANSFER.
		if store.update_draft(invoice.id, &card).await?.is_none() {
			return Ok(false);
		}
		let locked = store
			.set_status(invoice.id, InvoiceStatus::Draft, InvoiceStatus::Pending)
			.await?;
		self.audit(ctx, "invoice", Some(uid), "CARD-PAYMENT").await;
		Ok(locked)
	}

	/// `PENDING -> DRAFT`: the payment failed, was cancelled or expired, so the cart is editable
	/// again. This is what bounds the lock — Áfa tv. 163. §'s eight-day deadline runs from
	/// teljesítés, not from payment, so a lock with no way back is not an option.
	pub async fn unlock(&self, ctx: &Ctx, uid: &str) -> ClResult<bool> {
		self.set_status(ctx, uid, InvoiceStatus::Pending, InvoiceStatus::Draft).await
	}

	async fn set_status(
		&self,
		ctx: &Ctx,
		uid: &str,
		from: InvoiceStatus,
		to: InvoiceStatus,
	) -> ClResult<bool> {
		let invoice = self.invoice(ctx, uid).await?;
		// The lock is the seller's, as every other mutation here is: `ctx.org()` above scopes the
		// invoice to the buyer, which is not the org whose taxpayer id the document carries.
		let seller = self.seller_of_invoice(&invoice).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		// `unlock` stays open on a closed seller: releasing a dead payment is not a new document.
		if to == InvoiceStatus::Pending {
			issue::seller_open(&seller)?;
		}
		self.store().set_status(invoice.id, from, to).await
	}

	/// Issue a draft, locked or not. Idempotent on status: an already-`ISSUED` invoice returns
	/// unchanged. No step-up: issuing a draft is routine work, unlike [`Invoices::storno`].
	/// A fresh issue mails the invoice per the seller org's `invoice.mail.auto`.
	pub async fn issue(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		self.issue_opts(ctx, uid, &crate::manage::IssueOpts::default()).await
	}

	/// [`Self::issue`], with `send` overriding `invoice.mail.auto`; `Some(false)` also opts the
	/// invoice (and its storno) out, `Some(true)` opts it back in. On an already-issued invoice
	/// only `Some(true)` acts: it queues the automatic mail if the invoice has no mail row yet. A
	/// `FAILED`/`NO_EMAIL` row stays as it is; [`Self::mail_resend`] retries those.
	pub async fn issue_with(&self, ctx: &Ctx, uid: &str, send: Option<bool>) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		self.require_document_role(ctx, &self.seller_of_invoice(&invoice).await?, Role::Admin)
			.await?;
		// A CARD invoice is issued from its payment's own lock; unlocked, nothing has paid it.
		if invoice.payment_method == PaymentMethod::Card && invoice.status == InvoiceStatus::Draft {
			return Err(conflict(
				"E-INV-CARD-UNPAID",
				"a card invoice issues only once its payment opens",
			));
		}
		let was_open = matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Pending);
		let store = self.store();
		let issued = issue::run(&self.app, ctx, store.as_ref(), invoice).await?;
		if was_open {
			self.try_audit(ctx, "invoice", Some(issued.uid.as_str()), "ISSUE").await?;
			mintworks_core::hooks::emit(
				&self.app,
				crate::events::Issued { invoice: issued.uid.clone() },
			);
		}
		if was_open || send == Some(true) {
			self.after_issue(ctx, &issued, send).await;
		}
		Ok(issued)
	}

	/// What [`Self::issue`] would produce now: expected number, fulfilment and due dates. The
	/// number is peeked, not reserved. Same gate and the same pre-allocation refusals as issue.
	pub async fn issue_plan(&self, ctx: &Ctx, uid: &str) -> ClResult<issue::IssuePlan> {
		let invoice = self.open_draft_as_admin(ctx, uid).await?;
		issue::preview(&self.app, self.store().as_ref(), &invoice).await
	}

	/// The draft `uid` (or `Pending`), gated on the seller admin role; else `not_draft()`.
	async fn open_draft_as_admin(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		self.require_document_role(ctx, &self.seller_of_invoice(&invoice).await?, Role::Admin)
			.await?;
		if !matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Pending) {
			return Err(not_draft());
		}
		Ok(invoice)
	}

	/// What [`Self::issue`] would print now for a stored draft: watermarked, rendered on the
	/// spot, stored nowhere. Same gate and refusals as [`Self::issue_plan`].
	pub async fn preview_pdf(&self, ctx: &Ctx, uid: &str) -> ClResult<Vec<u8>> {
		let invoice = self.open_draft_as_admin(ctx, uid).await?;
		crate::pdf::preview(&self.app, self.store().as_ref(), &invoice, None).await
	}

	/// The same preview for a draft body that is never persisted (the subscription editor).
	/// Validated and priced as [`Self::draft`] does (`draft::resolve`, then the pricing hook),
	/// then planned as issue would plan it. `request_id` is ignored: nothing is written.
	pub async fn preview_draft_pdf(&self, ctx: &Ctx, req: &NewDraft) -> ClResult<Vec<u8>> {
		let org = ctx.org()?;
		let store = self.store();
		let seller_row = self.seller_of_org(ctx).await?;
		self.require_document_role(ctx, &seller_row, Role::Admin).await?;
		issue::seller_open(&seller_row)?;
		let prepared = self.prepare_draft(ctx, req, &seller_row).await?;
		// The row `create_draft_full` would write, held in memory only. `id` 0 is never read:
		// `pdf::preview` is handed the lines instead of loading them.
		let invoice = Invoice {
			fulfilment_date: req.fulfilment_date.clone(),
			due_date: req.due_date.clone(),
			period_start: req.period_start.clone(),
			period_end: req.period_end.clone(),
			..new_invoice(org, seller_row.id, req, &prepared).draft_row(Timestamp::now())
		};
		let lines = prepared.lines;
		crate::pdf::preview(&self.app, store.as_ref(), &invoice, Some(lines)).await
	}

	// ------------------------------------------------------------ numbering series

	/// The seller's series, default first. Read gate as [`Self::seller`].
	pub async fn list_series(&self, ctx: &Ctx) -> ClResult<Vec<SellerSeries>> {
		let seller = self.seller_of_org(ctx).await?;
		self.store().list_series(seller.id).await
	}

	/// A new series; `isDefault: true` makes it the default and moves `sellers.series_code`.
	/// A duplicate code is `Error::Conflict`.
	pub async fn create_series(
		&self,
		ctx: &Ctx,
		code: &str,
		patch: &SeriesPatch,
	) -> ClResult<SellerSeries> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let code = code.trim();
		crate::store::bounded_text("code", code, crate::store::MAX_SERIES_CODE)?;
		if code.is_empty() {
			return Err(bad_text("code must not be blank".into()));
		}
		self.hold_logo(ctx, seller.org_id, &patch.logo_blob).await?;
		let series = self.store().create_series(seller.id, code, patch).await?;
		self.audit(ctx, "seller_series", Some(code), "CREATE").await;
		Ok(series)
	}

	/// Set a series' logo or make it the default. Unsetting the default is `E-INV-SERIES-DEFAULT`.
	///
	/// For a config-seeded seller, boot re-applies the configured series as the default, so a
	/// promotion made here lasts until the next restart; see `InvoiceStore::put_seller`.
	pub async fn update_series(
		&self,
		ctx: &Ctx,
		code: &str,
		patch: &SeriesPatch,
	) -> ClResult<SellerSeries> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		let current = crate::store::series_by_code(self.store().as_ref(), seller.id, code)
			.await?
			.ok_or(Error::NotFound)?;
		if patch.is_default == Some(false) && current.is_default {
			return Err(crate::store::default_series_locked());
		}
		self.hold_logo(ctx, seller.org_id, &patch.logo_blob).await?;
		let series = self
			.store()
			.update_series(seller.id, code, patch)
			.await?
			.ok_or(Error::NotFound)?;
		self.audit(ctx, "seller_series", Some(code), "UPDATE").await;
		Ok(series)
	}

	/// Refused for the default (`E-INV-SERIES-DEFAULT`) and for a series any invoice, draft
	/// included, carries (`E-INV-SERIES-IN-USE`).
	pub async fn delete_series(&self, ctx: &Ctx, code: &str) -> ClResult<()> {
		let seller = self.seller_admin(ctx).await?;
		issue::seller_open(&seller)?;
		if !self.store().delete_series(seller.id, code).await? {
			return Err(Error::NotFound);
		}
		self.audit(ctx, "seller_series", Some(code), "DELETE").await;
		Ok(())
	}

	/// `E-INV-SERIES-UNKNOWN` unless `code` is one of the seller's series. The store checks
	/// again at allocation; this answers at draft/patch time, while the draft is correctable.
	async fn check_series(&self, seller_id: i64, code: &str) -> ClResult<()> {
		if crate::store::series_by_code(self.store().as_ref(), seller_id, code)
			.await?
			.is_some()
		{
			return Ok(());
		}
		Err(crate::store::unknown_series())
	}

	/// Claims a logo blob for the seller's org, so the blob GC never collects one a seller
	/// version or series points at. Also the access check: the blob must be the seller org's.
	/// One holder per org and never released, so a replaced logo stays stored (old
	/// seller versions still name it); release per holder if logo churn ever matters.
	async fn hold_logo(&self, ctx: &Ctx, org: i64, logo: &Patch<String>) -> ClResult<()> {
		if let Patch::Value(uid) = logo {
			let blobs = mintworks_core::blob::Blobs::from_app(&self.app)?;
			let blob = blobs.get(ctx, uid).await?;
			if blob.org_id != Some(org) {
				return Err(Error::NotFound);
			}
			if !LOGO_MIMES.contains(&blob.mime.as_str()) {
				return Err(bad_text(format!(
					"logo must be PNG, JPEG or SVG, not '{}'",
					blob.mime
				)));
			}
			if !usize::try_from(blob.size).is_ok_and(|n| n <= crate::pdf::MAX_LOGO_BYTES) {
				return Err(bad_text("logo exceeds 2 MiB".into()));
			}
			let path = mintworks_core::blob::blob_path(&self.app.config.data_dir, &blob.sha256)?;
			if !logo_file_matches(&path, &blob.mime).await? {
				return Err(bad_text(format!(
					"logo must be PNG, JPEG or SVG; the bytes are not {}",
					blob.mime
				)));
			}
			blobs.claim(ctx, uid, &logo_holder(org)).await?;
		}
		Ok(())
	}

	/// A seller logo's bytes, for any member of the acting org: a PNG, JPEG or SVG blob of that org
	/// which some seller version or series claimed. Anything else — another org's blob, an
	/// invoice PDF, an unclaimed upload — is NotFound.
	pub async fn logo(
		&self,
		ctx: &Ctx,
		uid: &str,
	) -> ClResult<(mintworks_core::store::Blob, Vec<u8>)> {
		mintworks_core::auth_mw::require_role(&self.app, ctx, Role::Member).await?;
		let blobs = mintworks_core::blob::Blobs::from_app(&self.app)?;
		let blob = blobs.get(ctx, uid).await?;
		let org = ctx.org()?;
		if blob.org_id != Some(org)
			|| !LOGO_MIMES.contains(&blob.mime.as_str())
			|| !blobs.refs(ctx, uid).await?.contains(&logo_holder(org))
		{
			return Err(Error::NotFound);
		}
		let (blob, path) = blobs.open(ctx, uid).await?;
		Ok((blob, read_document(&path).await?))
	}

	/// Stores an uploaded logo as an unclaimed blob of the acting org; Admin, checked first. The
	/// `Content-Type` (parameters ignored) must be PNG, JPEG or SVG and agree with the bytes.
	pub async fn upload_logo(
		&self,
		ctx: &Ctx,
		content_type: &str,
		body: axum::body::Bytes,
	) -> ClResult<mintworks_core::ids::BlobId> {
		mintworks_core::auth_mw::require_role(&self.app, ctx, Role::Admin).await?;
		let claimed = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
		let mime = match LOGO_MIMES.into_iter().find(|m| *m == claimed) {
			Some(m) if logo_bytes_match(m, body.clone()).await? => m,
			_ => {
				return Err(Error::Validation(
					"the logo must be a PNG, JPEG or SVG image matching its Content-Type".into(),
				));
			}
		};
		mintworks_core::blob::Blobs::from_app(&self.app)?
			.put(ctx, ctx.org()?, body, mime, None)
			.await
	}

	/// Cancel an issued invoice, returning the STORNO counter-invoice.
	///
	/// **Step-up.** The gate lives here rather than in the handler: `routes::org_manage`
	/// is the bundle most consumers leave unmounted, so a router-level gate would let the
	/// primary integration path file a legally binding NAV modification with no re-presented
	/// credential. `require_stepup` exempts `Actor::System`. The storno is mailed per
	/// `invoice.mail.auto` unless the original was opted out.
	pub async fn storno(&self, ctx: &Ctx, uid: &str, reason: &str) -> ClResult<Invoice> {
		self.storno_with(ctx, uid, reason, None).await
	}

	/// [`Self::storno`], with `send` overriding `invoice.mail.auto`.
	pub async fn storno_with(
		&self,
		ctx: &Ctx,
		uid: &str,
		reason: &str,
		send: Option<bool>,
	) -> ClResult<Invoice> {
		self.storno_inner(ctx, uid, reason, StornoMode { send, nav_gate: true, replacement: None })
			.await
	}

	/// [`Self::storno`] without the NAV gate, for a caller that cannot retry a refusal (a
	/// called-off pay-ahead). Safe because the storno's `NAV_REPORT` waits for the original's
	/// acceptance in `mintworks_nav::job`; the role and step-up checks still apply.
	pub async fn storno_queued(&self, ctx: &Ctx, uid: &str, reason: &str) -> ClResult<Invoice> {
		self.storno_inner(
			ctx,
			uid,
			reason,
			StornoMode { send: None, nav_gate: false, replacement: None },
		)
		.await
	}

	pub(crate) async fn storno_inner(
		&self,
		ctx: &Ctx,
		uid: &str,
		reason: &str,
		mode: StornoMode,
	) -> ClResult<Invoice> {
		// `storno::run` stores this verbatim in the counter-invoice's `notes` column, so it
		// takes the same gate the other two `notes` paths do — and this one cannot be
		// corrected afterwards: the counter-invoice is numbered and immutable at creation.
		check_notes(Some(reason))?;
		let original = self.invoice(ctx, uid).await?;
		let seller = self.seller_of_invoice(&original).await?;
		self.require_document_role(ctx, &seller, Role::Admin).await?;
		mintworks_core::auth_mw::require_stepup(&self.app, ctx).await?;
		issue::seller_open(&seller)?;
		// Only the NAV reasons refuse here; DRAFT / ALREADY_STORNOED / IS_STORNO keep
		// `storno::run`'s older codes.
		if mode.nav_gate
			&& let Some(reason @ ("NAV_HELD" | "NOT_CONFIRMED" | "NAV_UNKNOWN")) =
				self.storno_gate(ctx, &original).await.reason
		{
			return Err(storno_blocked(reason));
		}
		let store = self.store();
		let cancelled =
			storno::run(&self.app, ctx, store.as_ref(), &original, reason, mode.replacement)
				.await?;
		self.try_audit(ctx, "invoice", Some(cancelled.uid.as_str()), "STORNO").await?;
		self.after_issue(ctx, &cancelled, mode.send).await;
		Ok(cancelled)
	}

	/// [`storno::can_storno`] for the storno gate: a probe error reads as `NAV_UNKNOWN`.
	pub(crate) async fn storno_gate(&self, ctx: &Ctx, inv: &Invoice) -> storno::StornoCheck {
		self.filing_and_gate(ctx, inv).await.1
	}

	/// `ISSUED -> PAID`, with the `audit_logs` row the bare store write never had.
	///
	/// Unrouted, and no longer the payment path: `BillingStore::settle` writes `PAID` from the
	/// allocation sum, in the transaction that wrote the allocation. What is left for this is
	/// an operator declaring an invoice paid with no `payments` row behind it at all.
	///
	/// There is deliberately no counterpart for `STORNOED`. [`Invoices::storno`] is the only
	/// way to reach it, because the status flip on its own leaves a cancelled invoice with no
	/// counter-invoice — which is not a state NAV accepts.
	pub async fn mark_paid(&self, ctx: &Ctx, uid: &str) -> ClResult<Invoice> {
		let invoice = self.invoice(ctx, uid).await?;
		self.require_document_role(ctx, &self.seller_of_invoice(&invoice).await?, Role::Admin)
			.await?;
		require_transfer(&invoice)?;
		if !self.store().mark_paid(invoice.id).await? {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-INV-IMMUTABLE",
				"only an ISSUED invoice can be marked paid",
			));
		}
		self.audit(ctx, "invoice", Some(uid), "PAID").await;
		self.invoice(ctx, uid).await
	}

	/// Record how much of an issued invoice has been paid, with the `audit_logs` row the bare
	/// store write never had. `paid_at` is stamped by the caller when `paid_amount` first
	/// reaches `gross`; `mintworks-billing` owns `payment_allocations` and recomputes the total
	/// from it, which is why this method takes the amount rather than deriving one.
	///
	/// Distinct from [`Invoices::mark_paid`]: this writes the amount, that flips the status.
	/// A partial payment is the case where one happens without the other.
	pub async fn set_paid(
		&self,
		ctx: &Ctx,
		uid: &str,
		paid_amount: Money,
		paid_at: Option<Timestamp>,
	) -> ClResult<Invoice> {
		// A `Money` past the envelope stored here is unreadable afterwards — `read_money`
		// rejects it, and this method reads the invoice first, so it cannot repair the row.
		let paid_amount = Money(bounded(paid_amount.0)?);
		let invoice = self.invoice(ctx, uid).await?;
		self.require_document_role(ctx, &self.seller_of_invoice(&invoice).await?, Role::Admin)
			.await?;
		require_transfer(&invoice)?;
		if !self.store().set_paid(invoice.id, paid_amount, paid_at).await? {
			return Err(Error::coded(
				StatusCode::CONFLICT,
				"E-INV-IMMUTABLE",
				"only an ISSUED or PAID invoice can take a payment",
			));
		}
		self.audit(ctx, "invoice", Some(uid), "PAY").await;
		self.invoice(ctx, uid).await
	}

	/// Draft, lines, VAT determination and issue in one call — what subscription renewal and
	/// the payment-succeeded job use, with no consumer in the loop. Deduped on `request_id`
	/// exactly as [`Invoices::draft`] is, so a retried checkout yields one invoice.
	pub async fn issue_now(&self, ctx: &Ctx, req: &NewDraft) -> ClResult<Invoice> {
		let invoice = self.draft(ctx, req).await?;
		// A retried `request_id` hands back the already-issued row; that must not emit twice.
		let was_open = matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Pending);
		let store = self.store();
		let issued = issue::run(&self.app, ctx, store.as_ref(), invoice).await?;
		self.try_audit(ctx, "invoice", Some(issued.uid.as_str()), "ISSUE").await?;
		if was_open {
			mintworks_core::hooks::emit(
				&self.app,
				crate::events::Issued { invoice: issued.uid.clone() },
			);
			self.after_issue(ctx, &issued, None).await;
		}
		Ok(issued)
	}
}

/// How [`Invoices::storno_inner`] runs: `send` overrides `invoice.mail.auto`, `nav_gate`
/// refuses on the NAV reasons, `replacement` is the Javítás draft `invoice.on_storno` reports.
pub(crate) struct StornoMode {
	pub send: Option<bool>,
	pub nav_gate: bool,
	pub replacement: Option<InvoiceId>,
}

/// `409 E-INV-STORNO-BLOCKED`, the reason code as the message suffix; `NAV_UNKNOWN` is a
/// retryable `503`, since NAV's answer is only unknown, not negative.
pub(crate) fn storno_blocked(reason: &str) -> Error {
	let msg = format!("this invoice cannot be cancelled: {reason}");
	match reason {
		"NAV_UNKNOWN" => {
			Error::coded_retry(StatusCode::SERVICE_UNAVAILABLE, "E-INV-STORNO-BLOCKED", msg)
		}
		_ => Error::coded(StatusCode::CONFLICT, "E-INV-STORNO-BLOCKED", msg),
	}
}

/// Every `invoices.notes` write, wherever it enters: `draft`, `patch`, and the storno `reason`,
/// which is stored in the same column.
fn check_notes(notes: Option<&str>) -> ClResult<()> {
	match notes {
		Some(v) => crate::store::bounded_multiline_text("notes", v, crate::store::MAX_NOTES),
		None => Ok(()),
	}
}

fn to_patch(value: Option<String>) -> Patch<String> {
	match value {
		Some(v) => Patch::Value(v),
		None => Patch::Undefined,
	}
}

/// This crate's condition alerts, registered by the application with
/// `AppBuilder::alerts(mintworks_invoice::service_api::alerts)`.
///
/// One code, `A-RATE-MISSING`. Nothing failed — `FETCH_RATES` succeeding while MNB publishes
/// no series for a newly enabled currency is the usual way here — so no job alert covers it;
/// the first sign would otherwise be `E-INV-NO-RATE` on somebody's issue attempt, which is
/// exactly when it is too late.
///
/// Probed per currency rather than in SQL, the way `issue` probes: the usable-rate rule spans
/// `currencies.mode` and two settings, which SQL cannot join against. Both of `issue`'s legs
/// are checked — the pricing rate against `currency.base`, and the HUF figure Áfa tv. 172. §
/// makes mandatory — so a non-HUF-base deployment flags its own base currency when the HUF
/// leg is missing.
///
/// # Errors
/// Propagates the settings and store reads; `Error::Internal` when no `InvoiceStore` was
/// registered.
pub async fn alerts(app: App) -> ClResult<Vec<Alert>> {
	let store = store(&app)?;
	let base = CurrencyCode::parse(&app.settings.text("currency.base").await?)?;
	let source = app.settings.text("currency.rate_source").await?;
	let max_age = app.settings.int("currency.max_rate_age_days").await?;
	let today = resolved_today()?;

	let mut broken = Vec::new();
	for cur in store.currency_list(false).await? {
		for target in [&CurrencyCode::huf(), &base] {
			let rate = currency::effective_rate_e6(
				store.as_ref(),
				&cur,
				target,
				&base,
				&source,
				&today,
				max_age,
			)
			.await;
			if rate.is_err() {
				broken.push(cur.code.clone());
				break;
			}
		}
	}
	if broken.is_empty() {
		return Ok(Vec::new());
	}
	Ok(vec![Alert {
		code: "A-RATE-MISSING",
		severity: Severity::Error,
		count: i64::try_from(broken.len()).unwrap_or(i64::MAX),
		message: format!(
			"no usable {source} rate for {} on {today}; issuing in {} will fail",
			broken.iter().map(CurrencyCode::as_str).collect::<Vec<_>>().join(", "),
			if broken.len() == 1 { "it" } else { "them" }
		),
		since: None,
		link: None,
	}])
}

/// A file's first eight bytes (fewer if shorter), for `sniff_image`.
async fn read_head(path: &std::path::Path) -> std::io::Result<Vec<u8>> {
	use tokio::io::AsyncReadExt as _;
	let mut head = Vec::with_capacity(8);
	tokio::fs::File::open(path).await?.take(8).read_to_end(&mut head).await?;
	Ok(head)
}

/// The route bundles' entry points: each takes a wire body, resolves the currency its amounts
/// are in, calls the domain method and hydrates the result, so a handler makes one call.
impl Invoices {
	/// `POST /api/invoices`: [`Self::draft`] from a wire body, hydrated.
	///
	/// # Errors
	/// `E-INV-LINE` (400) on a malformed line; otherwise see [`Self::draft`].
	pub async fn draft_body(&self, ctx: &Ctx, body: NewDraftBody) -> ClResult<FullInvoice> {
		let cur = self.currency(ctx, body.currency.as_ref()).await?;
		let draft = self.draft(ctx, &body.into_draft(&cur)?).await?;
		self.hydrate(ctx, draft, true).await
	}

	/// `PATCH /api/invoices/{uid}`: [`Self::patch_by_uid`] from a wire body, hydrated.
	///
	/// # Errors
	/// See [`Self::patch_by_uid`].
	pub async fn patch_body(
		&self,
		ctx: &Ctx,
		uid: &str,
		body: InvoicePatchBody,
	) -> ClResult<FullInvoice> {
		let patch = InvoicePatch {
			payment_method: body.payment_method,
			fulfilment_date: body.fulfilment_date,
			due_date: body.due_date,
			period_start: body.period_start,
			period_end: body.period_end,
			notes: body.notes,
			series_code: body.series_code,
			doc_lang: body.doc_lang,
			keep_draft: body.keep_draft,
			..Default::default()
		};
		let updated = self
			.patch_by_uid(
				ctx,
				uid,
				body.billing_party_uid.as_deref(),
				body.currency.as_ref(),
				&patch,
			)
			.await?;
		self.hydrate(ctx, updated, true).await
	}

	/// `POST /api/invoices/preview`: a stored draft or an unsaved draft body, as a preview PDF.
	///
	/// # Errors
	/// See [`Self::preview_pdf`] and [`Self::preview_draft_pdf`].
	pub async fn preview_body(&self, ctx: &Ctx, body: PreviewBody) -> ClResult<Vec<u8>> {
		match body {
			PreviewBody::Uid { uid } => self.preview_pdf(ctx, &uid).await,
			PreviewBody::Draft(body) => {
				let cur = self.currency(ctx, body.currency.as_ref()).await?;
				self.preview_draft_pdf(ctx, &(*body).into_draft(&cur)?).await
			}
		}
	}

	/// `POST /api/invoices/{uid}/lines`: [`Self::add_line`] from a wire body, hydrated.
	///
	/// # Errors
	/// `E-INV-LINE` (400) on a malformed line; otherwise see [`Self::add_line`].
	pub async fn add_line_body(
		&self,
		ctx: &Ctx,
		uid: &str,
		body: LineBody,
	) -> ClResult<FullInvoice> {
		let cur = self.invoice_currency(ctx, uid).await?;
		let updated = self.add_line(ctx, uid, body.into_line(&cur)?).await?;
		self.hydrate(ctx, updated, true).await
	}

	/// `PATCH /api/invoices/{uid}/lines/{lineNo}`: [`Self::edit_line`] from a wire body, hydrated.
	///
	/// # Errors
	/// See [`Self::edit_line`].
	pub async fn edit_line_body(
		&self,
		ctx: &Ctx,
		uid: &str,
		line_no: u32,
		body: LinePatchBody,
	) -> ClResult<FullInvoice> {
		let cur = self.invoice_currency(ctx, uid).await?;
		let updated = self.edit_line(ctx, uid, line_no, body.into_patch(&cur)?).await?;
		self.hydrate(ctx, updated, true).await
	}

	/// [`Self::remove_line`], hydrated.
	///
	/// # Errors
	/// See [`Self::remove_line`].
	pub async fn remove_line_full(
		&self,
		ctx: &Ctx,
		uid: &str,
		line_no: u32,
	) -> ClResult<FullInvoice> {
		let updated = self.remove_line(ctx, uid, line_no).await?;
		self.hydrate(ctx, updated, true).await
	}

	/// [`Self::issue_opts`], hydrated.
	///
	/// # Errors
	/// See [`Self::issue_opts`].
	pub async fn issue_full(
		&self,
		ctx: &Ctx,
		uid: &str,
		opts: &crate::manage::IssueOpts,
	) -> ClResult<FullInvoice> {
		let issued = self.issue_opts(ctx, uid, opts).await?;
		self.hydrate(ctx, issued, true).await
	}

	/// [`Self::storno_with`], hydrated: the STORNO counter-invoice, not the cancelled one.
	///
	/// # Errors
	/// See [`Self::storno_with`].
	pub async fn storno_full(
		&self,
		ctx: &Ctx,
		uid: &str,
		reason: &str,
		send: Option<bool>,
	) -> ClResult<FullInvoice> {
		let cancelled = self.storno_with(ctx, uid, reason, send).await?;
		self.hydrate(ctx, cancelled, true).await
	}
}

impl LineBody {
	/// The four unset fields of a catalogue line are filled from the `services` row later,
	/// by `draft::resolve`; an ad-hoc line must carry its own.
	pub(crate) fn into_line(self, cur: &Currency) -> ClResult<Line> {
		let bad = |msg: &'static str| Error::coded(StatusCode::BAD_REQUEST, "E-INV-LINE", msg);
		// `serviceCode` with `vatCode` is refused by `draft::resolve`, the trust boundary (a copy
		// here would let `Invoices::draft` bypass it); its `unitPrice` overrides the catalogue's.
		let unit_price = self.unit_price.as_ref().map(|w| catalog::money_in(w, cur)).transpose()?;
		let discount = discount_of(self.discount_kind, self.discount_value)?;
		// Blank is not absent: NAV's `lineDescription` is `SimpleText512NotBlankType`, so an
		// empty string is filed, rejected, and retried eight times, then hourly by
		// `NAV_SWEEP` forever.
		let blank = |s: &Option<String>| s.as_ref().is_none_or(|v| v.trim().is_empty());
		let catalogue = self.service_code.is_some() || self.service_uid.is_some();
		if !catalogue {
			if blank(&self.description) || blank(&self.unit) {
				return Err(bad("an ad-hoc line needs a description and a unit"));
			}
			// No `services` row to fall back on, and `Money::ZERO` passes the step, sign and
			// `draft::price` checks below. An explicit `"0.00"` stays legal.
			if self.unit_price.is_none() {
				return Err(bad("an ad-hoc line needs a unit price"));
			}
		}
		// `vatCode` is optional on the wire for an ad-hoc line and defaults to `STD27`; on a
		// catalogue line it stays `None`, which is what `resolve` refuses.
		let vat_code =
			if catalogue { self.vat_code } else { Some(self.vat_code.unwrap_or(VatCode::Std27)) };
		Ok(Line {
			unit_price,
			discount,
			vat_code,
			code: self.service_code,
			service_uid: self.service_uid,
			description: self.description.unwrap_or_default(),
			unit: self.unit.unwrap_or_default(),
			qty: self.qty,
			discount_description: self.discount_description,
			note: self.note,
			product: self.product,
		})
	}
}

impl NewDraftBody {
	pub(crate) fn into_draft(self, cur: &Currency) -> ClResult<NewDraft> {
		let billing_party = match &self.billing_party_uid {
			Some(uid) => Party::Uid(PartyId::parse(uid)?),
			None => Party::OrgDefault,
		};
		let mut lines = Vec::with_capacity(self.lines.len());
		for line in self.lines {
			lines.push(line.into_line(cur)?);
		}
		Ok(NewDraft {
			billing_party,
			lines,
			discount: discount_of(self.discount_kind, self.discount_value)?,
			request_id: self.request_id,
			source_ref: self.source_ref,
			payment_method: self.payment_method,
			currency: self.currency,
			fulfilment_date: self.fulfilment_date,
			due_date: self.due_date,
			period_start: self.period_start,
			period_end: self.period_end,
			notes: self.notes,
			series_code: self.series_code,
			doc_lang: self.doc_lang,
			keep_draft: self.keep_draft,
		})
	}
}

impl LinePatchBody {
	pub(crate) fn into_patch(self, cur: &Currency) -> ClResult<LinePatch> {
		// `LinePatch::discount` is `Option<Option<_>>`: outer absent leaves it alone, inner
		// `None` clears it. An explicit `null` on either half is the clear.
		let discount = match (self.discount_kind, self.discount_value) {
			(Patch::Undefined, Patch::Undefined) => None,
			(Patch::Null, _) | (_, Patch::Null) => Some(None),
			(kind, value) => Some(discount_of(
				match kind {
					Patch::Value(k) => Some(k),
					_ => None,
				},
				match value {
					Patch::Value(v) => Some(v),
					_ => None,
				},
			)?),
		};
		let unit_price = match &self.unit_price {
			Patch::Value(w) => Patch::Value(catalog::money_in(w, cur)?),
			Patch::Null => Patch::Null,
			Patch::Undefined => Patch::Undefined,
		};
		Ok(LinePatch {
			unit_price,
			discount,
			description: self.description,
			qty: self.qty,
			vat_code: self.vat_code,
			discount_description: match self.discount_description {
				Patch::Undefined => None,
				Patch::Null => Some(None),
				Patch::Value(v) => Some(Some(v)),
			},
			note: match self.note {
				Patch::Undefined => None,
				Patch::Null => Some(None),
				Patch::Value(v) => Some(Some(v)),
			},
			product: self.product,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A ~2 MB `notes` — axum's default body limit — made `RENDER_PDF` exhaust its eight
	/// attempts, after which `Invoices::document` answers `E-INV-PDF-PENDING` forever for an
	/// invoice that is numbered, immutable and so beyond correction.
	#[test]
	fn notes_are_bounded_and_refuse_control_characters() {
		assert_eq!(
			check_notes(Some(&"x".repeat(crate::store::MAX_NOTES + 1)))
				.unwrap_err()
				.parts()
				.1,
			"E-INV-TOO-LONG"
		);
		assert_eq!(check_notes(Some("before\u{1}after")).unwrap_err().parts().1, "E-INV-BAD-TEXT");

		// Line breaks stay legal here, unlike every NAV-bound field: `notes` reaches no
		// `invoiceData` element, and an invoice note is naturally multi-line.
		check_notes(Some("first line\nsecond line")).unwrap();
		check_notes(Some("tab\there")).unwrap();
		check_notes(None).unwrap();
	}
}

// vim: ts=4
