// SPDX-License-Identifier: MPL-2.0
//! Nothing credential-shaped: login, refresh, step-up, password, TOTP, passkey, QR and API-key
//! methods are served by `mount("auth.public")` / `mount("auth.authenticated")`.

use crate::api::*;

#[rune::function]
pub async fn org(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.org(&ctx).await.map_err(ScriptError)?)
}

/// `auth::registration_mode(ctx)` — `"open"` | `"invite"` | `"closed"`.
#[rune::function]
pub async fn registration_mode(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.registration_mode_for(&ctx).await.map_err(ScriptError)?)
}

/// `auth::members(ctx)` — the active org's members.
#[rune::function]
pub async fn members(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.members(&ctx).await.map_err(ScriptError)?)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OrgPeersOpts {
	org: String,
	app_role: String,
}

/// `auth::org_peers(ctx, #{org, appRole}) -> [#{accountUid, name}]` — `Auth::org_peers`.
#[rune::function]
pub async fn org_peers(c: Ref<ScriptCtx>, opts: Value) -> R<Value> {
	let a: OrgPeersOpts = de(&opts, "auth::org_peers")?;
	let org = OrgId::parse(&a.org).map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.org_peers(&ctx, &org, &a.app_role).await.map_err(ScriptError)?)
}

/// `auth::my_orgs(ctx) -> [#{uid, kind, name, parentUid, rank, appRole}]` — `Auth::my_orgs`.
#[rune::function]
pub async fn my_orgs(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.my_orgs(&ctx).await.map_err(ScriptError)?)
}

/// `auth::org_by_slug(ctx, slug) -> #{uid, name, slug} | ()` — `Auth::org_by_slug`, callable
/// anonymously (see it for the tier a public route needs); only an active shared org is found.
#[rune::function]
pub async fn org_by_slug(c: Ref<ScriptCtx>, slug: String) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.org_by_slug(&ctx, &slug).await.map_err(ScriptError)?)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MemberUids {
	#[serde(default)]
	app_role: Option<String>,
	#[serde(default)]
	min_rank: Option<mintworks_core::store::Role>,
}

/// `auth::member_uids(ctx, #{appRole?, minRank?}) -> [acc_…]` — `Auth::member_uids`.
#[rune::function]
pub async fn member_uids(c: Ref<ScriptCtx>, opts: Value) -> R<Value> {
	let a: MemberUids = de(&opts, "auth::member_uids")?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let uids = auth
		.member_uids(&ctx, a.app_role.as_deref(), a.min_rank)
		.await
		.map_err(ScriptError)?;
	out(&uids.iter().map(AccountId::as_str).collect::<Vec<_>>())
}

#[rune::function]
pub async fn list_orgs(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.list_orgs(&ctx).await.map_err(ScriptError)?)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetMemberRole {
	org: String,
	account: String,
	app_role: String,
}

/// `auth::set_member_role(ctx, #{org, account, appRole})` — `Auth::set_member_app_role`. A
/// core-DB write, so it joins `tx::run`.
#[rune::function]
pub async fn set_member_role(c: Ref<ScriptCtx>, args: Value) -> R<()> {
	let a: SetMemberRole = de(&args, "auth::set_member_role")?;
	let (org, account) = (
		OrgId::parse(&a.org).map_err(ScriptError)?,
		AccountId::parse(&a.account).map_err(ScriptError)?,
	);
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	auth.set_member_app_role(&ctx, &org, &account, &a.app_role)
		.await
		.map_err(ScriptError)
}

/// `auth::create_invite_code(ctx, org, #{appRole?, role?, usesLeft?, expiresAt?})` — a class
/// code, `Auth::create_invite_code`. A core-DB write, so it joins `tx::run`.
#[rune::function]
pub async fn create_invite_code(c: Ref<ScriptCtx>, org: String, opts: Value) -> R<Value> {
	let opts: mintworks_auth::InviteCodeOpts = de(&opts, "auth::create_invite_code")?;
	let org = OrgId::parse(&org).map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.create_invite_code(&ctx, &org, &opts).await.map_err(ScriptError)?)
}

/// `auth::invite_codes(ctx, org)` — `org`'s email-less `org_invite` refs.
#[rune::function]
pub async fn invite_codes(c: Ref<ScriptCtx>, org: String) -> R<Value> {
	let org = OrgId::parse(&org).map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.invite_codes(&ctx, &org).await.map_err(ScriptError)?)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateOrg {
	name: String,
	#[serde(default)]
	parent: Option<String>,
	#[serde(default)]
	app_role: Option<String>,
}

/// `auth::create_org(ctx, #{name, parent?, appRole?}) -> #{uid, kind, name, status, role, …}`
/// — `Auth::create_org_in`; no `parent` is the `POST /api/orgs` rule. Joins `tx::run`.
#[rune::function]
pub async fn create_org(c: Ref<ScriptCtx>, args: Value) -> R<Value> {
	let a: CreateOrg = de(&args, "auth::create_org")?;
	let parent = a.parent.as_deref().map(OrgId::parse).transpose().map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let org = auth
		.create_org_in(&ctx, &a.name, None, parent.as_ref(), a.app_role.as_deref())
		.await
		.map_err(ScriptError)?;
	out(&mintworks_auth::OrgDetail::created(org))
}

/// `auth::me(ctx) -> #{uid, email, lang, displayName, handle, appRoles, createdAt}` —
/// `Auth::me_view`, the acting account.
#[rune::function]
pub async fn me(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.me_view(&ctx).await.map_err(ScriptError)?)
}

/// `auth::set_handle(ctx, account, handle | ())` — `Auth::set_handle`, operator only; `()`
/// clears it. A core-DB write, so it joins `tx::run`.
#[rune::function]
pub async fn set_handle(c: Ref<ScriptCtx>, account: String, value: Value) -> R<()> {
	let account = AccountId::parse(&account).map_err(ScriptError)?;
	let value: Option<String> = de(&value, "auth::set_handle")?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	auth.set_handle(&ctx, &account, value.as_deref()).await.map_err(ScriptError)
}

/// `auth::account_roles(ctx, account | ()) -> [role…]` — `Auth::account_roles`; `()` reads the
/// caller's own, another uid needs an operator or System.
#[rune::function]
pub async fn account_roles(c: Ref<ScriptCtx>, account: Value) -> R<Value> {
	let account: Option<String> = de(&account, "auth::account_roles")?;
	let account = account.as_deref().map(AccountId::parse).transpose().map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.account_roles(&ctx, account.as_ref()).await.map_err(ScriptError)?)
}

/// `auth::accounts_with_role(ctx, role) -> [acc_…]` — `Auth::accounts_with_role`, operator
/// or System only.
#[rune::function]
pub async fn accounts_with_role(c: Ref<ScriptCtx>, role: String) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let uids = auth.accounts_with_role(&ctx, &role).await.map_err(ScriptError)?;
	out(&uids.iter().map(AccountId::as_str).collect::<Vec<_>>())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountLookup {
	#[serde(default)]
	email: Option<String>,
	#[serde(default)]
	uid: Option<String>,
}

/// `auth::account_lookup(ctx, #{email?, uid?}) -> () | #{uid, email, displayName, …}` —
/// `Auth::account_lookup`, operator only (not under `sys::escalate`).
#[rune::function]
pub async fn account_lookup(c: Ref<ScriptCtx>, args: Value) -> R<Value> {
	let a: AccountLookup = de(&args, "auth::account_lookup")?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let found = auth.account_lookup(&ctx, a.email.as_deref(), a.uid.as_deref()).await;
	out(&found.map_err(ScriptError)?)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAccountRole {
	account: String,
	role: String,
	on: bool,
}

/// `auth::set_account_role(ctx, #{account, role, on})` — `Auth::set_account_role`, operator
/// or System only. A core-DB write, so it joins `tx::run`.
#[rune::function]
pub async fn set_account_role(c: Ref<ScriptCtx>, args: Value) -> R<()> {
	let a: SetAccountRole = de(&args, "auth::set_account_role")?;
	let account = AccountId::parse(&a.account).map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	auth.set_account_role(&ctx, &account, &a.role, a.on).await.map_err(ScriptError)
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct InviteAccountRole {
	email: String,
	role: String,
}

/// `auth::invite_account_role(ctx, #{email, role}) -> "granted" | "invited"` —
/// `Auth::invite_account_role`, operator or System only. A core-DB write, so it joins
/// `tx::run`.
#[rune::function]
pub async fn invite_account_role(c: Ref<ScriptCtx>, args: Value) -> R<Value> {
	let a: InviteAccountRole = de(&args, "auth::invite_account_role")?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.invite_account_role(&ctx, &a.email, &a.role).await.map_err(ScriptError)?)
}

/// `auth::handles(ctx, [uid…]) -> [#{uid, handle}]` — `Auth::handles`, for any uid. Malformed
/// uids and accounts without a handle are dropped; more than 500 uids is `E-AUTH-TOO-MANY`.
#[rune::function]
pub async fn handles(c: Ref<ScriptCtx>, uids: Vec<String>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	if uids.len() > mintworks_auth::service_api::MAX_HANDLES {
		let cap = i64::try_from(mintworks_auth::service_api::MAX_HANDLES).unwrap_or(i64::MAX);
		return Err(ScriptError(mintworks_auth::store::too_many("handles", cap)));
	}
	let uids: Vec<AccountId> = uids.iter().filter_map(|u| AccountId::parse(u).ok()).collect();
	out(&auth.handles(&ctx, &uids).await.map_err(ScriptError)?)
}

/// `auth::consents(ctx) -> [#{kind, docVersion, docSha256, granted, at, withdrawnAt, orgUid}]`
/// — `Auth::list_consents`, the `GET /api/consents` shape: the caller's latest row per kind
/// and scope, app-declared kinds included.
#[rune::function]
pub async fn consents(c: Ref<ScriptCtx>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	out(&auth.list_consents(&ctx).await.map_err(ScriptError)?)
}

/// `auth::accounts(ctx, [uid…]) -> [#{uid, email?, displayName}]` — `Auth::account_views`;
/// a malformed uid is dropped like an unknown one.
#[rune::function]
pub async fn accounts(c: Ref<ScriptCtx>, uids: Vec<String>) -> R<Value> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let uids: Vec<AccountId> = uids.iter().filter_map(|u| AccountId::parse(u).ok()).collect();
	out(&auth.account_views(&ctx, &uids).await.map_err(ScriptError)?)
}

/// `auth::delete_org(ctx, org)` — `Auth::delete_org` as the deployment: a job or init ctx only,
/// an escalated one is `E-AUTH-FORBIDDEN`.
#[rune::function]
pub async fn delete_org(c: Ref<ScriptCtx>, org: String) -> R<()> {
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	auth.delete_org(&ctx, &org).await.map_err(ScriptError)
}

/// `auth::erase_account(ctx, account)` — `Auth::erase_account_system`: a job or init ctx only,
/// an escalated one is `E-AUTH-FORBIDDEN`.
#[rune::function]
pub async fn erase_account(c: Ref<ScriptCtx>, account: String) -> R<Value> {
	let account = AccountId::parse(&account).map_err(ScriptError)?;
	let (auth, ctx) = c.handle(mintworks_auth::service_api::Auth::from_app)?;
	drop(c);
	let erased = auth.erase_account_system(&ctx, &account).await.map_err(ScriptError)?;
	out(&mintworks_auth::gdpr::DeleteResponse::from(erased))
}

pub fn module() -> Result<Module, ContextError> {
	let mut m = Module::with_item(["auth"])?;
	m.function_meta(me)?;
	m.function_meta(accounts)?;
	m.function_meta(org)?;
	m.function_meta(registration_mode)?;
	m.function_meta(members)?;
	m.function_meta(org_peers)?;
	m.function_meta(my_orgs)?;
	m.function_meta(org_by_slug)?;
	m.function_meta(member_uids)?;
	m.function_meta(list_orgs)?;
	m.function_meta(set_member_role)?;
	m.function_meta(create_invite_code)?;
	m.function_meta(invite_codes)?;
	m.function_meta(create_org)?;
	m.function_meta(set_handle)?;
	m.function_meta(handles)?;
	m.function_meta(account_roles)?;
	m.function_meta(accounts_with_role)?;
	m.function_meta(account_lookup)?;
	m.function_meta(set_account_role)?;
	m.function_meta(invite_account_role)?;
	m.function_meta(consents)?;
	m.function_meta(delete_org)?;
	m.function_meta(erase_account)?;
	Ok(m)
}

// vim: ts=4
