// SPDX-License-Identifier: MPL-2.0
//! OAuth 2.0 / OpenID Connect login over application-registered providers.
//!
//! Mintworks names no provider: the consumer application registers each one through the
//! [`OauthProviders`] extension (Rust) or `app.oauth_provider(…)` (Rune), declaring its own
//! client-id setting and client-secret secret. The only key this crate declares is the secret
//! `auth.oauth_state_key`.
//!
//! The flow is authorization code + PKCE as a confidential client, with the identity read off
//! the userinfo endpoint. There is no ID-token verification: the code is redeemed server-side
//! over TLS, and PKCE plus `state` is the replay guard. The `nonce` is sent but never checked,
//! because userinfo carries none. The discovery document's `issuer` must match the configured
//! one, and its endpoints must be `https` (loopback excepted).

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use axum::extract::{Path as UriPath, Query, State};
use axum::http::header::{CACHE_CONTROL, LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use mintworks_core::app::App;
use mintworks_core::auth_mw::cookie_value;
use mintworks_core::crypto::{ct_eq, fill_random};
use mintworks_core::ctx::Ctx;
use mintworks_core::error::StatusCode;
use mintworks_core::prelude::*;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ids::OauthIdentityId;
use crate::register::{self, ConsentInput};
use crate::service_api::{Auth, LoginOutcome};
use crate::store::{NewOauthIdentity, oauth_linked};
use crate::token::{self, Tokens};
use crate::{login, pow, routes};

/// One registered provider.
#[derive(Clone)]
pub struct OauthProvider {
	pub name: String,                    // the {p} path segment; [a-z][a-z0-9_-]{0,31}
	pub client_id_key: &'static str,     // a setting the app declares
	pub client_secret_key: &'static str, // a secret the app declares
	pub kind: ProviderKind,
	/// false: an unknown identity whose verified email belongs to an existing account is refused
	/// ([`link_required`]) instead of linked; the user links it from a signed-in session (link
	/// mode). Registering a new account is unaffected.
	pub auto_link: bool,
}

#[derive(Clone)]
pub enum ProviderKind {
	Oidc {
		issuer: String,
	}, // /.well-known/openid-configuration; scope "openid email profile"
	Oauth2 {
		authorize_url: String,
		token_url: String,
		userinfo_url: String,
		scope: String,
		subject: String,
		email: String, // top-level field names in the userinfo JSON
		email_verified: Verified,
	},
}

/// How an `Oauth2` provider's email is judged verified: a boolean userinfo field, or every
/// returned email — the latter is the application's trust decision, not mintworks'.
#[derive(Clone)]
#[non_exhaustive]
pub enum Verified {
	Field(String),
	Trusted,
}

/// The providers the application registered, as an `AppBuilder::extension`.
#[derive(Clone, Default)]
pub struct OauthProviders(pub Vec<OauthProvider>);

/// `E-AUTH-OAUTH-PROVIDER`: the provider is not registered, or is registered but disabled.
pub fn provider_unavailable(name: &str) -> Error {
	Error::coded(
		StatusCode::NOT_FOUND,
		"E-AUTH-OAUTH-PROVIDER",
		format!("login provider '{name}' is not available"),
	)
}

/// `E-AUTH-OAUTH-EXCHANGE`: the provider could not be reached or answered something unusable.
pub fn exchange_failed(what: &str) -> Error {
	Error::coded(StatusCode::BAD_GATEWAY, "E-AUTH-OAUTH-EXCHANGE", format!("login provider {what}"))
}

/// `E-AUTH-OAUTH-STATE`: the state cookie is missing, forged, expired or for another provider,
/// or the callback's `state` is not the one it carries.
fn bad_state() -> Error {
	Error::coded(StatusCode::BAD_REQUEST, "E-AUTH-OAUTH-STATE", "login flow state is invalid")
}

/// `E-AUTH-OAUTH-DENIED`: the provider answered `?error=…`, usually the user cancelling.
fn denied() -> Error {
	Error::coded(StatusCode::FORBIDDEN, "E-AUTH-OAUTH-DENIED", "login provider denied the login")
}

/// `E-AUTH-OAUTH-UNVERIFIED`: an unknown identity without a verified email, which is never
/// linked or registered.
pub(crate) fn unverified() -> Error {
	Error::coded(
		StatusCode::FORBIDDEN,
		"E-AUTH-OAUTH-UNVERIFIED",
		"login provider did not verify an email address",
	)
}

/// `E-AUTH-OAUTH-LINK-REQUIRED`: an unknown identity of a provider without `auto_link` whose
/// verified email belongs to an existing account.
pub(crate) fn link_required() -> Error {
	Error::coded(
		StatusCode::CONFLICT,
		"E-AUTH-OAUTH-LINK-REQUIRED",
		"this email has an account: sign in and link the provider from settings",
	)
}

/// `E-AUTH-OAUTH-LAST-METHOD`: unlinking would leave the account no way to sign in.
pub fn last_method() -> Error {
	Error::coded(
		StatusCode::CONFLICT,
		"E-AUTH-OAUTH-LAST-METHOD",
		"that is the account's last way to sign in",
	)
}

/// The provider registered as `name`, enabled or not.
pub(crate) fn find<'a>(app: &'a App, name: &str) -> Option<&'a OauthProvider> {
	app.extensions
		.get::<OauthProviders>()
		.and_then(|ps| ps.0.iter().find(|p| p.name == name))
}

/// The provider registered as `name` with its trimmed client id and client secret, when both
/// resolve non-blank; otherwise [`provider_unavailable`]. Resolved per call, so an operator
/// enables or disables a provider by setting or clearing the keys, without a restart.
async fn resolve<'a>(app: &'a App, name: &str) -> ClResult<(&'a OauthProvider, String, String)> {
	let p = find(app, name).ok_or_else(|| provider_unavailable(name))?;
	let id = app.settings.text(p.client_id_key).await?.trim().to_owned();
	let secret = app.secrets.get(p.client_secret_key).await?.unwrap_or_default();
	let secret = String::from_utf8(secret)
		.map_err(|_| Error::Setting(format!("{} is not UTF-8", p.client_secret_key)))?
		.trim()
		.to_owned();
	if id.is_empty() || secret.is_empty() {
		return Err(provider_unavailable(name));
	}
	Ok((p, id, secret))
}

/// The endpoints of an `Oidc` issuer's discovery document that the flow uses.
#[derive(Clone, Debug, Deserialize)]
#[allow(clippy::struct_field_names)] // the discovery document's own names
pub(crate) struct Discovery {
	#[serde(default)]
	pub issuer: String,
	pub authorization_endpoint: String,
	pub token_endpoint: String,
	pub userinfo_endpoint: String,
}

const DEADLINE: Duration = Duration::from_secs(10);

// Only a success is cached, for an hour, so a rotated endpoint is picked up without a restart.
const DISCOVERY_TTL: Duration = Duration::from_hours(1);
static DISCOVERY: LazyLock<Mutex<HashMap<String, (Instant, Discovery)>>> =
	LazyLock::new(Default::default);

/// Plain `http` only for loopback, which is where a test's mock provider listens.
fn secure_endpoint(raw: &str) -> bool {
	// Parsed, not prefix-matched: `http://localhost:80@evil.example` starts like loopback.
	let Ok(u) = url::Url::parse(raw) else { return false };
	let loopback = match u.host() {
		Some(url::Host::Domain(d)) => d == "localhost",
		Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
		Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
		None => false,
	};
	u.username().is_empty()
		&& u.password().is_none()
		&& match u.scheme() {
			"https" => true,
			"http" => loopback,
			_ => false,
		}
}

/// `issuer`'s discovery document, cached for [`DISCOVERY_TTL`].
pub(crate) async fn discover(issuer: &str) -> ClResult<Discovery> {
	if let Some((at, d)) = DISCOVERY.lock().get(issuer)
		&& at.elapsed() < DISCOVERY_TTL
	{
		return Ok(d.clone());
	}
	if !secure_endpoint(issuer) {
		return Err(exchange_failed("discovery names a non-https endpoint"));
	}
	let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
	// Plain `get`, not `get_external`: the issuer is application-declared, so trusted.
	let (status, _, body) =
		mintworks_core::http::get(&url, &[("accept", "application/json")], DEADLINE)
			.await
			.map_err(|_| exchange_failed("discovery is unreachable"))?;
	if !status.is_success() {
		return Err(exchange_failed("discovery answered an error"));
	}
	let d: Discovery = serde_json::from_slice(&body)
		.map_err(|_| exchange_failed("discovery document is malformed"))?;
	// OIDC Discovery §4.3: a document naming another issuer is not this issuer's.
	if d.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
		return Err(exchange_failed("discovery issuer does not match"));
	}
	if ![&d.authorization_endpoint, &d.token_endpoint, &d.userinfo_endpoint]
		.iter()
		.all(|u| secure_endpoint(u))
	{
		return Err(exchange_failed("discovery names a non-https endpoint"));
	}
	DISCOVERY.lock().insert(issuer.to_owned(), (Instant::now(), d.clone()));
	Ok(d)
}

/// The provider's three endpoints, and the scope to ask for.
async fn endpoints(p: &OauthProvider) -> ClResult<(Discovery, &str)> {
	Ok(match &p.kind {
		ProviderKind::Oidc { issuer } => (discover(issuer).await?, "openid email profile"),
		ProviderKind::Oauth2 { authorize_url, token_url, userinfo_url, scope, .. } => {
			// A provider registered from Rust skips the script's `https` check.
			if ![authorize_url, token_url, userinfo_url].iter().all(|u| secure_endpoint(u)) {
				return Err(exchange_failed("discovery names a non-https endpoint"));
			}
			(
				Discovery {
					issuer: String::new(),
					authorization_endpoint: authorize_url.clone(),
					token_endpoint: token_url.clone(),
					userinfo_endpoint: userinfo_url.clone(),
				},
				scope.as_str(),
			)
		}
	})
}

// ---------------------------------------------------------------- flow state

/// The signed flow-state cookie: `base64url(JSON).hmacHex`, scoped to [`STATE_PATH`].
pub const STATE_COOKIE: &str = "oauth_state";
const STATE_PATH: &str = "/api/auth/oauth";
const STATE_TTL_SECONDS: i64 = 600;
const STATE_KEY: &str = "auth.oauth_state_key";

/// Whether a flow signs in, or attaches the identity to an account already signed in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
	Login,
	/// The uid of the account the identity is attached to.
	Link(String),
}

/// What the state cookie carries from `start` to the login decision.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Carried {
	pub provider: String,
	#[serde(rename = "ref")]
	pub ref_code: Option<String>,
	/// Already [`safe_next`]-checked.
	pub next: String,
	pub mode: Mode,
	/// The consents the sign-up page collected: an identity with no account registers only
	/// with every required one (`register::check_consents`).
	#[serde(default)]
	pub consents: Vec<ConsentInput>,
	/// The sign-up page's locale for a new account, already [`register::is_locale`]-checked.
	#[serde(default)]
	pub locale: Option<String>,
}

/// What a login flow carries for an account it may create: the ref, the consents and the
/// locale of the sign-up page that started it. A link flow carries none.
#[derive(Clone, Debug, Default)]
pub struct Signup {
	pub ref_code: Option<String>,
	pub consents: Vec<ConsentInput>,
	pub locale: Option<String>,
}

/// The identity the provider vouched for, as its userinfo endpoint answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalIdentity {
	pub provider: String,
	pub subject: String,
	/// Trimmed, not lowercased; `None` when absent or blank.
	pub email: Option<String>,
	/// Never true without an `email`.
	pub email_verified: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Flow {
	#[serde(flatten)]
	carried: Carried,
	state: String,
	nonce: String,
	verifier: String,
	exp: i64,
}

fn seal(key: &[u8], flow: &Flow) -> ClResult<String> {
	crate::sealed::seal(key, flow)
}

/// `None` for anything but an intact, unexpired cookie minted for `provider`.
fn open(key: &[u8], raw: &str, provider: &str, now: i64) -> Option<Flow> {
	let flow: Flow = crate::sealed::open(key, raw)?;
	(flow.exp > now && flow.carried.provider == provider).then_some(flow)
}

async fn open_cookie(app: &App, provider: &str, cookie: Option<&str>) -> ClResult<Flow> {
	let key = pow::hmac_key(app, STATE_KEY).await?;
	cookie
		.and_then(|c| open(&key, c, provider, Timestamp::now().0))
		.ok_or_else(bad_state)
}

fn state_cookie(value: &str, max_age: i64) -> String {
	format!(
		"{STATE_COOKIE}={value}; HttpOnly; Secure; SameSite=Lax; Path={STATE_PATH}; Max-Age={max_age}"
	)
}

/// `next` as a same-origin path: one leading `/`, never `//` or `/\` (browsers read either as
/// a host), printable ASCII, no fragment of its own (errors are appended as one), at most 512
/// bytes. Anything else is `/`.
pub(crate) fn safe_next(next: Option<&str>) -> String {
	match next {
		Some(n)
			if n.starts_with('/')
				&& !n.starts_with("//")
				&& !n.starts_with("/\\")
				&& n.len() <= 512
				&& n.bytes().all(|b| b.is_ascii_graphic() && b != b'#') =>
		{
			n.to_owned()
		}
		_ => "/".to_owned(),
	}
}

/// `{base_url}{path}`; `Config` already stripped `base_url`'s trailing slash.
pub(crate) fn absolute(app: &App, path: &str) -> String {
	format!("{}{path}", app.config.base_url)
}

fn redirect_uri(app: &App, p: &OauthProvider) -> String {
	absolute(app, &format!("{STATE_PATH}/{}/callback", p.name))
}

fn random_b64(len: usize) -> String {
	let mut buf = vec![0u8; len];
	fill_random(&mut buf);
	B64.encode(buf)
}

/// `application/x-www-form-urlencoded`, every byte but the RFC 3986 unreserved set escaped —
/// valid in a query string and in a form body alike.
fn form(pairs: &[(&str, &str)]) -> String {
	let enc = |s: &str| {
		s.bytes()
			.map(|b| match b {
				b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
					char::from(b).to_string()
				}
				_ => format!("%{b:02X}"),
			})
			.collect::<String>()
	};
	pairs
		.iter()
		.map(|(k, v)| format!("{}={}", enc(k), enc(v)))
		.collect::<Vec<_>>()
		.join("&")
}

// ---------------------------------------------------------------- the flow

/// Begins a flow: the provider's authorize URL, and the `Set-Cookie` value carrying the signed
/// state. `next` is reduced to a same-origin path here, a `ref` over 128 bytes is dropped, and so
/// is a locale [`register::is_locale`] refuses.
pub(crate) async fn oauth_start(
	app: &App,
	_ctx: &Ctx,
	provider: &str,
	signup: Signup,
	next: Option<String>,
	mode: Mode,
) -> ClResult<(String, String)> {
	let (p, client_id, _) = resolve(app, provider).await?;
	let (ep, scope) = endpoints(p).await?;
	let flow = Flow {
		carried: Carried {
			provider: p.name.clone(),
			ref_code: signup.ref_code.filter(|r| r.len() <= 128),
			next: safe_next(next.as_deref()),
			mode,
			consents: signup.consents,
			locale: signup.locale.filter(|l| register::is_locale(l)),
		},
		state: random_b64(16),
		nonce: random_b64(16),
		verifier: random_b64(32),
		exp: Timestamp::now().0 + STATE_TTL_SECONDS,
	};
	let challenge = B64.encode(Sha256::digest(flow.verifier.as_bytes()));
	let query = form(&[
		("response_type", "code"),
		("client_id", &client_id),
		("redirect_uri", &redirect_uri(app, p)),
		("scope", scope),
		("state", &flow.state),
		("nonce", &flow.nonce),
		("code_challenge", &challenge),
		("code_challenge_method", "S256"),
	]);
	let sep = if ep.authorization_endpoint.contains('?') { '&' } else { '?' };
	let url = format!("{}{sep}{query}", ep.authorization_endpoint);
	let key = pow::hmac_key(app, STATE_KEY).await?;
	Ok((url, state_cookie(&seal(&key, &flow)?, STATE_TTL_SECONDS)))
}

/// Completes a flow from its callback's `code` and `state` and the state cookie: the identity,
/// and what the cookie carried for the login decision.
pub(crate) async fn oauth_exchange(
	app: &App,
	_ctx: &Ctx,
	provider: &str,
	code: &str,
	state: &str,
	cookie: &str,
) -> ClResult<(ExternalIdentity, Carried)> {
	let flow = open_cookie(app, provider, Some(cookie)).await?;
	let ident = redeem(app, &flow, Some(code), Some(state)).await?;
	Ok((ident, flow.carried))
}

#[derive(Deserialize)]
struct TokenResponse {
	access_token: String,
}

/// Checks `state`, redeems `code` with the PKCE verifier, and reads userinfo.
async fn redeem(
	app: &App,
	flow: &Flow,
	code: Option<&str>,
	state: Option<&str>,
) -> ClResult<ExternalIdentity> {
	let state = state.ok_or_else(bad_state)?;
	if !ct_eq(state.as_bytes(), flow.state.as_bytes()) {
		return Err(bad_state());
	}
	let code = code
		.filter(|c| !c.is_empty())
		.ok_or_else(|| exchange_failed("returned no code"))?;
	let (p, client_id, secret) = resolve(app, &flow.carried.provider).await?;
	let (ep, _) = endpoints(p).await?;
	let body = form(&[
		("grant_type", "authorization_code"),
		("code", code),
		("redirect_uri", &redirect_uri(app, p)),
		("client_id", &client_id),
		("client_secret", &secret),
		("code_verifier", &flow.verifier),
	]);
	// Plain `post`, not `post_external`: the endpoint is app-declared or from its issuer's discovery.
	let (status, _, resp) = mintworks_core::http::post(
		&ep.token_endpoint,
		&[
			("content-type", "application/x-www-form-urlencoded"),
			("accept", "application/json"),
		],
		body.into_bytes(),
		DEADLINE,
	)
	.await
	.map_err(|_| exchange_failed("token endpoint is unreachable"))?;
	if !status.is_success() {
		return Err(exchange_failed(&format!("token endpoint answered {status}")));
	}
	let token: TokenResponse = serde_json::from_slice(&resp)
		.map_err(|_| exchange_failed("token response is malformed"))?;
	let bearer = format!("Bearer {}", token.access_token);
	// Plain `get`, not `get_external`: the endpoint is app-declared or from its issuer's discovery.
	let (status, _, resp) = mintworks_core::http::get(
		&ep.userinfo_endpoint,
		&[("authorization", &bearer), ("accept", "application/json")],
		DEADLINE,
	)
	.await
	.map_err(|_| exchange_failed("userinfo endpoint is unreachable"))?;
	if !status.is_success() {
		return Err(exchange_failed(&format!("userinfo endpoint answered {status}")));
	}
	let info: Value =
		serde_json::from_slice(&resp).map_err(|_| exchange_failed("userinfo is malformed"))?;
	map_userinfo(p, &info)
}

/// OIDC's `sub`/`email`/`email_verified` claims, or an `Oauth2` provider's declared fields.
fn map_userinfo(p: &OauthProvider, info: &Value) -> ClResult<ExternalIdentity> {
	let oidc = Verified::Field("email_verified".to_owned());
	let (sub, email, verified) = match &p.kind {
		ProviderKind::Oidc { .. } => ("sub", "email", &oidc),
		ProviderKind::Oauth2 { subject, email, email_verified, .. } => {
			(subject.as_str(), email.as_str(), email_verified)
		}
	};
	let subject = match &info[sub] {
		Value::String(s) if !s.is_empty() => s.clone(),
		Value::Number(n) => n.to_string(),
		_ => return Err(exchange_failed("userinfo carries no subject")),
	};
	let email = info[email].as_str().map(str::trim).filter(|e| !e.is_empty()).map(str::to_owned);
	let email_verified = email.is_some()
		&& match verified {
			Verified::Trusted => true,
			Verified::Field(f) => {
				info[f.as_str()] == Value::Bool(true) || info[f.as_str()].as_str() == Some("true")
			}
		};
	Ok(ExternalIdentity { provider: p.name.clone(), subject, email, email_verified })
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
	code: Option<String>,
	state: Option<String>,
	error: Option<String>,
}

/// Where a callback sends the browser, and the token pair to set when it signed in.
pub(crate) struct Landing {
	location: String,
	tokens: Option<Tokens>,
}

/// The whole callback. Never fails: every error lands on `next#oauthError=<code>`, or on
/// `/` when there is no trusted `next` because the cookie did not open.
pub(crate) async fn oauth_callback(
	app: &App,
	ctx: &Ctx,
	provider: &str,
	q: CallbackQuery,
	cookie: Option<&str>,
) -> Landing {
	let flow = match open_cookie(app, provider, cookie).await {
		Ok(flow) => flow,
		Err(e) => return failed(app, "/", &e),
	};
	let next = flow.carried.next.clone();
	land(app, ctx, q, flow).await.unwrap_or_else(|e| failed(app, &next, &e))
}

async fn land(app: &App, ctx: &Ctx, q: CallbackQuery, flow: Flow) -> ClResult<Landing> {
	if q.error.is_some() {
		return Err(denied());
	}
	let ident = redeem(app, &flow, q.code.as_deref(), q.state.as_deref()).await?;
	let next = absolute(app, &flow.carried.next);
	if let Mode::Link(uid) = &flow.carried.mode {
		link(app, ctx, &ident, uid).await?;
		return Ok(Landing { location: next, tokens: None });
	}
	let outcome = Auth::from_app(app)?.oauth_login(ctx, ident, flow.carried).await?;
	Ok(match outcome {
		LoginOutcome::Signed(tokens) => Landing { location: next, tokens: Some(*tokens) },
		// A fragment never reaches a server or its logs; the SPA spends it on `login/totp`.
		LoginOutcome::TotpRequired { totp_token: Some(ticket) } => {
			Landing { location: format!("{next}#totp={ticket}"), tokens: None }
		}
		LoginOutcome::TotpRequired { totp_token: None } => {
			return Err(Error::internal("oauth: a TOTP step without a ticket"));
		}
	})
}

/// Link mode's landing: attaches the identity to the account whose session started the flow,
/// whatever its email. Already linked to that account is a no-op; to another, `-LINKED`.
async fn link(app: &App, ctx: &Ctx, ident: &ExternalIdentity, account_uid: &str) -> ClResult<()> {
	let store = routes::store(app)?;
	let account = store
		.account_by_uid(&AccountId::parse(account_uid)?)
		.await?
		.ok_or(Error::NotFound)?;
	// The cookie alone is not the session: a replayed link cookie must not attach to its account.
	match ctx.actor.account_id() {
		Some(id) if id == account.id => {}
		Some(_) => return Err(bad_state()),
		None => {
			return Err(Error::coded(
				StatusCode::UNAUTHORIZED,
				"E-AUTH-TOKEN",
				"linking a login provider needs the session cookie",
			));
		}
	}
	login::ensure_usable(&account)?;
	match store.oauth_identity_by_subject(&ident.provider, &ident.subject).await? {
		Some(found) if found.account_id == account.id => return Ok(()),
		Some(_) => return Err(oauth_linked()),
		None => {}
	}
	let linked = store
		.oauth_identity_insert(&NewOauthIdentity {
			account_id: account.id,
			provider: ident.provider.clone(),
			subject: ident.subject.clone(),
			email: ident.email.clone(),
			email_verified: ident.email_verified,
			created_at: Timestamp::now(),
		})
		.await?;
	mintworks_core::audit::log(
		&app.store,
		ctx,
		"oauth_identity",
		Some(linked.uid.as_str()),
		"OAUTH_LINKED",
		Some(serde_json::json!({ "provider": ident.provider, "account": account_uid })),
	)
	.await;
	Ok(())
}

fn failed(app: &App, next: &str, e: &Error) -> Landing {
	let (status, code) = e.parts();
	if status.is_server_error() {
		tracing::warn!("oauth: {e}");
	}
	Landing { location: format!("{}#oauthError={code}", absolute(app, next)), tokens: None }
}

fn found(location: &str, cookie: Option<&str>) -> ClResult<Response> {
	let value = |v: &str| {
		HeaderValue::from_str(v).map_err(|e| Error::internal(format!("oauth redirect: {e}")))
	};
	let mut resp = StatusCode::FOUND.into_response();
	resp.headers_mut().insert(LOCATION, value(location)?);
	resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
	if let Some(c) = cookie {
		resp.headers_mut().append(SET_COOKIE, value(c)?);
	}
	Ok(resp)
}

// ---------------------------------------------------------------- account management

/// One linked identity as `GET /api/account/oauth` lists it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityView {
	pub uid: OauthIdentityId,
	pub provider: String,
	pub email: Option<String>,
	pub created_at: Timestamp,
	pub last_login_at: Option<Timestamp>,
}

async fn actor_account(app: &App, ctx: &Ctx) -> ClResult<crate::store::Account> {
	let id = ctx
		.actor
		.account_id()
		.ok_or_else(|| Error::coded(StatusCode::UNAUTHORIZED, "E-AUTH-TOKEN", "sign in first"))?;
	routes::store(app)?.account_by_id(id).await?.ok_or(Error::NotFound)
}

/// The caller's linked identities, oldest first.
pub(crate) async fn oauth_identities(app: &App, ctx: &Ctx) -> ClResult<Vec<IdentityView>> {
	let account = actor_account(app, ctx).await?;
	let rows = routes::store(app)?.oauth_identities(account.id).await?;
	Ok(rows
		.into_iter()
		.map(|i| IdentityView {
			uid: i.uid,
			provider: i.provider,
			email: i.email,
			created_at: i.created_at,
			last_login_at: i.last_login_at,
		})
		.collect())
}

/// Starts a link-mode flow for the caller: the authorize URL and the state `Set-Cookie`. Step-up
/// first, so an impersonator is refused before the provider is even resolved.
///
/// # Errors
/// The step-up refusals, then `404 E-AUTH-OAUTH-PROVIDER`.
pub(crate) async fn oauth_connect(
	app: &App,
	ctx: &Ctx,
	provider: &str,
	next: Option<String>,
) -> ClResult<(String, String)> {
	mintworks_core::auth_mw::require_stepup(app, ctx).await?;
	let account = actor_account(app, ctx).await?;
	let mode = Mode::Link(account.uid.into_string());
	oauth_start(app, ctx, provider, Signup::default(), next, mode).await
}

/// Unlinks one of the caller's identities, unless it is the account's last way to sign in
/// (password, passkeys, other identities). Another account's uid is `E-CORE-NOTFOUND`.
pub(crate) async fn oauth_unlink(app: &App, ctx: &Ctx, uid: &OauthIdentityId) -> ClResult<()> {
	mintworks_core::auth_mw::require_stepup(app, ctx).await?;
	let account = actor_account(app, ctx).await?;
	let store = routes::store(app)?;
	let identities = store.oauth_identities(account.id).await?;
	if !identities.iter().any(|i| &i.uid == uid) {
		return Err(Error::NotFound);
	}
	let others = usize::from(account.pwd_hash.is_some())
		+ store.webauthn_for_account(account.id).await?.len()
		+ identities.len()
		- 1;
	if others == 0 {
		return Err(last_method());
	}
	// The store re-checks atomically: a concurrent unlink may have taken the other method.
	if !store.oauth_identity_delete(account.id, uid).await? {
		let still = store.oauth_identities(account.id).await?.iter().any(|i| &i.uid == uid);
		return Err(if still { last_method() } else { Error::NotFound });
	}
	mintworks_core::audit::log(
		&app.store,
		ctx,
		"oauth_identity",
		Some(uid.as_str()),
		"OAUTH_UNLINKED",
		None,
	)
	.await;
	Ok(())
}

// ---------------------------------------------------------------- handlers

#[derive(Debug, Deserialize)]
pub struct StartQuery {
	#[serde(rename = "ref")]
	ref_code: Option<String>,
	next: Option<String>,
	/// `KIND:version,…`: the sign-up page's consents ([`parse_consents`]).
	consents: Option<String>,
	locale: Option<String>,
}

/// A start query's `consents`; the whole list is dropped when over 512 bytes or when any entry
/// is not `KIND:version`, so a new account is then refused rather than half-consented.
fn parse_consents(s: Option<&str>) -> Vec<ConsentInput> {
	let Some(s) = s.filter(|s| !s.is_empty() && s.len() <= 512) else {
		return Vec::new();
	};
	s.split(',')
		.map(|e| {
			let (kind, version) = e.split_once(':')?;
			Some(ConsentInput { kind: kind.parse().ok()?, version: version.to_owned() })
		})
		.collect::<Option<Vec<_>>>()
		.unwrap_or_default()
}

/// `GET /api/auth/oauth/{provider}/start` — a browser navigation, so every outcome is a `302`.
pub(crate) async fn start(
	State(app): State<App>,
	ctx: Option<Ctx>,
	UriPath(provider): UriPath<String>,
	Query(q): Query<StartQuery>,
) -> ClResult<Response> {
	let ctx = ctx.unwrap_or_else(|| Ctx::public("oauth.start"));
	let next = safe_next(q.next.as_deref());
	let signup = Signup {
		ref_code: q.ref_code,
		consents: parse_consents(q.consents.as_deref()),
		locale: q.locale,
	};
	let started = async {
		Auth::from_app(&app)?
			.oauth_start(&ctx, &provider, signup, Some(next.clone()), Mode::Login)
			.await
	};
	match started.await {
		Ok((url, cookie)) => found(&url, Some(&cookie)),
		Err(e) => found(&failed(&app, &next, &e).location, None),
	}
}

/// `GET /api/auth/oauth/{provider}/callback` — always clears the browser's state cookie; the
/// code itself is single-use at the provider.
pub(crate) async fn callback(
	State(app): State<App>,
	ctx: Option<Ctx>,
	UriPath(provider): UriPath<String>,
	Query(q): Query<CallbackQuery>,
	headers: HeaderMap,
) -> ClResult<Response> {
	let ctx = ctx.unwrap_or_else(|| Ctx::public("oauth.callback"));
	let cookie = cookie_value(&headers, STATE_COOKIE);
	let landing = oauth_callback(&app, &ctx, &provider, q, cookie.as_deref()).await;
	let mut resp = found(&landing.location, Some(&state_cookie("", 0)))?;
	if let Some(tokens) = &landing.tokens {
		token::set_token_cookies(&mut resp, tokens)?;
	}
	Ok(resp)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn endpoints_are_https_or_loopback_http() {
		for ok in ["https://x", "http://127.0.0.1:8080/a", "http://[::1]/", "http://localhost"] {
			assert!(secure_endpoint(ok), "{ok}");
		}
		for bad in ["http://localhost:80@evil.example/x", "http://evil.example", "ftp://x", "x"] {
			assert!(!secure_endpoint(bad), "{bad}");
		}
	}

	fn flow(provider: &str, exp: i64) -> Flow {
		Flow {
			carried: Carried {
				provider: provider.to_owned(),
				ref_code: Some("r1".to_owned()),
				next: "/app".to_owned(),
				mode: Mode::Link("acc_1".to_owned()),
				consents: vec![],
				locale: None,
			},
			state: "s".to_owned(),
			nonce: "n".to_owned(),
			verifier: "v".to_owned(),
			exp,
		}
	}

	#[test]
	fn the_state_cookie_opens_only_intact_unexpired_and_for_its_provider() {
		let raw = seal(b"k", &flow("idp", 100)).unwrap();
		let opened = open(b"k", &raw, "idp", 99).unwrap();
		assert_eq!(opened.carried.mode, Mode::Link("acc_1".to_owned()));
		assert_eq!(opened.carried.ref_code.as_deref(), Some("r1"));
		assert!(open(b"k", &raw, "idp", 100).is_none(), "expired");
		assert!(open(b"k", &raw, "other", 99).is_none(), "another provider");
		assert!(open(b"other-key", &raw, "idp", 99).is_none(), "another key");
		let forged =
			format!("{}.{}", B64.encode(br#"{"exp":1}"#), &raw[raw.find('.').unwrap() + 1..]);
		assert!(open(b"k", &forged, "idp", 0).is_none(), "body swapped under the signature");
	}

	#[test]
	fn consents_parse_whole_or_not_at_all() {
		let got = parse_consents(Some("TOS:1,PRIVACY:2"));
		assert_eq!(got.len(), 2);
		assert_eq!(
			(got[1].kind.clone(), got[1].version.as_str()),
			(crate::store::LegalKind::Privacy, "2")
		);
		for bad in
			[None, Some(""), Some("TOS:1,PRIVACY"), Some("TOS"), Some(&*"TOS:1,".repeat(100))]
		{
			assert!(parse_consents(bad).is_empty(), "{bad:?}");
		}
	}

	#[test]
	fn next_is_a_same_origin_path_or_root() {
		for ok in ["/", "/app/x?y=1"] {
			assert_eq!(safe_next(Some(ok)), ok);
		}
		for bad in [
			None,
			Some(""),
			Some("app"),
			Some("//evil"),
			Some("/\\evil"),
			Some("/a#b"),
			Some("https://evil/"),
			Some("/a b"),
		] {
			assert_eq!(safe_next(bad), "/", "{bad:?}");
		}
	}

	#[test]
	fn form_escapes_all_but_unreserved() {
		assert_eq!(form(&[("a b", "x/y?z=&é~")]), "a%20b=x%2Fy%3Fz%3D%26%C3%A9~");
	}

	fn oauth2(verified: Verified) -> OauthProvider {
		OauthProvider {
			name: "idp".to_owned(),
			client_id_key: "app.idp.client_id",
			client_secret_key: "app.idp.client_secret",
			kind: ProviderKind::Oauth2 {
				authorize_url: String::new(),
				token_url: String::new(),
				userinfo_url: String::new(),
				scope: String::new(),
				subject: "id".to_owned(),
				email: "mail".to_owned(),
				email_verified: verified,
			},
			auto_link: true,
		}
	}

	#[test]
	fn userinfo_maps_declared_fields_and_judges_verification() {
		let info = serde_json::json!({ "id": 42, "mail": " a@b.hu " });
		let i = map_userinfo(&oauth2(Verified::Trusted), &info).unwrap();
		assert_eq!(
			(i.subject.as_str(), i.email.as_deref(), i.email_verified),
			("42", Some("a@b.hu"), true)
		);
		let i = map_userinfo(&oauth2(Verified::Field("ok".to_owned())), &info).unwrap();
		assert!(!i.email_verified, "an absent field is unverified");

		let oidc = OauthProvider {
			kind: ProviderKind::Oidc { issuer: String::new() },
			..oauth2(Verified::Trusted)
		};
		let i = map_userinfo(&oidc, &serde_json::json!({ "sub": "s", "email_verified": true }))
			.unwrap();
		assert!(!i.email_verified, "verified without an email is not verified");
		assert!(
			map_userinfo(&oidc, &serde_json::json!({ "email": "a@b.hu" })).is_err(),
			"no subject"
		);
	}
}

// vim: ts=4
