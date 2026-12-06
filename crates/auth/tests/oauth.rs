// SPDX-License-Identifier: MPL-2.0
//! OAuth login end to end: the mounted `start`/`callback` routes and the account routes against
//! two made-up providers on one wiremock server — `oidp` (OIDC, served discovery) and `plain`
//! (OAuth2, numeric subject, `Verified::Trusted`). `Auth::oauth_login` is `pub(crate)`, so every
//! login here goes through the callback route.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::header::{COOKIE, LOCATION, SET_COOKIE};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use http_body_util::BodyExt;
use mintworks_auth::register;
use mintworks_auth::service_api::{Auth, Credentials, LoginOutcome};
use mintworks_auth::store::{
	AccountStatus, AuthStore, LegalKind, NewAccount, NewConsent, NewLegalDoc, NewOauthIdentity,
	NewTotpCredential,
};
use mintworks_auth::{OAUTH_STATE_COOKIE, OauthProvider, OauthProviders, ProviderKind, Verified};
use mintworks_core::auth_mw::{ACCESS_COOKIE, ClientIp};
use mintworks_core::ctx::{Actor, Ctx};
use mintworks_core::settings::SettingDef;
use mintworks_core::store::CoreStore;
use mintworks_core::{App, AppBuilder, config::Config, prelude::*};
use mintworks_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "correct-horse-battery";
const PEER: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 4242);
const BASE: &str = "https://app.example";

static OAUTH_SETTINGS: &[SettingDef] = &[
	SettingDef::text("app.oidp_client_id", "", "test OIDC provider client id"),
	SettingDef::text("app.plain_client_id", "", "test OAuth2 provider client id"),
	SettingDef::text("app.blank_client_id", "", "never set"),
];

struct TmpDb(std::path::PathBuf);

impl TmpDb {
	fn new(name: &str) -> Self {
		let dir = std::env::temp_dir()
			.join(format!("mintworks-auth-oauth-test-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		Self(dir)
	}

	fn config(&self) -> Config {
		Config {
			master_key: [0; 32],
			db_path: self.0.join("test.db").to_string_lossy().into_owned(),
			data_dir: self.0.to_string_lossy().into_owned(),
			listen: String::new(),
			base_url: BASE.to_owned(),
			jobs_workers: None,
		}
	}
}

impl Drop for TmpDb {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.0);
	}
}

/// One test's world. The `TmpDb` and the `MockServer` are held for the test's length.
struct H {
	_db: TmpDb,
	_idp: MockServer,
	app: App,
	store: SqliteStore,
	router: Router,
}

fn oauth2(name: &str, base: &str, client_id_key: &'static str) -> OauthProvider {
	OauthProvider {
		name: name.to_owned(),
		client_id_key,
		client_secret_key: "app.plain_client_secret",
		kind: ProviderKind::Oauth2 {
			authorize_url: format!("{base}/authorize"),
			token_url: format!("{base}/token"),
			userinfo_url: format!("{base}/userinfo"),
			scope: "profile".to_owned(),
			subject: "id".to_owned(),
			email: "mail".to_owned(),
			email_verified: Verified::Trusted,
		},
		auto_link: true,
	}
}

/// A provider server answering every userinfo call with `userinfo`. Its own server per test:
/// discovery is cached per issuer for the process's life.
async fn harness(name: &str, userinfo: Value) -> H {
	harness_with(name, userinfo, None).await
}

/// [`harness`] whose discovery document names `issuer` instead of the server itself.
async fn harness_with(name: &str, userinfo: Value, issuer: Option<&str>) -> H {
	let idp = MockServer::builder().start().await;
	let base = idp.uri();
	Mock::given(method("GET"))
		.and(path("/.well-known/openid-configuration"))
		.respond_with(ResponseTemplate::new(200).set_body_json(json!({
			"issuer": issuer.unwrap_or(&base),
			"authorization_endpoint": format!("{base}/authorize"),
			"token_endpoint": format!("{base}/token"),
			"userinfo_endpoint": format!("{base}/userinfo"),
		})))
		.mount(&idp)
		.await;
	Mock::given(method("POST"))
		.and(path("/token"))
		.respond_with(ResponseTemplate::new(200).set_body_json(json!({ "access_token": "at" })))
		.mount(&idp)
		.await;
	Mock::given(method("GET"))
		.and(path("/userinfo"))
		.respond_with(ResponseTemplate::new(200).set_body_json(userinfo))
		.mount(&idp)
		.await;

	let providers = OauthProviders(vec![
		OauthProvider {
			name: "oidp".to_owned(),
			client_id_key: "app.oidp_client_id",
			client_secret_key: "app.oidp_client_secret",
			kind: ProviderKind::Oidc { issuer: base.clone() },
			auto_link: true,
		},
		oauth2("plain", &base, "app.plain_client_id"),
		OauthProvider { auto_link: false, ..oauth2("nolink", &base, "app.plain_client_id") },
		oauth2("blank", &base, "app.blank_client_id"),
		oauth2("insecure", "http://example.com", "app.plain_client_id"),
	]);

	let db = TmpDb::new(name);
	let store = SqliteStore::open(&db.config()).await.unwrap();
	store.migrate(&[mintworks_store_sqlite::FRAMEWORK]).await.unwrap();
	let auth: Arc<dyn AuthStore> = Arc::new(store.clone());
	let app = AppBuilder::new()
		.config(db.config())
		.store(Arc::new(store.clone()) as Arc<dyn CoreStore>)
		.settings(mintworks_auth::SETTINGS)
		.ref_purposes(mintworks_auth::REF_PURPOSES)
		.settings(mintworks_invoice::SETTINGS)
		.settings(mintworks_core::blob::SETTINGS)
		.settings(OAUTH_SETTINGS)
		.extension(auth)
		.extension(Arc::new(store.clone()) as Arc<dyn mintworks_core::refs::RefStore>)
		.extension(providers)
		.build()
		.await
		.unwrap();
	app.settings.set("app.oidp_client_id", "oidp-client", None).await.unwrap();
	app.settings.set("app.plain_client_id", "plain-client", None).await.unwrap();
	app.secrets.set("app.oidp_client_secret", b"oidp-secret", None).await.unwrap();
	app.secrets.set("app.plain_client_secret", b"plain-secret", None).await.unwrap();

	let router = mintworks_auth::routes::public()
		.merge(mintworks_auth::routes::authenticated())
		.layer(axum::Extension(ClientIp(PEER.ip())))
		.layer(axum::Extension(app.clone()))
		.with_state(app.clone());
	H { _db: db, _idp: idp, app, store, router }
}

async fn send(router: &Router, method: &str, uri: &str, headers: &[(&str, &str)]) -> Response {
	let mut req = Request::builder().method(method).uri(uri);
	for (k, v) in headers {
		req = req.header(*k, *v);
	}
	let req = req.body(axum::body::Body::empty()).unwrap();
	tower::ServiceExt::oneshot(router.clone(), req).await.unwrap()
}

fn location(resp: &Response) -> String {
	resp.headers().get(LOCATION).unwrap().to_str().unwrap().to_owned()
}

fn set_cookies(resp: &Response) -> Vec<String> {
	resp.headers()
		.get_all(SET_COOKIE)
		.iter()
		.map(|v| v.to_str().unwrap().to_owned())
		.collect()
}

/// The `oauth_state` value a response set, if any.
fn state_cookie(resp: &Response) -> Option<String> {
	set_cookies(resp).iter().find_map(|c| {
		let v = c.strip_prefix(&format!("{}=", OAUTH_STATE_COOKIE))?.split(';').next()?;
		(!v.is_empty()).then(|| v.to_owned())
	})
}

/// The `state` query parameter of an authorize URL (base64url, so never escaped).
fn state_param(url: &str) -> String {
	let query = url.split_once('?').unwrap().1;
	query.split('&').find_map(|kv| kv.strip_prefix("state=")).unwrap().to_owned()
}

/// The start query a sign-up page sends: both gating documents at version 1 ([`publish_docs`]).
const SIGNUP: &str = "consents=TOS:1,PRIVACY:1";

/// A started flow from the sign-up page ([`SIGNUP`]): the state cookie and the `state` the
/// provider would echo back.
async fn start(h: &H, provider: &str) -> (String, String) {
	start_with(h, provider, SIGNUP).await
}

/// [`start`] with `query` added to `next=/home`.
async fn start_with(h: &H, provider: &str, query: &str) -> (String, String) {
	publish_docs(&h.store, "en").await;
	let uri = format!("/api/auth/oauth/{provider}/start?next=/home&{query}");
	let resp = send(&h.router, "GET", &uri, &[]).await;
	assert_eq!(resp.status(), StatusCode::FOUND);
	let url = location(&resp);
	assert!(url.contains("code_challenge="), "{url}");
	(state_cookie(&resp).expect("no state cookie"), state_param(&url))
}

async fn callback(h: &H, provider: &str, query: &str, cookie: Option<&str>) -> Response {
	callback_as(h, provider, query, cookie, None).await
}

/// [`callback`] from a browser also holding `access`'s session cookie.
async fn callback_as(
	h: &H,
	provider: &str,
	query: &str,
	cookie: Option<&str>,
	access: Option<&str>,
) -> Response {
	let cookie = [
		cookie.map(|c| format!("{}={c}", OAUTH_STATE_COOKIE)),
		access.map(|a| format!("{ACCESS_COOKIE}={a}")),
	]
	.into_iter()
	.flatten()
	.collect::<Vec<_>>()
	.join("; ");
	let headers: Vec<(&str, &str)> =
		if cookie.is_empty() { vec![] } else { vec![(COOKIE.as_str(), cookie.as_str())] };
	let resp =
		send(&h.router, "GET", &format!("/api/auth/oauth/{provider}/callback?{query}"), &headers)
			.await;
	assert_eq!(resp.status(), StatusCode::FOUND);
	assert!(
		set_cookies(&resp)
			.iter()
			.any(|c| c.starts_with("oauth_state=;") && c.contains("Max-Age=0")),
		"the callback did not clear the state cookie"
	);
	resp
}

/// A whole login with `provider`: start, then the callback the provider redirects to.
async fn login(h: &H, provider: &str) -> Response {
	let (cookie, state) = start(h, provider).await;
	callback(h, provider, &format!("code=c&state={state}"), Some(&cookie)).await
}

fn signed_in(resp: &Response) -> bool {
	set_cookies(resp)
		.iter()
		.any(|c| c.starts_with(&format!("{ACCESS_COOKIE}=")) && !c.contains("Max-Age=0"))
}

/// An account with a real password hash, `PENDING` unless `activate`.
async fn account(
	store: &SqliteStore,
	email: &str,
	activate: bool,
) -> mintworks_auth::store::Account {
	let hash = register::hash_password(PASSWORD.to_owned()).await.unwrap();
	let (account, _) = store
		.create_account(
			&NewAccount {
				email: email.to_owned(),
				pwd_hash: Some(hash),
				name: None,
				locale: "hu".to_owned(),
				org_name: email.to_owned(),
			},
			&[],
		)
		.await
		.unwrap();
	if activate {
		store.set_account_status(account.id, AccountStatus::Active).await.unwrap();
		sqlx::query("UPDATE accounts SET activated_at = ? WHERE id = ?")
			.bind(Timestamp::now().0)
			.bind(account.id)
			.execute(store.write_pool())
			.await
			.unwrap();
	}
	store.account_by_id(account.id).await.unwrap().unwrap()
}

async fn link_identity(store: &SqliteStore, account_id: i64, provider: &str, subject: &str) {
	store
		.oauth_identity_insert(&NewOauthIdentity {
			account_id,
			provider: provider.to_owned(),
			subject: subject.to_owned(),
			email: None,
			email_verified: false,
			created_at: Timestamp::now(),
		})
		.await
		.unwrap();
}

fn ctx_for(account: &mintworks_auth::store::Account) -> Ctx {
	Ctx {
		actor: Actor::User { account_id: account.id },
		org_id: None,
		ip: None,
		auth_at: Some(Timestamp::now().0),
		ses: Some(Timestamp::now().0),
		request_id: String::new(),
		on_behalf_of: None,
		escalated: false,
		impersonated: false,
		via_key_id: None,
	}
}

async fn access_token(app: &App, email: &str) -> String {
	let creds = Credentials { email: email.to_owned(), password: PASSWORD.to_owned(), pow: None };
	match Auth::from_app(app).unwrap().login(&Ctx::system("test"), &creds).await.unwrap() {
		LoginOutcome::Signed(t) => t.access_token,
		LoginOutcome::TotpRequired { .. } => panic!("a one-factor account was expected"),
	}
}

/// Publish the gating legal documents in `locale` at version 1, if absent.
async fn publish_docs(store: &SqliteStore, locale: &str) {
	for kind in [LegalKind::Tos, LegalKind::Privacy] {
		if store
			.current_legal_doc(kind.clone(), locale, Timestamp::now())
			.await
			.unwrap()
			.is_none()
		{
			store
				.insert_legal_doc(&NewLegalDoc {
					kind: kind.clone(),
					locale: locale.to_owned(),
					version: "1".to_owned(),
					title: format!("{kind:?}"),
					body: "…".to_owned(),
					sha256: format!("{:064x}", 0),
					effective_from: Timestamp(0),
				})
				.await
				.unwrap();
			mintworks_auth::consent::invalidate_document_cache();
		}
	}
}

/// Publish the gating legal documents if absent and record `email`'s consent to them, since
/// connect is consent-gated and nothing in force gates fail-closed.
async fn consent_all(store: &SqliteStore, email: &str) {
	let account = store.account_by_email(email).await.unwrap().unwrap();
	publish_docs(store, &account.locale).await;
	for kind in [LegalKind::Tos, LegalKind::Privacy] {
		let now = Timestamp::now();
		let doc = store
			.current_legal_doc(kind.clone(), &account.locale, now)
			.await
			.unwrap()
			.unwrap();
		store
			.record_consent(
				&NewConsent {
					account_id: account.id,
					org_id: None,
					kind,
					legal_doc_id: Some(doc.id),
					doc_version: doc.version,
					doc_sha256: doc.sha256,
					granted: true,
					ip: None,
					user_agent: None,
				},
				now,
			)
			.await
			.unwrap();
	}
}

/// A link-mode flow begun by `email`'s session, landing on `/settings`: the state cookie, the
/// `state`, and the session's access token the callback must carry.
async fn connect(h: &H, email: &str, provider: &str) -> (String, String, String) {
	consent_all(&h.store, email).await;
	let token = access_token(&h.app, email).await;
	let bearer = format!("Bearer {token}");
	let resp = send(
		&h.router,
		"POST",
		&format!("/api/account/oauth/{provider}/connect?next=/settings"),
		&[("authorization", &bearer)],
	)
	.await;
	assert_eq!(resp.status(), StatusCode::OK);
	let cookie = state_cookie(&resp).expect("connect set no state cookie");
	let body: Value =
		serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
	(cookie, state_param(body["url"].as_str().unwrap()), token)
}

#[tokio::test]
async fn an_unregistered_provider_and_one_without_a_client_id_are_refused() {
	let h = harness("unavailable", json!({})).await;
	for provider in ["nope", "blank"] {
		let resp = send(&h.router, "GET", &format!("/api/auth/oauth/{provider}/start"), &[]).await;
		assert_eq!(resp.status(), StatusCode::FOUND);
		assert_eq!(location(&resp), format!("{BASE}/#oauthError=E-AUTH-OAUTH-PROVIDER"));
		assert!(state_cookie(&resp).is_none(), "{provider} started a flow");
	}
}

#[tokio::test]
async fn an_oauth2_provider_maps_a_numeric_subject_and_trusts_its_email() {
	let h = harness("oauth2-mapping", json!({ "id": 4242, "mail": " num@e.st " })).await;
	let resp = login(&h, "plain").await;
	assert_eq!(location(&resp), format!("{BASE}/home"));
	let ident = h.store.oauth_identity_by_subject("plain", "4242").await.unwrap().unwrap();
	assert_eq!(ident.email.as_deref(), Some("num@e.st"));
	assert!(ident.email_verified);
}

#[tokio::test]
async fn an_unknown_verified_identity_registers_an_active_account() {
	let h =
		harness("register", json!({ "sub": "s-1", "email": "fresh@e.st", "email_verified": true }))
			.await;
	let resp = login(&h, "oidp").await;
	assert_eq!(location(&resp), format!("{BASE}/home"));
	assert!(signed_in(&resp), "{:?}", set_cookies(&resp));
	let account = h.store.account_by_email("fresh@e.st").await.unwrap().unwrap();
	assert_eq!(account.status, AccountStatus::Active);
	assert!(account.pwd_hash.is_none());
	let ident = h.store.oauth_identity_by_subject("oidp", "s-1").await.unwrap().unwrap();
	assert_eq!(ident.account_id, account.id);
}

/// A new identity registers only with the sign-up page's consents: none (a login page) is
/// `E-AUTH-CONSENT-REQUIRED` with no account and no identity; every required one makes the
/// account with its consent rows, in the carried locale.
#[tokio::test]
async fn a_new_identity_registers_only_with_the_required_consents() {
	let h =
		harness("consents", json!({ "sub": "s-c", "email": "new@e.st", "email_verified": true }))
			.await;
	for query in ["", "consents=TOS:1", "consents=TOS:1,PRIVACY:9", "consents=garbage"] {
		let (cookie, state) = start_with(&h, "oidp", query).await;
		let resp = callback(&h, "oidp", &format!("code=c&state={state}"), Some(&cookie)).await;
		assert_eq!(
			location(&resp),
			format!("{BASE}/home#oauthError=E-AUTH-CONSENT-REQUIRED"),
			"{query}"
		);
		assert!(!signed_in(&resp), "{query}");
		assert!(h.store.account_by_email("new@e.st").await.unwrap().is_none(), "{query}");
		assert!(h.store.oauth_identity_by_subject("oidp", "s-c").await.unwrap().is_none());
	}
	publish_docs(&h.store, "hu").await;
	let (cookie, state) = start_with(&h, "oidp", &format!("{SIGNUP}&locale=hu")).await;
	let resp = callback(&h, "oidp", &format!("code=c&state={state}"), Some(&cookie)).await;
	assert!(signed_in(&resp), "{}", location(&resp));
	let account = h.store.account_by_email("new@e.st").await.unwrap().unwrap();
	assert_eq!(account.locale, "hu");
	let kinds: Vec<String> = sqlx::query_scalar(
		"SELECT kind FROM consents WHERE account_id = ? AND granted = 1 ORDER BY kind",
	)
	.bind(account.id)
	.fetch_all(h.store.read_pool())
	.await
	.unwrap();
	assert_eq!(kinds, ["PRIVACY", "TOS"]);
}

#[tokio::test]
async fn a_verified_email_auto_links_and_activates_a_pending_account() {
	let h =
		harness("pending", json!({ "sub": "s-2", "email": "Wait@e.st", "email_verified": "true" }))
			.await;
	let pending = passwordless_pending(&h.store, "wait@e.st").await;
	let resp = login(&h, "oidp").await;
	assert!(signed_in(&resp), "{}", location(&resp));
	let after = h.store.account_by_id(pending.id).await.unwrap().unwrap();
	assert_eq!(after.status, AccountStatus::Active);
	let ident = h.store.oauth_identity_by_subject("oidp", "s-2").await.unwrap().unwrap();
	assert_eq!(ident.account_id, pending.id);
}

/// A `PENDING` account with no password or passkey, as a half-finished OAuth signup leaves.
async fn passwordless_pending(store: &SqliteStore, email: &str) -> mintworks_auth::store::Account {
	let new = NewAccount {
		email: email.to_owned(),
		pwd_hash: None,
		name: None,
		locale: "hu".to_owned(),
		org_name: email.to_owned(),
	};
	let (account, _) = store.create_account(&new, &[]).await.unwrap();
	assert_eq!(account.status, AccountStatus::Pending);
	account
}

#[tokio::test]
async fn a_provider_without_auto_link_refuses_an_existing_email_and_registers_a_new_one() {
	let h = harness("no-auto-link", json!({ "id": 21, "mail": "Taken@e.st" })).await;
	let existing = account(&h.store, "taken@e.st", true).await;
	let resp = login(&h, "nolink").await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-LINK-REQUIRED"));
	assert!(!signed_in(&resp));
	assert!(h.store.oauth_identity_by_subject("nolink", "21").await.unwrap().is_none());
	assert!(h.store.oauth_identities(existing.id).await.unwrap().is_empty());

	let h = harness("no-auto-link-new", json!({ "id": 22, "mail": "new@e.st" })).await;
	let resp = login(&h, "nolink").await;
	assert!(signed_in(&resp), "{}", location(&resp));
	let account = h.store.account_by_email("new@e.st").await.unwrap().unwrap();
	let ident = h.store.oauth_identity_by_subject("nolink", "22").await.unwrap().unwrap();
	assert_eq!(ident.account_id, account.id);
}

#[tokio::test]
async fn a_pending_account_with_a_password_is_not_adopted() {
	let h =
		harness("squat", json!({ "sub": "s-9", "email": "victim@e.st", "email_verified": true }))
			.await;
	let squatted = account(&h.store, "victim@e.st", false).await;
	let resp = login(&h, "oidp").await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-PENDING"));
	assert!(!signed_in(&resp));
	assert!(h.store.oauth_identity_by_subject("oidp", "s-9").await.unwrap().is_none());
	let after = h.store.account_by_id(squatted.id).await.unwrap().unwrap();
	assert_eq!(after.status, AccountStatus::Pending);
}

#[tokio::test]
async fn a_link_callback_without_the_starting_session_is_refused() {
	let h = harness("link-replay", json!({ "id": 11, "mail": "z@e.st" })).await;
	let starter = account(&h.store, "starter@e.st", true).await;
	account(&h.store, "intruder@e.st", true).await;
	consent_all(&h.store, "intruder@e.st").await;
	let intruder = access_token(&h.app, "intruder@e.st").await;
	let (cookie, state, _) = connect(&h, "starter@e.st", "plain").await;
	let query = format!("code=c&state={state}");
	// Anonymous is told it needs a session; another account is a bad state.
	for (access, code) in [(None, "E-AUTH-TOKEN"), (Some(intruder.as_str()), "E-AUTH-OAUTH-STATE")]
	{
		let resp = callback_as(&h, "plain", &query, Some(&cookie), access).await;
		assert_eq!(location(&resp), format!("{BASE}/settings#oauthError={code}"));
	}
	assert!(h.store.oauth_identity_by_subject("plain", "11").await.unwrap().is_none());
	assert!(h.store.oauth_identities(starter.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_oauth2_provider_with_a_plain_http_endpoint_is_refused() {
	let h = harness("insecure-oauth2", json!({})).await;
	let resp = send(&h.router, "GET", "/api/auth/oauth/insecure/start?next=/home", &[]).await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-EXCHANGE"));
	assert!(state_cookie(&resp).is_none());
}

#[tokio::test]
async fn a_mismatched_discovery_issuer_is_refused() {
	let h =
		harness_with("bad-issuer", json!({ "sub": "s-10" }), Some("https://evil.example")).await;
	let resp = send(&h.router, "GET", "/api/auth/oauth/oidp/start?next=/home", &[]).await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-EXCHANGE"));
	assert!(state_cookie(&resp).is_none());
}

#[tokio::test]
async fn an_unverified_email_is_neither_linked_nor_registered() {
	let h = harness(
		"unverified",
		json!({ "sub": "s-3", "email": "who@e.st", "email_verified": false }),
	)
	.await;
	let existing = account(&h.store, "who@e.st", true).await;
	let resp = login(&h, "oidp").await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-UNVERIFIED"));
	assert!(!signed_in(&resp));
	assert!(h.store.oauth_identity_by_subject("oidp", "s-3").await.unwrap().is_none());
	assert!(h.store.oauth_identities(existing.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_totp_account_gets_a_ticket_not_a_session() {
	let h =
		harness("totp", json!({ "sub": "s-4", "email": "two@e.st", "email_verified": true })).await;
	let acct = account(&h.store, "two@e.st", true).await;
	h.store
		.put_totp(&NewTotpCredential {
			account_id: acct.id,
			secret_nonce: vec![0; 12],
			secret_enc: vec![0; 32],
			digits: 6,
			period: 30,
			recovery_hashes: "[]".to_owned(),
		})
		.await
		.unwrap();
	h.store.confirm_totp(acct.id, Timestamp::now(), "[]").await.unwrap();
	let resp = login(&h, "oidp").await;
	let loc = location(&resp);
	assert!(loc.starts_with(&format!("{BASE}/home#totp=")) && loc.len() > BASE.len() + 11, "{loc}");
	assert!(!signed_in(&resp));
}

#[tokio::test]
async fn link_mode_attaches_an_identity_with_a_different_email() {
	let h = harness("link", json!({ "id": 7, "mail": "elsewhere@e.st" })).await;
	let acct = account(&h.store, "linker@e.st", true).await;
	let (cookie, state, token) = connect(&h, "linker@e.st", "plain").await;
	let query = format!("code=c&state={state}");
	let resp = callback_as(&h, "plain", &query, Some(&cookie), Some(&token)).await;
	assert_eq!(location(&resp), format!("{BASE}/settings"));
	assert!(!signed_in(&resp), "link mode minted a session");
	let ident = h.store.oauth_identity_by_subject("plain", "7").await.unwrap().unwrap();
	assert_eq!(ident.account_id, acct.id);

	let listed = Auth::from_app(&h.app).unwrap().oauth_identities(&ctx_for(&acct)).await.unwrap();
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].provider, "plain");
	assert!(h.store.account_by_email("elsewhere@e.st").await.unwrap().is_none());
}

#[tokio::test]
async fn an_identity_linked_to_another_account_is_refused() {
	let h = harness("linked-elsewhere", json!({ "id": 8, "mail": "x@e.st" })).await;
	let owner = account(&h.store, "owner@e.st", true).await;
	link_identity(&h.store, owner.id, "plain", "8").await;
	let other = account(&h.store, "other@e.st", true).await;
	let (cookie, state, token) = connect(&h, "other@e.st", "plain").await;
	let query = format!("code=c&state={state}");
	let resp = callback_as(&h, "plain", &query, Some(&cookie), Some(&token)).await;
	assert_eq!(location(&resp), format!("{BASE}/settings#oauthError=E-AUTH-OAUTH-LINKED"));
	assert!(h.store.oauth_identities(other.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_last_way_to_sign_in_cannot_be_unlinked() {
	let h = harness(
		"last-method",
		json!({ "sub": "s-5", "email": "only@e.st", "email_verified": true }),
	)
	.await;
	login(&h, "oidp").await;
	let social = h.store.account_by_email("only@e.st").await.unwrap().unwrap();
	let uid = h.store.oauth_identities(social.id).await.unwrap().remove(0).uid;
	let err = Auth::from_app(&h.app)
		.unwrap()
		.oauth_unlink(&ctx_for(&social), &uid)
		.await
		.unwrap_err();
	assert_eq!(err.parts().1, "E-AUTH-OAUTH-LAST-METHOD");
	assert_eq!(h.store.oauth_identities(social.id).await.unwrap().len(), 1);

	// A password is another way in, so the same unlink succeeds.
	let with_pwd = account(&h.store, "pwd@e.st", true).await;
	link_identity(&h.store, with_pwd.id, "plain", "9").await;
	let uid = h.store.oauth_identities(with_pwd.id).await.unwrap().remove(0).uid;
	Auth::from_app(&h.app)
		.unwrap()
		.oauth_unlink(&ctx_for(&with_pwd), &uid)
		.await
		.unwrap();
	assert!(h.store.oauth_identities(with_pwd.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_bad_or_missing_state_is_refused() {
	let h =
		harness("bad-state", json!({ "sub": "s-6", "email": "st@e.st", "email_verified": true }))
			.await;
	let (cookie, _) = start(&h, "oidp").await;
	let resp = callback(&h, "oidp", "code=c&state=forged", Some(&cookie)).await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-STATE"));

	let (_, state) = start(&h, "oidp").await;
	let resp = callback(&h, "oidp", &format!("code=c&state={state}"), None).await;
	assert_eq!(location(&resp), format!("{BASE}/#oauthError=E-AUTH-OAUTH-STATE"));

	// A cookie minted for one provider does not open another's callback.
	let (cookie, state) = start(&h, "oidp").await;
	let resp = callback(&h, "plain", &format!("code=c&state={state}"), Some(&cookie)).await;
	assert_eq!(location(&resp), format!("{BASE}/#oauthError=E-AUTH-OAUTH-STATE"));
	assert!(h.store.account_by_email("st@e.st").await.unwrap().is_none());
}

#[tokio::test]
async fn a_provider_error_lands_as_denied() {
	let h = harness("denied", json!({ "sub": "s-7", "email": "no@e.st", "email_verified": true }))
		.await;
	let (cookie, state) = start(&h, "oidp").await;
	let resp =
		callback(&h, "oidp", &format!("error=access_denied&state={state}"), Some(&cookie)).await;
	assert_eq!(location(&resp), format!("{BASE}/home#oauthError=E-AUTH-OAUTH-DENIED"));
	assert!(h.store.account_by_email("no@e.st").await.unwrap().is_none());
}

// vim: ts=4
