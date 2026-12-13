//! `graph-flow-action` — the **kgV `ActionHandler`** (the minimal executor plug)
//! plus the **cold-path → MUL → hot** dispatch chain.
//!
//! # Where this sits (see ada-docs `architecture/COLD_PATH_MUL_ACTIONHANDLER.md`)
//!
//! The full action governance is three layers, and **almost all of it already
//! lives in the contract**:
//!
//! - **Cold path (hard floor)** — the irreversible lifecycle gates
//!   `{ RBAC · Libet do/don't · Rubikon letzte Phase · SLA }`. These are
//!   `contract::action::ActionInvocation::commit_via`, the one authoritative
//!   gate (decision ACTION-GATE, 2026-10-20), which adjudicates, in order:
//!   def-match → **access** (`ActionDef.access`: `Public`, or
//!   `Restricted(role)` held by the actor AND granted by the `ClassRbac`
//!   registry) → **state guard** (Libet do/don't) → **MUL impact** (the
//!   Rubicon crossing: `Flow → Committed`, `Hold → Pending`,
//!   `Block → Cancelled`).
//! - **MUL (the one soft window)** — `contract::mul::GateDecision`, passed as
//!   `impact`; deliberated *before* the Libet veto, by the planner / cognition.
//! - **Hot path (execution)** — [`ActionHandler::handle`], reached only when the
//!   cold path returns `Committed`.
//!
//! This crate adds the **kgV plug** ([`ActionHandler`]) and the thin
//! [`dispatch_via`] that wires *routing* (capability / applicability) → the
//! cold floor (`commit_via`) → the hot `handle`. HIRO / Bardioc / rig dock by
//! writing `impl ActionHandler`.
//!
//! `Committed` means the gate admitted the action, not that its effect
//! executed or durably landed.
//!
//! # The invariant (`I-ACTIONHANDLER-IS-KGV-NOT-CHOKEPOINT`)
//!
//! `ActionHandler` is the **kleinste gemeinsame Vielfache** — the minimal
//! interface every executor fits into. **Thinking stays wide and upstream; it
//! does not crawl under this waist.** A `ThinkingStyle` (or any cognition type)
//! imported into this crate is a **structural violation** — the dependency list
//! is intentionally `contract`-only, and the governance lives in
//! `dispatch_via`, not in the trait, so an executor implements *only*
//! `handle()` and never drags the cold path or the MUL window.

#![forbid(unsafe_code)]

use lance_graph_contract::action::{ActionDef, ActionInvocation, ActionState};
use lance_graph_contract::mul::GateDecision;
use lance_graph_contract::rbac::{ActorId, ClassRbac};

/// The minimal executor port — the *kleinste gemeinsame Vielfache* every
/// executor (HIRO / Bardioc / rig) fits into. It carries only what **every**
/// executor needs; anything richer stops it being the kgV. The governance (cold
/// path + MUL) is in [`dispatch_via`], **not** here — so an `impl ActionHandler`
/// drags neither RBAC nor cognition.
pub trait ActionHandler {
    /// The `auth_store` classid (`0x0B01`) this handler authorizes through — its
    /// `Configuration` membrane (HIRO `ActionHandler → Configuration`). Pure
    /// provenance: the actual RBAC adjudication is the cold path's
    /// (`ActionDef.access` against the `ClassRbac` registry).
    fn configuration(&self) -> u32;

    /// `ActionCapability` — *can this handler execute this `ActionDef` at all?*
    /// Routing, not authorization (e.g. "I am the ssh executor").
    fn capability(&self, action: &ActionDef) -> bool;

    /// `ActionApplicability` — *does this handler apply to this invocation's
    /// target?* Routing guard (e.g. "on `ogit/_id`").
    fn applicability(&self, inv: &ActionInvocation) -> bool;

    /// The hot path — the consummated act. Reached **only** after the cold path
    /// (`commit_via`) returns `Committed`. The executor runs the body here
    /// (lancedb / surreal-kv-lance / an LLM call / a shell command).
    fn handle(&self, action: &ActionDef, inv: &mut ActionInvocation) -> HandlerOutcome;
}

/// The outcome of a [`dispatch_via`] — each variant names which layer decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandlerOutcome {
    /// The hot path ran (`Committed` → `handle`).
    Done,
    /// The cold path refused: def-mismatch or **access** (`ActionAccess`) — the
    /// invocation is `Failed`. Fail-closed.
    Denied,
    /// **MUL `Hold`** — the soft window deferred; the invocation stays `Pending`
    /// (re-assess next cycle). = HIRO `guardFailurePolicy = Postponable`.
    Postponed,
    /// **MUL `Block`** *or* the **state guard** (Libet do/don't) vetoed — the
    /// invocation is `Cancelled`; escalate (human / LLM resolves the tail).
    Escalated,
    /// The handler does not route here (`capability` / `applicability` false).
    /// The cold path was never consulted; the invocation is untouched.
    NotApplicable,
}

/// Run an action through **routing → cold floor → hot path**.
///
/// The one dispatch path. The cold floor is [`ActionInvocation::commit_via`],
/// which resolves access through the grant table (`ClassRbac::actor_roles` →
/// `ClassRbac::grant_permits`). An admin must hold an explicitly granted role on
/// the action's class; there is no `ActorContext` fallback. (The former
/// `dispatch`, which went through the deprecated `commit`, is removed: it had no
/// caller outside its own tests, and under ACTION-GATE it could no longer
/// authorize a `Restricted` action.)
///
/// 1. **Routing**: `capability` ∧ `applicability`. False ⇒ [`HandlerOutcome::NotApplicable`].
/// 2. **Cold floor** ([`ActionInvocation::commit_via`]): def-match → ClassRbac grant →
///    state guard → MUL impact. Returns [`ActionState`].
/// 3. **Hot path**: only on `Committed` do we call [`ActionHandler::handle`].
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn dispatch_via<H: ActionHandler, R: ClassRbac>(
    handler: &H,
    rbac: &R,
    actor_id: ActorId<'_>,
    gate: &GateDecision,
    action: &ActionDef,
    inv: &mut ActionInvocation,
    guard_field_value: Option<&str>,
    now_millis: u64,
) -> HandlerOutcome {
    if !handler.capability(action) || !handler.applicability(inv) {
        return HandlerOutcome::NotApplicable;
    }
    match inv.commit_via(action, rbac, actor_id, gate, guard_field_value, now_millis) {
        ActionState::Committed => handler.handle(action, inv),
        ActionState::Pending => HandlerOutcome::Postponed,
        ActionState::Cancelled => HandlerOutcome::Escalated,
        ActionState::Failed => HandlerOutcome::Denied,
    }
}

#[cfg(test)]
mod dispatch_via_tests {
    use super::*;
    use lance_graph_contract::action::{ActionAccess, StateGuard};
    use lance_graph_contract::canonical_node::NodeGuid;
    use lance_graph_contract::kanban::ExecTarget;
    use lance_graph_contract::mul::{FlowState, TrustTexture};
    use lance_graph_contract::rbac::{ActorId, ClassId, ClassRbac, Operation, RoleId};
    use std::cell::Cell;

    const PATIENT: u32 = 0x0901;

    /// Records how often the hot path ran, so a refusal can be shown never to
    /// reach `handle`.
    struct CountingHandler {
        can: bool,
        handled: Cell<u32>,
    }
    impl CountingHandler {
        fn new(can: bool) -> Self {
            Self {
                can,
                handled: Cell::new(0),
            }
        }
    }
    impl ActionHandler for CountingHandler {
        fn configuration(&self) -> u32 {
            0x0B01
        }
        fn capability(&self, _a: &ActionDef) -> bool {
            self.can
        }
        fn applicability(&self, _inv: &ActionInvocation) -> bool {
            true
        }
        fn handle(&self, _a: &ActionDef, _inv: &mut ActionInvocation) -> HandlerOutcome {
            self.handled.set(self.handled.get() + 1);
            HandlerOutcome::Done
        }
    }

    /// Minimal ClassRbac fixture: "dr-house" → physician → ACT on PATIENT.
    struct FixtureRbac;
    impl ClassRbac for FixtureRbac {
        fn actor_roles(&self, actor: ActorId<'_>) -> &[RoleId] {
            match actor {
                "dr-house" => &["physician"],
                _ => &[],
            }
        }
        fn grant_permits(&self, role: RoleId, class: ClassId, op: &Operation<'_>) -> bool {
            role == "physician"
                && class as u16 == PATIENT as u16
                && matches!(op, Operation::Act { .. })
        }
    }

    const PHYSICIAN: ActionAccess = ActionAccess::Restricted("physician");

    fn def(access: ActionAccess, guard: Option<StateGuard>) -> ActionDef {
        ActionDef {
            predicate: "approve",
            object_class: PATIENT,
            exec: ExecTarget::Native,
            guard,
            access,
            overrides: None,
        }
    }

    fn inv() -> ActionInvocation {
        ActionInvocation::pending(
            PATIENT,
            "approve",
            NodeGuid::new(PATIENT, 0, 0, 0, 0, 0),
            1,
            0,
            0,
        )
    }

    fn run(
        h: &CountingHandler,
        actor: ActorId<'_>,
        gate: &GateDecision,
        action: &ActionDef,
        i: &mut ActionInvocation,
        guard_value: Option<&str>,
    ) -> HandlerOutcome {
        dispatch_via(h, &FixtureRbac, actor, gate, action, i, guard_value, 1000)
    }

    #[test]
    fn via_authorized_flow_commits_and_handles() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let out = run(
            &h,
            "dr-house",
            &GateDecision::Flow,
            &def(PHYSICIAN, None),
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::Done);
        assert_eq!(i.state, ActionState::Committed);
        assert_eq!(h.handled.get(), 1);
    }

    /// A refused invocation never reaches the hot path: the actor holds no
    /// granted role, the gate says `Failed`, and `handle` is not called.
    #[test]
    fn via_ungranted_actor_denied_and_handler_not_called() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let out = run(
            &h,
            "unknown-user",
            &GateDecision::Flow,
            &def(PHYSICIAN, None),
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::Denied);
        assert_eq!(i.state, ActionState::Failed);
        assert_eq!(h.handled.get(), 0, "a refusal must never reach handle");
    }

    /// A role the actor holds but the action does not name is refused too.
    #[test]
    fn via_other_role_denied_and_handler_not_called() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let action = def(ActionAccess::Restricted("cashier"), None);
        let out = run(&h, "dr-house", &GateDecision::Flow, &action, &mut i, None);
        assert_eq!(out, HandlerOutcome::Denied);
        assert_eq!(h.handled.get(), 0);
    }

    /// Explicit `Public`: an actor unknown to the registry is admitted, and
    /// the handler runs once.
    #[test]
    fn via_explicit_public_admits_any_actor() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let action = def(ActionAccess::Public, None);
        let out = run(
            &h,
            "unknown-user",
            &GateDecision::Flow,
            &action,
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::Done);
        assert_eq!(h.handled.get(), 1);
    }

    /// `Public` still runs the state guard: an unsatisfied guard escalates
    /// and the handler is not called.
    #[test]
    fn via_public_still_vetoed_by_the_state_guard() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let guard = Some(StateGuard {
            field: "status",
            value: "ready",
        });
        let out = run(
            &h,
            "unknown-user",
            &GateDecision::Flow,
            &def(ActionAccess::Public, guard),
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::Escalated);
        assert_eq!(h.handled.get(), 0);
    }

    #[test]
    fn via_libet_state_guard_unsatisfied_escalates() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let guard = Some(StateGuard {
            field: "status",
            value: "ready",
        });
        let out = run(
            &h,
            "dr-house",
            &GateDecision::Flow,
            &def(PHYSICIAN, guard),
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::Escalated);
        assert_eq!(i.state, ActionState::Cancelled);
        assert_eq!(h.handled.get(), 0);
    }

    #[test]
    fn via_mul_hold_postpones() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let hold = GateDecision::Hold {
            texture: TrustTexture::Uncertain,
            flow: FlowState::Transition,
        };
        let out = run(&h, "dr-house", &hold, &def(PHYSICIAN, None), &mut i, None);
        assert_eq!(out, HandlerOutcome::Postponed);
        assert_eq!(i.state, ActionState::Pending);
        assert_eq!(h.handled.get(), 0);
    }

    #[test]
    fn via_mul_block_escalates() {
        let h = CountingHandler::new(true);
        let mut i = inv();
        let block = GateDecision::Block {
            texture: TrustTexture::Overconfident,
            flow: FlowState::Anxiety,
        };
        let out = run(&h, "dr-house", &block, &def(PHYSICIAN, None), &mut i, None);
        assert_eq!(out, HandlerOutcome::Escalated);
        assert_eq!(i.state, ActionState::Cancelled);
        assert_eq!(h.handled.get(), 0);
    }

    #[test]
    fn via_not_applicable_never_consults_cold_path() {
        let h = CountingHandler::new(false);
        let mut i = inv();
        let out = run(
            &h,
            "dr-house",
            &GateDecision::Flow,
            &def(PHYSICIAN, None),
            &mut i,
            None,
        );
        assert_eq!(out, HandlerOutcome::NotApplicable);
        assert_eq!(i.state, ActionState::Pending); // untouched
        assert_eq!(h.handled.get(), 0);
    }
}
