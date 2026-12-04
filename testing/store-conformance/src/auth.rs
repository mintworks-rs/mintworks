// SPDX-License-Identifier: MPL-2.0
//! `AuthStore` conformance: the store-level authorization and account-safety guarantees — GDPR
//! erasure scope and irreversibility, membership revocation, the TOTP compare-and-swaps,
//! activation's first password, and API-key org scoping. The per-request query plans are
//! backend-specific and stay in each adapter's own tests.

use mintworks_auth::store::{
	AccountStatus, AuthStore, ErasurePlan, NewAccount, NewApiKey, NewOauthIdentity,
	NewTotpCredential, NewWebauthnCredential, OrgKind, OrgStatus, Role,
};
use mintworks_core::ids::RefId;
use mintworks_core::prelude::*;
use mintworks_core::refs::{NewRef, RefStatus, RefStore};
use mintworks_core::store::CoreStore;
use serde_json::{Value, json};

use crate::{Harness, fresh};

fn new_account(email: &str) -> NewAccount {
	NewAccount {
		email: email.to_owned(),
		pwd_hash: Some("argon2-placeholder".to_owned()),
		name: None,
		locale: "hu".to_owned(),
		org_name: email.to_owned(),
	}
}

async fn add_party<H: Harness>(h: &H, org_id: i64, uid: &str) {
	h.exec(
		"INSERT INTO billing_parties (uid, org_id, kind, name, country, city, created_at,
			updated_at)
		 VALUES (?, ?, 'P', 'Kiss Anna', 'HU', 'Budapest', 0, 0)",
		&[json!(uid), json!(org_id)],
	)
	.await;
}

async fn party_name<H: Harness>(h: &H, uid: &str) -> String {
	h.scalar_text("SELECT name FROM billing_parties WHERE uid = ?", &[json!(uid)])
		.await
}

/// The allowlist itself is `mintworks_auth::gdpr::ERASURE` and is `pub(crate)` to that crate — what
/// the adapter owes is honouring *whatever* plan it is handed, and the `kind = 'PERSONAL'` scoping it
/// cannot read off the plan. So the suite brings its own, shaped like the real one.
pub(crate) const ERASURE: ErasurePlan = ErasurePlan {
	accounts: &[("name", None), ("pwd_hash", None)],
	orgs: &[("name", Some("[erased]"))],
	agent_runs: &[("spec", Some("{}")), ("error", None), ("account_id", None)],
	billing_parties: &[
		("name", Some("[erased]")),
		("postcode", None),
		("city", None),
		("street", None),
		("email", None),
		("emails", Some("[]")),
	],
	invoice_emails: &[("recipient", Some("")), ("cc", Some("[]"))],
	delete_by_account: &["totp_credentials"],
	null_uid_refs: &[("account_roles", "granted_by")],
	blank_job_kinds: &["SEND_EMAIL"],
};

/// `false`, and **nothing written**, while the account still owns an organisation. The service
/// pre-checks this on the reader pool for the message, so a `POST /api/orgs` landing between
/// that read and this transaction anonymized the owner of a live organisation: `remove_member`
/// refuses to remove an `OWNER` and `set_member_role` refuses to assign one, so no route
/// recovers it. Erasing an owner is also no licence to destroy the organisation's customer
/// records, which are other people's data.
pub async fn anonymize_account_refuses_an_account_that_still_owns_an_organisation<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-scope");
	let store = h.store();

	let (account, personal) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Céges Kft.",
			account.id,
			None,
		)
		.await
		.unwrap();
	add_party(&h, personal.id, "prt_personal").await;
	add_party(&h, org.id, "prt_org").await;

	assert!(!store.anonymize_account(account.id, Timestamp(1_000), &ERASURE).await.unwrap());

	let row = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(row.email, "owner@e.st", "a refused erasure writes nothing");
	assert_eq!(row.status, AccountStatus::Pending);
	assert_eq!(party_name(&h, "prt_personal").await, "Kiss Anna");
	assert_eq!(party_name(&h, "prt_org").await, "Kiss Anna");
}

/// A download link keeps serving an invoice to whoever holds the code, so the erased person's
/// org loses its refs. A company's links are not the person's, and another person's stay too.
pub async fn erasure_revokes_the_personal_orgs_refs<H: Harness>()
where
	H::Store: AuthStore + CoreStore + RefStore,
{
	let h = fresh!(H, "erasure-refs");
	let store = h.store();
	let (subject, personal) = store.create_account(&new_account("sub@e.st"), &[]).await.unwrap();
	let (other, other_personal) =
		store.create_account(&new_account("oth@e.st"), &[]).await.unwrap();
	let shared = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Céges Kft.",
			other.id,
			None,
		)
		.await
		.unwrap();
	store.put_membership(shared.id, subject.id, Role::Member).await.unwrap();
	for (code, org_id) in
		[("PERSONAL", personal.id), ("OTHER", other_personal.id), ("SHARED", shared.id)]
	{
		store
			.ref_insert(&NewRef {
				uid: RefId::generate(),
				code: code.to_owned(),
				ref_type: "invoice_download".to_owned(),
				org_id,
				created_by: None,
				target: None,
				email: None,
				params: json!({}),
				uses_left: None,
				expires_at: None,
			})
			.await
			.unwrap();
	}

	store.anonymize_account(subject.id, Timestamp::now(), &ERASURE).await.unwrap();

	for (code, status) in [
		("PERSONAL", RefStatus::Revoked),
		("OTHER", RefStatus::Active),
		("SHARED", RefStatus::Active),
	] {
		assert_eq!(store.ref_by_code(code).await.unwrap().unwrap().status, status, "{code}");
	}
}

/// A key belongs to the person, not to an org. Scoped to the subject's *personal* org,
/// erasure left a mere member's organisation-scoped keys live while `gdpr`'s module doc
/// promised "every key revoked".
pub async fn erasure_revokes_the_subjects_organisation_keys<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-api-keys");
	let store = h.store();

	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("member@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Céges Kft.",
			owner.id,
			None,
		)
		.await
		.unwrap();
	store.put_membership(org.id, member.id, Role::Member).await.unwrap();
	store
		.create_api_key(
			&NewApiKey {
				org_id: org.id,
				account_id: member.id,
				name: "member key".to_owned(),
				prefix: "mmmmmmmm".to_owned(),
				key_hash: "argon2-member".to_owned(),
				scopes: "[]".to_owned(),
				expires_at: None,
			},
			i64::MAX,
		)
		.await
		.unwrap();

	store.anonymize_account(member.id, Timestamp(1_000), &ERASURE).await.unwrap();

	let key = store.api_key_by_prefix("mmmmmmmm").await.unwrap().unwrap();
	assert_eq!(key.revoked_at, Some(Timestamp(1_000)));
	// `api_key_by_id` reads the same row, revoked or not.
	let by_id = store.api_key_by_id(key.id).await.unwrap().unwrap();
	assert_eq!((by_id.prefix.as_str(), by_id.revoked_at), ("mmmmmmmm", Some(Timestamp(1_000))));
	assert!(store.api_key_by_id(key.id + 1_000).await.unwrap().is_none());
}

/// Removal ends *this* org and nothing else. The middleware's org lookup must stop
/// resolving, and `token_epoch` must stay put: it is account-wide, so bumping it would let
/// one org's admin sign the account out of every other org it belongs to.
pub async fn removing_a_membership_revokes_the_member_at_once<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "membership-revoke");
	let store = h.store();

	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("member@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Céges Kft.",
			owner.id,
			None,
		)
		.await
		.unwrap();
	store.put_membership(org.id, member.id, Role::Member).await.unwrap();

	// The exact lookup `mintworks_core::auth_mw` does to turn a `org` claim into `Ctx.org_id`.
	let resolves = async |account_id: i64| -> Option<i64> {
		h.opt_i64(
			"SELECT t.id FROM orgs t
			 JOIN memberships m ON m.org_id = t.id
			 WHERE t.uid = ? AND m.account_id = ?",
			&[json!(org.uid.as_str()), json!(account_id)],
		)
		.await
	};

	assert_eq!(resolves(member.id).await, Some(org.id));
	let before = store.account_by_id(member.id).await.unwrap().unwrap().token_epoch;

	assert!(store.remove_membership(org.id, member.id).await.unwrap());

	assert_eq!(resolves(member.id).await, None, "a removed member must not resolve the org");
	let after = store.account_by_id(member.id).await.unwrap().unwrap().token_epoch;
	assert_eq!(after, before, "a membership change must not sign the account out everywhere");

	// A no-op removal changes nothing either.
	assert!(!store.remove_membership(org.id, member.id).await.unwrap());
	let again = store.account_by_id(member.id).await.unwrap().unwrap().token_epoch;
	assert_eq!(again, before);

	// And the same account's *other* orgs keep their membership: it is the removed org
	// that ends, not the member.
	let other = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Masik Kft.",
			owner.id,
			None,
		)
		.await
		.unwrap();
	store.put_membership(other.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(other.id, member.id, Timestamp::now()).await.unwrap();
	assert!(!store.remove_membership(org.id, member.id).await.unwrap());
	assert_eq!(
		store.accepted_membership_role(other.id, member.id).await.unwrap(),
		Some(Role::Member),
		"removing one membership must leave the account's other orgs alone"
	);
}

/// `set_member_role`, `remove_member` and `attach_member` guard the owner by reading
/// `membership_role` off the **reader pool**, where a `transfer_org_ownership` that has not
/// committed yet is invisible, and then wrote unconditionally. The loser's write then left
/// `orgs.owner_account_id` pointing at an account with no membership row, and `owner_of`
/// answers `E-CORE-NOTFOUND` for everyone — no transfer, no deletion, no erasure, ever.
pub async fn the_owner_membership_survives_a_concurrent_remove<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "owner-membership-race");
	let store = h.store();

	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("member@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(
			OrgKind::Shared,
			store.root_org_id().await.unwrap(),
			"Céges Kft.",
			owner.id,
			None,
		)
		.await
		.unwrap();
	store.put_membership(org.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(org.id, member.id, Timestamp::now()).await.unwrap();

	assert!(store.transfer_org_ownership(org.id, owner.id, member.id).await.unwrap());

	// Both are the write the losing request would have issued after its stale read.
	assert!(!store.remove_membership(org.id, member.id).await.unwrap());
	assert!(!store.put_membership(org.id, member.id, Role::Member).await.unwrap());
	assert_eq!(
		store.accepted_membership_role(org.id, member.id).await.unwrap(),
		Some(Role::Owner),
		"the org must stay administrable"
	);
}

/// `set_app_role` writes the label and the rank together, a rank-only `put_membership` keeps the
/// label, and the `OWNER`'s row and a missing row are both refused.
pub async fn set_app_role_writes_both_columns_and_spares_the_owner<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "set-app-role");
	let store = h.store();

	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("member@e.st"), &[]).await.unwrap();
	let (stranger, _) = store.create_account(&new_account("stranger@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(OrgKind::Shared, store.root_org_id().await.unwrap(), "Iskola", owner.id, None)
		.await
		.unwrap();
	store.put_membership(org.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(org.id, member.id, Timestamp::now()).await.unwrap();

	assert!(
		store
			.set_app_role(org.id, member.id, Some("teacher"), Role::Admin, true)
			.await
			.unwrap()
	);
	let row = |rows: Vec<mintworks_auth::store::Member>| {
		rows.into_iter().find(|m| m.account_uid == member.uid).unwrap()
	};
	let m = row(store.members(org.id, 10).await.unwrap());
	assert_eq!((m.app_role.as_deref(), m.role), (Some("teacher"), Role::Admin));
	let listed = store.orgs_for_account(member.id).await.unwrap();
	let o = listed.iter().find(|o| o.uid == org.uid).unwrap();
	assert_eq!(o.app_role.as_deref(), Some("teacher"));

	assert!(store.put_membership(org.id, member.id, Role::Member).await.unwrap());
	let m = row(store.members(org.id, 10).await.unwrap());
	assert_eq!((m.app_role.as_deref(), m.role), (Some("teacher"), Role::Member));

	assert!(
		!store
			.set_app_role(org.id, owner.id, Some("teacher"), Role::Admin, true)
			.await
			.unwrap()
	);
	assert_eq!(store.membership_role(org.id, owner.id).await.unwrap(), Some(Role::Owner));
	assert!(
		!store
			.set_app_role(org.id, stranger.id, Some("teacher"), Role::Admin, true)
			.await
			.unwrap()
	);
	assert_eq!(store.membership_role(org.id, stranger.id).await.unwrap(), None);
}

/// `join_membership` inserts an accepted, labelled row; on an existing row `None` keeps the
/// label and `Some(None)` clears it; the `OWNER`'s row is refused untouched.
pub async fn join_membership_upserts_accepted_and_spares_the_owner<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "join-membership");
	let store = h.store();
	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("member@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(OrgKind::Shared, store.root_org_id().await.unwrap(), "Iskola", owner.id, None)
		.await
		.unwrap();
	let label = |rows: Vec<mintworks_auth::store::Member>| {
		let m = rows.into_iter().find(|m| m.account_uid == member.uid).unwrap();
		(m.app_role, m.role)
	};
	let at = Timestamp::now();

	let join = |role, app_role| store.join_membership(org.id, member.id, role, app_role, None, at);
	assert!(join(Role::Member, Some(Some("student"))).await.unwrap());
	assert_eq!(
		store.accepted_membership_role(org.id, member.id).await.unwrap(),
		Some(Role::Member)
	);
	assert_eq!(
		label(store.members(org.id, 10).await.unwrap()),
		(Some("student".into()), Role::Member)
	);

	assert!(join(Role::Admin, None).await.unwrap());
	assert_eq!(
		label(store.members(org.id, 10).await.unwrap()),
		(Some("student".into()), Role::Admin)
	);
	assert!(join(Role::Admin, Some(None)).await.unwrap());
	assert_eq!(label(store.members(org.id, 10).await.unwrap()), (None, Role::Admin));

	assert!(
		!store
			.join_membership(org.id, owner.id, Role::Member, Some(Some("student")), None, at)
			.await
			.unwrap()
	);
	assert_eq!(store.membership_role(org.id, owner.id).await.unwrap(), Some(Role::Owner));
}

/// `create_org_as` labels the owner's row and leaves its rank at `OWNER`; `create_org` leaves
/// it unlabelled.
pub async fn create_org_as_labels_the_owner<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "create-org-as");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let org = store
		.create_org_as(OrgKind::Shared, root, "Osztály", owner.id, None, Some("teacher"))
		.await
		.unwrap();
	let rows = store.members(org.id, 10).await.unwrap();
	let m = rows.iter().find(|m| m.account_uid == owner.uid).unwrap();
	assert_eq!((m.app_role.as_deref(), m.role), (Some("teacher"), Role::Owner));

	let plain = store
		.create_org(OrgKind::Shared, root, "Csoport", owner.id, None)
		.await
		.unwrap();
	let rows = store.members(plain.id, 10).await.unwrap();
	assert_eq!((rows[0].app_role.as_deref(), rows[0].role), (None, Role::Owner));
}

/// The compare-and-swap behind `totp::spend_recovery`. Both racing requests read the same
/// array; only the one that writes first may win, or a code spent by one is resurrected by
/// the other.
pub async fn a_recovery_code_set_can_only_be_swapped_once<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "recovery-cas");
	let store = h.store();

	let (account, _) = store.create_account(&new_account("2fa@e.st"), &[]).await.unwrap();
	let both = r#"["hash-a","hash-b"]"#;
	store
		.put_totp(&NewTotpCredential {
			account_id: account.id,
			secret_nonce: vec![0; 12],
			secret_enc: vec![0; 32],
			digits: 6,
			period: 30,
			recovery_hashes: both.to_owned(),
		})
		.await
		.unwrap();

	// Two requests, each having read `both`, each spending one of the two codes.
	let first = store.swap_totp_recovery(account.id, both, r#"["hash-b"]"#).await.unwrap();
	let second = store.swap_totp_recovery(account.id, both, r#"["hash-a"]"#).await.unwrap();
	assert!(first, "the first swap holds the value it read and must win");
	assert!(!second, "the loser must not clobber the winner's write");

	let left = h
		.scalar_text(
			"SELECT recovery_hashes FROM totp_credentials WHERE account_id = ?",
			&[json!(account.id)],
		)
		.await;
	assert_eq!(left, r#"["hash-b"]"#);
}

/// The precondition on `put_totp`. `begin_enrolment` read `totp_by_account`, saw
/// `confirmed_at IS NULL` and *then* upserted, so a `confirm_totp` landing between the two
/// was wiped by the unconditional `DO UPDATE`: 2FA off, and the user holding eight printed
/// recovery codes that matched nothing.
pub async fn an_enrolment_cannot_wipe_a_confirmed_credential<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "totp-enrol-cas");
	let store = h.store();

	let (account, _) = store.create_account(&new_account("wipe@e.st"), &[]).await.unwrap();
	let credential = |hashes: &str| NewTotpCredential {
		account_id: account.id,
		secret_nonce: vec![0; 12],
		secret_enc: vec![0; 32],
		digits: 6,
		period: 30,
		recovery_hashes: hashes.to_owned(),
	};

	// An unconfirmed row is still replaceable — a restarted enrolment is legitimate.
	assert!(store.put_totp(&credential("[]")).await.unwrap());
	assert!(store.put_totp(&credential("[]")).await.unwrap());

	assert!(store.confirm_totp(account.id, Timestamp(1_000), r#"["hash-a"]"#).await.unwrap());
	assert!(
		!store.put_totp(&credential("[]")).await.unwrap(),
		"an enrolment overwrote a confirmed credential"
	);

	let row = h
		.rows(
			"SELECT confirmed_at, recovery_hashes FROM totp_credentials WHERE account_id = ?",
			&[json!(account.id)],
		)
		.await
		.remove(0);
	assert_eq!(row[0], json!(1_000), "2FA was silently turned off");
	assert_eq!(row[1], json!(r#"["hash-a"]"#), "the printed codes no longer match anything");
}

/// `last_used_step < ?` is the whole of the TOTP replay guard — the only thing stopping a
/// shoulder-surfed, logged or proxied 6-digit code being spent twice — and nothing presented
/// the same code twice anywhere. An adapter writing `<=` passes the rest of this suite and
/// ships a second-factor bypass.
pub async fn a_totp_code_cannot_be_spent_twice<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "totp-replay");
	let store = h.store();

	let (account, _) = store.create_account(&new_account("replay@e.st"), &[]).await.unwrap();
	store
		.put_totp(&NewTotpCredential {
			account_id: account.id,
			secret_nonce: vec![0; 12],
			secret_enc: vec![0; 32],
			digits: 6,
			period: 30,
			recovery_hashes: "[]".to_owned(),
		})
		.await
		.unwrap();

	assert!(store.advance_totp_step(account.id, 100).await.unwrap());
	assert!(!store.advance_totp_step(account.id, 100).await.unwrap(), "a code was replayed");
	assert!(!store.advance_totp_step(account.id, 99).await.unwrap(), "the counter rewound");
	assert!(store.advance_totp_step(account.id, 101).await.unwrap(), "the next step is legal");
}

/// An invited account is created with `pwd_hash = NULL`; without this it activated into an
/// `ACTIVE` account that could never log in.
pub async fn activation_sets_an_invited_accounts_first_password<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "activate-password");
	let store = h.store();

	let invited = NewAccount { pwd_hash: None, ..new_account("invited@e.st") };
	let (account, _) = store.create_account(&invited, &[]).await.unwrap();
	assert!(account.pwd_hash.is_none());

	assert!(
		store
			.activate_account(account.id, Some("argon2-set-here"), Timestamp(1_000))
			.await
			.unwrap()
	);
	let fresh = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(fresh.pwd_hash.as_deref(), Some("argon2-set-here"));
	assert_eq!(fresh.activated_at, Some(Timestamp(1_000)));

	// Replay: no longer PENDING, so nothing is touched — least of all the password.
	assert!(
		!store
			.activate_account(account.id, Some("other"), Timestamp(2_000))
			.await
			.unwrap()
	);
	let again = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(again.pwd_hash.as_deref(), Some("argon2-set-here"));
}

/// The personal OWNER membership is accepted on creation. Without `accepted_at`,
/// `mintworks_auth::token::pick_org` skips it and login mints a token with no `org` claim,
/// so a fresh account cannot reach a single org-scoped route.
pub async fn a_new_accounts_own_org_is_already_accepted<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "own-org-accepted");
	let store = h.store();

	let (account, org) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let orgs = store.orgs_for_account(account.id).await.unwrap();

	assert_eq!(orgs.len(), 1);
	assert_eq!(orgs[0].uid, org.uid);
	assert!(orgs[0].accepted_at.is_some(), "the owner does not invite themselves");
}

/// Enrolment used to stamp `confirmed_at` and write `recovery_hashes` in two statements
/// with N argon2 passes between them. A failure in the gap armed 2FA with no recovery codes
/// and returned none, and `enrol` refuses an already-confirmed credential — an unrecoverable
/// lockout. One statement is what makes it all-or-nothing.
pub async fn confirming_a_factor_arms_it_and_stores_its_recovery_codes_together<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "confirm-atomic");
	let store = h.store();

	let (account, _) = store.create_account(&new_account("atomic@e.st"), &[]).await.unwrap();
	store
		.put_totp(&NewTotpCredential {
			account_id: account.id,
			secret_nonce: vec![0; 12],
			secret_enc: vec![0; 32],
			digits: 6,
			period: 30,
			recovery_hashes: "[]".to_owned(),
		})
		.await
		.unwrap();

	let unconfirmed = store.totp_by_account(account.id).await.unwrap().unwrap();
	assert!(unconfirmed.confirmed_at.is_none());
	assert_eq!(unconfirmed.recovery_hashes, "[]");

	store
		.confirm_totp(account.id, Timestamp::now(), r#"["h1","h2"]"#)
		.await
		.unwrap();

	let confirmed = store.totp_by_account(account.id).await.unwrap().unwrap();
	assert!(confirmed.confirmed_at.is_some(), "the factor is armed");
	assert_eq!(confirmed.recovery_hashes, r#"["h1","h2"]"#, "…and never without its codes");
}

/// `anonymize_account` reached out to the **reader** pool mid-transaction to ask whether
/// `billing_parties` exists — a read-modify-write across two connections, which is the pattern
/// this project bans. `has_table` now runs on the transaction itself. This is what proves the
/// erasure still reaches that table, and that every statement in the transaction lands
/// together: an erasure that half-applies is the worst outcome the method has.
pub async fn erasure_reaches_every_table_in_one_transaction<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-atomic");
	let store = h.store();
	let (account, org) = store.create_account(&new_account("erase@e.st"), &[]).await.unwrap();

	// A natural person's billing party in the account's own personal org — the one
	// cross-crate entry on the allowlist, and the branch `has_table` guards.
	h.exec(
		"INSERT INTO billing_parties (uid, org_id, kind, name, country, postcode, city,
		 street, email, created_at, updated_at)
		 VALUES ('prt_x', ?, 'P', 'Erase Me', 'HU', '1111', 'Budapest', 'Fo u. 1',
		 'erase@e.st', 0, 0)",
		&[json!(org.id)],
	)
	.await;
	let (grantee, _) = store.create_account(&new_account("grantee@e.st"), &[]).await.unwrap();
	let at = Timestamp::now();
	store
		.set_account_role(&grantee.uid, "editor", true, Some(&account.uid), at)
		.await
		.unwrap();

	store.anonymize_account(account.id, Timestamp::now(), &ERASURE).await.unwrap();

	let role = h
		.rows("SELECT granted_by FROM account_roles WHERE account_id = ?", &[json!(grantee.id)])
		.await;
	assert_eq!(role, vec![vec![Value::Null]], "the grant survives, its granter's uid does not");

	let erased = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(erased.status, AccountStatus::Anonymized);
	assert!(!erased.email.contains("erase@e.st"), "{}", erased.email);

	let org_name = h
		.scalar_text(
			"SELECT name FROM orgs WHERE owner_account_id = ? AND kind = 'PERSONAL'",
			&[json!(account.id)],
		)
		.await;
	assert_eq!(org_name, "[erased]");

	let party = h.rows("SELECT name, email FROM billing_parties WHERE uid = 'prt_x'", &[]).await;
	assert_eq!(
		party,
		vec![vec![json!("[erased]"), Value::Null]],
		"the guarded branch must have run"
	);
}

/// A personal party's other addresses are the erased person's too, so mail queued to them goes;
/// one party's malformed `emails` must not abort the erasure.
pub async fn erasure_blanks_email_jobs_to_a_partys_secondary_addresses<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-party-emails");
	let store = h.store();
	let (account, org) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	for (uid, emails) in [("prt_x", r#"["head@e.st","second@e.st"]"#), ("prt_y", "not json")] {
		h.exec(
			"INSERT INTO billing_parties (uid, org_id, kind, name, country, email, emails,
			 created_at, updated_at)
			 VALUES (?, ?, 'P', 'Erase Me', 'HU', 'head@e.st', ?, 0, 0)",
			&[json!(uid), json!(org.id), json!(emails)],
		)
		.await;
	}
	let payloads = [
		r#"{"to":"second@e.st"}"#,
		r#"{"to":"other@e.st","cc":["Second@e.st"]}"#,
		r#"{"to":"other@e.st"}"#,
	];
	for p in payloads {
		h.exec(
			"INSERT INTO jobs (kind, payload, status, run_at, created_at)
			 VALUES ('SEND_EMAIL', ?, 'PENDING', 0, 0)",
			&[json!(p)],
		)
		.await;
	}

	store.anonymize_account(account.id, Timestamp::now(), &ERASURE).await.unwrap();

	let left: Vec<Value> = h
		.rows("SELECT payload FROM jobs ORDER BY id", &[])
		.await
		.into_iter()
		.map(|r| r[0].clone())
		.collect();
	assert_eq!(left, vec![json!(""), json!(""), json!(payloads[2])]);
	let emails = h.rows("SELECT emails FROM billing_parties WHERE uid = 'prt_x'", &[]).await;
	assert_eq!(emails, vec![vec![json!("[]")]]);
}

/// A party address is unverified, so one another org lists or another account owns may be a
/// stranger's, and mail other orgs queued to it stays. The account's own email blanks anyway.
pub async fn erasure_keeps_mail_to_an_address_another_org_holds<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-shared-address");
	let store = h.store();
	let (account, org) = store.create_account(&new_account("owner@e.st"), &[]).await.unwrap();
	let (_, other) = store.create_account(&new_account("peer@e.st"), &[]).await.unwrap();
	for (uid, org_id, emails) in [
		("prt_x", org.id, r#"["only@e.st","Shared@e.st","Peer@e.st"]"#),
		("prt_y", other.id, r#"["shared@e.st","owner@e.st"]"#),
		("prt_z", other.id, "not json"),
	] {
		h.exec(
			"INSERT INTO billing_parties (uid, org_id, kind, name, country, emails,
			 created_at, updated_at)
			 VALUES (?, ?, 'P', 'Erase Me', 'HU', ?, 0, 0)",
			&[json!(uid), json!(org_id), json!(emails)],
		)
		.await;
	}
	let payloads = [
		r#"{"to":"only@e.st"}"#,
		r#"{"to":"owner@e.st"}"#,
		r#"{"to":"shared@e.st"}"#,
		r#"{"to":"peer@e.st"}"#,
	];
	for p in payloads {
		h.exec(
			"INSERT INTO jobs (kind, payload, status, run_at, created_at)
			 VALUES ('SEND_EMAIL', ?, 'PENDING', 0, 0)",
			&[json!(p)],
		)
		.await;
	}

	store.anonymize_account(account.id, Timestamp::now(), &ERASURE).await.unwrap();

	let left: Vec<Value> = h
		.rows("SELECT payload FROM jobs ORDER BY id", &[])
		.await
		.into_iter()
		.map(|r| r[0].clone())
		.collect();
	assert_eq!(left, vec![json!(""), json!(""), json!(payloads[2]), json!(payloads[3])]);
}

/// A queued email to the erased address — as `to`, or as a `cc` in any letter case — loses its
/// payload; an unrelated one and an unparsable one are untouched, and neither aborts the erasure.
pub async fn erasure_blanks_email_jobs_addressed_to_or_copying_the_account<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "erasure-email-jobs");
	let store = h.store();
	let (account, _) = store.create_account(&new_account("erased@e.st"), &[]).await.unwrap();
	let payloads = [
		r#"{"to":"erased@e.st"}"#,
		r#"{"to":"other@e.st","cc":["Erased@E.st"]}"#,
		r#"{"to":"other@e.st","cc":["third@e.st"]}"#,
		"not json",
	];
	for p in payloads {
		h.exec(
			"INSERT INTO jobs (kind, payload, status, run_at, created_at)
			 VALUES ('SEND_EMAIL', ?, 'PENDING', 0, 0)",
			&[json!(p)],
		)
		.await;
	}

	store.anonymize_account(account.id, Timestamp::now(), &ERASURE).await.unwrap();

	let left: Vec<Value> = h
		.rows("SELECT payload FROM jobs ORDER BY id", &[])
		.await
		.into_iter()
		.map(|r| r[0].clone())
		.collect();
	assert_eq!(left, vec![json!(""), json!(""), json!(payloads[2]), json!(payloads[3])]);

	// ASCII case only, on every engine: `É` and `é` are two addresses.
	let (accented, _) = store.create_account(&new_account("Érased@e.st"), &[]).await.unwrap();
	let payloads = [r#"{"to":"ÉRASED@E.ST"}"#, r#"{"to":"érased@e.st"}"#];
	for p in payloads {
		h.exec(
			"INSERT INTO jobs (kind, payload, status, run_at, created_at)
			 VALUES ('SEND_EMAIL', ?, 'PENDING', 0, 0)",
			&[json!(p)],
		)
		.await;
	}

	store.anonymize_account(accented.id, Timestamp::now(), &ERASURE).await.unwrap();

	let left: Vec<Value> = h
		.rows("SELECT payload FROM jobs ORDER BY id", &[])
		.await
		.into_iter()
		.map(|r| r[0].clone())
		.collect();
	assert_eq!(left[4..], [json!(""), json!(payloads[1])]);
}

/// `record_login_failure` is a bare counter — the lockout ladder that built
/// `locked_until = CASE failed_logins + 1 …` at runtime is gone. Two things still matter to a
/// store adapter: the count goes up, and the `UPDATE` is unconditional, so the unknown-address
/// branch costs the same writer round trip and the route stays silent about which exist.
pub async fn a_failed_login_counts_and_an_unknown_account_costs_the_same_write<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "failure-count");
	let store = h.store();
	let (account, _) = store.create_account(&new_account("ladder@e.st"), &[]).await.unwrap();

	// Twice, not three times: if the increment works at 2 it works at 3.
	for expected in 1..=2 {
		store.record_login_failure(account.id).await.unwrap();
		let reloaded = store.account_by_id(account.id).await.unwrap().unwrap();
		assert_eq!(reloaded.failed_logins, expected);
	}

	// `login::NO_ACCOUNT` — matches nothing, must still succeed rather than error out.
	store.record_login_failure(0).await.unwrap();
}

/// `revoke_api_key` resolved a `key_<ULID>` taken from a request body with no org
/// predicate, so any org could revoke any other org's key. The trait signature could
/// not even express the scope, so no caller was in a position to fix it.
pub async fn one_org_cannot_revoke_another_orgs_api_key<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "api-key-org");
	let store = h.store();

	let (a, org_a) = store.create_account(&new_account("a@e.st"), &[]).await.unwrap();
	let (b, org_b) = store.create_account(&new_account("b@e.st"), &[]).await.unwrap();

	let key = async |org_id: i64, account_id: i64, prefix: &str| {
		store
			.create_api_key(
				&NewApiKey {
					org_id,
					account_id,
					name: format!("{prefix} key"),
					prefix: prefix.to_owned(),
					key_hash: format!("argon2-{prefix}"),
					scopes: "[]".to_owned(),
					expires_at: None,
				},
				i64::MAX,
			)
			.await
			.unwrap()
			.unwrap()
	};
	let key_a = key(org_a.id, a.id, "aaaaaaaa").await;
	let key_b = key(org_b.id, b.id, "bbbbbbbb").await;

	assert!(
		!store.revoke_api_key(org_a.id, &key_b.uid, Timestamp(1_000)).await.unwrap(),
		"another org's key is a miss, not a revocation"
	);
	assert!(
		store.api_key_by_prefix("bbbbbbbb").await.unwrap().unwrap().revoked_at.is_none(),
		"B's key has to stay live"
	);

	// An org's own key still revokes, and only once.
	assert!(store.revoke_api_key(org_a.id, &key_a.uid, Timestamp(1_000)).await.unwrap());
	assert!(!store.revoke_api_key(org_a.id, &key_a.uid, Timestamp(2_000)).await.unwrap());
	assert_eq!(
		store.api_key_by_prefix("aaaaaaaa").await.unwrap().unwrap().revoked_at,
		Some(Timestamp(1_000))
	);
}

/// The liveness read is one statement with three joins, and every column it returns is a way a
/// key dies without ever being revoked. A test that only revokes cannot see any of it: the join
/// *is* the feature, so the same row is driven through a removed membership, a suspended account
/// and a suspended org.
pub async fn api_key_liveness_carries_membership_account_and_org<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "machine-key-liveness");
	let store = h.store();

	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("keyowner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("keymember@e.st"), &[]).await.unwrap();
	// A `MEMBER` on a shared org, not the account's own: `remove_membership` refuses an `OWNER`.
	let shared = store.create_org(OrgKind::Shared, root, "Kft.", owner.id, None).await.unwrap();
	store.put_membership(shared.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(shared.id, member.id, Timestamp(1)).await.unwrap();
	// `create_account` leaves the account `PENDING` until activation; move it to `ACTIVE` so the
	// baseline is a genuinely live key and each later assertion is the transition that killed it.
	store.set_account_status(member.id, AccountStatus::Active).await.unwrap();
	// The value `create_api_key` returns is the same joined shape every read produces, so the
	// mint path's insert-then-read-back is asserted here rather than only through a later read.
	let minted = store
		.create_api_key(
			&NewApiKey {
				org_id: shared.id,
				account_id: member.id,
				name: "CI".to_owned(),
				prefix: "abcd1234".to_owned(),
				key_hash: "sha256-hex".to_owned(),
				scopes: "[\"invoice:read\"]".to_owned(),
				expires_at: None,
			},
			i64::MAX,
		)
		.await
		.unwrap()
		.unwrap();
	assert!(minted.member, "an accepted membership is what makes the minted key live");
	assert_eq!((minted.account_status.as_str(), minted.org_status.as_str()), ("ACTIVE", "ACTIVE"));

	let key = store.api_key_by_prefix("abcd1234").await.unwrap().unwrap();
	assert!(key.member, "an accepted membership is what makes the key live");
	assert_eq!((key.account_status.as_str(), key.org_status.as_str()), ("ACTIVE", "ACTIVE"));
	assert_eq!(key.scopes, "[\"invoice:read\"]", "the column reaches the caller verbatim");
	assert!(key.revoked_at.is_none() && key.expires_at.is_none());

	// The key row is untouched, so only the join can kill it.
	assert!(store.remove_membership(shared.id, member.id).await.unwrap());
	assert!(!store.api_key_by_prefix("abcd1234").await.unwrap().unwrap().member);

	// `remove_membership` deletes the row, so an `accept` alone updates nothing: the membership
	// has to be put back before it can be accepted again.
	store.put_membership(shared.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(shared.id, member.id, Timestamp(2)).await.unwrap();
	assert!(store.api_key_by_prefix("abcd1234").await.unwrap().unwrap().member);

	// A suspended account and a suspended org must arrive as columns, never as a missing row:
	// `auth_mw` answers `E-AUTH-KEY-REVOKED` for both, and "unknown key" for neither.
	store.set_account_status(member.id, AccountStatus::Suspended).await.unwrap();
	let key = store.api_key_by_prefix("abcd1234").await.unwrap().unwrap();
	assert_eq!((key.account_status.as_str(), key.org_status.as_str()), ("SUSPENDED", "ACTIVE"));

	store.set_account_status(member.id, AccountStatus::Active).await.unwrap();
	store
		.update_org(shared.id, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap();
	let key = store.api_key_by_prefix("abcd1234").await.unwrap().unwrap();
	assert_eq!((key.account_status.as_str(), key.org_status.as_str()), ("ACTIVE", "SUSPENDED"));
	assert!(key.member);
}

/// `set_account_status` was a bare `UPDATE accounts SET status = ? WHERE id = ?` with no
/// `CHECK`, no trigger and no precondition, so an operator un-suspending a batch — or a
/// consumer calling the trait directly — could put an anonymized account back to `ACTIVE`,
/// which `auth_mw::account_for_token` then accepts on an account whose email is
/// `anonymized+…@invalid` and whose `pwd_hash` is NULL. GDPR erasure has to be irreversible.
///
/// One layer only: the business-rule triggers are gone, so the guard is `set_account_status` alone;
/// raw SQL against `accounts` is the consumer's problem.
pub async fn an_erased_account_cannot_be_brought_back<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "no-unerase");
	let store = h.store();
	let (account, _) = store.create_account(&new_account("erased@e.st"), &[]).await.unwrap();
	store.anonymize_account(account.id, Timestamp(1_000), &ERASURE).await.unwrap();

	for status in [AccountStatus::Active, AccountStatus::Pending, AccountStatus::Suspended] {
		let err = store.set_account_status(account.id, status).await.unwrap_err();
		assert_eq!(err.parts().1, "E-AUTH-ANONYMIZED", "{status:?} was accepted");
	}
	// The guard is narrow: an ordinary account still moves freely, and setting ANONYMIZED on
	// an already-anonymized one is a no-op rather than an error — `anonymize_account` is
	// idempotent and must stay so.
	let (live, _) = store.create_account(&new_account("live@e.st"), &[]).await.unwrap();
	store.set_account_status(live.id, AccountStatus::Active).await.unwrap();
	store.set_account_status(live.id, AccountStatus::Suspended).await.unwrap();
	store.set_account_status(live.id, AccountStatus::Active).await.unwrap();
	store.set_account_status(account.id, AccountStatus::Anonymized).await.unwrap();
}

/// Suspending revokes: `auth_mw` re-reads the epoch on privileged paths, but an ordinary read
/// carries on until `exp` otherwise. The service handle did the two writes separately, so a
/// `SQLITE_BUSY` on the second left the account `SUSPENDED` with every issued token still
/// resolving for up to 15 minutes — and no audit row. One transaction, or neither write.
pub async fn suspending_an_account_bumps_its_token_epoch_atomically<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "suspend-epoch");
	let store = h.store();
	let (account, _org) = store.create_account(&new_account("suspend@e.st"), &[]).await.unwrap();
	let before = store.account_by_id(account.id).await.unwrap().unwrap().token_epoch;

	store.set_account_status(account.id, AccountStatus::Suspended).await.unwrap();
	let after = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(after.status, AccountStatus::Suspended);
	assert_eq!(after.token_epoch, before + 1, "a suspension that did not revoke is the bug");

	// Every other status leaves the epoch alone — un-suspending must not sign anyone out.
	store.set_account_status(account.id, AccountStatus::Active).await.unwrap();
	let reactivated = store.account_by_id(account.id).await.unwrap().unwrap();
	assert_eq!(reactivated.status, AccountStatus::Active);
	assert_eq!(reactivated.token_epoch, before + 1);
}

/// `latest_consent` ordered by `at` while `list_consents` picks `MAX(id)` per scope, so two
/// grants whose clock order disagrees with their insertion order made `GET /api/consents`
/// report one row and `DELETE /api/consents/{kind}` withdraw the other. `id` is the key that
/// does not depend on the wall clock.
pub async fn latest_consent_and_list_consents_agree_across_a_clock_step_back<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	use mintworks_auth::store::{LegalKind, NewConsent};

	let h = fresh!(H, "consent-clock-step");
	let store = h.store();
	let (account, _org) = store.create_account(&new_account("consent@e.st"), &[]).await.unwrap();

	let grant = |version: &'static str| NewConsent {
		account_id: account.id,
		org_id: None,
		kind: LegalKind::Tos,
		legal_doc_id: None,
		doc_version: version.to_owned(),
		doc_sha256: format!("{:064x}", 0),
		granted: true,
		ip: None,
		user_agent: None,
	};
	store.record_consent(&grant("1"), Timestamp(2_000)).await.unwrap();
	// The clock stepped back between the two grants: the newer row carries the earlier `at`.
	let newest = store.record_consent(&grant("2"), Timestamp(1_000)).await.unwrap();

	let latest = store.latest_consent(account.id, LegalKind::Tos, None).await.unwrap().unwrap();
	let listed = store.list_consents(account.id).await.unwrap();
	assert_eq!(latest.id, newest);
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].id, latest.id, "the list and the withdrawal must name one row");
}

/// A locale with no translation reads `en`, not whichever translation was published last.
pub async fn a_missing_legal_locale_falls_back_to_en_before_a_newer_translation<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	use mintworks_auth::store::{LegalKind, NewLegalDoc};

	let h = fresh!(H, "legal-fallback-en");
	let store = h.store();
	for (locale, at) in [("en", 0), ("hu", 10)] {
		store
			.insert_legal_doc(&NewLegalDoc {
				kind: LegalKind::Tos,
				locale: locale.to_owned(),
				version: "1".to_owned(),
				title: "Terms".to_owned(),
				body: format!("terms {locale}"),
				sha256: format!("{at:064x}"),
				effective_from: Timestamp(at),
			})
			.await
			.unwrap();
	}
	let doc = store
		.current_legal_doc(LegalKind::Tos, "de", Timestamp(20))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(doc.locale, "en");
}

/// An `app.consent` kind is a bare TEXT tag: no CHECK refuses it, and it reads back as `App`.
pub async fn an_app_consent_kind_round_trips_through_docs_and_consents<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	use mintworks_auth::store::{LegalKind, NewConsent, NewLegalDoc};

	let h = fresh!(H, "consent-app-kind");
	let store = h.store();
	let (account, _org) = store.create_account(&new_account("age@e.st"), &[]).await.unwrap();
	let kind = LegalKind::App("AGE16".to_owned());
	store
		.insert_legal_doc(&NewLegalDoc {
			kind: kind.clone(),
			locale: "en".to_owned(),
			version: "1".to_owned(),
			title: "Age".to_owned(),
			body: "I am 16 or older.".to_owned(),
			sha256: format!("{:064x}", 0),
			effective_from: Timestamp(0),
		})
		.await
		.unwrap();
	let doc = store
		.current_legal_doc(kind.clone(), "en", Timestamp(1))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(doc.kind, kind);
	store
		.record_consent(
			&NewConsent {
				account_id: account.id,
				org_id: None,
				kind: kind.clone(),
				legal_doc_id: Some(doc.id),
				doc_version: doc.version,
				doc_sha256: doc.sha256,
				granted: true,
				ip: None,
				user_agent: None,
			},
			Timestamp(2),
		)
		.await
		.unwrap();
	let latest = store.latest_consent(account.id, kind.clone(), None).await.unwrap().unwrap();
	assert_eq!(latest.kind, kind);
	let listed = store.list_consents(account.id).await.unwrap();
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].kind, kind);
}

async fn grant<H: Harness>(h: &H, org_id: i64, account_id: i64, role: &str) {
	h.exec(
		"INSERT INTO memberships (org_id, account_id, role, accepted_at, created_at)
		 VALUES (?, ?, ?, 0, 0)",
		&[json!(org_id), json!(account_id), json!(role)],
	)
	.await;
}

/// Effective role is the **maximum** role held on an org or on any of its ancestors, so a
/// role granted high in the tree reaches every org below it and a lower direct grant cannot
/// take it away. Row filtering is untouched: only role resolution walks.
pub async fn a_role_on_an_ancestor_resolves_on_every_descendant<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "ancestor-walk");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();

	let (boss, _) = store.create_account(&new_account("boss@e.st"), &[]).await.unwrap();
	let (staff, _) = store.create_account(&new_account("staff@e.st"), &[]).await.unwrap();
	let (outsider, _) = store.create_account(&new_account("nobody@e.st"), &[]).await.unwrap();
	let parent = store
		.create_org(OrgKind::Shared, root, "Anya Kft.", boss.id, None)
		.await
		.unwrap();
	let child = store
		.create_org(OrgKind::Shared, parent.id, "Lanya Kft.", boss.id, None)
		.await
		.unwrap();

	grant(&h, parent.id, staff.id, "ADMIN").await;
	grant(&h, child.id, staff.id, "MEMBER").await;

	assert_eq!(store.org_role(staff.id, child.id).await.unwrap(), Some(Role::Admin));
	assert_eq!(
		store.org_membership_role(staff.id, child.uid.as_str()).await.unwrap(),
		Some((child.id, Role::Admin)),
		"the walk answers by uid too, in one round trip"
	);
	assert_eq!(store.org_role(outsider.id, child.id).await.unwrap(), None);
	assert_eq!(
		store.org_role(staff.id, parent.id).await.unwrap(),
		Some(Role::Admin),
		"the walk does not descend: a child grant never reaches its parent"
	);
}

/// School → class: `school` OWNED by `head`, `admin` its ADMIN, `pupil` a MEMBER of it, and
/// `class` below it holding `pupil` as a `student`.
async fn school_and_class<H: Harness>(h: &H) -> [(i64, String); 5]
where
	H::Store: AuthStore + CoreStore,
{
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (head, _) = store.create_account(&new_account("head@e.st"), &[]).await.unwrap();
	let (admin, _) = store.create_account(&new_account("admin@e.st"), &[]).await.unwrap();
	let (pupil, _) = store.create_account(&new_account("pupil@e.st"), &[]).await.unwrap();
	let school = store.create_org(OrgKind::Shared, root, "School", head.id, None).await.unwrap();
	let class = store
		.create_org(OrgKind::Shared, school.id, "Class 1A", head.id, None)
		.await
		.unwrap();
	grant(h, school.id, admin.id, "ADMIN").await;
	grant(h, school.id, pupil.id, "MEMBER").await;
	grant(h, class.id, pupil.id, "MEMBER").await;
	assert!(
		store
			.set_app_role(class.id, pupil.id, Some("student"), Role::Member, true)
			.await
			.unwrap()
	);
	[
		(head.id, head.uid.into_string()),
		(admin.id, admin.uid.into_string()),
		(pupil.id, pupil.uid.into_string()),
		(school.id, school.uid.into_string()),
		(class.id, class.uid.into_string()),
	]
}

fn is_too_many(e: &Error) -> bool {
	matches!(e, Error::Coded { code: "E-AUTH-TOO-MANY", .. })
}

/// `my_orgs` walks **down** from an org held at `ADMIN`+, with the effective rank and only the
/// direct app role; a `MEMBER` of the parent reaches nothing below it. Past the cap is an error.
pub async fn my_orgs_reaches_the_class_below_an_administered_school<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "my-orgs");
	let store = h.store();
	let [_, (admin, _), (pupil, _), (school_id, school), (_, class)] = school_and_class(&h).await;

	let facts = store.my_orgs(admin, 1000).await.unwrap();
	let row = facts
		.iter()
		.find(|f| f.uid.as_str() == class)
		.expect("the ADMIN reaches the class");
	assert_eq!(row.rank, Role::Admin);
	assert_eq!(
		row.parent_uid.as_ref().map(mintworks_core::ids::OrgId::as_str),
		Some(school.as_str())
	);
	assert_eq!(row.app_role, None, "an app role is never inherited");
	assert!(facts.iter().all(|f| f.kind != OrgKind::Root), "ROOT is no membership here");
	assert_eq!(facts.len(), 3, "personal org, school, class: each once");

	let facts = store.my_orgs(pupil, 1000).await.unwrap();
	let row = facts.iter().find(|f| f.uid.as_str() == class).unwrap();
	assert_eq!((row.rank, row.app_role.as_deref()), (Role::Member, Some("student")));

	let (outsider, _) = store.create_account(&new_account("out@e.st"), &[]).await.unwrap();
	grant(&h, school_id, outsider.id, "MEMBER").await;
	let facts = store.my_orgs(outsider.id, 1000).await.unwrap();
	assert!(facts.iter().all(|f| f.uid.as_str() != class), "a MEMBER of the school stops there");

	assert!(is_too_many(&store.my_orgs(admin, 2).await.unwrap_err()));
}

/// `member_uids` spans every org below one administered, filtered by direct app role and rank.
pub async fn member_uids_spans_the_administered_tree<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "member-uids");
	let store = h.store();
	let [(_, head), (admin, admin_uid), (pupil, pupil_uid), _, _] = school_and_class(&h).await;
	let uids = |v: Vec<AccountId>| v.into_iter().map(AccountId::into_string).collect::<Vec<_>>();

	let students = store.member_uids(admin, Some("student"), None, 100).await.unwrap();
	assert_eq!(uids(students), vec![pupil_uid.clone()], "the class is reached through the school");
	let mut staff = uids(store.member_uids(admin, None, Some(Role::Admin), 100).await.unwrap());
	staff.sort();
	let mut want = vec![head, admin_uid];
	want.sort();
	assert_eq!(staff, want);
	assert_eq!(
		uids(store.member_uids(pupil, None, None, 100).await.unwrap()),
		vec![pupil_uid],
		"a MEMBER administers only its own personal org"
	);
	assert!(is_too_many(&store.member_uids(admin, None, None, 1).await.unwrap_err()));
}

/// `set_account_role` reports a change only when a row moved: a repeat grant, a revoke of an
/// absent role and an unknown account are all `false`. Roles read back sorted.
pub async fn an_account_role_grant_and_revoke_report_only_a_real_change<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "account-roles");
	let store = h.store();
	let (op, _) = store.create_account(&new_account("op@e.st"), &[]).await.unwrap();
	let (acc, _) = store.create_account(&new_account("teacher@e.st"), &[]).await.unwrap();
	let now = Timestamp::now();
	let by = Some(&op.uid);

	assert!(store.set_account_role(&acc.uid, "teacher", true, by, now).await.unwrap());
	assert!(
		!store.set_account_role(&acc.uid, "teacher", true, by, now).await.unwrap(),
		"a held role is a no-op"
	);
	assert!(store.set_account_role(&acc.uid, "admin_tools", true, None, now).await.unwrap());
	assert_eq!(store.account_roles(&acc.uid).await.unwrap(), vec!["admin_tools", "teacher"]);
	assert!(store.account_roles(&op.uid).await.unwrap().is_empty());

	assert!(store.set_account_role(&acc.uid, "teacher", false, by, now).await.unwrap());
	assert!(
		!store.set_account_role(&acc.uid, "teacher", false, by, now).await.unwrap(),
		"an absent role is a no-op"
	);
	assert_eq!(store.account_roles(&acc.uid).await.unwrap(), vec!["admin_tools"]);

	let ghost = AccountId::generate();
	assert!(!store.set_account_role(&ghost, "teacher", true, None, now).await.unwrap());
	assert!(store.account_roles(&ghost).await.unwrap().is_empty());
}

/// `accounts_with_role` lists the holders of one role sorted by uid, and past `cap` is an error.
pub async fn accounts_with_role_lists_the_holders_and_refuses_past_the_cap<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "accounts-with-role");
	let store = h.store();
	let now = Timestamp::now();
	let mut want = Vec::new();
	for email in ["a@e.st", "b@e.st", "c@e.st"] {
		let (acc, _) = store.create_account(&new_account(email), &[]).await.unwrap();
		store.set_account_role(&acc.uid, "teacher", true, None, now).await.unwrap();
		want.push(acc.uid.into_string());
	}
	let (other, _) = store.create_account(&new_account("d@e.st"), &[]).await.unwrap();
	store.set_account_role(&other.uid, "student", true, None, now).await.unwrap();
	want.sort();

	let got = store.accounts_with_role("teacher", 3).await.unwrap();
	assert_eq!(got.into_iter().map(AccountId::into_string).collect::<Vec<_>>(), want);
	assert!(store.accounts_with_role("nobody", 3).await.unwrap().is_empty());
	assert!(is_too_many(&store.accounts_with_role("teacher", 2).await.unwrap_err()));
}

/// `parent_id` is a plain nullable self-reference, so nothing in the schema stops an operator
/// from closing a loop. The depth `LIMIT` in the recursive CTE is the standing guard: the walk
/// returns rather than spinning, and a loop never reaches `ROOT`, so it resolves no role.
pub async fn the_ancestor_walk_terminates_on_a_cycle<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "ancestor-cycle");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();

	let (boss, _) = store.create_account(&new_account("boss@e.st"), &[]).await.unwrap();
	let a = store.create_org(OrgKind::Shared, root, "A Kft.", boss.id, None).await.unwrap();
	let b = store.create_org(OrgKind::Shared, a.id, "B Kft.", boss.id, None).await.unwrap();
	// The control: while the chain reaches root, B's anchor membership is read.
	assert_eq!(store.org_role(boss.id, b.id).await.unwrap(), Some(Role::Owner));
	h.exec("UPDATE orgs SET parent_id = ? WHERE id = ?", &[json!(b.id), json!(a.id)])
		.await;

	assert_eq!(store.org_role(boss.id, b.id).await.unwrap(), None);
}

/// The root org's `owner_account_id` is `NULL`, so the "other members" count compared
/// against `NULL` never counted them: the platform root was deletable.
pub async fn the_root_org_is_never_deletable<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "root-undeletable");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	for email in ["a@e.st", "b@e.st"] {
		let (account, _) = store.create_account(&new_account(email), &[]).await.unwrap();
		store.put_membership(root, account.id, Role::Member).await.unwrap();
		store.accept_membership(root, account.id, Timestamp::now()).await.unwrap();
	}
	assert!(!store.delete_org(root).await.unwrap(), "the root is not deletable");
	assert!(store.org_by_id(root).await.unwrap().is_some());
}

/// `delete_org` pre-checked `invoices` and `consents` only, so a `sellers`, `services` or
/// `payments` row, or a child org, made the delete raise an FK error the service read as a 500.
pub async fn a_non_cascading_reference_keeps_an_org_undeletable<H: Harness>()
where
	H::Store: AuthStore + CoreStore + RefStore,
{
	let h = fresh!(H, "retention-refs");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("refs@e.st"), &[]).await.unwrap();

	let parent = store
		.create_org(OrgKind::Shared, root, "Parent Kft.", owner.id, None)
		.await
		.unwrap();
	store
		.create_org(OrgKind::Shared, parent.id, "Child Kft.", owner.id, None)
		.await
		.unwrap();
	assert!(!store.delete_org(parent.id).await.unwrap(), "a child org keeps the parent");

	let with_service = store
		.create_org(OrgKind::Shared, root, "Svc Kft.", owner.id, None)
		.await
		.unwrap();
	h.exec(
		"INSERT INTO services (uid, org_id, code, name, unit_price, vat_code, created_at, updated_at)
		 VALUES ('svc_x', ?, 'C', 'Consulting', 100, 'STD27', 0, 0)",
		&[json!(with_service.id)],
	)
	.await;
	assert!(!store.delete_org(with_service.id).await.unwrap());

	let with_seller = store
		.create_org(OrgKind::Shared, root, "Seller Kft.", owner.id, None)
		.await
		.unwrap();
	h.exec(
		"INSERT INTO sellers (id, uid, org_id, nav_base_url, created_at)
		 VALUES (50, 'sel_x', ?, '', 0)",
		&[json!(with_seller.id)],
	)
	.await;
	assert!(!store.delete_org(with_seller.id).await.unwrap());

	// The one that used to be a constraint error rather than a refusal.
	let with_payment = store
		.create_org(OrgKind::Shared, root, "Pay Kft.", owner.id, None)
		.await
		.unwrap();
	h.exec(
		"INSERT INTO payments (uid, org_id, kind, amount, currency, created_at, updated_at)
		 VALUES ('pay_x', ?, 'MANUAL', 0, 'HUF', 0, 0)",
		&[json!(with_payment.id)],
	)
	.await;
	assert!(!store.delete_org(with_payment.id).await.unwrap());

	let with_sub = store
		.create_org(OrgKind::Shared, root, "Sub Kft.", owner.id, None)
		.await
		.unwrap();
	h.exec(
		"INSERT INTO services (id, uid, org_id, code, name, unit_price, vat_code, created_at, updated_at)
		 VALUES (70, 'svc_sub', ?, 'P', 'Plan', 100, 'STD27', 0, 0)",
		&[json!(with_service.id)],
	)
	.await;
	h.exec(
		"INSERT INTO offers (id, uid, seller_org_id, code, name, kind, service_id, created_at, updated_at)
		 VALUES (71, 'ofr_x', ?, 'P', 'Plan', 'ONE_TIME', 70, 0, 0)",
		&[json!(with_service.id)],
	)
	.await;
	h.exec(
		"INSERT INTO subscriptions (uid, org_id, offer_id, status, currency, price, period_start,
		   period_end, pay_method, created_at, updated_at)
		 VALUES ('sub_x', ?, 71, 'ACTIVE', 'HUF', 0, 0, 1, 'CARD', 0, 0)",
		&[json!(with_sub.id)],
	)
	.await;
	assert!(!store.delete_org(with_sub.id).await.unwrap(), "a subscription keeps the org");

	// And the guard is per table, not a blanket refusal: an org holding none of them goes.
	let empty = store
		.create_org(OrgKind::Shared, root, "Empty Kft.", owner.id, None)
		.await
		.unwrap();
	assert!(store.delete_org(empty.id).await.unwrap());
}

/// `refs.org_id` does not cascade, yet an org whose invites minted `org_invite` refs stays deletable.
pub async fn an_org_that_sent_an_invite_is_deletable<H: Harness>()
where
	H::Store: AuthStore + CoreStore + RefStore,
{
	let h = fresh!(H, "invite-deletable");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("inv@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(OrgKind::Shared, root, "Invite Kft.", owner.id, None)
		.await
		.unwrap();
	store
		.ref_insert(&NewRef {
			uid: mintworks_core::ids::RefId::generate(),
			code: "inv-code".to_owned(),
			ref_type: "org_invite".to_owned(),
			org_id: org.id,
			created_by: Some(owner.id),
			target: None,
			email: Some("guest@e.st".to_owned()),
			params: json!({}),
			uses_left: Some(1),
			expires_at: None,
		})
		.await
		.unwrap();
	assert!(store.delete_org(org.id).await.unwrap());
	assert!(store.refs_of_org(org.id, None).await.unwrap().is_empty());
}

/// `settings.org_id` and `secrets.org_id` carry no FK, so nothing cascades them.
pub async fn deleting_an_org_takes_its_settings_and_secrets<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "org-delete-settings");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("cfg@e.st"), &[]).await.unwrap();
	let org = store
		.create_org(OrgKind::Shared, root, "Cfg Kft.", owner.id, None)
		.await
		.unwrap();
	store.setting_set(org.id, 0, "app.x", "1", None).await.unwrap();
	store.setting_set(org.id, owner.id, "app.y", "2", None).await.unwrap();
	store.secret_set(org.id, "app.key", &[0; 12], b"ct", None).await.unwrap();

	assert!(store.delete_org(org.id).await.unwrap());
	for table in ["settings", "secrets"] {
		let sql = format!("SELECT count(*) FROM {table} WHERE org_id = ?");
		assert_eq!(h.scalar_i64(&sql, &[json!(org.id)]).await, 0, "{table}");
	}
}

/// Every ancestor walk (`org_role`, `org_membership_role`, the API key's `member`, and the
/// `my_orgs`/`member_uids` liveness check) needs `ROOT` reached through `ACTIVE` orgs, so a
/// suspended root would darken every org at once — including the operator authority that is
/// the only way back.
pub async fn the_root_org_cannot_be_suspended<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "root-unsuspendable");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("suspend@e.st"), &[]).await.unwrap();
	let shared = store.create_org(OrgKind::Shared, root, "Kft.", owner.id, None).await.unwrap();

	let err = store
		.update_org(root, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap_err();
	assert_eq!(err.parts().1, "E-CORE-CONFLICT", "{err:?}");
	assert_eq!(store.org_by_id(root).await.unwrap().unwrap().status, OrgStatus::Active);

	store
		.update_org(shared.id, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap();
	assert_eq!(store.org_by_id(shared.id).await.unwrap().unwrap().status, OrgStatus::Suspended);
}

/// A suspended org darkens its whole subtree: no role on a child for a member of the child or
/// of an ancestor, no live key, nothing listed. A parentless non-root org never reaches `ROOT`.
pub async fn a_suspended_org_darkens_its_subtree<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "subtree-dark");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("dark-boss@e.st"), &[]).await.unwrap();
	let (staff, _) = store.create_account(&new_account("dark-staff@e.st"), &[]).await.unwrap();
	let (kid, _) = store.create_account(&new_account("dark-kid@e.st"), &[]).await.unwrap();
	store.set_account_status(kid.id, AccountStatus::Active).await.unwrap();
	let parent = store.create_org(OrgKind::Shared, root, "Anya", boss.id, None).await.unwrap();
	let child = store
		.create_org(OrgKind::Shared, parent.id, "Lanya", boss.id, None)
		.await
		.unwrap();
	grant(&h, parent.id, staff.id, "ADMIN").await;
	grant(&h, child.id, kid.id, "MEMBER").await;
	store
		.create_api_key(
			&NewApiKey {
				org_id: child.id,
				account_id: kid.id,
				name: "CI".to_owned(),
				prefix: "dddddddd".to_owned(),
				key_hash: "sha256-hex".to_owned(),
				scopes: "[\"invoice:read\"]".to_owned(),
				expires_at: None,
			},
			i64::MAX,
		)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(store.org_role(staff.id, child.id).await.unwrap(), Some(Role::Admin));
	assert!(store.api_key_by_prefix("dddddddd").await.unwrap().unwrap().member);

	store
		.update_org(parent.id, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap();
	for who in [staff.id, kid.id] {
		assert_eq!(store.org_role(who, child.id).await.unwrap(), None, "{who}");
		assert_eq!(store.org_membership_role(who, child.uid.as_str()).await.unwrap(), None);
		let facts = store.my_orgs(who, 1000).await.unwrap();
		assert!(facts.iter().all(|f| f.uid != child.uid && f.uid != parent.uid), "{who}");
	}
	let reached = store.member_uids(staff.id, None, None, 100).await.unwrap();
	assert_eq!(reached, vec![staff.uid.clone()], "only staff's own personal org is left");
	let key = store.api_key_by_prefix("dddddddd").await.unwrap().unwrap();
	assert!(!key.member, "a key below a suspended org is dark");
	assert_eq!(key.org_status.as_str(), "ACTIVE", "and still answers through its own org");

	h.exec(
		"INSERT INTO orgs (uid, parent_id, kind, name, created_at)
			VALUES ('org_orphan', NULL, 'SHARED', 'Orphan Kft.', 0)",
		&[],
	)
	.await;
	let orphan = h.scalar_i64("SELECT id FROM orgs WHERE uid = 'org_orphan'", &[]).await;
	grant(&h, orphan, kid.id, "OWNER").await;
	assert_eq!(store.org_role(kid.id, orphan).await.unwrap(), None, "parentless is not ROOT");
}

/// A membership with `inherits = false` keeps its rank on its own org; `true` passes it down.
/// `join_membership`'s `None` keeps the stored flag.
pub async fn a_non_inheriting_membership_stays_on_its_own_org<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "inherits");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("inh-boss@e.st"), &[]).await.unwrap();
	let (teacher, _) = store.create_account(&new_account("inh-teacher@e.st"), &[]).await.unwrap();
	let parent = store.create_org(OrgKind::Shared, root, "School", boss.id, None).await.unwrap();
	let child = store
		.create_org(OrgKind::Shared, parent.id, "Class", boss.id, None)
		.await
		.unwrap();
	let (pupil, _) = store.create_account(&new_account("inh-pupil@e.st"), &[]).await.unwrap();
	grant(&h, parent.id, teacher.id, "MEMBER").await;
	grant(&h, child.id, pupil.id, "MEMBER").await;

	assert!(
		store
			.set_app_role(parent.id, teacher.id, Some("teacher"), Role::Admin, false)
			.await
			.unwrap()
	);
	assert_eq!(store.org_role(teacher.id, parent.id).await.unwrap(), Some(Role::Admin));
	assert_eq!(store.org_role(teacher.id, child.id).await.unwrap(), None);
	assert_eq!(store.org_membership_role(teacher.id, child.uid.as_str()).await.unwrap(), None);
	let facts = store.my_orgs(teacher.id, 1000).await.unwrap();
	assert!(facts.iter().all(|f| f.uid != child.uid), "the switcher agrees with org_role");
	let reached = store.member_uids(teacher.id, None, None, 100).await.unwrap();
	assert!(!reached.contains(&pupil.uid), "member_uids stops at the parent too");

	let at = Timestamp::now();
	assert!(
		store
			.join_membership(parent.id, teacher.id, Role::Admin, None, None, at)
			.await
			.unwrap()
	);
	assert_eq!(store.org_role(teacher.id, child.id).await.unwrap(), None, "None keeps the flag");

	assert!(
		store
			.join_membership(parent.id, teacher.id, Role::Admin, Some(None), Some(true), at)
			.await
			.unwrap()
	);
	assert_eq!(store.org_role(teacher.id, child.id).await.unwrap(), Some(Role::Admin));
	assert!(
		store
			.my_orgs(teacher.id, 1000)
			.await
			.unwrap()
			.iter()
			.any(|f| f.uid == child.uid)
	);
	let reached = store.member_uids(teacher.id, None, None, 100).await.unwrap();
	assert!(reached.contains(&pupil.uid));
}

/// `org_reach_role` is the role a grant on the org may pass down: inheriting rows only, the
/// org's own included, on a live walk.
pub async fn org_reach_role_counts_only_inheriting_rows<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "reach-role");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("rr-boss@e.st"), &[]).await.unwrap();
	let (tutor, _) = store.create_account(&new_account("rr-tutor@e.st"), &[]).await.unwrap();
	let (dean, _) = store.create_account(&new_account("rr-dean@e.st"), &[]).await.unwrap();
	let top = store.create_org(OrgKind::Shared, root, "Top", boss.id, None).await.unwrap();
	let school = store
		.create_org(OrgKind::Shared, top.id, "School", boss.id, None)
		.await
		.unwrap();
	grant(&h, school.id, tutor.id, "MEMBER").await;
	assert!(
		store
			.set_app_role(school.id, tutor.id, Some("tutor"), Role::Admin, false)
			.await
			.unwrap()
	);
	grant(&h, top.id, dean.id, "ADMIN").await;

	assert_eq!(store.org_role(tutor.id, school.id).await.unwrap(), Some(Role::Admin));
	assert_eq!(store.org_reach_role(tutor.id, school.id).await.unwrap(), None);
	assert_eq!(store.org_reach_role(dean.id, school.id).await.unwrap(), Some(Role::Admin));
	h.exec("UPDATE orgs SET status = 'SUSPENDED' WHERE id = ?", &[json!(top.id)])
		.await;
	assert_eq!(store.org_reach_role(dean.id, school.id).await.unwrap(), None);
}

/// `my_orgs` (multi-start `live_orgs`) and `org_role` (anchored `reach`) are two
/// spellings of one rule: an org is listed exactly when it has a role.
pub async fn my_orgs_agrees_with_org_role<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "my-orgs-agree");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("ag-boss@e.st"), &[]).await.unwrap();
	let (tutor, _) = store.create_account(&new_account("ag-tutor@e.st"), &[]).await.unwrap();
	let (head, _) = store.create_account(&new_account("ag-head@e.st"), &[]).await.unwrap();
	let p = store.create_org(OrgKind::Shared, root, "P", boss.id, None).await.unwrap();
	let c = store.create_org(OrgKind::Shared, p.id, "C", boss.id, None).await.unwrap();
	h.exec(
		"INSERT INTO orgs (uid, parent_id, kind, name, created_at)
			VALUES ('org_agree_x', NULL, 'SHARED', 'X', 0)",
		&[],
	)
	.await;
	let x = h.scalar_i64("SELECT id FROM orgs WHERE uid = 'org_agree_x'", &[]).await;
	grant(&h, p.id, tutor.id, "MEMBER").await;
	assert!(
		store
			.set_app_role(p.id, tutor.id, Some("tutor"), Role::Admin, false)
			.await
			.unwrap()
	);
	grant(&h, p.id, head.id, "ADMIN").await;
	grant(&h, x, head.id, "OWNER").await;

	let accounts = [boss.id, tutor.id, head.id];
	let orgs = [(p.id, p.uid.clone()), (c.id, c.uid.clone())];
	agree(store, "live", &accounts, &orgs).await;
	assert_eq!(store.org_role(tutor.id, c.id).await.unwrap(), None, "non-inheriting stops at P");
	assert_eq!(store.org_role(head.id, c.id).await.unwrap(), Some(Role::Admin));
	assert_eq!(store.org_role(head.id, x).await.unwrap(), None, "parentless is not ROOT");

	h.exec("UPDATE orgs SET status = 'SUSPENDED' WHERE id = ?", &[json!(p.id)])
		.await;
	agree(store, "suspended", &accounts, &orgs).await;
	assert_eq!(store.org_role(head.id, c.id).await.unwrap(), None);
}

/// `org_depth` counts parent steps whatever the status; a parentless or unknown org is `0`.
pub async fn org_depth_counts_parent_steps<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "org-depth");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("od-boss@e.st"), &[]).await.unwrap();
	let p = store.create_org(OrgKind::Shared, root, "P", boss.id, None).await.unwrap();
	let c = store.create_org(OrgKind::Shared, p.id, "C", boss.id, None).await.unwrap();
	h.exec("UPDATE orgs SET status = 'SUSPENDED' WHERE id = ?", &[json!(p.id)])
		.await;
	assert_eq!(store.org_depth(root).await.unwrap(), 0);
	assert_eq!(store.org_depth(c.id).await.unwrap(), 2);
	assert_eq!(store.org_depth(i64::MAX).await.unwrap(), 0);
}

/// For each account: `my_orgs` lists each of `orgs` exactly when `org_role` is `Some`, and never
/// the parentless `org_agree_x`.
async fn agree<S: AuthStore + CoreStore>(
	store: &S,
	label: &str,
	accounts: &[i64],
	orgs: &[(i64, mintworks_core::ids::OrgId)],
) {
	for &acc in accounts {
		let listed = store.my_orgs(acc, 1000).await.unwrap();
		for (id, uid) in orgs {
			let role = store.org_role(acc, *id).await.unwrap();
			let shown = listed.iter().any(|f| &f.uid == uid);
			assert_eq!(shown, role.is_some(), "{label}: account {acc} on {uid}");
		}
		assert!(listed.iter().all(|f| f.uid.as_str() != "org_agree_x"), "{label}");
	}
}

/// `is_root_admin` reads the same row `org_role` does: a root ADMIN is an operator whatever its
/// `inherits` (the service never writes `false` on root, `Auth::grant_inherits`).
pub async fn is_root_admin_agrees_with_org_role_on_root<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "root-admin-inherits");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (op, _) = store.create_account(&new_account("ri-op@e.st"), &[]).await.unwrap();
	grant(&h, root, op.id, "MEMBER").await;
	assert!(!store.account_by_id(op.id).await.unwrap().unwrap().is_root_admin);
	for inherits in [false, true] {
		assert!(store.set_app_role(root, op.id, None, Role::Admin, inherits).await.unwrap());
		assert_eq!(store.org_role(op.id, root).await.unwrap(), Some(Role::Admin));
		assert!(store.account_by_id(op.id).await.unwrap().unwrap().is_root_admin, "{inherits}");
		let tok = store.account_for_token(op.uid.as_str()).await.unwrap().unwrap();
		assert!(tok.is_root_admin, "{inherits}");
	}
}

/// The new owner's row drops a non-inheriting label: OWNER rows cannot be relabelled later, so a
/// stuck `inherits = false` would keep the owner out of its own org's children for good.
pub async fn ownership_transfer_makes_the_new_owner_inherit<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "transfer-inherits");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (boss, _) = store.create_account(&new_account("ti-boss@e.st"), &[]).await.unwrap();
	let (heir, _) = store.create_account(&new_account("ti-heir@e.st"), &[]).await.unwrap();
	let parent = store
		.create_org_as(OrgKind::Shared, root, "School", boss.id, None, Some("principal"))
		.await
		.unwrap();
	let child = store
		.create_org(OrgKind::Shared, parent.id, "Class", boss.id, None)
		.await
		.unwrap();
	grant(&h, parent.id, heir.id, "MEMBER").await;
	assert!(
		store
			.set_app_role(parent.id, heir.id, Some("teacher"), Role::Admin, false)
			.await
			.unwrap()
	);
	assert_eq!(store.org_role(heir.id, child.id).await.unwrap(), None);

	assert!(store.transfer_org_ownership(parent.id, boss.id, heir.id).await.unwrap());
	assert_eq!(store.org_role(heir.id, child.id).await.unwrap(), Some(Role::Owner));
	let labelled = "SELECT COUNT(*) FROM memberships WHERE org_id = ? AND app_role IS NOT NULL";
	assert_eq!(h.scalar_i64(labelled, &[json!(parent.id)]).await, 0, "the old owner's label goes");
}

/// `idx_org_root` makes `kind = 'ROOT'` single-row; `parent_id IS NULL` is not constrained by
/// anything, so a read keyed on it can land on an unrelated parentless org.
pub async fn the_root_is_found_by_kind_not_by_being_parentless<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "root-by-kind");
	let store = h.store();
	h.exec(
		"INSERT INTO orgs (uid, parent_id, kind, name, created_at)
			VALUES ('org_shadow', NULL, 'SHARED', 'Shadow Kft.', 0)",
		&[],
	)
	.await;
	let shadow = h.scalar_i64("SELECT id FROM orgs WHERE uid = 'org_shadow'", &[]).await;
	let seeded = h.scalar_i64("SELECT id FROM orgs WHERE kind = 'ROOT'", &[]).await;
	let root = store.root_org_id().await.unwrap();
	assert_eq!(root, seeded);
	assert_ne!(root, shadow);
	assert_eq!(store.root_org_id().await.unwrap(), root);
}

/// A key minted on an org its holder reaches only through an ancestor. `Auth::create_api_key`
/// authorizes with `org_role`, an ancestor walk, so the mint succeeds — and the per-request
/// `member` flag was a direct-membership `EXISTS`, so the key was dead on arrival.
pub async fn a_key_on_a_child_org_is_live_through_an_ancestor_membership<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "machine-key-ancestor");
	let store = h.store();

	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("anc-owner@e.st"), &[]).await.unwrap();
	let (member, _) = store.create_account(&new_account("anc-member@e.st"), &[]).await.unwrap();
	store.set_account_status(member.id, AccountStatus::Active).await.unwrap();

	// The membership lives on the parent; the key lives on the child.
	let parent = store
		.create_org(OrgKind::Shared, root, "Parent Kft.", owner.id, None)
		.await
		.unwrap();
	store.put_membership(parent.id, member.id, Role::Member).await.unwrap();
	store.accept_membership(parent.id, member.id, Timestamp(1)).await.unwrap();
	let child = store
		.create_org(OrgKind::Shared, parent.id, "Unit", owner.id, None)
		.await
		.unwrap();

	let key = store
		.create_api_key(
			&NewApiKey {
				org_id: child.id,
				account_id: member.id,
				name: "CI".to_owned(),
				prefix: "eeeeeeee".to_owned(),
				key_hash: "sha256-hex".to_owned(),
				scopes: "[\"invoice:read\"]".to_owned(),
				expires_at: None,
			},
			i64::MAX,
		)
		.await
		.unwrap()
		.unwrap();
	assert!(key.member, "an accepted membership on an ancestor is what makes the key live");
	// The two agree: the mint authorized on this walk, and `member` now reads the same one.
	assert_eq!(store.org_role(member.id, child.id).await.unwrap(), Some(Role::Member));

	// The membership is the parent's, so suspending the parent has to kill the key even though
	// the key's own org is still ACTIVE — the same walk `org_role` does for a browser session.
	store
		.update_org(parent.id, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap();
	let key = store.api_key_by_prefix("eeeeeeee").await.unwrap().unwrap();
	assert!(!key.member, "a suspended ancestor still carried the membership");
	assert_eq!(key.org_status.as_str(), "ACTIVE", "the child org itself is untouched");
	assert_eq!(store.org_role(member.id, child.id).await.unwrap(), None, "and the session agrees");
	store
		.update_org(parent.id, None, Patch::Undefined, Some(OrgStatus::Active))
		.await
		.unwrap();

	// And the key dies when the ancestor membership goes.
	assert!(store.remove_membership(parent.id, member.id).await.unwrap());
	assert!(!store.api_key_by_prefix("eeeeeeee").await.unwrap().unwrap().member);
}

/// The passkey store round trip: enrol, look up by credential id (the usernameless-login path),
/// list per account, rename, touch, delete — and the duplicate-`credential_id` refusal, which is
/// what stops one authenticator's key from resolving to two accounts.
pub async fn a_webauthn_credential_round_trips_and_a_duplicate_id_conflicts<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "webauthn-round-trip");
	let store = h.store();
	let (alice, _) = store.create_account(&new_account("alice@e.st"), &[]).await.unwrap();
	let (bob, _) = store.create_account(&new_account("bob@e.st"), &[]).await.unwrap();

	let new = |account_id: i64, credential_id: &str, credential: &str| NewWebauthnCredential {
		account_id,
		credential_id: credential_id.to_owned(),
		credential: credential.to_owned(),
		name: "This device".to_owned(),
		created_at: Timestamp(10),
	};
	let put = store
		.put_webauthn_credential(&new(alice.id, "cred-alice", "{\"counter\":0}"), i64::MAX)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(put.account_id, alice.id);
	assert_eq!(put.name, "This device");
	assert_eq!(put.last_used_at, None);

	let by_id = store.webauthn_by_credential_id("cred-alice").await.unwrap().unwrap();
	assert_eq!(by_id.credential_id, "cred-alice");
	assert_eq!(store.webauthn_for_account(alice.id).await.unwrap().len(), 1);
	assert!(store.webauthn_for_account(bob.id).await.unwrap().is_empty());

	// Only the owner may rename.
	assert!(!store.rename_webauthn(bob.id, "cred-alice", "stolen").await.unwrap());
	assert!(store.rename_webauthn(alice.id, "cred-alice", "YubiKey").await.unwrap());
	assert_eq!(
		store.webauthn_by_credential_id("cred-alice").await.unwrap().unwrap().name,
		"YubiKey"
	);

	// One statement writes the counter and the timestamp, which describe the same assertion.
	store
		.touch_webauthn("cred-alice", "{\"counter\":1}", Timestamp(20))
		.await
		.unwrap();
	let touched = store.webauthn_by_credential_id("cred-alice").await.unwrap().unwrap();
	assert_eq!(touched.credential, "{\"counter\":1}");
	assert_eq!(touched.last_used_at, Some(Timestamp(20)));

	// A second account cannot register the same credential id.
	let dup = store
		.put_webauthn_credential(&new(bob.id, "cred-alice", "{}"), i64::MAX)
		.await
		.unwrap_err();
	assert_eq!(dup.parts().1, "E-CORE-CONFLICT");

	// Only the owner may delete, and deleting twice is false the second time.
	assert!(!store.delete_webauthn(bob.id, "cred-alice").await.unwrap());
	assert!(store.delete_webauthn(alice.id, "cred-alice").await.unwrap());
	assert!(!store.delete_webauthn(alice.id, "cred-alice").await.unwrap());
	assert!(store.webauthn_by_credential_id("cred-alice").await.unwrap().is_none());
}

/// The count and the insert share one statement, like the API-key cap: checked at the challenge
/// alone, two concurrent `register/challenge` calls both pass and the account overshoots it.
pub async fn put_webauthn_credential_refuses_past_the_cap<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "webauthn-cap");
	let store = h.store();
	let (alice, _) = store.create_account(&new_account("cap@e.st"), &[]).await.unwrap();
	let new = |credential_id: &str| NewWebauthnCredential {
		account_id: alice.id,
		credential_id: credential_id.to_owned(),
		credential: "{}".to_owned(),
		name: "This device".to_owned(),
		created_at: Timestamp(10),
	};
	assert!(store.put_webauthn_credential(&new("cred-one"), 1).await.unwrap().is_some());
	assert!(store.put_webauthn_credential(&new("cred-two"), 1).await.unwrap().is_none());
}

/// The OAuth identity round trip: link, look up by `(provider, subject)`, list, touch, delete —
/// and the refusal of a second link of the same identity, which is what stops one external
/// login from resolving to two accounts.
pub async fn an_oauth_identity_round_trips_and_a_second_link_is_refused<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "oauth-round-trip");
	let store = h.store();
	let (alice, _) = store.create_account(&new_account("alice@e.st"), &[]).await.unwrap();
	let (bob, _) = store.create_account(&new_account("bob@e.st"), &[]).await.unwrap();

	let new = |account_id: i64, provider: &str, subject: &str| NewOauthIdentity {
		account_id,
		provider: provider.to_owned(),
		subject: subject.to_owned(),
		email: Some("alice@e.st".to_owned()),
		email_verified: true,
		created_at: Timestamp(10),
	};
	let linked = store.oauth_identity_insert(&new(alice.id, "acme", "42")).await.unwrap();
	assert!(linked.uid.as_str().starts_with("oid_"));
	assert_eq!(linked.account_id, alice.id);
	assert_eq!(linked.email.as_deref(), Some("alice@e.st"));
	assert!(linked.email_verified);
	assert_eq!(linked.last_login_at, None);

	let found = store.oauth_identity_by_subject("acme", "42").await.unwrap().unwrap();
	assert_eq!(found.uid, linked.uid);
	// The same subject at another provider is another identity.
	assert!(store.oauth_identity_by_subject("other", "42").await.unwrap().is_none());

	// Already linked — to another account or to the same one.
	for account_id in [bob.id, alice.id] {
		let err = store.oauth_identity_insert(&new(account_id, "acme", "42")).await.unwrap_err();
		assert_eq!(err.parts().1, "E-AUTH-OAUTH-LINKED");
	}
	let unverified =
		NewOauthIdentity { email: None, email_verified: false, ..new(alice.id, "other", "42") };
	let second = store.oauth_identity_insert(&unverified).await.unwrap();
	assert_eq!(second.email, None);
	assert!(!second.email_verified);
	let listed = store.oauth_identities(alice.id).await.unwrap();
	assert_eq!(listed.len(), 2);
	assert_eq!(listed[0].uid, linked.uid);
	assert!(store.oauth_identities(bob.id).await.unwrap().is_empty());

	store.oauth_identity_touch(linked.id, Timestamp(20)).await.unwrap();
	assert_eq!(
		store
			.oauth_identity_by_subject("acme", "42")
			.await
			.unwrap()
			.unwrap()
			.last_login_at,
		Some(Timestamp(20))
	);

	// Only the owner may delete, and deleting twice is false the second time.
	assert!(!store.oauth_identity_delete(bob.id, &linked.uid).await.unwrap());
	assert!(store.oauth_identity_delete(alice.id, &linked.uid).await.unwrap());
	assert!(!store.oauth_identity_delete(alice.id, &linked.uid).await.unwrap());
	assert!(store.oauth_identity_by_subject("acme", "42").await.unwrap().is_none());
	// Unlinked, the identity is free to link again.
	store.oauth_identity_insert(&new(bob.id, "acme", "42")).await.unwrap();

	// An account whose only sign-in method is one identity keeps it.
	let carol = NewAccount { pwd_hash: None, ..new_account("carol@e.st") };
	let (carol, _) = store.create_account(&carol, &[]).await.unwrap();
	let only = store.oauth_identity_insert(&new(carol.id, "acme", "77")).await.unwrap();
	assert!(!store.oauth_identity_delete(carol.id, &only.uid).await.unwrap());
	assert!(store.oauth_identity_by_subject("acme", "77").await.unwrap().is_some());
}

/// "Live" is unrevoked *and* unexpired, as the setting's own text says: counting expired rows
/// refused a mint with "at most 20 live API keys per org" for keys that lapsed years ago.
pub async fn an_expired_api_key_does_not_count_against_the_live_cap<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "api-key-live-cap");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, _) = store.create_account(&new_account("caplive@e.st"), &[]).await.unwrap();
	let org = store.create_org(OrgKind::Shared, root, "Kft.", owner.id, None).await.unwrap();

	let key = |prefix: &str| NewApiKey {
		org_id: org.id,
		account_id: owner.id,
		name: "CI".to_owned(),
		prefix: prefix.to_owned(),
		key_hash: "sha256-hex".to_owned(),
		scopes: "[]".to_owned(),
		expires_at: None,
	};
	assert!(store.create_api_key(&key("aaaaaaaa"), 1).await.unwrap().is_some());
	assert!(
		store.create_api_key(&key("bbbbbbbb"), 1).await.unwrap().is_none(),
		"a second live key must hit the cap"
	);

	// Expired, not revoked: no longer live, so it frees the slot.
	h.exec(
		"UPDATE api_keys SET expires_at = ? WHERE prefix = ?",
		&[json!(Timestamp::now().0 - 1), json!("aaaaaaaa")],
	)
	.await;
	assert!(
		store.create_api_key(&key("cccccccc"), 1).await.unwrap().is_some(),
		"an expired key was counted as live"
	);
}

pub async fn accounts_by_uid_returns_the_known_and_drops_the_unknown<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "accounts-by-uid");
	let store = h.store();

	let (a, _) = store.create_account(&new_account("a@e.st"), &[]).await.unwrap();
	let (b, _) = store.create_account(&new_account("b@e.st"), &[]).await.unwrap();
	let ghost = AccountId::generate();

	let mut got: Vec<String> = store
		.accounts_by_uid(&[a.uid.clone(), ghost, b.uid.clone()])
		.await
		.unwrap()
		.into_iter()
		.map(|x| x.email)
		.collect();
	got.sort();
	assert_eq!(got, ["a@e.st", "b@e.st"]);
	assert!(store.accounts_by_uid(&[]).await.unwrap().is_empty());
}

pub async fn a_handle_is_unique_in_any_case_and_clears_to_free<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "handle-unique");
	let store = h.store();

	let (a, _) = store.create_account(&new_account("a@e.st"), &[]).await.unwrap();
	let (b, _) = store.create_account(&new_account("b@e.st"), &[]).await.unwrap();
	assert_eq!(a.handle, None);
	store.set_handle(a.id, Some("alice")).await.unwrap();
	let err = store.set_handle(b.id, Some("ALICE")).await.unwrap_err();
	assert_eq!(err.parts().1, "E-AUTH-HANDLE-TAKEN");
	assert_eq!(store.account_by_id(a.id).await.unwrap().unwrap().handle.as_deref(), Some("alice"));

	// Clearing frees it, and two accounts may both have none.
	store.set_handle(a.id, None).await.unwrap();
	store.set_handle(b.id, Some("alice")).await.unwrap();
	assert_eq!(store.account_by_id(a.id).await.unwrap().unwrap().handle, None);
}

pub async fn set_profile_overwrites_only_the_given_columns<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "set-profile");
	let store = h.store();

	let (a, _) = store.create_account(&new_account("a@e.st"), &[]).await.unwrap();
	store.set_profile(a.id, Some("New"), None).await.unwrap();
	let got = store.account_by_id(a.id).await.unwrap().unwrap();
	assert_eq!((got.name.as_deref(), got.locale.as_str()), (Some("New"), "hu"));
	store.set_profile(a.id, None, Some("en")).await.unwrap();
	let got = store.account_by_id(a.id).await.unwrap().unwrap();
	assert_eq!((got.name.as_deref(), got.locale.as_str()), (Some("New"), "en"));
}

pub async fn an_org_is_found_by_its_slug_in_any_case<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "org-by-slug");
	let store = h.store();

	let (owner, _) = store.create_account(&new_account("o@e.st"), &[]).await.unwrap();
	let root = store.root_org_id().await.unwrap();
	let org = store.create_org(OrgKind::Shared, root, "Iskola", owner.id, None).await.unwrap();
	assert!(store.org_by_slug("iskola").await.unwrap().is_none());
	store.set_org_slug(org.id, Some("iskola")).await.unwrap();
	assert_eq!(store.org_by_slug("iskola").await.unwrap().unwrap().uid, org.uid);
	assert_eq!(store.org_by_slug("ISKOLA").await.unwrap().unwrap().uid, org.uid);
	assert!(store.org_by_slug("nincs").await.unwrap().is_none());
}

pub async fn handles_returns_only_accounts_with_one<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "handles");
	let store = h.store();

	let (a, _) = store.create_account(&new_account("a@e.st"), &[]).await.unwrap();
	let (b, _) = store.create_account(&new_account("b@e.st"), &[]).await.unwrap();
	store.set_handle(a.id, Some("alice")).await.unwrap();

	let got = store
		.handles(&[a.uid.clone(), b.uid.clone(), AccountId::generate()])
		.await
		.unwrap();
	assert_eq!(got, [(a.uid.clone(), "alice".to_owned())]);
	assert!(store.handles(&[]).await.unwrap().is_empty());
}

/// The root org and a suspended one are not among the orgs `sys::orgs` hands out; a personal
/// org is.
pub async fn active_org_uids_skips_root_and_suspended<H: Harness>()
where
	H::Store: AuthStore + CoreStore,
{
	let h = fresh!(H, "active-org-uids");
	let store = h.store();
	let root = store.root_org_id().await.unwrap();
	let (owner, personal) = store.create_account(&new_account("t@e.st"), &[]).await.unwrap();
	let active = store.create_org(OrgKind::Shared, root, "Kft.", owner.id, None).await.unwrap();
	let gone = store.create_org(OrgKind::Shared, root, "Bt.", owner.id, None).await.unwrap();
	store
		.update_org(gone.id, None, Patch::Undefined, Some(OrgStatus::Suspended))
		.await
		.unwrap();

	assert_eq!(store.active_org_uids().await.unwrap(), [personal.uid, active.uid]);
}

// vim: ts=4
