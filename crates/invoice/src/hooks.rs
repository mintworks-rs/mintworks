// SPDX-License-Identifier: MPL-2.0
//! This crate's hook points, declared by [`crate::install`]; see `mintworks_core::hooks`. An `Err`
//! from any implementation aborts the operation.
//!
//! - [`BeforeIssue`] is a **pre-step**: it runs before the issue is planned, with no transaction
//!   open, because planning makes VIES/MNB calls that cannot hold the writer. Its writes (a
//!   draft patch included — the draft is re-read after it) commit on their own.
//! - [`OnDelete`] and [`OnStorno`] run **in-tx**: inside one write transaction, opened by the
//!   registered [`TxScope`], with the store write they guard, so an implementation's framework
//!   writes roll back with the operation. With no [`TxScope`] registered they run un-transacted
//!   right before the write and still veto.

use std::pin::Pin;
use std::sync::Arc;

use mintworks_core::error::{ClResult, Error};
use mintworks_core::hooks::{self, HookPoint};
use mintworks_core::ids::OrgId;
use mintworks_core::{App, Ctx};
use serde::Serialize;

use crate::ids::InvoiceId;
use crate::store::{Invoice, InvoiceStore};

/// [`crate::service_api::Invoices::issue_with`] / `issue_now`, on a `DRAFT` or `PENDING`
/// invoice, before the issue is planned and numbered; not in-tx.
pub struct BeforeIssue;

impl HookPoint for BeforeIssue {
	const NAME: &'static str = "invoice.before_issue";
	type Input = InvoiceRef;
}

/// [`crate::service_api::Invoices::delete_draft`], in-tx, before the row is deleted.
pub struct OnDelete;

impl HookPoint for OnDelete {
	const NAME: &'static str = "invoice.on_delete";
	type Input = InvoiceRef;
}

/// `Invoices::storno_with` / `storno_queued` / `correct`, in-tx, before the counter-invoice is
/// written. `invoice` is the original being cancelled; `replacement` is set when the storno is
/// a Javítás's.
pub struct OnStorno;

impl HookPoint for OnStorno {
	const NAME: &'static str = "invoice.on_storno";
	type Input = InvoiceRef;
}

/// Serializes as `{"invoice": "inv_…", "org": "tnt_…"}`; `org` is the org the invoice belongs
/// to (`invoices.org_id`), the one its reads are scoped to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InvoiceRef {
	pub invoice: InvoiceId,
	pub org: OrgId,
	/// `invoice.on_storno` only: the Javítás draft when `Invoices::correct` makes the storno.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub replacement: Option<InvoiceId>,
}

/// The body a [`TxScope`] runs in its transaction.
pub type TxBody<'a> = Pin<Box<dyn Future<Output = ClResult<()>> + Send + 'a>>;

/// Opens the write transaction the in-tx hook points run in, registered as an
/// `Arc<dyn TxScope>` extension by the composition root. `scoped` commits on `Ok` and rolls
/// back on `Err`, and every store write `body` makes on its task must join that transaction
/// (`scope_writes` in both store adapters); a `tokio::spawn` inside `body` does not.
pub trait TxScope: Send + Sync {
	fn scoped<'a>(&'a self, body: TxBody<'a>) -> TxBody<'a>;
}

pub(crate) async fn input(store: &dyn InvoiceStore, invoice: &Invoice) -> ClResult<InvoiceRef> {
	let org = store.buyers(&[invoice.org_id]).await?.pop().ok_or(Error::NotFound)?.1.org_uid;
	Ok(InvoiceRef { invoice: invoice.uid.clone(), org, replacement: None })
}

/// Runs `H`'s implementations and then `op` in one [`TxScope`] transaction.
pub(crate) async fn in_tx<H, T, Fut>(
	app: &App,
	ctx: &Ctx,
	store: &dyn InvoiceStore,
	invoice: &Invoice,
	op: Fut,
) -> ClResult<T>
where
	H: HookPoint<Input = InvoiceRef>,
	T: Send,
	Fut: Future<Output = ClResult<T>> + Send,
{
	in_tx_input::<H, _, _>(app, ctx, input(store, invoice).await?, op).await
}

/// [`in_tx`] with a caller-built input (`invoice.on_storno`'s `replacement`).
pub(crate) async fn in_tx_input<H, T, Fut>(
	app: &App,
	ctx: &Ctx,
	input: InvoiceRef,
	op: Fut,
) -> ClResult<T>
where
	H: HookPoint<Input = InvoiceRef>,
	T: Send,
	Fut: Future<Output = ClResult<T>> + Send,
{
	let Some(scope) = app.extensions.get::<Arc<dyn TxScope>>().cloned() else {
		hooks::run::<H>(app, ctx, &input).await?;
		return op.await;
	};
	let mut out = None;
	scope
		.scoped(Box::pin(async {
			hooks::run::<H>(app, ctx, &input).await?;
			out = Some(op.await?);
			Ok(())
		}))
		.await?;
	out.ok_or_else(|| Error::internal("TxScope committed without running its body"))
}

// vim: ts=4
