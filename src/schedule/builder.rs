//! Authoring API that validates and compiles an ECS schedule against a [`World`].
//!
//! Resolves system ordering within stages, event producer/consumer reachability,
//! flush policy, fixed-update configuration, and execution-lease attachment before
//! returning an executable [`Schedule`].

use crate::event::EventRetention;
use crate::operation::StageOperation;
use crate::schedule::compiled::{CompiledSchedule, CompiledStage, CompiledSystem};
use crate::schedule::condition::Condition;
use crate::schedule::error::BuildError;
use crate::schedule::owner::{ExecutionLease, ScheduleOwner};
use crate::schedule::stage::{self, StageDescriptor};
use crate::schedule::system::{
    EventRoleKind, FlushMode, System, SystemBodySource, SystemData, SystemInitContext, SystemSet,
};
use crate::schedule::Schedule;
use crate::time::{FixedAccumulator, FixedConfig};
use crate::world::World;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BinaryHeap};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Reverse;

const LINEAR_NAME_LIMIT: usize = 64;

#[derive(Copy, Clone, Eq, PartialEq)]
struct StageOrdinal(usize);

struct RegisteredSystem {
    stage: StageOrdinal,
    data: SystemData,
}

impl core::ops::Deref for RegisteredSystem {
    type Target = SystemData;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

/// Authoring graph for a validated compiled schedule.
pub struct ScheduleBuilder {
    owner: ScheduleOwner,
    stages: Vec<StageDescriptor>,
    stage_index: BTreeMap<String, usize>,
    systems: Vec<RegisteredSystem>,
    // Empty through LINEAR_NAME_LIMIT; otherwise all registration ordinals sorted by name.
    systems_by_name: Vec<usize>,
    sets: BTreeMap<Box<str>, Condition>,
    set_ordering: Vec<(String, String)>,
    fixed_config: Option<FixedConfig>,
    default_update_flush: FlushMode,
}

impl ScheduleBuilder {
    /// Empty builder; stages and systems must be added explicitly.
    pub fn new() -> Self {
        Self {
            owner: ScheduleOwner::new(),
            stages: Vec::new(),
            stage_index: BTreeMap::new(),
            systems: Vec::new(),
            systems_by_name: Vec::new(),
            sets: BTreeMap::new(),
            set_ordering: Vec::new(),
            fixed_config: None,
            default_update_flush: FlushMode::Final,
        }
    }

    /// Preloads Startup, FixedUpdate, Update, and Render with stage-level Update flush.
    pub fn standard() -> Self {
        let mut builder = Self::new();
        builder.default_update_flush = FlushMode::Stage;
        builder
            .add_stage(stage::STARTUP, StageOperation::Update)
            .expect("builtin");
        builder
            .add_stage(stage::FIXED_UPDATE, StageOperation::Update)
            .expect("builtin");
        builder
            .add_stage(stage::UPDATE, StageOperation::Update)
            .expect("builtin");
        builder
            .add_stage(stage::RENDER, StageOperation::Render)
            .expect("builtin");
        builder
    }

    /// Registers a stage label for an operation.
    ///
    /// Duplicate labels must share the same operation. Built-in stage labels
    /// must use their canonical operation: Startup, FixedUpdate, and Update
    /// belong to Update; Render belongs to Render.
    pub fn add_stage(
        &mut self,
        label: impl Into<String>,
        operation: StageOperation,
    ) -> Result<(), BuildError> {
        let label = label.into();
        validate_builtin_stage_operation(&label, operation)?;
        if let Some(index) = self.stage_index.get(&label).copied() {
            let existing = &self.stages[index];
            if existing.operation != operation {
                return Err(BuildError::StageOperationMismatch { label });
            }
            return Ok(());
        }
        let flush_mode = match operation {
            StageOperation::Update => self.default_update_flush,
            StageOperation::Render => FlushMode::Final,
        };
        let index = self.stages.len();
        self.stages.push(StageDescriptor {
            label: label.clone(),
            operation,
            flush_mode,
        });
        self.stage_index.insert(label, index);
        Ok(())
    }

    /// Declares a system-set label with an always-on gate until [`Self::set_run_if`] replaces it.
    pub fn register_set(&mut self, set: SystemSet) -> Result<&mut Self, BuildError> {
        use alloc::collections::btree_map::Entry;
        match self.sets.entry(set.into_boxed_label()) {
            Entry::Vacant(slot) => {
                slot.insert(Condition::always());
            }
            Entry::Occupied(mut slot) => {
                drop(slot.insert(Condition::always()));
                return Err(BuildError::DuplicateSystemSet {
                    label: String::from(&**slot.key()),
                });
            }
        }
        Ok(self)
    }

    /// Sets when deferred commands flush for an Update or Render stage.
    pub fn set_stage_flush_mode(
        &mut self,
        label: impl AsRef<str>,
        mode: FlushMode,
    ) -> Result<&mut Self, BuildError> {
        let label = label.as_ref();
        let index =
            self.stage_index
                .get(label)
                .copied()
                .ok_or_else(|| BuildError::UnknownStage {
                    label: label.into(),
                })?;
        let operation = self.stages[index].operation;
        let valid = matches!(
            (operation, mode),
            (StageOperation::Update, FlushMode::Final | FlushMode::Stage)
                | (StageOperation::Render, FlushMode::Final)
        );
        if !valid {
            return Err(BuildError::InvalidStageFlushMode {
                label: label.into(),
                mode,
            });
        }
        self.stages[index].flush_mode = mode;
        Ok(self)
    }

    /// Gates every system in a registered set behind one shared condition.
    pub fn set_run_if(
        &mut self,
        set: &SystemSet,
        condition: Condition,
    ) -> Result<&mut Self, BuildError> {
        match self.sets.get_mut(set.label()) {
            Some(existing) => {
                *existing = condition;
                Ok(self)
            }
            None => Err(BuildError::UnknownSystemSet {
                label: set.label().into(),
            }),
        }
    }

    /// Orders all systems in `before` ahead of all systems in `after` within shared stages.
    pub fn order_set_before(
        &mut self,
        before: &SystemSet,
        after: &SystemSet,
    ) -> Result<&mut Self, BuildError> {
        self.ensure_registered_set(before)?;
        self.ensure_registered_set(after)?;
        self.set_ordering
            .push((before.label().into(), after.label().into()));
        Ok(self)
    }

    /// Convenience alias for [`Self::order_set_before`] with reversed arguments.
    pub fn order_set_after(
        &mut self,
        after: &SystemSet,
        before: &SystemSet,
    ) -> Result<&mut Self, BuildError> {
        self.order_set_before(before, after)
    }

    fn ensure_registered_set(&self, set: &SystemSet) -> Result<(), BuildError> {
        if self.sets.contains_key(set.label()) {
            Ok(())
        } else {
            Err(BuildError::UnknownSystemSet {
                label: set.label().into(),
            })
        }
    }

    /// Registers a system; stage, set membership, and flush mode are validated here.
    pub fn add_system(&mut self, system: System) -> Result<(), BuildError> {
        let stage_index = self
            .stage_index
            .get(&system.stage_label)
            .copied()
            .ok_or_else(|| BuildError::UnknownStage {
                label: system.stage_label.clone(),
            })?;
        let system = system.data;
        let duplicate = || BuildError::DuplicateSystemLabel {
            label: system.name.clone(),
        };
        let position = if self.systems_by_name.is_empty() {
            if self.systems.iter().any(|other| other.name == system.name) {
                return Err(duplicate());
            }
            None
        } else {
            match self
                .systems_by_name
                .binary_search_by(|&i| self.systems[i].name.cmp(&system.name))
            {
                Ok(_) => return Err(duplicate()),
                Err(position) => Some(position),
            }
        };
        validate_system_flush_mode(&system, self.stages[stage_index].operation)?;
        if let Some(set_label) = &system.in_set {
            if !self.sets.contains_key(set_label.as_str()) {
                return Err(BuildError::UnknownSystemSet {
                    label: set_label.clone(),
                });
            }
        }
        for set_label in system.before_sets.iter().chain(&system.after_sets) {
            if !self.sets.contains_key(set_label.as_str()) {
                return Err(BuildError::UnknownSystemSet {
                    label: set_label.clone(),
                });
            }
        }
        let index = self.systems.len();
        self.systems.push(RegisteredSystem {
            stage: StageOrdinal(stage_index),
            data: system,
        });
        if let Some(position) = position {
            self.systems_by_name.insert(position, index);
        } else if index == LINEAR_NAME_LIMIT {
            self.systems_by_name.extend(0..self.systems.len());
            self.systems_by_name
                .sort_unstable_by(|&a, &b| self.systems[a].name.cmp(&self.systems[b].name));
        }
        Ok(())
    }

    /// Enables fixed-timestep accumulation for systems in the FixedUpdate stage.
    pub fn fixed(&mut self, config: FixedConfig) -> &mut Self {
        self.fixed_config = Some(config);
        self
    }

    /// Compiles the graph, attaches the world execution lease, and returns a runnable schedule.
    ///
    /// Requires an idle, non-poisoned world with no pending commands or live lease.
    pub fn build(self, world: &mut World) -> Result<Schedule, BuildError> {
        if world.has_pending_commands() {
            return Err(BuildError::PendingCommands);
        }
        if !world.run_guard_is_idle() {
            return Err(BuildError::WorldRunning);
        }
        if world.is_mutation_poisoned() {
            return Err(BuildError::WorldMutationPoisoned);
        }
        world.prune_dead_execution_lease();
        if world.has_live_execution_lease() {
            return Err(BuildError::LiveLeaseAlreadyAttached);
        }

        for descriptor in &self.stages {
            validate_builtin_stage_operation(&descriptor.label, descriptor.operation)?;
        }

        let fixed_stage = self
            .stages
            .iter()
            .position(|stage| {
                stage.label == stage::FIXED_UPDATE && stage.operation == StageOperation::Update
            })
            .map(StageOrdinal);
        if self.fixed_config.is_none()
            && fixed_stage.is_some_and(|fixed| self.systems.iter().any(|s| s.stage == fixed))
        {
            return Err(BuildError::FixedUpdateWithoutConfig);
        }
        if self.fixed_config.is_some() && fixed_stage.is_none() {
            return Err(BuildError::FixedConfigWithoutFixedUpdate);
        }

        let mut stage_systems = vec![Vec::new(); self.stages.len()];
        for (index, system) in self.systems.iter().enumerate() {
            let stage_index = system.stage.0;
            stage_systems[stage_index].push(index);
            validate_system_flush_mode(system, self.stages[stage_index].operation)?;
            for label in system.before.iter().chain(&system.after) {
                resolve_system(&self.systems, &self.systems_by_name, label)?;
            }
            if system.before.contains(&system.name) || system.after.contains(&system.name) {
                return Err(BuildError::SelfEdge {
                    label: system.name.clone(),
                });
            }
            for set_label in system.before_sets.iter().chain(&system.after_sets) {
                if !self.sets.contains_key(set_label.as_str()) {
                    return Err(BuildError::UnknownSystemSet {
                        label: set_label.clone(),
                    });
                }
            }
        }

        let mut required_resources = Vec::<core::any::TypeId>::new();
        for system in &self.systems {
            for type_id in &system.required_resources {
                if required_resources.contains(type_id) {
                    continue;
                }
                if !world.resource_present(*type_id) {
                    return Err(BuildError::MissingRequiredResource {
                        name: world
                            .resource_type_name(*type_id)
                            .unwrap_or("<resource>")
                            .into(),
                    });
                }
                required_resources.push(*type_id);
            }
        }

        let ordering_edges = collect_ordering_edges(
            &self.systems,
            &self.sets,
            &self.set_ordering,
            &self.systems_by_name,
        )?;
        drop(self.systems_by_name);

        let mut compiled_stages = Vec::with_capacity(self.stages.len());
        let generation = 1u32;
        let lease = ExecutionLease::new();
        let mut indegree = Vec::new();
        if !ordering_edges.is_empty() {
            indegree.resize(self.systems.len(), 0);
            for &(_, to) in &ordering_edges {
                indegree[to] += 1;
            }
        }

        for (descriptor, stage_members) in self.stages.iter().zip(stage_systems) {
            let order =
                topological_sort(stage_members, &self.systems, &ordering_edges, &mut indegree)?;
            compiled_stages.push(CompiledStage {
                descriptor: descriptor.clone(),
                system_order: order,
                set_range: 0..0,
            });
        }

        let mut compiled_event_access =
            validate_event_roles(&self.systems, &self.stages, &ordering_edges, world)?.into_iter();

        let gated = self.sets.values().filter(|c| !c.is_always()).count();
        let mut set_conditions = Vec::with_capacity(gated);
        let mut set_index_map = BTreeMap::new();
        let mut cursor_range = gated..0;
        for (label, mut condition) in self.sets {
            if !condition.is_always() {
                condition.bind_resource_slots(world);
                if condition.has_cursors {
                    cursor_range.start = cursor_range.start.min(set_conditions.len());
                    cursor_range.end = set_conditions.len() + 1;
                }
                set_index_map.insert(label, set_conditions.len());
                set_conditions.push(condition);
            }
        }

        let mut empty_event_access = None;
        let mut compiled_systems = Vec::with_capacity(self.systems.len());
        for (
            index,
            RegisteredSystem {
                stage,
                data: mut system,
            },
        ) in self.systems.into_iter().enumerate()
        {
            for condition in &mut system.conditions {
                condition.bind_resource_slots(world);
            }
            let stage_index = stage.0;
            let in_set_index = system
                .in_set
                .as_deref()
                .and_then(|label| set_index_map.get(label).copied());
            if let Some(set_index) = in_set_index {
                let range = &mut compiled_stages[stage_index].set_range;
                if range.start == range.end {
                    *range = set_index..set_index + 1;
                } else {
                    range.start = range.start.min(set_index);
                    range.end = range.end.max(set_index + 1);
                }
            }
            let body = match system.body {
                SystemBodySource::Ready(body) => body,
                SystemBodySource::Initialize(initializer) => {
                    let mut context = SystemInitContext::new(world);
                    match initializer(&mut context) {
                        Ok(body) => body,
                        Err(detail) => {
                            return Err(BuildError::SystemInitialization {
                                system: system.name,
                                detail,
                            });
                        }
                    }
                }
            };
            compiled_systems.push(CompiledSystem {
                name: system.name,
                body,
                enabled: system.enabled,
                flush_mode: system.flush_mode,
                conditions: system.conditions.into_boxed_slice(),
                in_set_index,
                id: crate::schedule::system::SystemId::new(
                    self.owner.clone(),
                    index as u32,
                    generation,
                ),
                event_access: {
                    let access = compiled_event_access
                        .next()
                        .expect("validated system access");
                    if system.event_roles.is_empty() {
                        Rc::clone(empty_event_access.get_or_insert_with(|| Rc::new(access)))
                    } else {
                        Rc::new(access)
                    }
                },
            });
        }

        let update_stage_order = self
            .stages
            .iter()
            .enumerate()
            .filter(|(_, stage)| stage.operation == StageOperation::Update)
            .map(|(index, _)| index)
            .collect();
        let render_stage_order = self
            .stages
            .iter()
            .enumerate()
            .filter(|(_, stage)| stage.operation == StageOperation::Render)
            .map(|(index, _)| index)
            .collect();

        world.attach_execution_lease_with_locks(lease.downgrade(), required_resources);

        Ok(Schedule {
            compiled: CompiledSchedule {
                owner: self.owner,
                lease,
                generation,
                stages: compiled_stages,
                systems: compiled_systems,
                update_stage_order,
                render_stage_order,
                fixed_config: self.fixed_config,
                fixed_accumulator: FixedAccumulator::new(),
                startup_complete: false,
                set_conditions,
                cursor_range,
            },
        })
    }
}

fn validate_builtin_stage_operation(label: &str, actual: StageOperation) -> Result<(), BuildError> {
    let expected = match label {
        stage::STARTUP | stage::FIXED_UPDATE | stage::UPDATE => StageOperation::Update,
        stage::RENDER => StageOperation::Render,
        _ => return Ok(()),
    };
    if actual == expected {
        Ok(())
    } else {
        Err(BuildError::InvalidBuiltinStageOperation {
            label: label.into(),
            expected,
            actual,
        })
    }
}

#[derive(Clone)]
struct ResolvedEventRole {
    event_id: crate::event::EventId,
    event_name: &'static str,
    kind: EventRoleKind,
    external_source: bool,
}

fn validate_event_roles(
    systems: &[RegisteredSystem],
    stages: &[StageDescriptor],
    ordering_edges: &[(usize, usize)],
    world: &World,
) -> Result<Vec<crate::world::guard::EventAccess>, BuildError> {
    if systems.iter().all(|system| system.event_roles.is_empty()) {
        return Ok(vec![
            crate::world::guard::EventAccess::default();
            systems.len()
        ]);
    }

    let mut resolved = Vec::with_capacity(systems.len());
    let mut producers_by_event = BTreeMap::<usize, Vec<usize>>::new();
    for (system_index, system) in systems.iter().enumerate() {
        let stage_index = system.stage.0;
        let system_operation = stages[stage_index].operation;
        let mut roles = Vec::with_capacity(system.event_roles.len());
        for role in &system.event_roles {
            let event_id = match role.kind {
                EventRoleKind::Emits | EventRoleKind::Consumes => {
                    world.event_id_of_type(role.type_id)
                }
                EventRoleKind::ConsumesOnAdd => world.lifecycle_event_id(role.type_id, true),
                EventRoleKind::ConsumesOnRemove => world.lifecycle_event_id(role.type_id, false),
            }
            .ok_or_else(|| {
                if matches!(
                    role.kind,
                    EventRoleKind::ConsumesOnAdd | EventRoleKind::ConsumesOnRemove
                ) && world.registry_id_of_type(role.type_id).is_some()
                {
                    BuildError::ComponentLifecycleEventsDisabled {
                        system: system.name.clone(),
                        component: String::from(role.type_name),
                    }
                } else {
                    BuildError::UnregisteredEventRole {
                        system: system.name.clone(),
                        event: String::from(role.type_name),
                    }
                }
            })?;
            let options = world
                .event_options(&event_id)
                .expect("resolved event has registered options");
            let event_operation = match role.kind {
                EventRoleKind::ConsumesOnAdd | EventRoleKind::ConsumesOnRemove => {
                    Some(StageOperation::Update)
                }
                EventRoleKind::Emits | EventRoleKind::Consumes => match options.retention() {
                    EventRetention::Frame(operation) => Some(operation),
                    EventRetention::Manual | EventRetention::Bounded(_) => None,
                },
            };
            if let Some(event_operation) = event_operation {
                if event_operation != system_operation {
                    return Err(BuildError::EventOperationMismatch {
                        system: system.name.clone(),
                        event: String::from(role.type_name),
                        event_operation,
                        system_operation,
                    });
                }
            }
            if role.kind == EventRoleKind::Emits && !options.is_external_source() {
                let producers = producers_by_event.entry(event_id.index()).or_default();
                if producers.last() != Some(&system_index) {
                    producers.push(system_index);
                }
            }
            roles.push(ResolvedEventRole {
                event_id,
                event_name: role.type_name,
                kind: role.kind,
                external_source: options.is_external_source(),
            });
        }
        resolved.push(roles);
    }

    let mut reverse = None;
    for (consumer_index, roles) in resolved.iter().enumerate() {
        for consumer in roles {
            if consumer.kind != EventRoleKind::Consumes || consumer.external_source {
                continue;
            }
            let Some(producers) = producers_by_event.get(&consumer.event_id.index()) else {
                return Err(BuildError::MissingEventProducer {
                    system: systems[consumer_index].name.clone(),
                    event: consumer.event_name.into(),
                });
            };
            let consumer_stage = systems[consumer_index].stage.0;
            for &producer_index in producers {
                let producer_stage = systems[producer_index].stage.0;
                let precedes = if producer_stage != consumer_stage {
                    producer_stage < consumer_stage
                        && stages[producer_stage].operation == stages[consumer_stage].operation
                } else if ordering_edges.is_empty() {
                    false
                } else if ordering_edges
                    .binary_search(&(producer_index, consumer_index))
                    .is_ok()
                {
                    true
                } else {
                    reverse
                        .get_or_insert_with(|| ReversePaths::new(systems.len(), ordering_edges))
                        .reaches(producer_index, consumer_index)
                };
                if precedes {
                    continue;
                }
                return Err(BuildError::UnreachableEventProducer {
                    producer: systems[producer_index].name.clone(),
                    consumer: systems[consumer_index].name.clone(),
                    event: consumer.event_name.into(),
                });
            }
        }
    }

    Ok(resolved
        .into_iter()
        .zip(systems)
        .map(|(roles, system)| {
            if let [role] = roles.as_slice() {
                if role.kind == EventRoleKind::Emits {
                    return crate::world::guard::EventAccess::SingleEmit(
                        system.event_roles[0].type_id,
                        role.event_id.clone(),
                    );
                }
            }
            let emitted = roles
                .iter()
                .filter(|role| role.kind == EventRoleKind::Emits)
                .map(|role| role.event_id.clone())
                .collect();
            let consumed = roles
                .iter()
                .filter(|role| role.kind != EventRoleKind::Emits)
                .map(|role| role.event_id.clone())
                .collect();
            crate::world::guard::EventAccess::new(emitted, consumed)
        })
        .collect())
}

struct ReversePaths {
    incoming: Vec<(usize, usize)>,
    marked_for: Vec<usize>,
    pending: Vec<usize>,
    consumer: Option<usize>,
}

impl ReversePaths {
    fn new(system_count: usize, edges: &[(usize, usize)]) -> Self {
        let mut incoming: Vec<_> = edges.iter().map(|&(from, to)| (to, from)).collect();
        incoming.sort_unstable();
        Self {
            incoming,
            marked_for: vec![usize::MAX; system_count],
            pending: Vec::new(),
            consumer: None,
        }
    }

    fn reaches(&mut self, producer: usize, consumer: usize) -> bool {
        // Each consumer is visited in one contiguous group, so its index is a unique stamp.
        if self.consumer != Some(consumer) {
            self.consumer = Some(consumer);
            self.pending.push(consumer);
            while let Some(current) = self.pending.pop() {
                let first = self.incoming.partition_point(|&(to, _)| to < current);
                for &(to, from) in &self.incoming[first..] {
                    if to != current {
                        break;
                    }
                    // Mark only after following an edge: a zero-length path does not qualify.
                    if self.marked_for[from] != consumer {
                        self.marked_for[from] = consumer;
                        self.pending.push(from);
                    }
                }
            }
        }
        self.marked_for[producer] == consumer
    }
}

fn validate_system_flush_mode(
    system: &SystemData,
    operation: StageOperation,
) -> Result<(), BuildError> {
    let valid = matches!(system.flush_mode, FlushMode::Final)
        || matches!(
            (operation, system.flush_mode),
            (StageOperation::Update, FlushMode::AfterSystem)
        );
    if valid {
        Ok(())
    } else {
        Err(BuildError::InvalidSystemFlushMode {
            label: system.name.clone(),
            mode: system.flush_mode,
        })
    }
}

fn resolve_system(
    systems: &[RegisteredSystem],
    by_name: &[usize],
    label: &str,
) -> Result<usize, BuildError> {
    let ordinal = if by_name.is_empty() {
        systems.iter().position(|system| system.name == label)
    } else {
        by_name
            .binary_search_by(|&i| systems[i].name.as_str().cmp(label))
            .ok()
            .map(|pos| by_name[pos])
    };
    ordinal.ok_or_else(|| BuildError::UnknownSystem {
        label: label.into(),
    })
}

fn collect_ordering_edges(
    systems: &[RegisteredSystem],
    sets: &BTreeMap<Box<str>, Condition>,
    set_ordering: &[(String, String)],
    by_name: &[usize],
) -> Result<Vec<(usize, usize)>, BuildError> {
    let mut edges = Vec::new();
    let members = core::cell::OnceCell::new();
    let members_of = |label: &str| -> &[usize] {
        let members = members.get_or_init(|| {
            let mut by_label = BTreeMap::<&str, Vec<usize>>::new();
            for (before, after) in set_ordering {
                by_label.entry(before).or_default();
                by_label.entry(after).or_default();
            }
            for system in systems {
                for label in system.before_sets.iter().chain(&system.after_sets) {
                    by_label.entry(label).or_default();
                }
            }
            for (index, system) in systems.iter().enumerate() {
                if let Some(rows) = system
                    .in_set
                    .as_deref()
                    .and_then(|label| by_label.get_mut(label))
                {
                    rows.push(index);
                }
            }
            by_label
        });
        members.get(label).map_or(&[], Vec::as_slice)
    };

    for (system_index, system) in systems.iter().enumerate() {
        for before in &system.before {
            let target = resolve_system(systems, by_name, before)?;
            push_ordering_edge(&mut edges, system_index, target, systems)?;
        }
        for after in &system.after {
            let source = resolve_system(systems, by_name, after)?;
            push_ordering_edge(&mut edges, source, system_index, systems)?;
        }
        for before_set in &system.before_sets {
            ensure_set_label(sets, before_set)?;
            for &target in members_of(before_set) {
                push_ordering_edge(&mut edges, system_index, target, systems)?;
            }
        }
        for after_set in &system.after_sets {
            ensure_set_label(sets, after_set)?;
            for &source in members_of(after_set) {
                push_ordering_edge(&mut edges, source, system_index, systems)?;
            }
        }
    }

    for (before_set, after_set) in set_ordering {
        ensure_set_label(sets, before_set)?;
        ensure_set_label(sets, after_set)?;
        for &source in members_of(before_set) {
            for &target in members_of(after_set) {
                push_ordering_edge(&mut edges, source, target, systems)?;
            }
        }
    }

    edges.sort_unstable();
    edges.dedup();
    Ok(edges)
}

fn ensure_set_label(sets: &BTreeMap<Box<str>, Condition>, label: &str) -> Result<(), BuildError> {
    if sets.contains_key(label) {
        Ok(())
    } else {
        Err(BuildError::UnknownSystemSet {
            label: label.into(),
        })
    }
}

fn push_ordering_edge(
    edges: &mut Vec<(usize, usize)>,
    from: usize,
    to: usize,
    systems: &[RegisteredSystem],
) -> Result<(), BuildError> {
    if from == to {
        return Err(BuildError::SelfEdge {
            label: systems[from].name.clone(),
        });
    }
    if systems[from].stage != systems[to].stage {
        return Err(BuildError::CrossStageSystemEdge {
            from: systems[from].name.clone(),
            to: systems[to].name.clone(),
        });
    }
    edges.push((from, to));
    Ok(())
}

impl Default for ScheduleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic Kahn sort: ready nodes are always taken in ascending index order.
fn topological_sort(
    stage_members: Vec<usize>,
    systems: &[RegisteredSystem],
    ordering_edges: &[(usize, usize)],
    indegree: &mut [usize],
) -> Result<Vec<usize>, BuildError> {
    // Members are in registration order; validated edges connect distinct stage peers.
    if ordering_edges.is_empty() || stage_members.iter().all(|&i| indegree[i] == 0) {
        return Ok(stage_members);
    }

    let mut ready: BinaryHeap<_> = stage_members
        .iter()
        .copied()
        .filter(|&i| indegree[i] == 0)
        .map(Reverse)
        .collect();

    let mut order = Vec::with_capacity(stage_members.len());
    while let Some(Reverse(index)) = ready.pop() {
        order.push(index);
        // collect_ordering_edges sorts by (from, to), so successors are contiguous.
        let first = ordering_edges.partition_point(|&(from, _)| from < index);
        for (from, to) in &ordering_edges[first..] {
            if *from != index {
                break;
            }
            let entry = &mut indegree[*to];
            *entry -= 1;
            if *entry == 0 {
                ready.push(Reverse(*to));
            }
        }
    }

    if order.len() != stage_members.len() {
        let path = stage_members
            .iter()
            .map(|index| systems[*index].name.clone())
            .collect();
        return Err(BuildError::Cycle { path });
    }

    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::time::ChangeTick;
    use crate::world::WorldBuilder;
    use crate::StageOperation;

    fn registered(system: System, index: usize) -> RegisteredSystem {
        RegisteredSystem {
            data: system.data,
            stage: StageOrdinal(index),
        }
    }

    #[test]
    fn build_rejects_running_world() {
        let mut world = WorldBuilder::new().build().expect("world");
        world.begin_run(StageOperation::Update).expect("begin");
        assert!(matches!(
            ScheduleBuilder::standard().build(&mut world),
            Err(BuildError::WorldRunning)
        ));
        world.end_run();
    }

    #[test]
    fn build_rejects_poisoned_world() {
        #[derive(Clone, Copy)]
        struct Health;

        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Health>(ComponentOptions::sparse())
            .expect("component");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("entity");
        world.insert(entity, Health).expect("seed");
        world.set_change_tick_for_test(ChangeTick::from_raw(u64::MAX - 1));
        world.insert(entity, Health).expect("consume last tick");
        let _ = world.insert(entity, Health);

        assert!(world.is_mutation_poisoned());
        assert!(matches!(
            ScheduleBuilder::standard().build(&mut world),
            Err(BuildError::WorldMutationPoisoned)
        ));
    }

    #[test]
    fn registration_rejects_duplicates_and_build_uses_registration_ordinals() {
        for count in [64, 65, 66] {
            let mut builder = ScheduleBuilder::new();
            builder
                .add_stage(stage::UPDATE, StageOperation::Update)
                .unwrap();
            let system = |name| System::new(name, stage::UPDATE, |_, _| {});
            builder.add_system(system(String::from("a"))).unwrap();
            builder
                .add_system(system(String::from("z")).before("a").after("m"))
                .unwrap();
            for i in 2..count - 1 {
                builder.add_system(system(alloc::format!("f{i}"))).unwrap();
            }
            builder.add_system(system(String::from("m"))).unwrap();
            assert_eq!(
                builder.add_system(system(String::from("m"))),
                Err(BuildError::DuplicateSystemLabel { label: "m".into() })
            );

            let mut world = WorldBuilder::new().build().unwrap();
            let schedule = builder.build(&mut world).unwrap();
            let expected: Vec<usize> = (2..count).chain([1, 0]).collect();
            assert_eq!(schedule.compiled.stages[0].system_order, expected);
        }
    }

    #[test]
    fn build_detects_fixed_update_without_config_when_add_system_validation_bypassed() {
        let mut world = WorldBuilder::new().build().expect("world");
        let mut builder = ScheduleBuilder::new();
        builder
            .add_stage(stage::FIXED_UPDATE, StageOperation::Update)
            .expect("stage");
        builder.systems.push(registered(
            System::new("fixed", stage::FIXED_UPDATE, |_world, _dt| {}),
            0,
        ));
        assert!(matches!(
            builder.build(&mut world),
            Err(BuildError::FixedUpdateWithoutConfig)
        ));
    }

    #[test]
    fn builtin_stage_labels_require_their_canonical_operations() {
        for (label, actual, expected) in [
            (
                stage::STARTUP,
                StageOperation::Render,
                StageOperation::Update,
            ),
            (
                stage::FIXED_UPDATE,
                StageOperation::Render,
                StageOperation::Update,
            ),
            (
                stage::UPDATE,
                StageOperation::Render,
                StageOperation::Update,
            ),
            (
                stage::RENDER,
                StageOperation::Update,
                StageOperation::Render,
            ),
        ] {
            for mut builder in [ScheduleBuilder::new(), ScheduleBuilder::standard()] {
                assert_eq!(
                    builder.add_stage(label, actual),
                    Err(BuildError::InvalidBuiltinStageOperation {
                        label: label.into(),
                        expected,
                        actual,
                    })
                );
            }
        }
    }

    #[test]
    fn build_rechecks_builtin_stage_operations() {
        let mut world = WorldBuilder::new().build().expect("world");
        let mut builder = ScheduleBuilder::new();
        builder.stages.push(StageDescriptor {
            label: stage::FIXED_UPDATE.into(),
            operation: StageOperation::Render,
            flush_mode: FlushMode::Final,
        });
        builder.stage_index.insert(stage::FIXED_UPDATE.into(), 0);

        assert!(matches!(
            builder.build(&mut world),
            Err(BuildError::InvalidBuiltinStageOperation {
                expected: StageOperation::Update,
                actual: StageOperation::Render,
                ..
            })
        ));
    }

    #[test]
    fn topological_sort_rejects_unknown_before_and_after_edges() {
        let sets = BTreeMap::new();
        let systems = vec![registered(
            System::new("leaf", stage::UPDATE, |_world, _dt| {}).before("ghost"),
            0,
        )];
        assert!(matches!(
            collect_ordering_edges(&systems, &sets, &[], &[]),
            Err(BuildError::UnknownSystem { label })
                if label == "ghost"
        ));

        let systems = vec![registered(
            System::new("leaf", stage::UPDATE, |_world, _dt| {}).after("missing"),
            0,
        )];
        assert!(matches!(
            collect_ordering_edges(&systems, &sets, &[], &[]),
            Err(BuildError::UnknownSystem { label })
                if label == "missing"
        ));
    }

    #[test]
    fn builder_reports_unknown_sets_and_invalid_flush_modes() {
        let mut builder = ScheduleBuilder::standard();
        assert!(matches!(
            builder.set_stage_flush_mode("missing", FlushMode::Final),
            Err(BuildError::UnknownStage { .. })
        ));
        assert!(matches!(
            builder.set_stage_flush_mode(stage::RENDER, FlushMode::Stage),
            Err(BuildError::InvalidStageFlushMode { .. })
        ));

        let missing = SystemSet::new("missing");
        assert!(matches!(
            builder.add_system(
                System::new("member", stage::UPDATE, |_world, _dt| {}).in_set(&missing)
            ),
            Err(BuildError::UnknownSystemSet { .. })
        ));
        assert!(matches!(
            builder.add_system(
                System::new("before", stage::UPDATE, |_world, _dt| {}).before_set(&missing)
            ),
            Err(BuildError::UnknownSystemSet { .. })
        ));
    }

    #[test]
    fn internal_ordering_helpers_cover_cycles_unknown_sets_and_invalid_edges() {
        let mut paths = ReversePaths::new(3, &[(0, 1), (1, 0)]);
        assert!(paths.reaches(0, 0));
        assert!(!paths.reaches(2, 0));
        assert!(!paths.reaches(0, 2));
        assert!(!paths.reaches(2, 2));

        let sets = BTreeMap::new();
        assert!(matches!(
            ensure_set_label(&sets, "missing"),
            Err(BuildError::UnknownSystemSet { .. })
        ));

        let systems = vec![
            registered(System::new("update", stage::UPDATE, |_world, _dt| {}), 0),
            registered(System::new("render", stage::RENDER, |_world, _dt| {}), 1),
        ];
        assert!(matches!(
            push_ordering_edge(&mut Vec::new(), 0, 0, &systems),
            Err(BuildError::SelfEdge { .. })
        ));
        assert!(matches!(
            push_ordering_edge(&mut Vec::new(), 0, 1, &systems),
            Err(BuildError::CrossStageSystemEdge { .. })
        ));
        assert!(matches!(
            validate_system_flush_mode(
                &System::new("render", stage::RENDER, |_world, _dt| {})
                    .flush_after()
                    .data,
                StageOperation::Render,
            ),
            Err(BuildError::InvalidSystemFlushMode { .. })
        ));
    }

    #[test]
    fn build_rechecks_unknown_before_set_when_validation_is_bypassed() {
        let mut world = WorldBuilder::new().build().expect("world");
        let missing = SystemSet::new("missing");
        let mut builder = ScheduleBuilder::standard();
        builder.systems.push(registered(
            System::new("bypassed", stage::UPDATE, |_world, _dt| {}).before_set(&missing),
            2,
        ));
        assert!(matches!(
            builder.build(&mut world),
            Err(BuildError::UnknownSystemSet { .. })
        ));
    }

    #[test]
    fn build_deduplicates_present_required_resource_locks() {
        #[derive(Clone)]
        struct SharedResource;

        let mut world_builder = WorldBuilder::new();
        world_builder.register_resource::<SharedResource>();
        let mut world = world_builder.build().expect("world");
        world
            .insert_resource(SharedResource)
            .expect("insert resource");

        let mut builder = ScheduleBuilder::standard();
        builder
            .add_system(
                System::new("first", stage::UPDATE, |_world, _dt| {})
                    .requires_resource::<SharedResource>(),
            )
            .expect("first");
        builder
            .add_system(
                System::new("second", stage::UPDATE, |_world, _dt| {})
                    .requires_resource::<SharedResource>(),
            )
            .expect("second");

        builder.build(&mut world).expect("schedule");
    }
}
