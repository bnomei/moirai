use moirai::component::ComponentOptions;
use moirai::query::{QueryPolicy, QuerySpec, QueryWindow};
use moirai::world::{
    Bundle, BundleWriter, DynamicBundle, FlushError, World, WorldBuilder, WorldError,
};
use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Health(i32);

struct OwnedHealth {
    value: i32,
    drops: Rc<Cell<usize>>,
}

impl Drop for OwnedHealth {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

#[test]
fn entity_ids_reflect_committed_slots_including_empty_entities() {
    let mut world = WorldBuilder::new().build().unwrap();
    let first = world.spawn().unwrap();
    let second = world.spawn().unwrap();
    world.despawn(first).unwrap();
    let mut commands = world.commands().unwrap();
    let replacement = commands.spawn().unwrap();
    commands.despawn(second).unwrap();
    let third = commands.spawn().unwrap();
    assert!(world.entity_ids().eq([second]));
    world.flush().unwrap();
    assert_ne!(first, replacement);
    assert!(world.entity_ids().eq([replacement, third]));
}

#[test]
fn deferred_spawn_is_not_alive_until_flush() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");

    let entity = world
        .commands()
        .expect("commands")
        .spawn()
        .expect("reserve");
    assert!(!world.is_alive(entity));
    assert!(matches!(
        world.get::<Health>(entity),
        Err(WorldError::EntityNotLive { .. })
    ));

    world
        .commands()
        .expect("commands")
        .insert(entity, Health(3))
        .expect("queue");
    let report = world.flush().expect("flush");
    assert_eq!(report.commands_applied, 2);
    assert!(world.is_alive(entity));
    assert_eq!(
        world.get::<Health>(entity).expect("get").map(|h| h.0),
        Some(3)
    );
}

#[test]
fn failed_flush_releases_reservations() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let live = world.spawn().expect("live");

    let entity = world
        .commands()
        .expect("commands")
        .spawn()
        .expect("reserve");
    world
        .commands()
        .expect("commands")
        .despawn(live)
        .expect("queue first despawn");
    world
        .commands()
        .expect("commands")
        .despawn(live)
        .expect("queue duplicate despawn");
    assert!(matches!(world.flush(), Err(WorldError::Flush(_))));
    assert!(!world.is_alive(entity));
    assert!(!world.has_pending_commands());
}

#[test]
fn discard_releases_reserved_entities() {
    let mut world = WorldBuilder::new().build().expect("build");
    let entity = world
        .commands()
        .expect("commands")
        .spawn()
        .expect("reserve");
    world.discard_commands().expect("discard");
    assert!(!world.is_alive(entity));
    assert!(!world.has_pending_commands());
}

#[derive(Clone, Copy)]
struct Marker;

#[test]
fn deferred_tag_insert_via_commands() {
    use moirai::world::DynamicBundle;

    let mut builder = WorldBuilder::new();
    let tag = builder
        .register_component::<Marker>(ComponentOptions::tag())
        .expect("tag");
    let mut world = builder.build().expect("build");
    let mut bundle = DynamicBundle::new();
    bundle.push_tag(&tag).expect("push");
    let entity = world
        .commands()
        .expect("commands")
        .spawn_bundle(bundle)
        .expect("spawn");
    world.flush().expect("flush");
    assert!(world.has_tag(entity, &tag).expect("has"));
}

#[test]
fn deferred_remove_component_via_commands() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Health(1)).expect("insert");

    world
        .commands()
        .expect("commands")
        .remove::<Health>(entity)
        .expect("queue");
    world.flush().expect("flush");
    assert!(world.get::<Health>(entity).expect("get").is_none());
}

#[test]
fn deferred_insert_moves_a_non_clone_value_and_drops_it_once() {
    let drops = Rc::new(Cell::new(0));
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<OwnedHealth>(ComponentOptions::table())
        .expect("register");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");

    world
        .commands()
        .expect("commands")
        .insert(
            entity,
            OwnedHealth {
                value: 7,
                drops: Rc::clone(&drops),
            },
        )
        .expect("queue");
    assert_eq!(drops.get(), 0);
    world.flush().expect("flush");
    assert_eq!(
        world
            .get::<OwnedHealth>(entity)
            .expect("get")
            .expect("present")
            .value,
        7
    );
    assert_eq!(drops.get(), 0);

    world
        .commands()
        .expect("commands")
        .remove::<OwnedHealth>(entity)
        .expect("queue remove");
    world.flush().expect("flush remove");
    assert_eq!(drops.get(), 1);
}

#[test]
fn deferred_non_clone_values_drop_once_on_discard_and_failed_preflight() {
    let drops = Rc::new(Cell::new(0));
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<OwnedHealth>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let live = world.spawn().expect("live");

    world
        .commands()
        .expect("commands")
        .insert(
            live,
            OwnedHealth {
                value: 1,
                drops: Rc::clone(&drops),
            },
        )
        .expect("queue");
    world.discard_commands().expect("discard");
    assert_eq!(drops.get(), 1);

    world
        .commands()
        .expect("commands")
        .insert(
            live,
            OwnedHealth {
                value: 2,
                drops: Rc::clone(&drops),
            },
        )
        .expect("queue");
    world
        .commands()
        .expect("commands")
        .despawn(live)
        .expect("first despawn");
    world
        .commands()
        .expect("commands")
        .despawn(live)
        .expect("duplicate despawn");
    assert!(matches!(world.flush(), Err(WorldError::Flush(_))));
    assert_eq!(drops.get(), 2);
    assert!(!world.has_pending_commands());
}

#[test]
fn deferred_bundle_inserts_into_an_existing_entity() {
    let drops = Rc::new(Cell::new(0));
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("health");
    builder
        .register_component::<OwnedHealth>(ComponentOptions::table())
        .expect("owned");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");

    world
        .commands()
        .expect("commands")
        .insert_bundle(
            entity,
            (
                Health(9),
                OwnedHealth {
                    value: 11,
                    drops: Rc::clone(&drops),
                },
            ),
        )
        .expect("bundle");
    assert!(world.get::<Health>(entity).expect("health").is_none());

    let report = world.flush().expect("flush");
    assert_eq!(report.commands_applied, 2);
    assert_eq!(
        world.get::<Health>(entity).expect("health"),
        Some(&Health(9))
    );
    assert_eq!(
        world
            .get::<OwnedHealth>(entity)
            .expect("owned")
            .expect("present")
            .value,
        11
    );
    assert_eq!(drops.get(), 0);
}

#[test]
fn deferred_dynamic_bundle_inserts_into_an_existing_entity() {
    let mut builder = WorldBuilder::new();
    let tag = builder.register_tag("selected").expect("tag");
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("health");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");
    let mut bundle = DynamicBundle::new();
    bundle.push(&world, Health(4)).expect("health");
    bundle.push_tag(&tag).expect("tag");

    world
        .commands()
        .expect("commands")
        .insert_bundle(entity, bundle)
        .expect("bundle");
    world.flush().expect("flush");

    assert_eq!(
        world.get::<Health>(entity).expect("health"),
        Some(&Health(4))
    );
    assert!(world.has_tag(entity, &tag).expect("tag"));
}

struct RejectedExistingBundle {
    drops: Rc<Cell<usize>>,
}

impl Bundle for RejectedExistingBundle {
    fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
        writer.insert(DropTrackedForBundle { drops: self.drops })?;
        Err(WorldError::WrongStorageKind {
            name: String::from("reject bundle"),
        })
    }
}

struct DropTrackedForBundle {
    drops: Rc<Cell<usize>>,
}

impl Drop for DropTrackedForBundle {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

#[test]
fn rejected_existing_entity_bundle_leaves_the_batch_unchanged() {
    let drops = Rc::new(Cell::new(0));
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<DropTrackedForBundle>(ComponentOptions::sparse())
        .expect("tracked");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");

    for pending in [false, true] {
        let mut commands = world.commands().expect("commands");
        let reserved = pending.then(|| commands.spawn().expect("queue spawn"));
        let before = drops.get();
        let error = commands
            .insert_bundle(
                entity,
                RejectedExistingBundle {
                    drops: Rc::clone(&drops),
                },
            )
            .expect_err("reject");
        assert!(matches!(error, WorldError::WrongStorageKind { .. }));
        assert_eq!(drops.get(), before + 1);
        assert_eq!(world.has_pending_commands(), pending);
        world.flush().expect("flush original batch");
        if let Some(reserved) = reserved {
            assert!(world.is_alive(reserved));
        }
    }
}

#[test]
fn flush_rejects_the_batch_when_a_queued_target_has_died() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let other = world.spawn().expect("other");

    // A queued despawn shifts the index of the first invalid command.
    for (at_once, index, action) in [
        (true, 3, "insert"),
        (true, 3, "remove"),
        (true, 3, "despawn"),
        (false, 5, "insert"),
        (false, 5, "remove"),
        (false, 5, "despawn"),
    ] {
        let target = world.spawn().expect("target");
        let tick = world.change_tick();
        let mut commands = world.commands().expect("commands");
        let reserved = commands.spawn().expect("reserve");
        commands.insert(reserved, Health(1)).expect("queue");
        commands.insert(other, Health(2)).expect("queue");
        if !at_once {
            commands.despawn(target).expect("queue");
            commands.insert(reserved, Health(3)).expect("queue");
        }
        match action {
            "insert" => commands.insert(target, Health(4)),
            "remove" => commands.remove::<Health>(target),
            _ => commands.despawn(target),
        }
        .expect("still a valid target");
        if at_once {
            world.despawn(target).expect("despawn");
            // A new entity in the same slot does not stand in for the dead one.
            world.spawn().expect("reuse");
        }

        let detail = format!("{action} target is not live in batch");
        assert_eq!(
            world.flush(),
            Err(WorldError::Flush(FlushError::CommandValidation {
                index,
                detail
            }))
        );
        assert_eq!(world.change_tick(), tick);
        assert!(!world.has_pending_commands());
        assert!(!world.is_alive(reserved));
        assert_eq!(world.is_alive(target), !at_once);
        assert_eq!(world.get::<Health>(other), Ok(None));
    }

    // Another entity's death leaves the batch valid.
    let bystander = world.spawn().expect("bystander");
    let mut commands = world.commands().expect("commands");
    commands.insert(other, Health(5)).expect("queue");
    world.despawn(bystander).expect("despawn");
    assert_eq!(world.flush().expect("flush").commands_applied, 1);
    assert_eq!(world.get::<Health>(other), Ok(Some(&Health(5))));
}

#[test]
fn every_deferred_spawn_announces_its_table_components() {
    struct A;
    struct B;
    struct C;

    let mut builder = WorldBuilder::new();
    builder
        .register_component::<A>(ComponentOptions::table())
        .expect("a");
    builder
        .register_component::<B>(ComponentOptions::table())
        .expect("b");
    builder
        .register_component::<C>(ComponentOptions::sparse())
        .expect("c");
    let mut world = builder.build().expect("world");
    let start = moirai::EventReaderStart::OldestRetained;
    let mut readers = [
        world.on_add_reader::<A>(start).expect("a"),
        world.on_add_reader::<B>(start).expect("b"),
        world.on_add_reader::<C>(start).expect("c"),
    ];

    // Once the destination table is cached, filling a preallocated row must still emit additions.
    let mut spawned = Vec::new();
    for _ in 0..3 {
        let mut commands = world.commands().expect("commands");
        spawned.push(commands.spawn_bundle((A, B, C)).expect("spawn"));
        world.flush().expect("flush");
    }
    for reader in &mut readers {
        let mut announced = Vec::new();
        while let Some(event) = world.read_event(reader).expect("read") {
            announced.push(event.entity);
        }
        assert_eq!(announced, spawned);
    }
}

/// Records its number when it is dropped. `KIND` makes distinct component types.
struct Logged<const KIND: u8> {
    id: u32,
    panics: bool,
    log: Rc<RefCell<Vec<u32>>>,
}

impl<const KIND: u8> Drop for Logged<KIND> {
    fn drop(&mut self) {
        self.log.borrow_mut().push(self.id);
        if self.panics {
            panic!("value {} panics", self.id);
        }
    }
}

struct RejectedAfterThree(Rc<RefCell<Vec<u32>>>);

impl Bundle for RejectedAfterThree {
    fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
        writer.insert(logged::<1>(6, &self.0))?;
        writer.insert(logged::<0>(7, &self.0))?;
        writer.insert(logged::<1>(8, &self.0))?;
        Err(WorldError::WrongStorageKind {
            name: String::from("reject bundle"),
        })
    }
}

fn logged<const KIND: u8>(id: u32, log: &Rc<RefCell<Vec<u32>>>) -> Logged<KIND> {
    Logged {
        id,
        panics: false,
        log: Rc::clone(log),
    }
}

#[test]
fn queued_values_that_never_reach_the_world_drop_in_queue_order() {
    let log = Rc::new(RefCell::new(Vec::new()));
    let drops = || log.take();
    let build = || {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Logged<0>>(ComponentOptions::sparse())
            .expect("sparse");
        builder
            .register_component::<Logged<1>>(ComponentOptions::table())
            .expect("table");
        let mut world = builder.build().expect("build");
        let entity = world.spawn().expect("spawn");
        (world, entity)
    };
    // Two types take turns, so dropping one type after the other gives another order.
    let queue = |world: &mut World, entity, panicking: Option<u32>| {
        let mut commands = world.commands().expect("commands");
        for id in 1..=5 {
            let panics = panicking == Some(id);
            let log = Rc::clone(&log);
            if id == 1 || id == 4 {
                commands.insert(entity, Logged::<0> { id, panics, log })
            } else {
                commands.insert(entity, Logged::<1> { id, panics, log })
            }
            .expect("queue");
        }
    };

    let (mut world, entity) = build();
    queue(&mut world, entity, None);
    world.discard_commands().expect("discard");
    assert_eq!(drops(), [1, 2, 3, 4, 5]);

    // A panicking destructor does not keep the values behind it.
    queue(&mut world, entity, Some(2));
    catch_unwind(AssertUnwindSafe(|| world.discard_commands())).expect_err("value 2 panics");
    assert_eq!(drops(), [1, 2, 3, 4, 5]);
    assert!(!world.has_pending_commands());

    // A rejected bundle takes back its own values only.
    queue(&mut world, entity, None);
    world
        .commands()
        .expect("commands")
        .insert_bundle(entity, RejectedAfterThree(Rc::clone(&log)))
        .expect_err("reject");
    assert_eq!(drops(), [6, 7, 8]);
    world.flush().expect("flush");
    assert_eq!(drops(), [2, 1, 3]);
    assert_eq!(world.get::<Logged<0>>(entity).unwrap().unwrap().id, 4);
    assert_eq!(world.get::<Logged<1>>(entity).unwrap().unwrap().id, 5);

    // A replaced value that panics stops the commit in the middle.
    world.despawn(entity).expect("despawn");
    let entity = world.spawn().expect("spawn");
    let mut first = logged::<1>(9, &log);
    first.panics = true;
    world.insert(entity, first).expect("insert");
    drops();
    queue(&mut world, entity, None);
    catch_unwind(AssertUnwindSafe(|| world.flush())).expect_err("value 9 panics");
    assert_eq!(drops(), [9, 3, 4, 5]);
    assert_eq!(world.get::<Logged<0>>(entity).unwrap().unwrap().id, 1);
    assert!(!world.has_pending_commands());

    // The queue works again, and a world drops what is still queued.
    queue(&mut world, entity, None);
    world.flush().expect("flush");
    assert_eq!(world.get::<Logged<0>>(entity).unwrap().unwrap().id, 4);
    drops();
    let (mut world, entity) = build();
    queue(&mut world, entity, None);
    drop(world);
    assert_eq!(drops(), [1, 2, 3, 4, 5]);
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Left(u32);
#[derive(Clone, Copy, Debug, PartialEq)]
struct Right(u32);
#[derive(Clone, Copy, Debug, PartialEq)]
struct Heat(u32);
struct Marked;

#[test]
fn repeated_deferred_spawns_keep_every_value_with_its_entity() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Left>(ComponentOptions::table())
        .expect("left");
    builder
        .register_component::<Heat>(ComponentOptions::sparse())
        .expect("heat");
    let tag = builder
        .register_component::<Marked>(ComponentOptions::tag())
        .expect("tag");
    builder
        .register_component::<Right>(ComponentOptions::table())
        .expect("right");
    let mut world = builder.build().expect("build");

    let spec = QuerySpec::new().added::<Right>();
    let mut added_right = world
        .prepare_query1::<Right>(spec, QueryPolicy::Prepared)
        .expect("prepare");

    // Rounds repeat so that later spawns follow the paths that earlier ones created.
    for round in 0..4 {
        let mut expected = Vec::new();
        let mut commands = world.commands().expect("commands");
        for at in 0..5 {
            let n = round * 100 + at * 10;
            // Tags and sparse values come before, between and after the table components.
            let spawns = [
                commands.spawn_bundle((Marked, Right(n), Heat(n + 1), Left(n + 2))),
                commands.spawn_bundle((Left(n + 3), Marked, Right(n + 4))),
                commands.spawn_bundle((Heat(n + 5), Marked)),
                commands.spawn_bundle((Right(n + 6),)),
                commands.spawn_bundle((Left(n), Left(n + 7), Right(n + 8))),
            ];
            let [a, b, c, d, e] = spawns.map(|spawned| spawned.expect("queue"));
            // The same bundle leads to another table when more inserts follow it.
            if at == 3 {
                commands.insert(d, Left(n + 9)).expect("queue");
            }
            // An insert for an earlier entity does not belong to the last spawn.
            commands.insert(a, Heat(n + 9)).expect("queue");
            expected.extend([
                (a, Some(n + 2), Some(n), Some(n + 9), true),
                (b, Some(n + 3), Some(n + 4), None, true),
                (c, None, None, Some(n + 5), true),
                (d, (at == 3).then_some(n + 9), Some(n + 6), None, false),
                (e, Some(n + 7), Some(n + 8), None, false),
            ]);
        }
        let before = world.change_tick();
        world.flush().expect("flush");
        for &(entity, left, right, heat, marked) in &expected {
            assert_eq!(world.get(entity).unwrap().copied(), left.map(Left));
            assert_eq!(world.get(entity).unwrap().copied(), right.map(Right));
            assert_eq!(world.get(entity).unwrap().copied(), heat.map(Heat));
            assert_eq!(world.has_tag(entity, &tag).unwrap(), marked);
        }
        let added = added_right.iter(&mut world, QueryWindow::Since(before));
        let mut added: Vec<_> = added.expect("query").map(|(_, right)| right.0).collect();
        added.sort_unstable();
        let mut rights: Vec<_> = expected.iter().filter_map(|spawned| spawned.2).collect();
        rights.sort_unstable();
        assert_eq!(added, rights);
        for (entity, ..) in expected.into_iter().step_by(2) {
            world.despawn(entity).expect("despawn");
        }
    }
}
