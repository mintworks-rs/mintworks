// SPDX-License-Identifier: MPL-2.0
// Wire shapes, camelCase, mirroring the framework's serde views. Amounts are
// strings and are never parsed into a JavaScript number: Money is i64 minor
// units server-side and a float here would lose the cent.

export interface MoneyWire {
	amount: string
	currency: string
}

export interface Page<T> {
	items: T[]
	nextCursor: string | null
	/** Rows the filter matches across every page; only `GET /api/invoices` and
	 *  `GET /api/billing-parties` send it. */
	total?: number
}

export interface ErrorBody {
	/** `fields` is present only on `E-CORE-VALIDATION`, keyed by field name and valued by an
	 *  **error code** (`E-CORE-FORMAT`, `E-CORE-RANGE`) — not by displayable prose, so a
	 *  consumer must map the code to text before showing it. */
	error: { errCode: string; errStr: string; fields?: Record<string, string> }
}

// --- proof of work (crates/auth/src/pow.rs) ---

/** The four scopes `GET /api/pow/challenge?scope=` accepts. */
export type PowScope = 'register' | 'resend-activation' | 'password-reset' | 'login'

export interface PowChallenge {
	salt: string
	/** Required leading zero *bits* of sha256(salt + String(nonce)). */
	difficulty: number
	exp: string
	sig: string
}

export interface PowProof {
	salt: string
	exp: string
	sig: string
	nonce: number
}

// --- auth (crates/auth/src/token.rs, consent.rs) ---

export type LegalKind = 'TOS' | 'PRIVACY' | 'EINVOICE' | 'WITHDRAWAL_WAIVER'

export interface Account {
	uid: string
	email: string
	name: string | null
	locale: string
	isOperator: boolean
	/** Public, unique; `null` until chosen. */
	handle: string | null
	/** `app.account_role` names held, sorted. Advisory, for the UI — the server re-checks. */
	appRoles: string[]
}

/** `PATCH /api/account`: `handle: null` clears it; `name` and `locale` only replace. */
export interface AccountPatch {
	handle?: string | null
	name?: string
	locale?: string
}

/** Exactly one `ROOT` org exists, the platform. This app creates personal orgs only. */
export type OrgKind = 'ROOT' | 'PERSONAL' | 'SHARED'
export type Role = 'MEMBER' | 'ADMIN' | 'OWNER'

export interface Org {
	uid: string
	name: string
	kind: OrgKind
	role: Role
	billingCurrency: string | null
}

/** The body of POST /api/auth/login, /refresh and GET /api/auth/me. The token
 *  fields are present but deliberately unused — auth rides the HttpOnly cookies. */
export interface LoginBody {
	accessToken?: string
	refreshToken?: string
	expiresIn?: number
	account: Account
	org: Org | null
	orgs: { uid: string; name: string; kind: OrgKind; role: Role }[]
	consentsRequired: LegalKind[]
}

/** The body of POST /api/auth/switch-org; the session itself rides the rotated cookies. */
export interface SwitchResponse {
	accessToken: string
	refreshToken: string
	expiresIn: number
}

export interface LegalDoc {
	kind: LegalKind
	locale: string
	version: string
	title: string
	/** Verbatim Markdown — the consent record is about this exact text. */
	body: string
	sha256: string
	effectiveFrom: string
}

// --- invoicing (crates/invoice/src/routes.rs) ---

// `billing_parties.kind` on the wire, one letter: the Rust enum in
// `crates/invoice/src/store.rs` renames its variants, so a spelt-out `PRIVATE` is a 422.
export type PartyKind = 'P' | 'C'

export interface BillingParty {
	uid: string
	kind: PartyKind
	name: string
	country: string
	taxNumber: string | null
	euVatId: string | null
	groupTaxNo: string | null
	postcode: string | null
	city: string | null
	street: string | null
	/** Always `emails[0]`; null when the list is empty. */
	email: string | null
	/** Every address, primary first; at most 10. */
	emails: string[]
	/** The currency a new draft for this party opens in; null falls back to the org's. */
	currency: string | null
	isDefault: boolean
	/** Overrides the seller's payment term; null inherits it. */
	paymentDays: number | null
	/** The method a new draft for this party starts with; null is TRANSFER. */
	paymentMethod: 'TRANSFER' | 'CASH' | null
	/** `hu`, `en` or `hu-en`; null derives it from `country` (HU -> `hu`, else `en`). */
	docLang: string | null
	createdAt: string
	updatedAt: string
	/** Unpaid gross of its live ISSUED invoices, one entry per currency; only the list sends it. */
	openReceivable?: MoneyWire[]
}

export interface ServiceView {
	uid: string
	code: string | null
	name: string
	description: string | null
	unit: string
	/** `null` = no catalogue price: each line supplies its own. */
	unitPrice: MoneyWire | null
	/** The base currency every `unitPrice` is in. */
	currency: string
	vatCode: string
	active: boolean
	/** Goods, reported to NAV as `PRODUCT`; false is a service. */
	product: boolean
	/** The line text on an `en` document; null falls back to `name`. */
	nameEn: string | null
	/** Own prices in non-base currencies, billed as is; `unitPrice` is in that currency. */
	prices: { currency: string; unitPrice: MoneyWire }[]
}

export interface LineView {
	lineNo: number
	description: string
	unit: string
	/** A decimal string with six places, like `MoneyWire.amount`: 2.5 hours is `'2.500000'`.
	 *  Not the raw 1e6 integer `Booking.qtyE6` carries — `Qty` serializes through
	 *  `to_decimal_string` (`crates/core/src/money.rs`). */
	qty: string
	unitPrice: MoneyWire
	discountKind: string | null
	discountValue: number | null
	discountAmount: MoneyWire
	discountDescription: string | null
	net: MoneyWire
	vatCode: string
	vatRateBp: number
	vat: MoneyWire
	gross: MoneyWire
	/** The booking's date and free-text note. */
	note: string | null
	/** Goods (`lineNatureIndicator = PRODUCT`); a snapshot taken at drafting. */
	product: boolean
	/** A catalogue line whose price is the seller's override, not the catalogue's. */
	callerPriced: boolean
	/** A catalogue line (it has a service, coded or not); `false` is an ad-hoc line. */
	hasService: boolean
	/** The catalogue service's code; absent on a free-text line or a service without one. */
	serviceCode?: string
	/** The catalogue service's uid; absent on a free-text line. */
	serviceUid?: string
}

export interface VatGroupView {
	vatCode: string
	vatRateBp: number
	net: MoneyWire
	vat: MoneyWire
	gross: MoneyWire
	netHuf: MoneyWire | null
	vatHuf: MoneyWire | null
	grossHuf: MoneyWire | null
}

export interface BuyerView {
	kind: PartyKind | null
	name: string | null
	country: string | null
	taxNumber: string | null
	euVatId: string | null
	groupTaxNo: string | null
	postcode: string | null
	city: string | null
	street: string | null
}

/** `PENDING` is a draft frozen while a gateway holds a charge against its total: unnumbered,
 *  never filed at NAV, and back to `DRAFT` if the payment fails. */
/**
 * `GET /api/seller` — the acting org's seller: the statutory data of the `CURRENT`
 * `seller_versions` row plus the live `sellers.series_code`.
 *
 * No currency field. An org's base currency is `LoginBody.org.billingCurrency`, falling back
 * to the deployment's `currency.base` setting — the seller does not carry one.
 */
export interface SellerView {
	uid: string
	/** Not yet live at NAV: invoices issue in the test series. `PUT /api/nav/live` ends it. */
	testMode: boolean
	/** PDF branding. `logoBlob` is a `blobs` uid. */
	email: string | null
	accent: string | null
	logoBlob: string | null
	name: string
	country: string
	taxNumber: string
	groupMemberTaxNo: string | null
	euVatId: string | null
	postcode: string
	city: string
	street: string
	bankAccount: string | null
	bankName: string | null
	smallBusiness: boolean
	cashAccounting: boolean
	/** `NORMAL` or `ALANYI_MENTES`; the income-tax regime is `incomeRegime`. */
	vatScheme: string
	/** `NONE`, `KATA` or `ATALANY`. */
	incomeRegime: string
	/** The átalányadó költséghányad; `null` is the year's general rate. */
	expenseRatioPct: number | null
	/** `YYYY-MM-DD` the current tax status started, when mid-year. */
	regimeSince: string | null
	seriesCode: string
	/** Which `seller_versions` row this is; an invoice names its own through `sellerVer`. */
	sellerVer: number
	status: 'DRAFT' | 'CURRENT' | 'ARCHIVED'
	validFrom: string | null
	supersededAt: string | null
	/** The acting org invoices under an ancestor's seller, not one of its own. */
	inherited: boolean
	/** Read-only since: only payments can be recorded. */
	closedAt: string | null
	/** An invoice has a number, so the tax number is fixed: a new one is a new company. */
	taxNumberLocked: boolean
	/** The org's own payment term; null inherits `defaultPaymentDays`. */
	paymentDays: number | null
	/** The deployment's `invoice.default_payment_days`. */
	defaultPaymentDays: number
	/** Revenue earned before using this app, counted into `TaxLimits` from January of
	 *  `priorRevenueYear`. A HUF amount; null when unset. */
	priorRevenueYear: number | null
	priorRevenue: MoneyWire | null
}

/** What a caller may know about a secret: whether it is set and when it changed. Never the value. */
export interface SecretStatus {
	set: boolean
	updatedAt: string | null
}

/** `POST /api/nav/credentials/test`: NAV took the stored credentials. */
export interface NavCredentialsTest {
	/** The exchange token's expiry, as NAV wrote it. */
	validTo: string
}

/** `GET`/`PUT /api/nav/credentials` — the acting org's seller's NAV connection. */
export interface NavCredentialsStatus {
	login: string | null
	/** The login and all three secrets are set. */
	connected: boolean
	/** Issued invoices not yet reported to NAV — what connecting releases. */
	unreported: number
	/** The seller's oldest open batch fault is NAV refusing the stored credentials. */
	credentialsRefused: boolean
	/** NAV spent a `requestId` of this seller's: nothing files until reconnect or release. */
	held: { code: string; since: string } | null
	techPassword: SecretStatus
	signKey: SecretStatus
	exchangeKey: SecretStatus
}

/** `PUT /api/nav/credentials` body. Write-only: nothing ever reads the three secrets back. */
export interface NavCredentials {
	login: string
	techPassword: string
	signKey: string
	exchangeKey: string
}

/** A `seller_series` row (`GET /api/seller/series`). Exactly one is the default. */
export interface SellerSeries {
	code: string
	/** A `blobs` uid: the series' own logo. */
	logoBlob: string | null
	isDefault: boolean
	/** Some invoice, a draft included, names it: `DELETE` answers `E-INV-SERIES-IN-USE`. */
	inUse: boolean
	createdAt: string
}

/** `PATCH /api/seller/series/{code}` body; `isDefault: false` on the default is refused. */
export interface SeriesPatch {
	logoBlob?: string | null
	isDefault?: boolean
}

/** `GET /api/invoices/{uid}/plan` — what issuing now would produce. The number is peeked,
 *  not reserved: a concurrent issue takes it. */
export interface IssuePlan {
	number: string
	fulfilmentDate: string
	dueDate: string
	testMode: boolean
	seriesCode: string
}

export type InvoiceStatus = 'DRAFT' | 'PENDING' | 'ISSUED' | 'PAID' | 'STORNO' | 'STORNOED'

/** One `GET /api/invoices/{uid}/mails` row: an attempt to email the invoice to its buyer. */
export interface InvoiceMail {
	uid: string
	kind: 'INVOICE' | 'STORNO'
	status: 'QUEUED' | 'SENT' | 'FAILED' | 'NO_EMAIL'
	/** The To; empty on `NO_EMAIL`. */
	recipient: string
	/** The Cc as queued. */
	cc: string[]
	reason: 'DAILY_LIMIT' | 'PDF_TIMEOUT' | 'SEND_FAILED' | null
	/** When it was queued. */
	at: string
	manual: boolean
}

/** `POST /api/invoices/{uid}/send`: the new row, or `NO_EMAIL` with an empty `uid`. */
export interface MailSent {
	uid: string
	status: InvoiceMail['status']
	recipient: string
}

/** `invoice.mail.intro`: the org's intro text per mail kind and language. */
export interface MailIntro {
	invoice: { hu: string; en: string }
	storno: { hu: string; en: string }
}

export interface InvoiceView {
	uid: string
	/** The draft's idempotency key: the caller's, or one the framework mints (`correct:`,
	 *  `plans:`, `sub:`); `null` when none. The minted keys' format is informative, not a
	 *  stable contract. */
	requestId: string | null
	/** Caller-owned reference to what made the draft; the framework never reads it. */
	sourceRef: string | null
	number: string | null
	kind: string
	status: InvoiceStatus
	billingPartyUid: string | null
	originalInvoiceUid: string | null
	stornoInvoiceUid: string | null
	seriesCode: string | null
	testMode: boolean
	docLang: string | null
	issuedAt: string | null
	fulfilmentDate: string | null
	dueDate: string | null
	periodStart: string | null
	periodEnd: string | null
	paymentMethod: string
	currency: string
	hufRate: string | null
	rateDate: string | null
	rateSource: string | null
	net: MoneyWire
	vat: MoneyWire
	gross: MoneyWire
	paidAmount: MoneyWire
	paidAt: string | null
	/** Every applicable Áfa tv. 169. § note key, in issue order. */
	vatNotes: string[]
	notes: string | null
	/** Exempt from the `invoice.draft_ttl_days` sweep while `DRAFT`. */
	keepDraft: boolean
	/** Public-link downloads only. */
	downloadedAt: string | null
	lastDownloadedAt: string | null
	downloadCount: number
	/** As asked for; the resolved figure is apportioned into each line's `discountAmount`. */
	discountKind: 'AMOUNT' | 'PERCENT' | null
	/** Basis points, on `PERCENT` only. */
	discountValue: number | null
	/** On `AMOUNT` only. */
	discountFixed: MoneyWire | null
	buyer: BuyerView | null
	/** Omitted on a listing, present on a single-invoice read. */
	lines?: LineView[]
	vatSummary?: VatGroupView[]
	document?: { kind: string; sha256: string; bytes: number; templateVersion: string }
	/** On a listing only; absent on a draft and in test mode. */
	navState?: 'NAV_OK' | 'NAV_ERROR' | 'NAV_PENDING' | 'NAV_ACK'
	/** On a listing filtered by `email=problem` only: the newest unresolved problem row. */
	mailProblem?: { status: 'NO_EMAIL' | 'FAILED'; at: string }
	/** On a single-invoice read only: whether a storno (or a correction) is allowed now. */
	canStorno?: StornoCheck
	createdAt: string
	updatedAt: string
}

/** Why a storno is refused, checked in this order. The NAV reasons are skipped in test
 *  mode and where no NAV filing probe is registered. */
export type StornoBlockReason = 'DRAFT' | 'ALREADY_STORNOED' | 'IS_STORNO' | 'NAV_HELD' | 'NOT_CONFIRMED' | 'NAV_UNKNOWN'

/** A refusal answers 409 `E-INV-STORNO-BLOCKED`. */
export interface StornoCheck {
	ok: boolean
	reason: StornoBlockReason | null
}

/** One line of a draft. A catalogue line names `serviceCode` or `serviceUid`, never both;
 *  `product` is ad-hoc only.
 *  Mirrors `LineBody` in `crates/invoice/src/routes.rs`; change both together. */
export interface LineBody {
	serviceCode?: string
	serviceUid?: string
	description?: string
	unit?: string
	/** Decimal string, like `LineView.qty`. */
	qty: string
	unitPrice?: MoneyWire
	vatCode?: string
	discountKind?: 'AMOUNT' | 'PERCENT'
	discountValue?: number
	discountDescription?: string
	note?: string
	product?: boolean
}

/** `POST` draft body. Dates are `YYYY-MM-DD`.
 *  Mirrors `NewDraftBody` in `crates/invoice/src/routes.rs`; change both together. */
export interface NewDraftBody {
	/** The draft's idempotency key: a replay returns the draft it made. */
	requestId?: string
	/** Opaque, caller-owned: stored as is and returned on reads. */
	sourceRef?: string
	billingPartyUid?: string
	currency?: string
	paymentMethod?: 'TRANSFER' | 'CARD' | 'CASH' | 'OTHER'
	fulfilmentDate?: string
	dueDate?: string
	periodStart?: string
	periodEnd?: string
	notes?: string
	discountKind?: 'AMOUNT' | 'PERCENT'
	discountValue?: number
	lines?: LineBody[]
	/** One of `GET /api/seller/series`; absent takes the default series. */
	seriesCode?: string
	/** `hu`, `en` or `hu-en`; absent takes the billing party's. */
	docLang?: string
	/** Exempts the draft from the `invoice.draft_ttl_days` sweep. */
	keepDraft?: boolean
}

/** `POST /api/invoices/{uid}/issue`. Dates are `YYYY-MM-DD`; the expected ones are what the
 *  client showed (`IssuePlan.fulfilmentDate` / `dueDate`), and a mismatch answers 409
 *  `E-INV-DATES-CHANGED`. An absent `send` follows `invoice.mail.auto`. */
export interface IssueBody {
	send?: boolean
	expectedFulfilmentDate?: string
	expectedDueDate?: string
}

/** `POST /api/invoices/{uid}/storno`. An absent `send` follows `invoice.mail.auto`. */
export interface StornoBody {
	reason?: string
	send?: boolean
}

/** `POST /api/invoices/{uid}/correct`: the storno issued and the new draft that replaces the
 *  original. */
export interface CorrectResult {
	stornoUid: string
	draftUid: string
}

/** `POST /api/payments/manual`, without the `invoiceUid` `useRecordPayment` adds. `paidOn` is `YYYY-MM-DD`, not in the future;
 *  an absent `amount` pays the remainder. A retry under the same `requestId` records nothing
 *  twice; the same key on another invoice is 409 `E-CORE-CONFLICT`. */
export interface ManualPaymentBody {
	amount?: MoneyWire
	paidOn: string
	requestId?: string
}

export type TimelineKind =
	| 'CREATED'
	| 'ISSUED'
	| 'NAV'
	| 'NAV_CHECK'
	| 'EMAIL'
	| 'DOWNLOAD'
	| 'PAID'
	| 'STORNO'
	| 'REPLACED'

/** The client owns the text: a code plus its `vars`. */
export type TimelineCode =
	| 'CREATED'
	| 'ISSUED' // {number}
	| 'NAV_DONE'
	| 'NAV_WARN'
	| 'NAV_REJECTED' // {error, msg}
	| 'NAV_FAILED' // {error, msg}
	| 'NAV_ATTENTION' // {error, msg}
	| 'NAV_PENDING'
	| 'NAV_HELD' // {result}
	| 'NAV_HELD_ACK' // {result}
	| `NAV_CHECK_${NavAdoptResult}` // {n}
	| 'MAIL_SENT' // {recipient}
	| 'MAIL_QUEUED' // {recipient}
	| 'MAIL_NO_EMAIL'
	| 'MAIL_FAILED' // {reason}
	| 'DOWNLOADED' // {count, last}
	| 'PAID'
	| 'STORNOED_BY' // {number}
	| 'STORNOES' // {number}
	| 'REPLACED_BY' // {number}
	| 'REPLACES' // {number}

export interface TimelineItem {
	/** RFC 3339. */
	at: string
	kind: TimelineKind
	code: TimelineCode
	vars: Record<string, unknown>
	/** The linked invoice's uid, on STORNO and REPLACED items. */
	ref: string | null
	/** The NAV verdict, on the NAV item. */
	verdict: NavVerdict | null
}

/** `GET /api/invoices/{uid}/timeline`, oldest first. `navDiff` is the last NAV comparison's
 *  diff, if any. */
export interface Timeline {
	items: TimelineItem[]
	canStorno: StornoCheck
	navDiff: NavDiff | null
}

/** `GET /api/invoices/counts`: the "needs attention" numbers across the acting org's seller. */
export interface InvoiceCounts {
	drafts: number
	navError: number
	navAttention: number
	emailProblem: number
	overdue: number
}

// --- the dashboard summary (`GET /api/app/summary`) ---
//
// Every bucket is keyed by currency and nothing is converted: no rate applies to a mixed sum,
// so a consumer presents one group per currency and never one summed number.

/** One `(status, currency)` pair. `paid` is what has been received against that bucket, so an
 *  `ISSUED` bucket's outstanding amount is `gross - paid`. */
export interface StatusBucket {
	status: InvoiceStatus
	currency: string
	count: number
	net: MoneyWire
	vat: MoneyWire
	gross: MoneyWire
	paid: MoneyWire
}

/** `'YYYY-MM'` off the fulfilment date, falling back to `issuedAt`. A draft has no number and
 *  never appears here, so the chart is issued business only. */
export interface MonthBucket {
	month: string
	currency: string
	count: number
	gross: MoneyWire
	paid: MoneyWire
}

/** `ISSUED`, past its due date, paid short of gross. */
export interface OverdueBucket {
	currency: string
	count: number
	outstanding: MoneyWire
}

export interface InvoiceSummary {
	statuses: StatusBucket[]
	months: MonthBucket[]
	overdue: OverdueBucket[]
	/** One amount per currency, by payment date in the current Budapest month — unlike
	 *  `months[].paid`, which is by fulfilment month. */
	paidThisMonth: MoneyWire[]
}

/** `GET /api/currencies` (`crates/invoice/src/catalog.rs::CurrencyView`), answered as a
 *  `Page`. `rate` is the base → this rate as a decimal string, null when none applies. */
export interface CurrencyView {
	code: string
	priceRoundStep: number
	/** Minor units a cash payment rounds to (HUF: 500); null = no rounding. */
	cashRoundStep: number | null
	mode: 'FIXED' | 'OFFICIAL'
	rate: string | null
	feeBp: number
	enabled: boolean
}

/** An `org_currencies` row; `feeBp: null` is the currency's own fee. */
export interface OrgCurrency {
	code: string
	convert: boolean
	feeBp: number | null
}

// --- NAV (crates/nav/src/submission.rs) ---
//
// `NavSubmission` is what the booking apps' own `/nav` route returns.

/** `nav_submissions.verdict`; null until NAV answers. Every variant is final. */
export type NavVerdict = 'DONE' | 'WARN' | 'REJECTED' | 'FAILED'
/** What comparing NAV's copy found, or how a bound row got here (`CONFIRMED`, `ATTACHED`). */
export type NavAdoptResult =
	| 'MATCH'
	| 'DIFFERENT'
	| 'NOT_FOUND'
	| 'COMPRESSED'
	| 'NO_ARCHIVE'
	| 'NO_TRANSACTION'
	| 'ALREADY_BOUND'
	| 'CONFIRMED'
	| 'ATTACHED'

export interface NavSubmission {
	op: string
	verdict: NavVerdict | null
	submittedAt: string | null
	message: string | null
}

export type FilingState =
	| 'CLAIMED'
	| 'POSTING'
	| 'IN_DOUBT'
	| 'HELD'
	| 'SENT'
	| 'ACCEPTED'
	| 'REJECTED'
	| 'FAILED'
	| 'CANCELLED'

/**
 * `filing_json` in `crates/nav/src/routes.rs`: the `POST /api/invoices/{uid}/nav/retry` reply.
 * A non-operator reads `transactionId` and `batchUid` as null, and `errorCode` and `errorMsg` only
 * from the invoice's own row; an operator also reads the batch's fault when the row has none.
 */
export interface NavFiling {
	state: FilingState
	op: string
	transactionId: string | null
	idx: number | null
	verdict: NavVerdict | null
	errorCode: string | null
	errorMsg: string | null
	createdAt: string
	doneAt: string | null
	batchUid: string | null
	resolvedAt: string | null
	adoptCheckedAt: string | null
	adoptResult: NavAdoptResult | null
	adoptDiff: NavDiff | null
}

/** `FilingSummary` in `crates/invoice/src/filing.rs`: an invoice's filing as `mintworks-invoice`
 *  reads it through its `FilingProbe`. */
export interface FilingSummary {
	verdict: NavVerdict | null
	state: FilingState | null
	errorCode: string | null
	errorMsg: string | null
	createdAt: string
	doneAt: string | null
	resolvedAt: string | null
	adoptResult: NavAdoptResult | null
	adoptCheckedAt: string | null
	adoptDiff: NavDiff | null
}

/** One field where NAV's copy differs. `field` is a stable code, not text to show. `rate` is the
 *  percentage or exemption case of a `VAT_RATE` item. A null side has no such value. */
export interface NavFieldDiff {
	section: 'SELLER' | 'BUYER' | 'DETAILS' | 'LINE' | 'VAT_RATE' | 'TOTALS'
	index: number | null
	rate: string | null
	field: string
	ours: string | null
	nav: string | null
}

/** `items` is capped at 50; `total` is not. */
export interface NavDiff {
	total: number
	items: NavFieldDiff[]
}

/** `GET /api/admin/nav-submissions` (operator): a filing and the invoice it belongs to. */
export type AdminFiling = NavFiling & { invoiceUid: string }

/** `GET /api/admin/nav-submissions/{uid}/archives`: the stored request/response pairs. */
export interface NavArchive {
	requestXml: string
	responseXml: string
}

/** `GET /api/invoices/lookup/taxpayer/{taxNo}` (Admin); a 204 (unknown, invalid, NAV down) reads as null. */
export interface TaxpayerLookup {
	name: string
	taxNumber: string
	address: { postcode: string; city: string; street: string } | null
}

/** `GET /api/invoices/lookup/vies/{euVatId}`; a 204 reads as null. */
export interface ViesLookup {
	name: string | null
	address: string | null
}

// --- tax limits (crates/invoice/src/taxlimits.rs) ---
//
// Amounts are whole forints as plain numbers, not `MoneyWire`.

/** Running totals of the year up to and including `month`. */
export interface TaxLimitMonth {
	month: string
	invoiced: number
	received: number
	outstanding: number
}

export interface TaxLimit {
	kind: string
	basis: 'INVOICED' | 'RECEIVED'
	/** Null when the year's figure is not published yet. */
	limit: number | null
	fullLimit: number | null
	since: string | null
	used: number
	/** Issued but unpaid; non-zero beside a `RECEIVED` basis only. */
	pending: number
	/** The first month whose running total passes `limit`. */
	crossedOn: string | null
	costPct?: number | null
	taxFreeIncome?: number | null
	startsOn?: string | null
}

/** `GET /api/invoices/tax-limits?year=`. */
export interface TaxLimits {
	year: number
	today: string
	months: TaxLimitMonth[]
	limits: TaxLimit[]
}

// --- bulk upsert (crates/invoice/src/bulk.rs) ---

/** `POST /api/billing-parties/bulk` and `POST /api/services/bulk` (Admin, at most 1000 rows).
 *  A row is field → text. 400 `E-INV-AMBIGUOUS-DECIMAL` refuses the whole request: ask, then
 *  retry with `decimalDot`. */
export interface BulkBody {
	rows: Record<string, string>[]
	onDuplicate: 'skip' | 'update'
	dryRun: boolean
	decimalDot?: 'decimal' | 'thousands'
}

export interface BulkRowResult {
	/** 0-based index into `rows`. */
	row: number
	status: 'create' | 'update' | 'skip' | 'error'
	/** Absent on an error row. */
	uid?: string | null
	error?: string
}

export interface BulkResult {
	results: BulkRowResult[]
}

// --- payments (mintworks-billing) ---

/** `crates/billing/src/provider.rs`. The first four are live; the rest are terminal. */
export type PaymentState =
	| 'PENDING'
	| 'AWAITING_USER'
	| 'RESERVED'
	| 'AUTHORIZED'
	| 'SUCCEEDED'
	| 'PARTIALLY_SUCCEEDED'
	| 'FAILED'
	| 'CANCELED'
	| 'EXPIRED'
	| 'REFUNDED'

export interface PaymentAllocationView {
	invoiceUid: string
	/** `null` on a draft, which has no number yet. */
	invoiceNumber: string | null
	amount: MoneyWire
	allocatedAt: string
}

export interface PaymentView {
	uid: string
	kind: string
	provider: string | null
	providerRef: string | null
	requestId: string | null
	status: PaymentState
	amount: MoneyWire
	refundedAmount: MoneyWire
	/** Where the gateway wants the browser sent; what "Continue payment" navigates to. */
	redirectUrl: string | null
	/** When the gateway must have given up; what the payment countdown reads. */
	expiresAt: string | null
	receivedAt: string | null
	extRef: string | null
	note: string | null
	createdAt: string
	updatedAt: string
	allocations: PaymentAllocationView[]
}

/** `POST /api/admin/payments` (operator): a payment recorded by hand, optionally allocated. */
export interface AdminPaymentBody {
	orgUid: string
	kind: string
	amount: MoneyWire
	receivedAt: string
	extRef?: string
	note?: string
	allocations?: { invoiceUid: string; amount: MoneyWire }[]
}

export interface ProviderView {
	id: string
	caps: { reservation: boolean; recurring: boolean; partialRefund: boolean }
}

/** What the customer chose at checkout. Cash is not offered by a web checkout. */
export type PayMethod = 'CARD' | 'TRANSFER'

// --- API keys (crates/auth/src/apikey.rs) ---

/** `GET /api/api-keys`. `key` is never here: the plaintext exists only in the mint response. */
export interface ApiKeyView {
	uid: string
	name: string
	prefix: string
	scopes: string[]
	createdAt: string
	lastUsedAt: string | null
	expiresAt: string | null
}

/** `POST /api/api-keys` — the one response carrying the plaintext, shown once and never again. */
export interface MintedKey {
	uid: string
	name: string
	prefix: string
	key: string
	scopes: string[]
	createdAt: string
	expiresAt: string | null
}

/** `GET /api/api-keys/scopes` — prefixes only. The verb follows the HTTP method at the route. */
export interface RegisteredScopes {
	prefixes: string[]
}

// --- passkeys (crates/auth/src/webauthn.rs) ---

/** One row of `GET /api/auth/wa/credentials`. */
export interface PasskeyView {
	credentialId: string
	name: string
	createdAt: string
	lastUsedAt: string | null
}

/** Both challenge routes' response: the browser's own options, plus the blob that carries their
 *  server-side state. `options` is the WebAuthn JSON encoding (base64url strings), which
 *  `navigator.credentials` does not accept — `~/auth/webauthn.ts` does the conversion. */
export interface WaChallenge {
	options: unknown
	blob: string
}

// --- QR login (crates/auth/src/qr.rs) ---

/** `POST /api/auth/qr/init`. `secret` is the desktop's alone: it goes back in `x-qr-secret`. */
export interface QrInit {
	sessionId: string
	secret: string
	matchCode: string
}

/** `GET /api/auth/qr/{sessionId}/details` — evidence for the human holding the phone. The match
 *  code is *not* here: the phone types the one shown on the initiating screen, which is what
 *  makes the code a check rather than a value the server hands to whoever saw the QR. */
export interface QrDetails {
	browser: string
	ip: string | null
}

/** The three outcomes that are not a sign-in. Approval answers the login body instead. */
export type QrPending = 'pending' | 'denied' | 'expired'

// --- agent (mintworks-agent) ---

export type AgentRunStatus = 'queued' | 'running' | 'done' | 'error' | 'cancelled' | 'interrupted'

/** A model-requested call. `arguments` is the raw JSON string the model produced. */
export interface AgentToolCall {
	id: string
	name: string
	arguments: string
}

/** One event of `GET /api/agent/runs/{uid}/events`: the SSE `id` is `seq`, `event` is `kind`,
 *  `data` the payload. A run's last event is `done` or `error`. */
export type AgentRunEvent = { seq: number } & (
	| { kind: 'queued'; data: Record<string, never> }
	| { kind: 'delta'; data: { text: string } }
	| {
			kind: 'message'
			data: { role: 'assistant'; content: string; model: string; toolCalls?: AgentToolCall[] }
	  }
	| { kind: 'tool_call'; data: AgentToolCall }
	| {
			kind: 'tool_result'
			data: { id: string; name: string } & (
				| { ok: true; result: unknown }
				| { ok: false; error: string }
			)
	  }
	| { kind: 'done'; data: { status: 'done' | 'cancelled' } }
	| {
			kind: 'error'
			data: { status: 'error' | 'interrupted'; errCode?: string; errStr?: string }
	  }
)

// --- refs (crates/core/src/refs.rs), members (crates/auth/src/org.rs) ---

/** `signup` and `org_invite` are minted by mintworks-auth; any other type is the app's own. */
export interface Ref {
	uid: string
	code: string
	type: string
	target: string | null
	/** The only address that may use it; `null` = anyone. */
	email: string | null
	params: unknown
	/** `null` = unlimited. */
	usesLeft: number | null
	expiresAt: string | null
	status: 'ACTIVE' | 'REVOKED'
	createdAt: string
}

/** `POST /api/refs`; `type` is fixed (and may be omitted) on `POST /api/auth/signup-refs`. */
export interface CreateRef {
	type?: string
	/** A chosen slug; absent mints a random code. */
	code?: string
	target?: string
	email?: string
	params?: unknown
	usesLeft?: number
	expiresAt?: string
}

/** `GET /api/refs/{code}`, public. No reason is given when `valid` is false. */
export interface RefPreview {
	type: string
	valid: boolean
	orgName?: string
}

/** A signed token `POST /api/auth/tokens/check` can judge. */
export type TokenPurpose = 'activate' | 'reset'

/** `totpRequired` is set for `reset` only. */
export interface TokenCheck {
	totpRequired?: boolean
}

/** `accountUid`, `email` and `status` are absent only in a role-change answer for an unanswered invitation; the listing returns accepted members only. */
export interface Member {
	accountUid?: string
	email?: string
	name?: string
	role: Role
	status?: string
	accepted: boolean
	createdAt: string
}

/** `POST /api/auth/register`. `refCode` is a signup/affiliate code or an org invitation. */
export interface RegisterBody {
	email: string
	name?: string
	locale?: string
	consents: { kind: LegalKind; version: string }[]
	pow: PowProof
	refCode?: string
}

// --- entitlements (crates/entitle/src/{service,store}.rs) ---

export interface Entitlements {
	features: string[]
	limits: Record<string, number>
	meters: Record<string, { balance: number; nextExpiry: string | null }>
}

export type GrantSource = 'SUBSCRIPTION' | 'PURCHASE' | 'REWARD' | 'MANUAL' | 'TRIAL'

export interface Grant {
	uid: string
	key: string
	amount: number
	validFrom: string
	/** `null` = forever. */
	validUntil: string | null
	source: GrantSource
	sourceRef: string | null
	createdAt: string
	used: number
}

// --- plans (crates/plans/src/{service,quote,checkout,store,admin}.rs) ---

export interface OfferView {
	uid: string
	code: string
	name: string
	kind: 'ONE_TIME' | 'RECURRING'
	family: string | null
	/** Higher is the bigger tier within a family. */
	rank: number
	interval: 'MONTH' | 'YEAR' | null
	intervalCount: number | null
	validityDays: number | null
	trialDays: number
	prices: MoneyWire[]
	entitlements: { key: string; amount: number; perSeat: boolean }[]
}

/** With `subscription` set it quotes a tier or seat change of that subscription. */
export interface QuoteReq {
	offer: string
	qty?: number
	currency?: string
	coupon?: string
	subscription?: string
}

export interface QuoteLine {
	description: string
	unit: string
	qty: number
	unitPrice: MoneyWire
	net: MoneyWire
	vat: MoneyWire
	gross: MoneyWire
}

/**
 * `effective: 'now'` — a purchase, or an upgrade billed pro rata for the rest of the period.
 * `'period_end'` — a queued change (a downgrade or an interval switch): totals are zero and the change waits for the renewal.
 */
export interface Quote {
	lines: QuoteLine[]
	net: MoneyWire
	vat: MoneyWire
	gross: MoneyWire
	currency: string
	periodStart?: string
	periodEnd?: string
	effective: 'now' | 'period_end'
	quoteToken: string
}

/** `pay`: card payment awaits (`POST /api/invoices/{uid}/pay`); `issued`: transfer invoice;
 *  `trialing`: nothing billed yet; `scheduled`: a queued change (a downgrade or an interval switch), no invoice. */
export interface Checkout {
	invoiceUid?: string
	subscriptionUid?: string
	next: 'pay' | 'issued' | 'trialing' | 'scheduled'
}

export type SubStatus = 'TRIALING' | 'ACTIVE' | 'PAST_DUE' | 'SUSPENDED' | 'CANCELED'

/** No offer code on the wire: match by `family` against `OfferView.family`, or list the
 *  subscriptions, whose `SubscriptionView` names it. */
export interface Subscription {
	uid: string
	family: string | null
	qty: number
	status: SubStatus
	currency: string
	/** Per seat per period, a decimal string in `currency`; grandfathered. */
	price: string
	periodStart: string
	periodEnd: string
	cancelAtPeriodEnd: boolean
	/** A queued seat change; a queued tier is not exposed. */
	nextQty: number | null
	payMethod: PayMethod
	couponPeriodsLeft: number | null
	createdAt: string
	updatedAt: string
}

/** A subscription as its org lists it (`listSubscriptions`), with what it owes. */
export interface SubscriptionView extends Subscription {
	/** The offer the subscription is on. */
	offerCode: string
	/** The offer its next renewal switches to: a queued downgrade or a pay-ahead interval switch. */
	nextOfferCode?: string
	/** The oldest unpaid period or upgrade invoice: pay it to stay (or come back) ACTIVE. */
	pendingInvoiceUid?: string
	/** That invoice's grace end; unpaid past it the subscription goes PAST_DUE. */
	graceUntil?: string
	/** The end of the period after `periodEnd` on a monthly and a yearly interval, by the
	 *  billing's own month rule. Absent once CANCELED. */
	nextPeriodEnd?: { MONTH: string; YEAR: string }
}

/** The org an operator listing row belongs to; `ownerEmail` is absent for the root. */
export interface Buyer {
	orgUid: string
	orgName: string
	ownerEmail: string | null
}

export interface AdminSubscription extends Subscription {
	buyerOrg: Buyer
	offerCode: string
}

/** An operator listing row: `GET /api/admin/invoices`, `GET /api/admin/invoices/{uid}`. */
export interface AdminInvoice extends InvoiceView {
	buyerOrg: Buyer | null
	/** The NAV filing, on the detail read only; absent in test mode, before issue, or unfiled. */
	navFiling?: FilingSummary | null
}

/** `GET /api/admin/payments`. */
export interface AdminPayment extends PaymentView {
	buyerOrg: Buyer | null
}

/** `POST /api/admin/invoices/{uid}/refresh`: each payment on it, re-asked at the gateway. */
export interface RefreshedPayment {
	uid: string
	status: PaymentState
	/** Still open at the gateway. */
	live: boolean
	/** Money moved onto an invoice. */
	moved: boolean
}

export interface AdminCancelReq {
	immediate: boolean
	/** `prorated` needs `immediate`. */
	refund?: 'none' | 'prorated'
}

// vim: ts=4
