// SPDX-License-Identifier: MPL-2.0
/**
 * Social login over the providers the application registered (`app.oauth_provider`).
 *
 * Login is a full-page navigation to `oauthStartUrl`, not a fetch: the server answers every
 * outcome with a redirect back to `next`, carrying a TOTP ticket or an error code in the
 * fragment, which `parseOauthFragment` reads and clears on the landing page.
 */

import { api } from '../http'

/** One row of `GET /api/account/oauth`. */
export interface OauthIdentityView {
	uid: string
	provider: string
	email: string | null
	createdAt: string
	lastLoginAt: string | null
}

/** What a landing page found in its fragment. */
export type OauthFragment = { totp: string } | { oauthError: string } | null

function withQuery(path: string, params: Record<string, string | undefined>): string {
	const q = new URLSearchParams()
	for (const [k, v] of Object.entries(params)) if (v) q.set(k, v)
	const s = q.toString()
	return s ? `${path}?${s}` : path
}

/** Where to send the browser to sign in or register with `provider`. `ref` is a registration
 *  or invite code; `next` a same-origin path to land on (anything else lands on `/`).
 *  `consents` (the current version of every required document, as `register` takes them) and
 *  `locale` are what a new account is created with: without them an identity with no account
 *  is refused with `E-AUTH-CONSENT-REQUIRED`. */
export function oauthStartUrl(
	provider: string,
	opts: {
		ref?: string
		next?: string
		consents?: { kind: string; version: string }[]
		locale?: string
	} = {}
): string {
	const { consents, ...rest } = opts
	return withQuery(`/api/auth/oauth/${encodeURIComponent(provider)}/start`, {
		...rest,
		consents: consents?.map((c) => `${c.kind}:${c.version}`).join(',')
	})
}

/** The signed-in account's linked identities, oldest first. */
export function oauthIdentities(): Promise<OauthIdentityView[]> {
	return api.get<OauthIdentityView[]>('/api/account/oauth')
}

/** Starts linking `provider` to the signed-in account (needs a fresh step-up). The answer
 *  sets the flow cookie; navigate to `url` to continue at the provider. */
export function oauthConnect(provider: string, next?: string): Promise<{ url: string }> {
	return api.post<{ url: string }>(
		withQuery(`/api/account/oauth/${encodeURIComponent(provider)}/connect`, { next })
	)
}

/** Unlinks one identity (needs a fresh step-up). Refused with `E-AUTH-OAUTH-LAST-METHOD` when
 *  it is the account's last way to sign in. */
export function oauthUnlink(uid: string): Promise<void> {
	return api.delete<void>(`/api/account/oauth/${encodeURIComponent(uid)}`)
}

/** Reads `#totp=` or `#oauthError=` off the current URL and removes the fragment, so a TOTP
 *  ticket does not linger in the address bar or history. `{ totp }` is spent on
 *  `POST /api/auth/login/totp`. */
export function parseOauthFragment(): OauthFragment {
	const params = new URLSearchParams(window.location.hash.slice(1))
	const totp = params.get('totp')
	const oauthError = params.get('oauthError')
	const found: OauthFragment = totp ? { totp } : oauthError ? { oauthError } : null
	if (found) {
		window.history.replaceState(
			window.history.state,
			'',
			window.location.pathname + window.location.search
		)
	}
	return found
}

// vim: ts=4
