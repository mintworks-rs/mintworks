// SPDX-License-Identifier: MPL-2.0
//! The typed lifecycle registry: **events** (post-commit, never veto) and **hook points**
//! (run by the owning operation, may veto it). Both are declared by the feature crate that owns
//! them; core names none of them, it only keys handlers by `TypeId`.
//!
//! - An [`EventKind`] is emitted with [`emit`] **after** the emitter's transaction commits, never
//!   inside one. Not an outbox: no table, no retry, no delivery guarantee; a subscriber's error
//!   is logged and never reaches the emitter. A durable signed-webhook outbox was rejected.
//! - A [`HookPoint`] is called with [`run`] at the point its owner documents — for an in-tx hook
//!   point, inside the operation's `store.write_tx()`, where the first `Err` aborts the operation
//!   and rolls it back. [`run`] takes no transaction handle (core has no transaction type): how
//!   an implementation's writes join the open transaction is the owning crate's to define.
//!
//! Every event and hook point also has a dotted [`EventKind::NAME`] / [`HookPoint::NAME`]
//! (`invoice.issued`), so a Rune subscriber registers by name ([`AppBuilder::on_named`],
//! [`AppBuilder::hook_named`]) and receives the payload as JSON. A name no crate declared, or two
//! types declaring one name, refuses to boot.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;

use crate::app::{App, AppBuilder};
use crate::ctx::Ctx;
use crate::error::{ClResult, Error};

/// A post-commit event. `NAME` is the dotted name Rune's `app.on_event(name, …)` matches.
pub trait EventKind: Clone + Send + Sync + Serialize + 'static {
	const NAME: &'static str;
}

/// A point in an owning operation where registered implementations run, in registration order;
/// the first `Err` wins and is returned to the operation. The owner documents whether it runs
/// in-tx. `Input` is serialized only when a by-name (Rune) implementation is registered.
pub trait HookPoint: 'static {
	const NAME: &'static str;
	type Input: Clone + Send + Sync + Serialize + 'static;
}

type BoxFut = Pin<Box<dyn Future<Output = ClResult<()>> + Send>>;
type Payload = Arc<dyn Any + Send + Sync>;
type ErasedEvent = Arc<dyn Fn(App, Payload) -> BoxFut + Send + Sync>;
type ErasedHook = Arc<dyn Fn(App, Ctx, Payload) -> BoxFut + Send + Sync>;
type ToJson = fn(&(dyn Any + Send + Sync)) -> Value;
/// A by-name event subscriber: the event as JSON (fields plus `kind` = the dotted name).
pub type NamedEventFn = Arc<dyn Fn(App, Value) -> BoxFut + Send + Sync>;
/// A by-name hook implementation: the hook point's `Input` as JSON.
pub type NamedHookFn = Arc<dyn Fn(App, Ctx, Value) -> BoxFut + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
	Event,
	Hook,
}

struct Decl {
	type_id: TypeId,
	kind: Kind,
	to_json: ToJson,
}

enum Pending {
	Event(TypeId, ErasedEvent),
	Hook(TypeId, ErasedHook),
	NamedEvent(String, NamedEventFn),
	NamedHook(String, NamedHookFn),
}

/// Builder-side state: declarations and handlers in registration order, resolved at `build()`.
#[derive(Default)]
pub(crate) struct Pend {
	decls: Vec<(&'static str, Decl)>,
	pending: Vec<Pending>,
}

/// The resolved registry, on [`crate::AppState::hooks`].
#[derive(Default)]
pub struct Registry {
	events: HashMap<TypeId, Vec<ErasedEvent>>,
	hooks: HashMap<TypeId, Vec<ErasedHook>>,
	names: HashMap<&'static str, Kind>,
}

impl Registry {
	/// Every declared event name, for a boot-time check of a by-name subscription.
	pub fn event_names(&self) -> impl Iterator<Item = &'static str> + '_ {
		self.names.iter().filter(|(_, k)| **k == Kind::Event).map(|(n, _)| *n)
	}

	/// Every declared hook-point name.
	pub fn hook_names(&self) -> impl Iterator<Item = &'static str> + '_ {
		self.names.iter().filter(|(_, k)| **k == Kind::Hook).map(|(n, _)| *n)
	}
}

fn to_json<T: Serialize + 'static>(a: &(dyn Any + Send + Sync)) -> Value {
	a.downcast_ref::<T>()
		.and_then(|t| serde_json::to_value(t).ok())
		.unwrap_or(Value::Null)
}

impl Pend {
	fn declare(&mut self, name: &'static str, type_id: TypeId, kind: Kind, to_json: ToJson) {
		self.decls.push((name, Decl { type_id, kind, to_json }));
	}

	pub(crate) fn finish(self) -> ClResult<Registry> {
		let mut decls: HashMap<&'static str, Decl> = HashMap::new();
		for (name, d) in self.decls {
			if let Some(prev) = decls.get(name) {
				if prev.type_id != d.type_id || prev.kind != d.kind {
					return Err(Error::internal(format!(
						"hook/event name '{name}' declared twice"
					)));
				}
				continue;
			}
			decls.insert(name, d);
		}
		let lookup = |name: &str, kind: Kind| match decls.get(name) {
			Some(d) if d.kind == kind => Ok((d.type_id, d.to_json)),
			_ => {
				// Renames carry no alias, so the list is how a stale name finds its successor.
				let mut known: Vec<_> =
					decls.iter().filter(|(_, d)| d.kind == kind).map(|(n, _)| *n).collect();
				known.sort_unstable();
				Err(Error::internal(format!(
					"no crate declares the {} '{name}' (declared: {})",
					if kind == Kind::Event { "event" } else { "hook point" },
					known.join(", ")
				)))
			}
		};
		let mut reg = Registry::default();
		for p in self.pending {
			match p {
				Pending::Event(t, f) => reg.events.entry(t).or_default().push(f),
				Pending::Hook(t, f) => reg.hooks.entry(t).or_default().push(f),
				Pending::NamedEvent(name, f) => {
					let (t, to_json) = lookup(&name, Kind::Event)?;
					let kind = Value::from(name);
					reg.events.entry(t).or_default().push(Arc::new(move |app, ev| {
						let mut v = to_json(&*ev);
						if let Value::Object(m) = &mut v {
							m.insert("kind".into(), kind.clone());
						}
						f(app, v)
					}));
				}
				Pending::NamedHook(name, f) => {
					let (t, to_json) = lookup(&name, Kind::Hook)?;
					reg.hooks
						.entry(t)
						.or_default()
						.push(Arc::new(move |app, ctx, input| f(app, ctx, to_json(&*input))));
				}
			}
		}
		reg.names = decls.into_iter().map(|(n, d)| (n, d.kind)).collect();
		Ok(reg)
	}
}

impl AppBuilder {
	/// Declares an event so a by-name subscriber may name it. [`Self::on`] declares implicitly;
	/// the owning crate's `install()` calls this so Rune can subscribe with no Rust subscriber.
	#[must_use]
	pub fn event<E: EventKind>(mut self) -> Self {
		self.hooks.declare(E::NAME, TypeId::of::<E>(), Kind::Event, to_json::<E>);
		self
	}

	/// Declares a hook point; see [`Self::event`].
	#[must_use]
	pub fn hook_point<H: HookPoint>(mut self) -> Self {
		// Keyed by `H`, not `Input`: two hook points may share one input type.
		self.hooks.declare(H::NAME, TypeId::of::<H>(), Kind::Hook, to_json::<H::Input>);
		self
	}

	/// Subscribes to `E` after commit. Subscribers run off the emitter's task in registration
	/// order, each after the previous one finishes; an `Err` or panic is logged, never returned.
	#[must_use]
	pub fn on<E, F, Fut>(self, f: F) -> Self
	where
		E: EventKind,
		F: Fn(App, E) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = ClResult<()>> + Send + 'static,
	{
		let mut this = self.event::<E>();
		let h: ErasedEvent = Arc::new(move |app, ev| match ev.downcast_ref::<E>() {
			Some(e) => Box::pin(f(app, e.clone())),
			None => Box::pin(async { Err(Error::internal("event payload type mismatch")) }),
		});
		this.hooks.pending.push(Pending::Event(TypeId::of::<E>(), h));
		this
	}

	/// Implements hook point `H`. Runs wherever the owner calls [`run`] — inside its transaction
	/// for an in-tx hook point — and an `Err` vetoes the operation.
	#[must_use]
	pub fn hook<H, F, Fut>(self, f: F) -> Self
	where
		H: HookPoint,
		F: Fn(App, Ctx, H::Input) -> Fut + Send + Sync + 'static,
		Fut: Future<Output = ClResult<()>> + Send + 'static,
	{
		let mut this = self.hook_point::<H>();
		let h: ErasedHook =
			Arc::new(move |app, ctx, input| match input.downcast_ref::<H::Input>() {
				Some(i) => Box::pin(f(app, ctx, i.clone())),
				None => Box::pin(async { Err(Error::internal("hook input type mismatch")) }),
			});
		this.hooks.pending.push(Pending::Hook(TypeId::of::<H>(), h));
		this
	}

	/// [`Self::on`] by dotted name, for Rune: the event arrives as JSON with `kind` set to the
	/// name. A name no crate declared fails `build()`.
	#[must_use]
	pub fn on_named(mut self, name: impl Into<String>, f: NamedEventFn) -> Self {
		self.hooks.pending.push(Pending::NamedEvent(name.into(), f));
		self
	}

	/// [`Self::hook`] by dotted name, for Rune: the input arrives as JSON.
	#[must_use]
	pub fn hook_named(mut self, name: impl Into<String>, f: NamedHookFn) -> Self {
		self.hooks.pending.push(Pending::NamedHook(name.into(), f));
		self
	}
}

/// Returns at once; one spawned task runs `E`'s subscribers in registration order, each to
/// completion inside its own task before the next, so a later one sees an earlier one's writes
/// and a panic is isolated. A failure is logged and the rest still run.
#[allow(clippy::needless_pass_by_value)] // by value: every emit site builds the event inline
pub fn emit<E: EventKind>(app: &App, ev: E) {
	let Some(subs) = app.hooks.events.get(&TypeId::of::<E>()).cloned() else { return };
	let app = app.clone();
	let ev: Payload = Arc::new(ev);
	tokio::spawn(async move {
		let kind = E::NAME;
		for sub in subs {
			match tokio::spawn(sub(app.clone(), Arc::clone(&ev))).await {
				Ok(Ok(())) => {}
				Ok(Err(e)) => tracing::error!(kind, error = %e, "event handler failed"),
				Err(e) => tracing::error!(kind, error = %e, "event handler panicked"),
			}
		}
	});
}

/// Runs every implementation of `H` in registration order on the caller's task — so a
/// task-local the caller set (an open transaction) is visible — and returns the first `Err`
/// without running the rest. The caller decides the phase: inside `write_tx()` the `Err`
/// rolls the operation back.
pub async fn run<H: HookPoint>(app: &App, ctx: &Ctx, input: &H::Input) -> ClResult<()> {
	let Some(impls) = app.hooks.hooks.get(&TypeId::of::<H>()) else { return Ok(()) };
	let input: Payload = Arc::new(input.clone());
	for h in impls {
		h(app.clone(), ctx.clone(), Arc::clone(&input)).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[derive(Clone, Serialize)]
	struct A;
	impl EventKind for A {
		const NAME: &'static str = "test.a";
	}
	#[derive(Clone, Serialize)]
	struct B;
	impl EventKind for B {
		const NAME: &'static str = "test.a";
	}

	fn named() -> NamedEventFn {
		Arc::new(|_, _| Box::pin(async { Ok(()) }))
	}

	#[test]
	fn two_types_with_one_name_refuse_to_boot() {
		let b = AppBuilder::default().event::<A>().event::<A>();
		assert!(b.hooks.finish().is_ok());
		let b = AppBuilder::default().event::<A>().event::<B>();
		assert!(b.hooks.finish().is_err());
	}

	#[test]
	fn a_by_name_subscriber_needs_a_declared_name() {
		let b = AppBuilder::default().on_named("test.a", named());
		assert!(b.hooks.finish().is_err());
		let b = AppBuilder::default().on_named("test.a", named()).event::<A>();
		let reg = b.hooks.finish().unwrap();
		assert_eq!(reg.events[&TypeId::of::<A>()].len(), 1);
	}

	#[test]
	fn an_unknown_name_lists_the_declared_ones() {
		let b = AppBuilder::default().on_named("test.old", named()).event::<A>();
		let err = b.hooks.finish().err().unwrap().to_string();
		assert!(err.contains("'test.old'") && err.contains("declared: test.a"), "{err}");
	}
}

// vim: ts=4
