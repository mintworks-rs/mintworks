// SPDX-License-Identifier: MPL-2.0
// Refs, invitations, entitlements and plans: one typed function per route. The React Query
// hooks over the reads live in `hooks.ts`; these are for everything else, and for the hooks.
//
// A tier or seat change is the purchase flow with `subscription` set: `quote` shows the price
// (or the zero-amount queued change and its `periodEnd`), `checkout` commits exactly that quote.

import { api } from './http'
import type {
	AdminCancelReq,
	AdminInvoice,
	AdminPayment,
	AdminSubscription,
	Checkout,
	CreateRef,
	Entitlements,
	Grant,
	Member,
	MoneyWire,
	OfferView,
	Page,
	PayMethod,
	PaymentView,
	Quote,
	QuoteReq,
	Ref,
	RefPreview,
	RefreshedPayment,
	RegisterBody,
	Subscription,
	SubscriptionView,
	SubStatus,
	TokenCheck,
	TokenPurpose
} from './types'

const enc = encodeURIComponent

// --- registration and invitations (mintworks-auth) ---

/** No token and no uid come back: the account has to be activated first. */
export const register = (body: RegisterBody) => api.post<void>('/api/auth/register', body)

/** Whether a mailed token would open, without spending it: `401 E-AUTH-TOKEN` when not. */
export const checkToken = (purpose: TokenPurpose, token: string) =>
	api.post<TokenCheck>('/api/auth/tokens/check', { purpose, token })

export type RegistrationMode = 'open' | 'invite' | 'closed'

/** `auth.registration`: whether signup works without a ref. */
export const getRegistration = (signal?: AbortSignal) =>
	api.get<{ mode: RegistrationMode }>('/api/auth/registration', signal)

/** The org's invitations, pending and used. */
export const listInvites = (signal?: AbortSignal) =>
	api.get<{ items: Ref[] }>('/api/org/invites', signal)

/** Mints an `org_invite` for `email`; no account is created until it is accepted. */
export const inviteMember = (email: string, role: Member['role']) =>
	api.post<void>('/api/org/members', { email, role })

export const listMembers = (signal?: AbortSignal) =>
	api.get<{ items: Member[] }>('/api/org/members', signal)

/** The signed-in account joins the inviting org. Call `useAuth().reload()` after, for `orgs`. */
export const acceptInvite = (code: string) =>
	api.post<void>(`/api/org/invites/${enc(code)}/accept`)

export const createSignupRef = (body: CreateRef) => api.post<Ref>('/api/auth/signup-refs', body)

// --- refs (mintworks-core) ---

/** Public: what a `/r/:code` landing page shows before sign-up. With `purpose` (e.g.
 *  `register`) it fails unless the ref can be spent for it right now. */
export const previewRef = (code: string, signal?: AbortSignal, purpose?: string) =>
	api.get<RefPreview>(
		`/api/refs/${enc(code)}${purpose ? `?purpose=${enc(purpose)}` : ''}`,
		signal
	)

export const listRefs = (type?: string, signal?: AbortSignal) =>
	api.get<{ items: Ref[] }>(type ? `/api/refs?type=${enc(type)}` : '/api/refs', signal)

export const createRef = (body: CreateRef) => api.post<Ref>('/api/refs', body)

export const revokeRef = (uid: string) => api.delete<void>(`/api/refs/${enc(uid)}`)

/** Back to active; expiry and uses left still apply. */
export const reactivateRef = (uid: string) => api.post<void>(`/api/refs/${enc(uid)}/reactivate`)

// --- entitlements (mintworks-entitle) ---

export const getEntitlements = (signal?: AbortSignal) =>
	api.get<Entitlements>('/api/entitlements', signal)

/** Operator only. */
export const listGrants = (orgUid: string, signal?: AbortSignal) =>
	api.get<{ items: Grant[] }>(`/api/admin/orgs/${enc(orgUid)}/grants`, signal)

/** Operator only: a `MANUAL` grant. */
export const addGrant = (orgUid: string, body: { key: string; amount: number; validUntil?: string }) =>
	api.post<Grant>(`/api/admin/orgs/${enc(orgUid)}/grants`, body)

// --- plans (mintworks-plans) ---

/** Public. */
export const listOffers = (signal?: AbortSignal) =>
	api.get<{ items: OfferView[] }>('/api/plans/offers', signal)

export const quote = (body: QuoteReq) => api.post<Quote>('/api/plans/quote', body)

/** `E-PLANS-QUOTE-STALE` (409) or `-EXPIRED` (410): quote again and show the new price. */
export const checkout = (quoteToken: string, payMethod: PayMethod) =>
	api.post<Checkout>('/api/plans/checkout', { quoteToken, payMethod })

export const listSubscriptions = (signal?: AbortSignal) =>
	api.get<{ items: SubscriptionView[] }>('/api/plans/subscriptions', signal)

/** `cancel` ends at `periodEnd`, `resume` undoes that, `cancel-change` drops a queued change (a downgrade or an interval switch). */
export type SubscriptionAction = 'cancel' | 'resume' | 'cancel-change'

export const subscriptionAction = (uid: string, action: SubscriptionAction) =>
	api.post<Subscription>(`/api/plans/subscriptions/${enc(uid)}/${action}`)

/**
 * Pays a CARD trial ahead: the unissued draft of its first paid period (from the trial's end),
 * paid like any invoice. `offer` (same family and rank) switches the interval.
 * `E-PLANS-PAYMENT-OPEN` (409): a payment of it is in flight.
 */
export const activateSubscription = (uid: string, offer?: string) =>
	api.post<{ invoiceUid: string }>(`/api/plans/subscriptions/${enc(uid)}/activate`, { offer })

/** `POST /api/invoices/{uid}/pay`: starts a gateway payment; `redirectUrl` is where to send the
 *  payer, `null` when there is no gateway step. */
export const payInvoice = (uid: string, body: { provider: string; returnUrl: string }) =>
	api.post<{ payment: PaymentView; redirectUrl: string | null }>(
		`/api/invoices/${enc(uid)}/pay`,
		body
	)

// --- operator (crates/plans/src/admin.rs) ---

const qs = (path: string, params: Record<string, string | number | undefined>) => {
	const p = new URLSearchParams()
	for (const [k, v] of Object.entries(params)) {
		if (v !== undefined && v !== '') p.set(k, String(v))
	}
	const s = p.toString()
	return s ? `${path}?${s}` : path
}

export const adminSubscriptions = (
	filter: { status?: SubStatus; org?: string } = {},
	signal?: AbortSignal
) =>
	api.get<{ items: AdminSubscription[] }>(
		qs('/api/admin/subscriptions', { status: filter.status, org: filter.org }),
		signal
	)

/** Step-up gated. `immediate` cuts the period's grants now; `prorated` refunds the rest. */
export const adminCancel = (uid: string, body: AdminCancelReq) =>
	api.post<Subscription>(`/api/admin/subscriptions/${enc(uid)}/cancel`, body)

// --- operator, seller side (invoice::routes::operator, billing::routes::operator) ---
// A plans checkout bills the buyer's own org, so these list every org's rows.

/** `GET /api/admin/invoices`: `GET /api/invoices`'s filters, minus `party` and `email`.
 *  `status` is comma-separated; `from`/`to` are inclusive `YYYY-MM-DD` issue dates. */
export const adminInvoices = (
	filter: {
		status?: string
		q?: string
		from?: string
		to?: string
		kind?: string
		cursor?: string
		limit?: number
	} = {},
	signal?: AbortSignal
) => api.get<Page<AdminInvoice>>(qs('/api/admin/invoices', filter), signal)

export const adminInvoice = (uid: string, signal?: AbortSignal) =>
	api.get<AdminInvoice>(`/api/admin/invoices/${enc(uid)}`, signal)

/** `<a href>` of any org's issued invoice PDF. */
export const adminInvoicePdfUrl = (uid: string) => `/api/admin/invoices/${enc(uid)}/pdf`

/** `GET /api/admin/payments`: `GET /api/payments`'s filters plus `org` (a buyer org uid).
 *  `receivedFrom`/`receivedTo` are `Z`-suffixed second-precision ISO timestamps. */
export const adminPayments = (
	filter: {
		status?: string
		kind?: string
		provider?: string
		invoiceUid?: string
		receivedFrom?: string
		receivedTo?: string
		org?: string
		cursor?: string
		limit?: number
	} = {},
	signal?: AbortSignal
) => api.get<Page<AdminPayment>>(qs('/api/admin/payments', filter), signal)

/** Re-asks the gateway about every payment on the invoice. No step-up. */
export const adminRefreshInvoice = (uid: string) =>
	api.post<Page<RefreshedPayment>>(`/api/admin/invoices/${enc(uid)}/refresh`, {})

/** Rewrites live subscribers' price from their next renewal; answers the subscriptions it changed. */
export const reprice = (offerCode: string, price: MoneyWire) =>
	api.post<{ items: Subscription[] }>(`/api/admin/offers/${enc(offerCode)}/reprice`, price)

// vim: ts=4
