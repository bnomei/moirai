//! Run conditions gating systems and system sets against read-only world state.
//!
//! Tick-based predicates advance cursors in [`crate::schedule::RunContext`] after a
//! system runs; set gates cache one evaluation per stage pass.

use alloc::boxed::Box;
use alloc::rc::Rc;
use core::any::TypeId;

use crate::schedule::RunContext;
use crate::state::State;
use crate::time::ChangeTick;
use crate::world::World;

type Predicate = Rc<dyn Fn(&World) -> bool>;

#[derive(Clone, Copy, Default)]
struct ResourceSlotHint {
    owner: u32, // zero is never issued: unbound, or slot too large to hint
    slot: u32,  // MAX with a bound owner means unregistered, not merely empty
}

impl ResourceSlotHint {
    fn bind(&mut self, owner: u32, slot: Option<usize>) {
        (self.owner, self.slot) = match slot {
            None => (owner, u32::MAX),
            Some(i) if i < u32::MAX as usize => (owner, i as u32),
            Some(_) => (0, u32::MAX),
        };
    }

    #[inline(always)]
    fn resolve(&self, world: &World, key: impl FnOnce() -> TypeId) -> Option<usize> {
        // WorldBuilder consumes a fresh owner with its finalized registry.
        // Value/tick changes leave slots fixed; swapping worlds swaps the owner.
        if self.owner != world.owner().token() {
            return world.resource_slot(key());
        }
        if self.slot == u32::MAX {
            return None;
        }
        Some(self.slot as usize)
    }
}

#[derive(Clone, Copy)]
struct ResourceProbe {
    type_id: TypeId,
    hint: ResourceSlotHint,
}

impl ResourceProbe {
    fn new<R: 'static>() -> Self {
        Self {
            type_id: TypeId::of::<R>(),
            hint: ResourceSlotHint::default(),
        }
    }

    fn ticks(&self, world: &World) -> Option<(ChangeTick, ChangeTick)> {
        let slot = self.hint.resolve(world, || self.type_id)?;
        world.resource_ticks_at(slot)
    }

    fn exists(&self, world: &World) -> bool {
        self.ticks(world).is_some()
    }

    fn added(&self, world: &World) -> Option<ChangeTick> {
        self.ticks(world).map(|(added, _)| added)
    }

    fn changed(&self, world: &World) -> Option<ChangeTick> {
        self.ticks(world).map(|(_, changed)| changed)
    }
}

#[derive(Clone, Copy)]
struct StateTickProbe {
    type_id: fn() -> TypeId,
    read: fn(&World, usize) -> Option<ChangeTick>,
    hint: ResourceSlotHint,
}

impl StateTickProbe {
    fn new<S: Eq + 'static>(read: fn(&World, usize) -> Option<ChangeTick>) -> Self {
        Self {
            type_id: TypeId::of::<State<S>>,
            read,
            hint: ResourceSlotHint::default(),
        }
    }

    fn pending<S: Eq + 'static>() -> Self {
        Self::new::<S>(|world, slot| world.probe_state_at::<S>(slot)?.pending_request_tick())
    }

    fn tick(&self, world: &World) -> Option<ChangeTick> {
        let slot = self.hint.resolve(world, self.type_id)?;
        (self.read)(world, slot)
    }
}

/// Run condition evaluated against read-only world state before a system body runs.
#[derive(Clone)]
pub struct Condition {
    kind: ConditionKind,
    // Only the root keeps this summary; boxed children need no extra storage.
    pub(super) has_cursors: bool,
}

/// Invalid fixed-step cadence configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConditionError {
    /// Fixed-step cadence period must be nonzero.
    ZeroPeriod,
    /// Period must be a power of two for bitmask indexing.
    PeriodNotPowerOfTwo { period: u64 },
    /// Phase must be strictly less than the period.
    PhaseOutOfRange { period: u64, phase: u64 },
}

#[derive(Clone)]
enum ConditionKind {
    Always,
    Never,
    ResourceExists(ResourceProbe),
    ResourceAdded(ResourceProbe),
    ResourceChanged(ResourceProbe),
    StateChanged(StateTickProbe),
    StatePending(StateTickProbe),
    StatePendingOnce(StateTickProbe),
    FixedStepMod { mask: u64, phase: u64 },
    And(Box<[ConditionKind; 2]>),
    Or(Box<[ConditionKind; 2]>),
    Predicate(Predicate),
}

impl Condition {
    pub(super) fn bind_resource_slots(&mut self, world: &World) {
        fn bind(kind: &mut ConditionKind, world: &World) {
            match kind {
                ConditionKind::ResourceExists(p)
                | ConditionKind::ResourceAdded(p)
                | ConditionKind::ResourceChanged(p) => {
                    p.hint
                        .bind(world.owner().token(), world.resource_slot(p.type_id));
                }
                ConditionKind::StateChanged(p)
                | ConditionKind::StatePending(p)
                | ConditionKind::StatePendingOnce(p) => p
                    .hint
                    .bind(world.owner().token(), world.resource_slot((p.type_id)())),
                ConditionKind::And(pair) | ConditionKind::Or(pair) => {
                    for child in pair.iter_mut() {
                        bind(child, world);
                    }
                }
                _ => {}
            }
        }
        bind(&mut self.kind, world);
    }

    pub(super) fn is_always(&self) -> bool {
        matches!(self.kind, ConditionKind::Always)
    }

    const fn without_cursors(kind: ConditionKind) -> Self {
        Self {
            kind,
            has_cursors: false,
        }
    }

    fn with_cursors(kind: ConditionKind) -> Self {
        Self {
            kind,
            has_cursors: true,
        }
    }

    /// Unconditional pass; default gate for newly registered system sets.
    pub const fn always() -> Self {
        Self::without_cursors(ConditionKind::Always)
    }

    /// Never runs the gated system or set.
    pub const fn never() -> Self {
        Self::without_cursors(ConditionKind::Never)
    }

    /// Passes while the resource type is present in the world.
    pub fn resource_exists<R: 'static>() -> Self {
        Self::without_cursors(ConditionKind::ResourceExists(ResourceProbe::new::<R>()))
    }

    /// Passes once per resource insertion until the system cursor advances.
    pub fn resource_added<R: 'static>() -> Self {
        Self::with_cursors(ConditionKind::ResourceAdded(ResourceProbe::new::<R>()))
    }

    /// Passes once per resource mutation until the system cursor advances.
    pub fn resource_changed<R: 'static>() -> Self {
        Self::with_cursors(ConditionKind::ResourceChanged(ResourceProbe::new::<R>()))
    }

    /// Passes once per applied state transition until the cursor advances.
    pub fn state_changed<S: Eq + 'static>() -> Self {
        Self::with_cursors(ConditionKind::StateChanged(StateTickProbe::new::<S>(
            |world, slot| world.probe_state_at::<S>(slot)?.transition_tick(),
        )))
    }

    /// Runs while a state transition has been requested but not yet applied.
    pub fn state_pending<S: Eq + 'static>() -> Self {
        Self::without_cursors(ConditionKind::StatePending(StateTickProbe::pending::<S>()))
    }

    /// Passes once per distinct pending state request until the system cursor advances.
    pub(crate) fn state_pending_once<S: Eq + 'static>() -> Self {
        Self::with_cursors(ConditionKind::StatePendingOnce(
            StateTickProbe::pending::<S>(),
        ))
    }

    /// Runs on one phase of a power-of-two fixed-step cadence.
    ///
    /// The condition is false outside `FixedUpdate`. Fixed-step indices are
    /// zero-based, so `(8, 0)` includes the first fixed substep. A coalesced
    /// fixed update passes when any index it represents matches the phase.
    pub fn fixed_step_mod(period: u64, phase: u64) -> Result<Self, ConditionError> {
        if period == 0 {
            return Err(ConditionError::ZeroPeriod);
        }
        if !period.is_power_of_two() {
            return Err(ConditionError::PeriodNotPowerOfTwo { period });
        }
        if phase >= period {
            return Err(ConditionError::PhaseOutOfRange { period, phase });
        }
        Ok(Self::without_cursors(ConditionKind::FixedStepMod {
            mask: period - 1,
            phase,
        }))
    }

    /// Creates a cloneable condition from a read-only world predicate.
    pub fn from_world<F>(predicate: F) -> Self
    where
        F: Fn(&World) -> bool + 'static,
    {
        Self::predicate(Rc::new(predicate))
    }

    /// Passes while [`crate::state::State`] holds the given value.
    pub fn in_state<S: Eq + 'static>(value: S) -> Self {
        Self::from_world(move |world| {
            world
                .probe_state::<S>()
                .is_some_and(|state| *state.current() == value)
        })
    }

    /// Conjunction; both sides must pass.
    pub fn and(self, other: Self) -> Self {
        Self {
            has_cursors: self.has_cursors || other.has_cursors,
            kind: ConditionKind::And(Box::new([self.kind, other.kind])),
        }
    }

    /// Disjunction; either side may pass.
    pub fn or(self, other: Self) -> Self {
        Self {
            has_cursors: self.has_cursors || other.has_cursors,
            kind: ConditionKind::Or(Box::new([self.kind, other.kind])),
        }
    }

    fn predicate(predicate: Predicate) -> Self {
        Self::without_cursors(ConditionKind::Predicate(predicate))
    }

    pub(crate) fn evaluate(
        &self,
        world: &World,
        system_index: usize,
        context: &RunContext,
    ) -> bool {
        evaluate_kind(&self.kind, world, system_index, context)
    }

    pub(crate) fn evaluate_for_set(
        &self,
        world: &World,
        set_index: usize,
        context: &RunContext,
    ) -> bool {
        evaluate_kind_for_set(&self.kind, world, set_index, context)
    }

    pub(crate) fn advance_cursors(
        &self,
        world: &World,
        system_index: usize,
        context: &mut RunContext,
    ) {
        if self.has_cursors {
            advance_kind_cursors(&self.kind, world, system_index, context);
        }
    }

    pub(crate) fn advance_set_cursors(
        &self,
        world: &World,
        set_index: usize,
        context: &mut RunContext,
    ) {
        if self.has_cursors {
            advance_kind_set_cursors(&self.kind, world, set_index, context);
        }
    }
}

fn evaluate_kind(
    kind: &ConditionKind,
    world: &World,
    system_index: usize,
    context: &RunContext,
) -> bool {
    match kind {
        ConditionKind::Always => true,
        ConditionKind::Never => false,
        ConditionKind::ResourceExists(p) => p.exists(world),
        ConditionKind::ResourceAdded(p) => resource_tick_advanced(p.added(world), || {
            context.resource_added_cursor(system_index, p.type_id)
        }),
        ConditionKind::ResourceChanged(p) => resource_tick_advanced(p.changed(world), || {
            context.resource_changed_cursor(system_index, p.type_id)
        }),
        ConditionKind::StateChanged(probe) => state_tick_advanced(probe.tick(world), || {
            context.state_transition_cursor(system_index, (probe.type_id)())
        }),
        ConditionKind::StatePending(probe) => probe.tick(world).is_some(),
        ConditionKind::StatePendingOnce(probe) => state_tick_advanced(probe.tick(world), || {
            context.state_pending_cursor(system_index, (probe.type_id)())
        }),
        ConditionKind::FixedStepMod { mask, phase } => context
            .fixed_step
            .is_some_and(|step| fixed_step_mod_matches(step, *mask, *phase)),
        ConditionKind::And(children) => {
            let [left, right] = children.as_ref();
            evaluate_kind(left, world, system_index, context)
                && evaluate_kind(right, world, system_index, context)
        }
        ConditionKind::Or(children) => {
            let [left, right] = children.as_ref();
            evaluate_kind(left, world, system_index, context)
                || evaluate_kind(right, world, system_index, context)
        }
        ConditionKind::Predicate(predicate) => predicate(world),
    }
}

fn evaluate_kind_for_set(
    kind: &ConditionKind,
    world: &World,
    set_index: usize,
    context: &RunContext,
) -> bool {
    match kind {
        ConditionKind::Always => true,
        ConditionKind::Never => false,
        ConditionKind::ResourceExists(p) => p.exists(world),
        ConditionKind::ResourceAdded(p) => resource_tick_advanced(p.added(world), || {
            context.resource_added_cursor_for_set(set_index, p.type_id)
        }),
        ConditionKind::ResourceChanged(p) => resource_tick_advanced(p.changed(world), || {
            context.resource_changed_cursor_for_set(set_index, p.type_id)
        }),
        ConditionKind::StateChanged(probe) => state_tick_advanced(probe.tick(world), || {
            context.state_transition_cursor_for_set(set_index, (probe.type_id)())
        }),
        ConditionKind::StatePending(probe) => probe.tick(world).is_some(),
        ConditionKind::StatePendingOnce(probe) => state_tick_advanced(probe.tick(world), || {
            context.state_pending_cursor_for_set(set_index, (probe.type_id)())
        }),
        ConditionKind::FixedStepMod { mask, phase } => context
            .fixed_step
            .is_some_and(|step| fixed_step_mod_matches(step, *mask, *phase)),
        ConditionKind::And(children) => {
            let [left, right] = children.as_ref();
            evaluate_kind_for_set(left, world, set_index, context)
                && evaluate_kind_for_set(right, world, set_index, context)
        }
        ConditionKind::Or(children) => {
            let [left, right] = children.as_ref();
            evaluate_kind_for_set(left, world, set_index, context)
                || evaluate_kind_for_set(right, world, set_index, context)
        }
        ConditionKind::Predicate(predicate) => predicate(world),
    }
}

fn fixed_step_mod_matches(step: crate::time::FixedStep, mask: u64, phase: u64) -> bool {
    let offset_to_phase = phase.wrapping_sub(step.index & mask) & mask;
    offset_to_phase < step.steps
}

fn advance_kind_cursors(
    kind: &ConditionKind,
    world: &World,
    system_index: usize,
    context: &mut RunContext,
) {
    match kind {
        ConditionKind::ResourceAdded(p) => {
            if let Some(tick) = p.added(world) {
                context.set_resource_added_cursor(system_index, p.type_id, tick);
            }
        }
        ConditionKind::ResourceChanged(p) => {
            if let Some(tick) = p.changed(world) {
                context.set_resource_changed_cursor(system_index, p.type_id, tick);
            }
        }
        ConditionKind::StateChanged(probe) => {
            if let Some(tick) = probe.tick(world) {
                context.set_state_transition_cursor(system_index, (probe.type_id)(), tick);
            }
        }
        ConditionKind::StatePendingOnce(probe) => {
            if let Some(tick) = probe.tick(world) {
                context.set_state_pending_cursor(system_index, (probe.type_id)(), tick);
            }
        }
        ConditionKind::And(children) | ConditionKind::Or(children) => {
            let [left, right] = children.as_ref();
            advance_kind_cursors(left, world, system_index, context);
            advance_kind_cursors(right, world, system_index, context);
        }
        _ => {}
    }
}

fn advance_kind_set_cursors(
    kind: &ConditionKind,
    world: &World,
    set_index: usize,
    context: &mut RunContext,
) {
    match kind {
        ConditionKind::ResourceAdded(p) => {
            if let Some(tick) = p.added(world) {
                context.set_resource_added_cursor_for_set(set_index, p.type_id, tick);
            }
        }
        ConditionKind::ResourceChanged(p) => {
            if let Some(tick) = p.changed(world) {
                context.set_resource_changed_cursor_for_set(set_index, p.type_id, tick);
            }
        }
        ConditionKind::StateChanged(probe) => {
            if let Some(tick) = probe.tick(world) {
                context.set_state_transition_cursor_for_set(set_index, (probe.type_id)(), tick);
            }
        }
        ConditionKind::StatePendingOnce(probe) => {
            if let Some(tick) = probe.tick(world) {
                context.set_state_pending_cursor_for_set(set_index, (probe.type_id)(), tick);
            }
        }
        ConditionKind::And(children) | ConditionKind::Or(children) => {
            let [left, right] = children.as_ref();
            advance_kind_set_cursors(left, world, set_index, context);
            advance_kind_set_cursors(right, world, set_index, context);
        }
        _ => {}
    }
}

impl core::fmt::Debug for Condition {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Condition")
    }
}

impl core::fmt::Display for ConditionError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ZeroPeriod => f.write_str("fixed-step cadence period must be nonzero"),
            Self::PeriodNotPowerOfTwo { period } => {
                write!(
                    f,
                    "fixed-step cadence period {period} is not a power of two"
                )
            }
            Self::PhaseOutOfRange { period, phase } => write!(
                f,
                "fixed-step cadence phase {phase} is outside period {period}"
            ),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConditionError {}

fn resource_tick_advanced(
    current: Option<ChangeTick>,
    cursor: impl FnOnce() -> ChangeTick,
) -> bool {
    current.is_some_and(|tick| tick > cursor())
}

fn state_tick_advanced(current: Option<ChangeTick>, cursor: impl FnOnce() -> ChangeTick) -> bool {
    current.is_some_and(|tick| tick > cursor())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::RunContext;
    use crate::time::ChangeTick;
    use crate::world::WorldBuilder;
    use alloc::string::ToString;

    #[derive(Clone)]
    struct Score(#[allow(dead_code)] i32);

    #[test]
    fn oversized_slot_is_an_unbound_hint_not_a_bound_miss() {
        let mut builder = WorldBuilder::new();
        builder.insert_resource(Score(1));
        let world = builder.build().expect("world");
        let owner = world.owner().token();
        let mut probe = ResourceProbe::new::<Score>();
        // Exercise the encoding boundary without allocating billions of slots.
        for huge in [u32::MAX as usize, usize::MAX] {
            probe.hint.bind(owner, Some(huge));
            assert_eq!(probe.hint.owner, 0);
            assert!(probe.exists(&world));
        }
    }

    #[test]
    fn fixed_step_mod_validates_binary_cadence() {
        assert_eq!(
            Condition::fixed_step_mod(0, 0).err(),
            Some(ConditionError::ZeroPeriod)
        );
        assert_eq!(
            Condition::fixed_step_mod(3, 0).err(),
            Some(ConditionError::PeriodNotPowerOfTwo { period: 3 })
        );
        assert_eq!(
            Condition::fixed_step_mod(4, 4).err(),
            Some(ConditionError::PhaseOutOfRange {
                period: 4,
                phase: 4,
            })
        );
        assert_eq!(
            ConditionError::ZeroPeriod.to_string(),
            "fixed-step cadence period must be nonzero"
        );
        assert!(ConditionError::PeriodNotPowerOfTwo { period: 3 }
            .to_string()
            .contains('3'));
        assert!(ConditionError::PhaseOutOfRange {
            period: 4,
            phase: 4
        }
        .to_string()
        .contains('4'));
    }

    #[test]
    fn fixed_step_mod_uses_zero_based_mask_and_is_false_outside_fixed_update() {
        let world = WorldBuilder::new().build().expect("world");
        let condition = Condition::fixed_step_mod(4, 0).expect("condition");
        let mut context = RunContext::new();
        assert!(!condition.evaluate(&world, 0, &context));

        for index in 0..8 {
            context.fixed_step = Some(crate::time::FixedStep {
                index,
                delta: core::time::Duration::from_millis(16),
                steps: 1,
            });
            assert_eq!(condition.evaluate(&world, 0, &context), index % 4 == 0);
            assert_eq!(
                condition.evaluate_for_set(&world, 0, &context),
                index % 4 == 0
            );
        }
    }

    #[test]
    fn resource_added_and_changed_advance_system_cursors() {
        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        let mut context = RunContext::new();

        assert!(!Condition::resource_added::<Score>().evaluate(&world, 0, &context));
        world.insert_resource(Score(1)).expect("insert");
        assert!(Condition::resource_added::<Score>().evaluate(&world, 0, &context));
        Condition::resource_added::<Score>().advance_cursors(&world, 0, &mut context);
        assert!(!Condition::resource_added::<Score>().evaluate(&world, 0, &context));

        world.insert_resource(Score(2)).expect("replace");
        assert!(Condition::resource_changed::<Score>().evaluate(&world, 1, &context));
        Condition::resource_changed::<Score>().advance_cursors(&world, 1, &mut context);
        assert!(!Condition::resource_changed::<Score>().evaluate(&world, 1, &context));
    }

    #[test]
    fn resource_added_evaluate_for_set_advances_set_cursors() {
        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        let mut context = RunContext::with_set_capacity(1);

        world.insert_resource(Score(1)).expect("insert");
        let condition = Condition::resource_added::<Score>();
        assert!(condition.evaluate_for_set(&world, 0, &context));
        condition.advance_set_cursors(&world, 0, &mut context);
        assert!(!condition.evaluate_for_set(&world, 0, &context));
    }

    #[test]
    fn and_or_combinators_delegate_cursor_advance() {
        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("build");
        let mut context = RunContext::new();
        world.insert_resource(Score(1)).expect("insert");

        let condition =
            Condition::resource_added::<Score>().and(Condition::resource_changed::<Score>());
        assert!(condition.evaluate(&world, 0, &context));
        condition.advance_cursors(&world, 0, &mut context);

        world.insert_resource(Score(2)).expect("change");
        let or_condition = Condition::never().or(Condition::resource_changed::<Score>());
        assert!(or_condition.evaluate(&world, 1, &context));
        or_condition.advance_set_cursors(&world, 1, &mut context);
        let tick = world
            .resource_changed_tick::<Score>()
            .expect("resource")
            .expect("tick");
        assert_eq!(
            context.resource_changed_cursor_for_set(1, core::any::TypeId::of::<Score>()),
            tick
        );
    }

    #[test]
    fn short_circuited_temporal_branch_samples_at_advance() {
        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        let mut world = builder.build().expect("world");
        let mut context = RunContext::with_set_capacity(1);

        let inert = Condition::always().or(Condition::never());
        let changed = Condition::resource_changed::<Score>();
        let gate = inert.clone().or(changed.clone()).and(inert);
        assert!(gate.evaluate(&world, 0, &context));
        assert!(gate.evaluate_for_set(&world, 0, &context));

        world.insert_resource(Score(1)).expect("insert after gates");
        assert!(changed.evaluate(&world, 0, &context));
        assert!(changed.evaluate_for_set(&world, 0, &context));
        gate.advance_cursors(&world, 0, &mut context);
        gate.advance_set_cursors(&world, 0, &mut context);
        assert!(!changed.evaluate(&world, 0, &context));
        assert!(!changed.evaluate_for_set(&world, 0, &context));
    }

    #[test]
    fn state_changed_condition_tracks_transitions() {
        use crate::state::State;

        let mut builder = WorldBuilder::new();
        builder.register_state::<u8>();
        let mut world = builder.build().expect("build");
        let mut context = RunContext::new();

        world.insert_resource(State::new(1u8)).expect("state");
        world
            .resource_mut::<State<u8>>()
            .expect("mut")
            .expect("present")
            .request(2)
            .expect("request");
        let tick = world.issue_change_tick_for_state().expect("tick");
        world
            .resource_mut::<State<u8>>()
            .expect("mut")
            .expect("present")
            .apply_pending(tick);

        let condition = Condition::state_changed::<u8>();
        assert!(condition.evaluate(&world, 0, &context));
        condition.advance_cursors(&world, 0, &mut context);
        assert!(!condition.evaluate(&world, 0, &context));
    }

    #[test]
    fn pending_once_set_gate_rearms_for_each_request_not_each_stage_pass() {
        use crate::schedule::{stage, System, SystemSet};
        use crate::time::FixedConfig;
        use crate::AppBuilder;
        use core::cell::RefCell;
        use core::time::Duration;

        let runs = Rc::new(RefCell::new(alloc::vec::Vec::new()));
        let mut builder = AppBuilder::new();
        builder
            .insert_state(1u8)
            .fixed(FixedConfig::new(Duration::from_millis(1)).expect("fixed"));
        // The exit-hook condition is internal; exercise its set-level execution
        // through the real runner rather than seeding cursor maps by hand.
        for label in ["first", "second"] {
            let set = SystemSet::new(label);
            builder.register_set(set.clone()).expect("set");
            builder
                .set_run_if(&set, Condition::state_pending_once::<u8>())
                .expect("gate");
            for member in ["a", "b"] {
                let seen = Rc::clone(&runs);
                builder
                    .add_system(
                        System::new(
                            alloc::format!("{label}-{member}"),
                            stage::FIXED_UPDATE,
                            move |world, _| {
                                let state = world.resource::<State<u8>>().unwrap().unwrap();
                                seen.borrow_mut().push((
                                    label,
                                    member,
                                    *state.current(),
                                    *state.pending().unwrap(),
                                ));
                            },
                        )
                        .in_set(&set),
                    )
                    .expect("system");
            }
        }
        builder
            .add_system(crate::state::apply::<u8>("apply", stage::UPDATE))
            .expect("apply");
        let mut app = builder.build().expect("app");

        app.update(0.003).expect("no request");
        assert!(runs.borrow().is_empty());
        for next in [2, 3] {
            app.world_mut()
                .resource_mut::<State<u8>>()
                .unwrap()
                .unwrap()
                .request(next)
                .expect("request");
            app.update(0.003)
                .expect("three substeps, one exit per member");
            app.update(0.003).expect("no pending request");
        }
        assert_eq!(
            &*runs.borrow(),
            &[
                ("first", "a", 1, 2),
                ("first", "b", 1, 2),
                ("second", "a", 1, 2),
                ("second", "b", 1, 2),
                ("first", "a", 2, 3),
                ("first", "b", 2, 3),
                ("second", "a", 2, 3),
                ("second", "b", 2, 3),
            ]
        );
    }

    #[test]
    fn resource_tick_advanced_helper() {
        let tick = ChangeTick::from_raw(5);
        assert!(!resource_tick_advanced(
            Some(ChangeTick::from_raw(4)),
            || tick
        ));
        assert!(resource_tick_advanced(
            Some(ChangeTick::from_raw(6)),
            || tick
        ));
        assert!(!resource_tick_advanced(None, || unreachable!()));
        assert!(!state_tick_advanced(Some(ChangeTick::from_raw(4)), || tick));
        assert!(state_tick_advanced(Some(ChangeTick::from_raw(6)), || tick));
        assert!(!state_tick_advanced(None, || unreachable!()));
    }

    #[test]
    fn evaluate_for_set_covers_exists_changed_state_and_combinators() {
        use crate::state::State;

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        builder.register_state::<u8>();
        let mut world = builder.build().expect("build");
        let mut context = RunContext::with_set_capacity(2);

        assert!(!Condition::resource_exists::<Score>().evaluate_for_set(&world, 0, &context));
        assert!(!Condition::never().evaluate_for_set(&world, 0, &context));
        assert!(Condition::always().evaluate_for_set(&world, 0, &context));

        world.insert_resource(Score(1)).expect("insert");
        assert!(Condition::resource_exists::<Score>().evaluate_for_set(&world, 0, &context));

        world.insert_resource(Score(2)).expect("change");
        let changed = Condition::resource_changed::<Score>();
        assert!(changed.evaluate_for_set(&world, 0, &context));
        changed.advance_set_cursors(&world, 0, &mut context);
        assert!(!changed.evaluate_for_set(&world, 0, &context));

        world.insert_resource(State::new(1u8)).expect("state");
        world
            .resource_mut::<State<u8>>()
            .expect("mut")
            .expect("present")
            .request(2)
            .expect("request");
        let tick = world.issue_change_tick_for_state().expect("tick");
        world
            .resource_mut::<State<u8>>()
            .expect("mut")
            .expect("present")
            .apply_pending(tick);
        let state_changed = Condition::state_changed::<u8>();
        assert!(state_changed.evaluate_for_set(&world, 1, &context));
        state_changed.advance_set_cursors(&world, 1, &mut context);
        assert!(!state_changed.evaluate_for_set(&world, 1, &context));

        let and = Condition::always().and(Condition::resource_exists::<Score>());
        assert!(and.evaluate_for_set(&world, 0, &context));
        let or = Condition::never().or(Condition::resource_exists::<Score>());
        assert!(or.evaluate_for_set(&world, 0, &context));

        let predicate = Condition::in_state(2u8);
        assert!(predicate.evaluate_for_set(&world, 0, &context));

        let and = Condition::resource_added::<Score>().and(Condition::resource_changed::<Score>());
        and.advance_cursors(&world, 0, &mut RunContext::new());
        and.advance_set_cursors(&world, 0, &mut context);
    }

    #[test]
    fn advancing_absent_temporal_values_leaves_cursors_at_zero() {
        use crate::state::State;
        use core::any::TypeId;

        let mut builder = WorldBuilder::new();
        builder.register_resource::<Score>();
        builder.register_state::<u8>();
        let world = builder.build().expect("build");
        let mut context = RunContext::with_set_capacity(1);

        let score = TypeId::of::<Score>();
        let state = TypeId::of::<State<u8>>();
        for condition in [
            Condition::resource_added::<Score>(),
            Condition::resource_changed::<Score>(),
            Condition::state_changed::<u8>(),
            Condition::state_pending_once::<u8>(),
        ] {
            condition.advance_cursors(&world, 0, &mut context);
            condition.advance_set_cursors(&world, 0, &mut context);
        }

        assert_eq!(context.resource_added_cursor(0, score), ChangeTick::ZERO);
        assert_eq!(context.resource_changed_cursor(0, score), ChangeTick::ZERO);
        assert_eq!(context.state_transition_cursor(0, state), ChangeTick::ZERO);
        assert_eq!(context.state_pending_cursor(0, state), ChangeTick::ZERO);
        assert_eq!(
            context.resource_added_cursor_for_set(0, score),
            ChangeTick::ZERO
        );
        assert_eq!(
            context.resource_changed_cursor_for_set(0, score),
            ChangeTick::ZERO
        );
        assert_eq!(
            context.state_transition_cursor_for_set(0, state),
            ChangeTick::ZERO
        );
    }
}
