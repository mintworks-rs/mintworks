// SPDX-License-Identifier: MPL-2.0
//! Upgrades for databases already carrying an earlier [`crate::schema`]. One `if from < N` block
//! per version, each an ordinary async fn body — it may probe with `PRAGMA table_info`, branch
//! and backfill, which the `.sql` files this replaced could not.
//!
//! Adding a change is three edits, all of them required:
//!   1. change the DDL in `schema.rs`'s `create` to the new shape
//!   2. add `if from < N { … }` here
//!   3. bump [`crate::schema::VERSION`] to N
//!
//! Never edit `schema.rs` for a change a shipped database has already seen — a fresh install
//! would then get a shape no upgraded database ever reaches, and nothing detects it.
//!
//! A block below [`crate::schema::OLDEST_UPGRADABLE`] is deleted when that floor moves: no live
//! database carries the version, so the block can only ratchet a shape nothing reaches. What it
//! did survives in git, and nowhere else.
//!
//! The runner stamps `schema_version` once, after `upgrade` returns, so no block sets a version.

use sqlx::SqliteConnection;

use mintworks_core::error::ClResult;

use crate::util::DbExt;

pub(crate) async fn upgrade(conn: &mut SqliteConnection, from: i64) -> ClResult<()> {
	// The settlement period of a periodic invoice (Áfa tv. 58. §); NULL on every existing row.
	if from < 14 {
		sqlx::raw_sql(
			"ALTER TABLE invoices ADD COLUMN period_start TEXT;
			 ALTER TABLE invoices ADD COLUMN period_end TEXT;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// Org-scoped secrets: every existing row is a global one, so it lands at org 0.
	if from < 15 {
		sqlx::raw_sql(
			"CREATE TABLE secrets_new (
				org_id		INTEGER NOT NULL DEFAULT 0,
				key		TEXT NOT NULL,
				nonce		BLOB NOT NULL,
				ciphertext	BLOB NOT NULL,
				updated_at	INTEGER NOT NULL,
				updated_by	INTEGER,
				PRIMARY KEY (org_id, key)
			 ) WITHOUT ROWID;
			 INSERT INTO secrets_new SELECT 0, key, nonce, ciphertext, updated_at, updated_by
				FROM secrets;
			 DROP TABLE secrets;
			 ALTER TABLE secrets_new RENAME TO secrets;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// A read-only company: NULL on every existing seller.
	if from < 16 {
		sqlx::raw_sql("ALTER TABLE sellers ADD COLUMN closed_at INTEGER;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	// Payment terms: NULL means "inherit", so every existing row keeps its behaviour. HUF gets
	// the 5 Ft cash rounding (2008. évi III. tv.) the fresh seed carries.
	if from < 17 {
		sqlx::raw_sql(
			"ALTER TABLE sellers ADD COLUMN payment_days INTEGER
				CHECK (payment_days BETWEEN 0 AND 36500);
			 ALTER TABLE billing_parties ADD COLUMN payment_days INTEGER
				CHECK (payment_days BETWEEN 0 AND 36500);
			 ALTER TABLE billing_parties ADD COLUMN payment_method TEXT
				CHECK (payment_method IN ('TRANSFER','CASH'));
			 ALTER TABLE currencies ADD COLUMN cash_round_step INTEGER
				CHECK (cash_round_step > 0);
			 UPDATE currencies SET cash_round_step = 500 WHERE code = 'HUF';",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `vat_scheme = 'KATA'` split into `NORMAL` + `income_regime = 'KATA'`: the VAT engine only
	// ever acted on `ALANYI_MENTES`, so behaviour is unchanged. A rebuild, since SQLite cannot
	// alter a CHECK; `invoices.seller_ver` references the table by name, so it survives.
	if from < 18 {
		sqlx::raw_sql(
			"CREATE TABLE seller_versions_new (
				seller_ver		INTEGER NOT NULL PRIMARY KEY,
				seller_id		INTEGER NOT NULL REFERENCES sellers(id),
				status			TEXT NOT NULL DEFAULT 'DRAFT'
							CHECK (status IN ('DRAFT','CURRENT','ARCHIVED')),
				name			TEXT NOT NULL,
				country			TEXT NOT NULL DEFAULT 'HU',
				tax_number		TEXT NOT NULL,
				group_member_tax_no	TEXT,
				eu_vat_id		TEXT,
				postcode		TEXT NOT NULL,
				city			TEXT NOT NULL,
				street			TEXT NOT NULL,
				bank_account		TEXT,
				bank_name		TEXT,
				small_business		INTEGER NOT NULL DEFAULT 0 CHECK (small_business IN (0,1)),
				vat_scheme		TEXT NOT NULL DEFAULT 'NORMAL'
							CHECK (vat_scheme IN ('NORMAL','ALANYI_MENTES')),
				income_regime		TEXT NOT NULL DEFAULT 'NONE'
							CHECK (income_regime IN ('NONE','KATA','ATALANY')),
				expense_ratio_pct	INTEGER CHECK (expense_ratio_pct IS NULL
							OR expense_ratio_pct IN (40,45,50,80,90)),
				regime_since		TEXT,
				created_at		INTEGER NOT NULL,
				valid_from		INTEGER,
				superseded_at		INTEGER,
				CHECK ((status = 'DRAFT')    = (valid_from    IS NULL)),
				CHECK ((status = 'ARCHIVED') = (superseded_at IS NOT NULL))
			 );
			 INSERT INTO seller_versions_new SELECT seller_ver, seller_id, status, name, country,
				tax_number, group_member_tax_no, eu_vat_id, postcode, city, street, bank_account,
				bank_name, small_business,
				CASE vat_scheme WHEN 'KATA' THEN 'NORMAL' ELSE vat_scheme END,
				CASE vat_scheme WHEN 'KATA' THEN 'KATA' ELSE 'NONE' END,
				NULL, NULL, created_at, valid_from, superseded_at
				FROM seller_versions;
			 DROP TABLE seller_versions;
			 ALTER TABLE seller_versions_new RENAME TO seller_versions;
			 CREATE UNIQUE INDEX idx_seller_version_draft
				ON seller_versions(seller_id) WHERE status = 'DRAFT';
			 CREATE UNIQUE INDEX idx_seller_version_current
				ON seller_versions(seller_id) WHERE status = 'CURRENT';
			 CREATE INDEX idx_seller_version_history
				ON seller_versions(seller_id, valid_from DESC) WHERE status <> 'DRAFT';",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `mintworks-llm`'s ledger and budgets. New tables; the DDL spelled out, as for v13.
	if from < 19 {
		sqlx::raw_sql(
			"
			CREATE TABLE llm_usage (
				id		INTEGER NOT NULL PRIMARY KEY,
				at		INTEGER NOT NULL,
				run_uid		TEXT,
				account_id	INTEGER,			-- no FK: the ledger outlives the account
				org_id		INTEGER,			-- no FK: same reason
				subject		TEXT,				-- opaque budget key, e.g. 'project:prj_…'
				step		TEXT NOT NULL,
				kind		TEXT NOT NULL CHECK (kind IN ('llm','search','fetch')),
				provider	TEXT NOT NULL,
				model		TEXT NOT NULL,
				tokens_in	INTEGER NOT NULL,
				tokens_out	INTEGER NOT NULL,
				cost_micro_eur	INTEGER NOT NULL,
				retry		INTEGER NOT NULL CHECK (retry IN (0,1))
			);

			CREATE INDEX idx_llm_usage_at      ON llm_usage(at, cost_micro_eur);
			CREATE INDEX idx_llm_usage_subject ON llm_usage(subject, cost_micro_eur) WHERE subject IS NOT NULL;

			CREATE TABLE llm_budgets (
				subject			TEXT NOT NULL PRIMARY KEY,
				budget_micro_eur	INTEGER NOT NULL CHECK (budget_micro_eur >= 0),
				updated_at		INTEGER NOT NULL
			) WITHOUT ROWID;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `mintworks-agent`'s runs and run events. New tables; the DDL spelled out, as for v13.
	if from < 20 {
		sqlx::raw_sql(
			"
			CREATE TABLE agent_runs (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				thread_uid	TEXT NOT NULL,			-- agent_threads.uid, in the app DB
				org_id		INTEGER NOT NULL,		-- no FK: the run record outlives the org, as llm_usage does
				account_id	INTEGER,			-- no FK; NULL once the account is erased
				role		TEXT NOT NULL,
				spec		TEXT NOT NULL,			-- JSON
				status		TEXT NOT NULL CHECK (status IN
						('queued','running','done','error','cancelled','interrupted')),
				error		TEXT,
				created_at	INTEGER NOT NULL,
				started_at	INTEGER,
				finished_at	INTEGER
			);

			-- D2, one live run per thread: integrity, not performance.
			CREATE UNIQUE INDEX idx_agent_runs_live ON agent_runs(thread_uid) WHERE status IN ('queued','running');
			CREATE INDEX idx_agent_runs_account ON agent_runs(account_id) WHERE account_id IS NOT NULL;

			CREATE TABLE agent_run_events (
				run_id		INTEGER NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
				seq		INTEGER NOT NULL,
				kind		TEXT NOT NULL CHECK (kind IN
						('queued','delta','tool_call','tool_result','message','done','error')),
				payload		TEXT NOT NULL,
				at		INTEGER NOT NULL,
				PRIMARY KEY (run_id, seq)
			) WITHOUT ROWID;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `mintworks-search`'s sources and search cache. New tables; the DDL spelled out, as for v13.
	if from < 21 {
		sqlx::raw_sql(
			"
			CREATE TABLE sources (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				url		TEXT NOT NULL,
				title		TEXT NOT NULL,
				fetched_at	INTEGER NOT NULL,
				sha256		TEXT NOT NULL,			-- hex, of text
				text		TEXT NOT NULL
			);

			CREATE INDEX idx_sources_url ON sources(url, fetched_at);

			CREATE TABLE search_cache (
				provider	TEXT NOT NULL,
				query		TEXT NOT NULL,
				lang		TEXT NOT NULL,			-- '' when absent, so it takes part in the key
				market		TEXT NOT NULL,			-- same
				results		TEXT NOT NULL,			-- JSON
				fetched_at	INTEGER NOT NULL,
				PRIMARY KEY (provider, query, lang, market)
			) WITHOUT ROWID;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `mintworks-pdf`'s `RENDER_DOC` hands its document sha256 back through the job row.
	if from < 22 {
		sqlx::raw_sql("ALTER TABLE jobs ADD COLUMN result TEXT;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	// `mintworks-pdf`'s `documents`. A new table; the DDL spelled out, as for v13.
	if from < 23 {
		sqlx::raw_sql(
			"
			CREATE TABLE documents (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,			-- 'doc_<ULID>'
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				template	TEXT NOT NULL,
				job_key		TEXT NOT NULL,			-- the RENDER_DOC dedup_key
				sha256		TEXT,				-- NULL until rendered; also its location
				bytes		INTEGER,
				created_at	INTEGER NOT NULL
			);

			CREATE INDEX idx_documents_sha ON documents(sha256);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `orgs` gains AUTOINCREMENT: FK-less `agent_runs`/`llm_usage` rows outlive an org, and a
	// reused id would hand them to the next org. `agent_runs.heartbeat_at` is the run lease.
	if from < 24 {
		sqlx::raw_sql(
			"
			CREATE TABLE orgs_new (
				id			INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
				uid			TEXT NOT NULL UNIQUE,
				parent_id		INTEGER REFERENCES orgs(id),
				kind			TEXT NOT NULL CHECK (kind IN ('ROOT','PERSONAL','SHARED')),
				name			TEXT NOT NULL,
				owner_account_id	INTEGER REFERENCES accounts(id),
				billing_currency	TEXT REFERENCES currencies(code),
				status			TEXT NOT NULL DEFAULT 'ACTIVE'
							CHECK (status IN ('ACTIVE','SUSPENDED')),
				created_at		INTEGER NOT NULL
			);
			INSERT INTO orgs_new (id, uid, parent_id, kind, name, owner_account_id,
					billing_currency, status, created_at)
				SELECT id, uid, parent_id, kind, name, owner_account_id,
					billing_currency, status, created_at FROM orgs;
			DROP TABLE orgs;
			ALTER TABLE orgs_new RENAME TO orgs;
			CREATE UNIQUE INDEX idx_org_personal
				ON orgs(owner_account_id) WHERE kind = 'PERSONAL';
			CREATE UNIQUE INDEX idx_org_root   ON orgs(kind) WHERE kind = 'ROOT';
			CREATE INDEX        idx_org_parent ON orgs(parent_id);

			ALTER TABLE agent_runs ADD COLUMN heartbeat_at INTEGER;
			UPDATE agent_runs SET heartbeat_at = created_at;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// `mintworks_core::refs` and the optional org slug. New tables; the DDL spelled out, as for
	// v13.
	if from < 25 {
		sqlx::raw_sql(
			"ALTER TABLE orgs ADD COLUMN slug TEXT COLLATE NOCASE;
			CREATE UNIQUE INDEX idx_org_slug ON orgs(slug) WHERE slug IS NOT NULL;

			CREATE TABLE refs (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				code		TEXT NOT NULL UNIQUE COLLATE NOCASE,
				type		TEXT NOT NULL,
				org_id		INTEGER NOT NULL REFERENCES orgs(id),
				created_by	INTEGER,
				target		TEXT,
				email		TEXT,
				params		TEXT NOT NULL DEFAULT '{}',
				uses_left	INTEGER CHECK (uses_left >= 0),
				expires_at	INTEGER,
				status		TEXT NOT NULL DEFAULT 'ACTIVE'
						CHECK (status IN ('ACTIVE','REVOKED')),
				created_at	INTEGER NOT NULL
			);
			CREATE INDEX idx_ref_org ON refs(org_id, type);

			CREATE TABLE ref_uses (
				id		INTEGER NOT NULL PRIMARY KEY,
				ref_id		INTEGER NOT NULL REFERENCES refs(id),
				account_id	INTEGER NOT NULL,
				org_id		INTEGER NOT NULL,
				at		INTEGER NOT NULL,
				UNIQUE (ref_id, account_id)
			);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// Registration and invitations on refs. Each outstanding invitation becomes an `org_invite`
	// ref; a still-`PENDING` invitee also gets it as `pending_ref_id`, so the activation link it
	// already holds still joins the org.
	if from < 26 {
		sqlx::raw_sql(
			"ALTER TABLE accounts ADD COLUMN pending_ref_id INTEGER REFERENCES refs(id);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
		let pending: Vec<(i64, i64, String, String, String, String)> = sqlx::query_as(
			"SELECT m.org_id, m.account_id, m.role, a.email, a.status, o.uid
			 FROM memberships m JOIN accounts a ON a.id = m.account_id JOIN orgs o ON o.id = m.org_id
			 WHERE m.accepted_at IS NULL",
		)
		.fetch_all(&mut *conn)
		.await
		.db()?;
		let now = mintworks_core::types::Timestamp::now().0;
		for (org_id, account_id, role, email, status, org_uid) in pending {
			let uid = mintworks_core::ids::RefId::generate();
			// The same 12 Crockford chars `mintworks_core::refs` mints: a ULID's random tail.
			let code = uid.as_str()[uid.as_str().len() - 12..].to_owned();
			let ref_id: i64 = sqlx::query_scalar(
				"INSERT INTO refs (uid, code, type, org_id, target, email, params, uses_left,
					expires_at, created_at)
				 VALUES (?, ?, 'org_invite', ?, ?, ?, ?, 1, ?, ?) RETURNING id",
			)
			.bind(uid.as_str())
			.bind(code)
			.bind(org_id)
			.bind(org_uid)
			.bind(email)
			.bind(serde_json::json!({ "role": role }).to_string())
			.bind(now + 14 * 86_400)
			.bind(now)
			.fetch_one(&mut *conn)
			.await
			.db()?;
			if status == "PENDING" {
				sqlx::query("UPDATE accounts SET pending_ref_id = ? WHERE id = ?")
					.bind(ref_id)
					.bind(account_id)
					.execute(&mut *conn)
					.await
					.db()?;
			}
		}
		sqlx::raw_sql(
			"DELETE FROM memberships WHERE accepted_at IS NULL;
			INSERT INTO settings (key, value, updated_at, updated_by)
				SELECT 'auth.registration',
					CASE WHEN lower(value) IN ('0', 'false', 'no', 'off') THEN 'closed' ELSE 'open' END,
					updated_at, updated_by
				FROM settings WHERE key = 'auth.registration_open'
				ON CONFLICT (key) DO NOTHING;
			DELETE FROM settings WHERE key = 'auth.registration_open';",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-entitle: grants and the usage ledger.
	if from < 27 {
		sqlx::raw_sql(
			"CREATE TABLE grants (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,			-- 'grt_<ULID>'
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				key		TEXT NOT NULL,
				amount		INTEGER NOT NULL CHECK (amount >= 0),
				valid_from	INTEGER NOT NULL,
				valid_until	INTEGER,				-- NULL = forever
				source		TEXT NOT NULL
						CHECK (source IN ('SUBSCRIPTION', 'PURCHASE', 'REWARD', 'MANUAL', 'TRIAL')),
				source_ref	TEXT,					-- NULL is never deduplicated
				created_at	INTEGER NOT NULL,
				UNIQUE (org_id, key, source, source_ref)
			);

			CREATE INDEX idx_grants_active ON grants(org_id, key, valid_until);

			-- One row per grant a debit drew from, numbered by `seq`; the unique index is what makes a
			-- retried (org, idem_key) debit once. `grant_id` NULL: debited with no active grant.
			CREATE TABLE usage (
				id		INTEGER NOT NULL PRIMARY KEY,
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				key		TEXT NOT NULL,
				grant_id	INTEGER REFERENCES grants(id) ON DELETE CASCADE,
				amount		INTEGER NOT NULL,
				at		INTEGER NOT NULL,
				idem_key	TEXT NOT NULL,
				seq		INTEGER NOT NULL,
				account_id	INTEGER,				-- no FK: the ledger outlives the account
				UNIQUE (org_id, idem_key, seq)
			);

			CREATE INDEX idx_usage_grant ON usage(grant_id);
			",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-plans: offers, subscriptions and plan_invoices.
	if from < 28 {
		sqlx::raw_sql(
			"CREATE TABLE offers (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,			-- 'ofr_<ULID>'
				seller_org_id	INTEGER NOT NULL REFERENCES orgs(id),
				code		TEXT NOT NULL,
				name		TEXT NOT NULL,
				kind		TEXT NOT NULL CHECK (kind IN ('ONE_TIME', 'RECURRING')),
				service_id	INTEGER NOT NULL REFERENCES services(id),
				family		TEXT,					-- tiers: one live sub per (org, family)
				rank		INTEGER NOT NULL DEFAULT 0,
				interval	TEXT CHECK (interval IN ('MONTH', 'YEAR')),
				interval_count	INTEGER CHECK (interval_count > 0),
				validity_days	INTEGER CHECK (validity_days > 0),	-- ONE_TIME; NULL = forever
				trial_days	INTEGER NOT NULL DEFAULT 0 CHECK (trial_days >= 0),
				active		INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
				created_at	INTEGER NOT NULL,
				updated_at	INTEGER NOT NULL,
				UNIQUE (seller_org_id, code),
				CHECK ((kind = 'RECURRING') = (interval IS NOT NULL AND interval_count IS NOT NULL))
			);

			CREATE TABLE offer_prices (
				offer_id	INTEGER NOT NULL REFERENCES offers(id) ON DELETE CASCADE,
				currency	TEXT NOT NULL REFERENCES currencies(code),
				amount		INTEGER NOT NULL CHECK (amount >= 0),	-- minor units
				PRIMARY KEY (offer_id, currency)
			) WITHOUT ROWID;

			CREATE TABLE offer_entitlements (
				offer_id	INTEGER NOT NULL REFERENCES offers(id) ON DELETE CASCADE,
				key		TEXT NOT NULL,
				amount		INTEGER NOT NULL CHECK (amount >= 0),
				per_seat	INTEGER NOT NULL DEFAULT 0 CHECK (per_seat IN (0, 1)),
				PRIMARY KEY (offer_id, key)
			) WITHOUT ROWID;

			CREATE TABLE subscriptions (
				id			INTEGER NOT NULL PRIMARY KEY,
				uid			TEXT NOT NULL UNIQUE,		-- 'sub_<ULID>'
				org_id			INTEGER NOT NULL REFERENCES orgs(id),
				offer_id		INTEGER NOT NULL REFERENCES offers(id),
				family			TEXT,
				qty			INTEGER NOT NULL DEFAULT 1 CHECK (qty > 0),
				status			TEXT NOT NULL
							CHECK (status IN ('TRIALING', 'ACTIVE', 'PAST_DUE', 'SUSPENDED', 'CANCELED')),
				currency		TEXT NOT NULL REFERENCES currencies(code),
				price			INTEGER NOT NULL CHECK (price >= 0),	-- per seat per period, grandfathered
				period_start		INTEGER NOT NULL,
				period_end		INTEGER NOT NULL,
				cancel_at_period_end	INTEGER NOT NULL DEFAULT 0 CHECK (cancel_at_period_end IN (0, 1)),
				next_offer_id		INTEGER REFERENCES offers(id),
				next_qty		INTEGER CHECK (next_qty > 0),
				pay_method		TEXT NOT NULL CHECK (pay_method IN ('CARD', 'TRANSFER')),
				provider		TEXT,
				recurrence_ref		TEXT,				-- gateway reference, not a credential
				coupon_ref_id		INTEGER REFERENCES refs(id),
				coupon_periods_left	INTEGER,
				created_at		INTEGER NOT NULL,
				updated_at		INTEGER NOT NULL
			);

			-- Integrity, not a lookup aid: one live subscription per (org, family).
			CREATE UNIQUE INDEX idx_sub_family_live ON subscriptions(org_id, family)
				WHERE family IS NOT NULL AND status <> 'CANCELED';
			CREATE INDEX idx_sub_org ON subscriptions(org_id);
			CREATE INDEX idx_sub_due ON subscriptions(period_end)
				WHERE status IN ('TRIALING', 'ACTIVE', 'PAST_DUE');

			-- Why an invoice exists. CASCADE: a deleted or swept draft takes its link with it.
			CREATE TABLE plan_invoices (
				invoice_id	INTEGER NOT NULL PRIMARY KEY REFERENCES invoices(id) ON DELETE CASCADE,
				subscription_id	INTEGER REFERENCES subscriptions(id),
				offer_id	INTEGER NOT NULL REFERENCES offers(id),
				kind		TEXT NOT NULL CHECK (kind IN ('PURCHASE', 'SUBSCRIBE', 'RENEWAL', 'UPGRADE')),
				qty		INTEGER NOT NULL CHECK (qty > 0),
				period_start	INTEGER,
				period_end	INTEGER,
				coupon_ref_id	INTEGER REFERENCES refs(id),
				CHECK ((kind = 'PURCHASE') = (subscription_id IS NULL))
			);

			CREATE INDEX idx_plan_invoices_sub ON plan_invoices(subscription_id, period_start);
			",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-plans: the renewal anchor, and an upgrade link's replaced tier.
	if from < 29 {
		sqlx::raw_sql(
			"ALTER TABLE subscriptions ADD COLUMN billing_anchor INTEGER NOT NULL DEFAULT 0;
			ALTER TABLE plan_invoices ADD COLUMN prev_offer_id INTEGER REFERENCES offers(id);
			ALTER TABLE plan_invoices ADD COLUMN prev_qty INTEGER;
			UPDATE subscriptions SET billing_anchor = COALESCE(
				(SELECT MIN(p.period_start) FROM plan_invoices p
				 WHERE p.subscription_id = subscriptions.id AND p.kind IN ('SUBSCRIBE', 'RENEWAL')),
				CASE status WHEN 'TRIALING' THEN period_end ELSE period_start END);
			",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-plans: a coupon use held by its draft invoice until payment.
	if from < 30 {
		sqlx::raw_sql(
			"ALTER TABLE ref_uses ADD COLUMN invoice_uid TEXT;
			ALTER TABLE ref_uses ADD COLUMN held INTEGER NOT NULL DEFAULT 0;
			",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-auth: app-declared membership roles (`app.member_role`).
	if from < 31 {
		sqlx::raw_sql("ALTER TABLE memberships ADD COLUMN app_role TEXT;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	// Scoped settings: every existing row is a global one, so it lands at (0, 0).
	if from < 32 {
		sqlx::raw_sql(
			"CREATE TABLE settings_new (
				org_id		INTEGER NOT NULL DEFAULT 0,
				account_id	INTEGER NOT NULL DEFAULT 0,
				key		TEXT NOT NULL,
				value		TEXT NOT NULL,
				updated_at	INTEGER NOT NULL,
				updated_by	INTEGER,
				PRIMARY KEY (org_id, account_id, key)
			 ) WITHOUT ROWID;
			 INSERT INTO settings_new SELECT 0, 0, key, value, updated_at, updated_by FROM settings;
			 DROP TABLE settings;
			 ALTER TABLE settings_new RENAME TO settings;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-auth: the public account handle.
	if from < 33 {
		sqlx::raw_sql(
			"ALTER TABLE accounts ADD COLUMN handle TEXT;
			 CREATE UNIQUE INDEX idx_account_handle ON accounts(handle COLLATE NOCASE)
				WHERE handle IS NOT NULL;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-auth: app-declared consent kinds — the `kind IN (…)` CHECKs go, so both tables
	// are rebuilt (FKs are off for the whole upgrade, so `consents.legal_doc_id` survives).
	if from < 34 {
		sqlx::raw_sql(
			"CREATE TABLE legal_docs_new (
				id		INTEGER NOT NULL PRIMARY KEY,
				kind		TEXT NOT NULL,
				locale		TEXT NOT NULL,
				version		TEXT NOT NULL,
				title		TEXT NOT NULL,
				body		TEXT NOT NULL,
				sha256		TEXT NOT NULL,
				effective_from	INTEGER NOT NULL,
				created_at	INTEGER NOT NULL,
				UNIQUE (kind, locale, version)
			 );
			 INSERT INTO legal_docs_new (id, kind, locale, version, title, body, sha256,
				effective_from, created_at)
			 SELECT id, kind, locale, version, title, body, sha256, effective_from, created_at
			   FROM legal_docs;
			 DROP TABLE legal_docs;
			 ALTER TABLE legal_docs_new RENAME TO legal_docs;
			 CREATE TABLE consents_new (
				id		INTEGER NOT NULL PRIMARY KEY,
				account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
				org_id		INTEGER REFERENCES orgs(id),
				kind		TEXT NOT NULL,
				legal_doc_id	INTEGER REFERENCES legal_docs(id),
				doc_version	TEXT NOT NULL,
				doc_sha256	TEXT NOT NULL,
				granted		INTEGER NOT NULL DEFAULT 1 CHECK (granted IN (0,1)),
				at		INTEGER NOT NULL,
				ip		TEXT,
				user_agent	TEXT,
				withdrawn_at	INTEGER
			 );
			 INSERT INTO consents_new (id, account_id, org_id, kind, legal_doc_id, doc_version,
				doc_sha256, granted, at, ip, user_agent, withdrawn_at)
			 SELECT id, account_id, org_id, kind, legal_doc_id, doc_version, doc_sha256, granted,
				at, ip, user_agent, withdrawn_at
			   FROM consents;
			 DROP TABLE consents;
			 ALTER TABLE consents_new RENAME TO consents;
			 CREATE INDEX idx_consent_account ON consents(account_id, kind, at DESC);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-core: content-addressed blobs and their holders.
	if from < 35 {
		sqlx::raw_sql(
			"CREATE TABLE blobs (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,			-- 'blb_<ULID>'
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				sha256		TEXT NOT NULL,			-- also its location under blobs/
				mime		TEXT NOT NULL,
				size		INTEGER NOT NULL,
				name		TEXT,
				created_by	INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
				created_at	INTEGER NOT NULL,
				unref_at	INTEGER				-- NULL while a blob_refs row holds it
			 );

			 CREATE INDEX idx_blobs_sha ON blobs(sha256);
			 CREATE INDEX idx_blobs_unref ON blobs(unref_at) WHERE unref_at IS NOT NULL;

			 CREATE TABLE blob_refs (
				blob_id		INTEGER NOT NULL REFERENCES blobs(id) ON DELETE CASCADE,
				ref		TEXT NOT NULL,
				created_at	INTEGER NOT NULL,
				claimed_by	INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
				PRIMARY KEY (blob_id, ref)
			 );",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-llm: `kind = 'api'` for script-booked costs, so the CHECK forces a rebuild; the
	// subject index moves to `(subject, at)` for `llm::spent`'s windowed sums.
	if from < 36 {
		sqlx::raw_sql(
			"CREATE TABLE llm_usage_new (
				id		INTEGER NOT NULL PRIMARY KEY,
				at		INTEGER NOT NULL,
				run_uid		TEXT,
				account_id	INTEGER,			-- no FK: the ledger outlives the account
				org_id		INTEGER,			-- no FK: same reason
				subject		TEXT,				-- opaque budget key, e.g. 'project:prj_…'
				step		TEXT NOT NULL,
				kind		TEXT NOT NULL CHECK (kind IN ('llm','search','fetch','api')),
				provider	TEXT NOT NULL,
				model		TEXT NOT NULL,
				tokens_in	INTEGER NOT NULL,
				tokens_out	INTEGER NOT NULL,
				cost_micro_eur	INTEGER NOT NULL,
				retry		INTEGER NOT NULL CHECK (retry IN (0,1))
			 );
			 INSERT INTO llm_usage_new (id, at, run_uid, account_id, org_id, subject, step, kind,
				provider, model, tokens_in, tokens_out, cost_micro_eur, retry)
			 SELECT id, at, run_uid, account_id, org_id, subject, step, kind, provider, model,
				tokens_in, tokens_out, cost_micro_eur, retry
			   FROM llm_usage;
			 DROP TABLE llm_usage;
			 ALTER TABLE llm_usage_new RENAME TO llm_usage;
			 CREATE INDEX idx_llm_usage_at      ON llm_usage(at, cost_micro_eur);
			 CREATE INDEX idx_llm_usage_subject ON llm_usage(subject, at) WHERE subject IS NOT NULL;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-llm: rolling per-subject budget windows.
	if from < 37 {
		sqlx::raw_sql(
			"CREATE TABLE llm_budget_windows (
				subject		TEXT NOT NULL,
				window_secs	INTEGER NOT NULL CHECK (window_secs > 0),
				cap_micro_eur	INTEGER NOT NULL CHECK (cap_micro_eur >= 0),
				updated_at	INTEGER NOT NULL,
				PRIMARY KEY (subject, window_secs)
			 ) WITHOUT ROWID;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-entitle: seat assignments.
	if from < 38 {
		sqlx::raw_sql(
			"CREATE TABLE seat_assignments (
					id		INTEGER NOT NULL PRIMARY KEY,
					org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
					key		TEXT NOT NULL,				-- a declared `Limit` entitlement
					account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
					assigned_at	INTEGER NOT NULL,
					released_at	INTEGER					-- NULL = active; erase releases, never deletes
				);

				CREATE UNIQUE INDEX idx_seat_active ON seat_assignments(org_id, key, account_id)
					WHERE released_at IS NULL;
				CREATE INDEX idx_seat_account ON seat_assignments(account_id) WHERE released_at IS NULL;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-auth: account-level app roles.
	if from < 39 {
		sqlx::raw_sql(
			"CREATE TABLE account_roles (
					account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
					role		TEXT NOT NULL,				-- an `app.account_role` name; no rank
					granted_by	TEXT,					-- the granting account's uid; NULL = System
					created_at	INTEGER NOT NULL,
					PRIMARY KEY (account_id, role)
				) WITHOUT ROWID;

				CREATE INDEX idx_account_roles_role ON account_roles(role);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-invoice: numbering series per seller, test mode, partner document language and
	// the seller-version branding columns. A column CHECK is fine in `ADD COLUMN`; only the
	// table-level ones need a rebuild. Every invoice's series is seeded, not just the default:
	// a storno reuses its original's, and allocation refuses a code `seller_series` lacks.
	if from < 40 {
		sqlx::raw_sql(
			"CREATE TABLE seller_series (
					seller_id	INTEGER NOT NULL REFERENCES sellers(id),
					code		TEXT NOT NULL,
					logo_blob	TEXT,				-- a blobs.uid
					is_default	INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0,1)),
					created_at	INTEGER NOT NULL,
					PRIMARY KEY (seller_id, code)
				) WITHOUT ROWID;

				CREATE UNIQUE INDEX idx_seller_series_default ON seller_series(seller_id)
					WHERE is_default = 1;

				INSERT INTO seller_series (seller_id, code, is_default, created_at)
					SELECT id, series_code, 1, created_at FROM sellers;
				INSERT OR IGNORE INTO seller_series (seller_id, code, is_default, created_at)
					SELECT DISTINCT i.seller_id, i.series_code, 0, s.created_at
					  FROM invoices i JOIN sellers s ON s.id = i.seller_id
					 WHERE i.series_code IS NOT NULL;

				ALTER TABLE sellers ADD COLUMN test_mode INTEGER NOT NULL DEFAULT 0
					CHECK (test_mode IN (0,1));
				ALTER TABLE invoices ADD COLUMN test_mode INTEGER NOT NULL DEFAULT 0
					CHECK (test_mode IN (0,1));
				ALTER TABLE invoices ADD COLUMN doc_lang TEXT
					CHECK (doc_lang IN ('hu','en','hu-en'));
				ALTER TABLE billing_parties ADD COLUMN doc_lang TEXT
					CHECK (doc_lang IN ('hu','en','hu-en'));
				ALTER TABLE seller_versions ADD COLUMN email TEXT;
				ALTER TABLE seller_versions ADD COLUMN accent TEXT;
				ALTER TABLE seller_versions ADD COLUMN logo_blob TEXT;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 41 {
		sqlx::raw_sql(
			"ALTER TABLE seller_versions ADD COLUMN cash_accounting INTEGER NOT NULL DEFAULT 0
				CHECK (cash_accounting IN (0,1));",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 43 {
		sqlx::raw_sql(
			"ALTER TABLE billing_parties ADD COLUMN emails TEXT NOT NULL DEFAULT '[]';
			ALTER TABLE billing_parties ADD COLUMN currency TEXT REFERENCES currencies(code);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 44 {
		sqlx::raw_sql(
			"ALTER TABLE services ADD COLUMN name_en TEXT;
			CREATE TABLE service_prices (
				service_id	INTEGER NOT NULL REFERENCES services(id) ON DELETE CASCADE,
				currency	TEXT NOT NULL REFERENCES currencies(code),
				unit_price	INTEGER NOT NULL,
				PRIMARY KEY (service_id, currency)
			) WITHOUT ROWID;
			INSERT OR IGNORE INTO currencies
				(code, price_round_step, cash_round_step, mode, fee_bp, enabled)
				VALUES ('EUR', 1, 1, 'OFFICIAL', 0, 0), ('USD', 1, 1, 'OFFICIAL', 0, 0);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// No backfill: conversion stays off for every existing org until it opts in.
	if from < 45 {
		sqlx::raw_sql(
			"CREATE TABLE org_currencies (
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				code		TEXT NOT NULL REFERENCES currencies(code),
				convert		INTEGER NOT NULL DEFAULT 0 CHECK (convert IN (0,1)),
				fee_bp		INTEGER CHECK (fee_bp IS NULL OR fee_bp BETWEEN 0 AND 1000000),
				PRIMARY KEY (org_id, code)
			) WITHOUT ROWID;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// No backfill: a valid row's NULL requester misses `cache_answers` once and refreshes.
	if from < 47 {
		sqlx::raw_sql("ALTER TABLE vies_checks ADD COLUMN requester TEXT;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	// Not a data migration: filing rows are discarded on purpose, as no deployment holds any.
	// Takes `schema::NAV`, unlike the blocks above, so the two shapes cannot differ.
	if from < 48 {
		sqlx::raw_sql("DROP TABLE nav_submission_xml; DROP TABLE nav_submissions;")
			.execute(&mut *conn)
			.await
			.db()?;
		sqlx::raw_sql(crate::schema::NAV).execute(&mut *conn).await.db()?;
	}
	// Only from the previous version: an older database got these columns from `schema::NAV` above.
	if from == 48 {
		sqlx::raw_sql(
			"ALTER TABLE nav_submissions ADD COLUMN adopt_result TEXT;
			ALTER TABLE nav_submissions ADD COLUMN adopt_detail TEXT;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// No backfill: no invoice was mailed by the framework before.
	if from < 50 {
		sqlx::raw_sql(
			"ALTER TABLE invoices ADD COLUMN mail_optout INTEGER NOT NULL DEFAULT 0
				CHECK (mail_optout IN (0,1));
-- One row per attempt to mail an issued invoice or storno to its buyer
-- (`mintworks_invoice::mail`). Its own `INVOICE_MAIL` job is queued in the same transaction.
CREATE TABLE invoice_emails (
	id		INTEGER NOT NULL PRIMARY KEY,
	uid		TEXT NOT NULL UNIQUE,		-- 'iml_<ULID>'
	org_id		INTEGER NOT NULL,
	invoice_id	INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
	kind		TEXT NOT NULL CHECK (kind IN ('INVOICE','STORNO')),
	status		TEXT NOT NULL CHECK (status IN ('QUEUED','SENT','FAILED','NO_EMAIL')),
	recipient	TEXT NOT NULL,			-- the To; '' on NO_EMAIL
	cc		TEXT NOT NULL DEFAULT '[]',	-- JSON array of the Cc addresses, as queued
	reason		TEXT CHECK (reason IN ('DAILY_LIMIT','PDF_TIMEOUT','SEND_FAILED')),
	at		INTEGER NOT NULL,		-- queued
	manual		INTEGER NOT NULL CHECK (manual IN (0,1))
);

CREATE INDEX idx_invoice_emails_invoice ON invoice_emails(org_id, invoice_id);
CREATE INDEX idx_invoice_emails_queued ON invoice_emails(at) WHERE status = 'QUEUED';
CREATE INDEX idx_invoice_emails_at ON invoice_emails(at);
",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 51 {
		sqlx::raw_sql(
			"ALTER TABLE invoice_lines ADD COLUMN caller_priced INTEGER NOT NULL DEFAULT 0
				CHECK (caller_priced IN (0,1))",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 52 {
		sqlx::raw_sql(
			"ALTER TABLE services ADD COLUMN product INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1));
			 ALTER TABLE invoice_lines ADD COLUMN product INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1))",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 53 {
		sqlx::raw_sql(
			"ALTER TABLE invoices ADD COLUMN replaces_invoice_id INTEGER REFERENCES invoices(id);
			 CREATE INDEX idx_invoice_replaces ON invoices(replaces_invoice_id)
				WHERE replaces_invoice_id IS NOT NULL",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 54 {
		sqlx::raw_sql(
			"ALTER TABLE seller_versions ADD COLUMN prior_revenue_year INTEGER;
			 ALTER TABLE seller_versions ADD COLUMN prior_revenue_huf INTEGER CHECK (prior_revenue_huf >= 0)",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// mintworks-spend takes over the ledger: the open `kind` CHECK and nullable `model` force a
	// rebuild that keeps `id`; the budget tables and the two settings keys only move.
	if from < 55 {
		sqlx::raw_sql(
			"CREATE TABLE spend_ledger (
				id		INTEGER NOT NULL PRIMARY KEY,
				at		INTEGER NOT NULL,
				ref_uid		TEXT,
				account_id	INTEGER,
				org_id		INTEGER,
				subject		TEXT,
				step		TEXT NOT NULL,
				kind		TEXT NOT NULL CHECK (kind <> ''),
				provider	TEXT NOT NULL,
				model		TEXT,
				units_in	INTEGER NOT NULL,
				units_out	INTEGER NOT NULL,
				cost_micro_eur	INTEGER NOT NULL,
				retry		INTEGER NOT NULL CHECK (retry IN (0,1))
			 );
			 INSERT INTO spend_ledger (id, at, ref_uid, account_id, org_id, subject, step, kind,
				provider, model, units_in, units_out, cost_micro_eur, retry)
			 SELECT id, at, run_uid, account_id, org_id, subject, step, kind, provider,
				NULLIF(model, ''), tokens_in, tokens_out, cost_micro_eur, retry
			   FROM llm_usage;
			 DROP TABLE llm_usage;
			 CREATE INDEX idx_spend_ledger_at      ON spend_ledger(at, cost_micro_eur);
			 CREATE INDEX idx_spend_ledger_subject ON spend_ledger(subject, at) WHERE subject IS NOT NULL;
			 ALTER TABLE llm_budgets RENAME TO spend_budgets;
			 ALTER TABLE llm_budget_windows RENAME TO spend_budget_windows;
			 INSERT OR IGNORE INTO settings (org_id, account_id, key, value, updated_at, updated_by)
				SELECT org_id, account_id, 'spend.' || substr(key, 5), value, updated_at, updated_by
				FROM settings
				WHERE key IN ('llm.daily_ceiling_micro_eur', 'llm.alert_loaded_cost_micro_eur');
			 DELETE FROM settings
				WHERE key IN ('llm.daily_ceiling_micro_eur', 'llm.alert_loaded_cost_micro_eur');",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 56 {
		sqlx::raw_sql(
			"ALTER TABLE invoices ADD COLUMN keep_draft INTEGER NOT NULL DEFAULT 0
				CHECK (keep_draft IN (0,1))",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 57 {
		// oauth_identities: a new table, nothing to backfill.
		sqlx::raw_sql(
			"CREATE TABLE oauth_identities (
					id		INTEGER NOT NULL PRIMARY KEY,
					uid		TEXT NOT NULL UNIQUE,		-- 'oid_<ULID>'
					account_id	INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
					provider	TEXT NOT NULL,			-- the app-registered provider name
					subject		TEXT NOT NULL,			-- the provider's user id
					email		TEXT,				-- as reported at link time
					email_verified	INTEGER NOT NULL DEFAULT 0 CHECK (email_verified IN (0,1)),
					created_at	INTEGER NOT NULL,
					last_login_at	INTEGER,
					UNIQUE (provider, subject)
				);

				CREATE INDEX idx_oauth_identities_account ON oauth_identities(account_id);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 58 {
		// The object store is gone; nothing reads its rows.
		sqlx::raw_sql("DROP TABLE IF EXISTS object_index; DROP TABLE IF EXISTS objects;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	if from < 59 {
		// The PDF moves into `blobs`; no deployment holds documents, so the table is rebuilt.
		sqlx::raw_sql(
			"DROP TABLE documents;
			CREATE TABLE documents (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				org_id		INTEGER NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
				template	TEXT NOT NULL,
				job_key		TEXT NOT NULL,
				blob_id		INTEGER REFERENCES blobs(id) ON DELETE CASCADE,
				created_at	INTEGER NOT NULL
			);
			CREATE INDEX idx_documents_blob ON documents(blob_id);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 60 {
		// The invoice PDF row points at its blob; no deployment holds invoices, so it is rebuilt.
		sqlx::raw_sql(
			"DROP TABLE invoice_documents;
			CREATE TABLE invoice_documents (
				invoice_id		INTEGER NOT NULL REFERENCES invoices(id) ON DELETE CASCADE,
				kind			TEXT NOT NULL DEFAULT 'PDF' CHECK (kind IN ('PDF')),
				blob_id			INTEGER NOT NULL REFERENCES blobs(id),
				template_version	TEXT NOT NULL,
				rendered_at		INTEGER NOT NULL,
				PRIMARY KEY (invoice_id, kind)
			) WITHOUT ROWID;
			CREATE INDEX idx_invoice_documents_blob ON invoice_documents(blob_id);
			CREATE INDEX IF NOT EXISTS idx_blob_refs_ref ON blob_refs(ref);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 61 {
		sqlx::raw_sql(
			"ALTER TABLE jobs ADD COLUMN confined_org_id INTEGER;
			ALTER TABLE jobs ADD COLUMN on_behalf_of INTEGER;
			ALTER TABLE jobs ADD COLUMN via_key_id INTEGER;
			ALTER TABLE memberships ADD COLUMN inherits INTEGER NOT NULL DEFAULT 1;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 62 {
		// Calendar budget windows: `window_secs` turns nullable beside `calendar`, so the table
		// is rebuilt with a unique index for its key.
		sqlx::raw_sql(
			"CREATE TABLE spend_budget_windows_new (
				subject			TEXT NOT NULL,
				window_secs		INTEGER,		-- a rolling window; NULL for a calendar one
				calendar		TEXT,			-- 'day' | 'week' | 'month' in spend.calendar_tz
				cap_micro_eur		INTEGER NOT NULL CHECK (cap_micro_eur >= 0),
				updated_at		INTEGER NOT NULL,
				CHECK ((window_secs IS NOT NULL AND window_secs > 0 AND calendar IS NULL)
					OR (window_secs IS NULL AND calendar IS NOT NULL AND calendar IN ('day','week','month')))
			);
			INSERT INTO spend_budget_windows_new (subject, window_secs, cap_micro_eur, updated_at)
				SELECT subject, window_secs, cap_micro_eur, updated_at FROM spend_budget_windows;
			DROP TABLE spend_budget_windows;
			ALTER TABLE spend_budget_windows_new RENAME TO spend_budget_windows;
			CREATE UNIQUE INDEX idx_spend_budget_windows_window
				ON spend_budget_windows(subject, COALESCE(window_secs, 0), COALESCE(calendar, ''));",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 63 {
		// Takes `schema::CACHE`, so the two shapes cannot differ.
		sqlx::raw_sql(crate::schema::CACHE).execute(&mut *conn).await.db()?;
	}
	// A blob owned by a holder ref: `org_id` loses NOT NULL, so a rebuild.
	if from < 64 {
		sqlx::raw_sql(
			"
			CREATE TABLE blobs_new (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				org_id		INTEGER REFERENCES orgs(id) ON DELETE CASCADE,
				sha256		TEXT NOT NULL,
				mime		TEXT NOT NULL,
				size		INTEGER NOT NULL,
				name		TEXT,
				created_by	INTEGER REFERENCES accounts(id) ON DELETE SET NULL,
				created_at	INTEGER NOT NULL,
				unref_at	INTEGER,
				owner_ref	TEXT,
				CHECK ((org_id IS NULL) <> (owner_ref IS NULL))
			);
			INSERT INTO blobs_new (id, uid, org_id, sha256, mime, size, name, created_by,
					created_at, unref_at)
				SELECT id, uid, org_id, sha256, mime, size, name, created_by,
					created_at, unref_at FROM blobs;
			DROP TABLE blobs;
			ALTER TABLE blobs_new RENAME TO blobs;
			CREATE INDEX idx_blobs_sha ON blobs(sha256);
			CREATE INDEX idx_blobs_unref ON blobs(unref_at) WHERE unref_at IS NOT NULL;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	// A service may have no catalogue price: `unit_price` loses NOT NULL, so a rebuild.
	if from < 65 {
		sqlx::raw_sql(
			"
			CREATE TABLE services_new (
				id		INTEGER NOT NULL PRIMARY KEY,
				uid		TEXT NOT NULL UNIQUE,
				org_id		INTEGER NOT NULL REFERENCES orgs(id),
				code		TEXT,
				name		TEXT NOT NULL,
				description	TEXT,
				unit		TEXT NOT NULL DEFAULT 'db',
				unit_price	INTEGER,
				vat_code	TEXT NOT NULL
						CHECK (vat_code IN ('STD27','RED18','RED05','AAM','TAM','EUFAD37','HO','ATK')),
				active		INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0,1)),
				created_at	INTEGER NOT NULL,
				updated_at	INTEGER NOT NULL,
				name_en		TEXT,
				product		INTEGER NOT NULL DEFAULT 0 CHECK (product IN (0,1))
			);
			INSERT INTO services_new (id, uid, org_id, code, name, description, unit, unit_price,
					vat_code, active, created_at, updated_at, name_en, product)
				SELECT id, uid, org_id, code, name, description, unit, unit_price,
					vat_code, active, created_at, updated_at, name_en, product FROM services;
			DROP TABLE services;
			ALTER TABLE services_new RENAME TO services;
			CREATE UNIQUE INDEX idx_service_code   ON services(org_id, code);
			CREATE INDEX        idx_service_active ON services(org_id, active, name);",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 66 {
		sqlx::raw_sql(
			"ALTER TABLE invoices ADD COLUMN downloaded_at INTEGER;
			 ALTER TABLE invoices ADD COLUMN last_downloaded_at INTEGER;
			 ALTER TABLE invoices ADD COLUMN download_count INTEGER NOT NULL DEFAULT 0;",
		)
		.execute(&mut *conn)
		.await
		.db()?;
	}
	if from < 67 {
		sqlx::raw_sql("ALTER TABLE invoices ADD COLUMN source_ref TEXT;")
			.execute(&mut *conn)
			.await
			.db()?;
	}
	Ok(())
}

// vim: ts=4
