use moirai::component::ComponentOptions;
use moirai::query::{QueryPolicy, QuerySpec, QueryWindow};
use moirai::world::{Bundle, BundleWriter, DynamicBundle, World, WorldBuilder, WorldError};
use moirai::EntityId;
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Position(i32);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Velocity(i32);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Mass(i32);

struct UnrelatedTable;

struct NonCloneTable(Box<i32>);

struct NonCloneSparse(Box<i32>);

struct IdentityTracked {
    token: Box<u64>,
    clones: Rc<Cell<usize>>,
    drops: Rc<Cell<usize>>,
}

impl Clone for IdentityTracked {
    fn clone(&self) -> Self {
        self.clones.set(self.clones.get() + 1);
        Self {
            token: Box::new(*self.token),
            clones: Rc::clone(&self.clones),
            drops: Rc::clone(&self.drops),
        }
    }
}

impl Drop for IdentityTracked {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

#[test]
fn spawn_bundle_with_table_components() {
    let mut builder = WorldBuilder::new();
    let position = builder
        .register_component::<Position>(ComponentOptions::table())
        .expect("position");
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .expect("velocity");
    assert_eq!(
        builder
            .register_component::<Position>(ComponentOptions::table())
            .unwrap(),
        position
    );
    let mut world = builder.build().expect("build");

    let entity = world
        .spawn_bundle((Position(1), Velocity(2)))
        .expect("spawn bundle");
    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get position")
            .map(|p| p.0),
        Some(1)
    );
    assert_eq!(
        world
            .get::<Velocity>(entity)
            .expect("get velocity")
            .map(|v| v.0),
        Some(2)
    );
}

#[test]
fn tuple_and_dynamic_bundles_spawn_non_clone_values() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<NonCloneTable>(ComponentOptions::table())
        .expect("table");
    builder
        .register_component::<NonCloneSparse>(ComponentOptions::sparse())
        .expect("sparse");
    let mut world = builder.build().expect("build");

    let tuple_entity = world
        .spawn_bundle((NonCloneTable(Box::new(1)), NonCloneSparse(Box::new(2))))
        .expect("tuple bundle");
    assert_eq!(
        *world
            .get::<NonCloneTable>(tuple_entity)
            .expect("get")
            .expect("present")
            .0,
        1
    );

    let mut dynamic = DynamicBundle::new();
    dynamic
        .push(&world, NonCloneTable(Box::new(3)))
        .expect("dynamic table");
    dynamic
        .push(&world, NonCloneSparse(Box::new(4)))
        .expect("dynamic sparse");
    let dynamic_entity = world.spawn_bundle(dynamic).expect("dynamic bundle");
    assert_eq!(
        *world
            .get::<NonCloneSparse>(dynamic_entity)
            .expect("get")
            .expect("present")
            .0,
        4
    );
}

#[test]
fn exact_table_mutation_reads_the_requested_rows_across_migrations() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Mass>(ComponentOptions::table())
        .unwrap();
    let mut world = builder.build().unwrap();
    let ids: Vec<_> = (0..5)
        .map(|i| world.spawn_bundle((Position(i), Velocity(10 + i))).unwrap())
        .collect();
    world.insert(ids[1], Mass(7)).unwrap();
    world.insert(ids[3], Mass(9)).unwrap();
    let order = [4, 0, 3, 1, 2].map(|i| ids[i]);
    let spec =
        QuerySpec::new().exact_ids(order.to_vec(), moirai::ExactIdPolicy::ErrorOnUnavailable);
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared)
        .unwrap();
    let mut visited = Vec::new();
    query
        .for_each_mut_read(&mut world, QueryWindow::All, |id, p, v| {
            visited.push(id);
            p.0 += v.0;
            Ok(())
        })
        .unwrap();
    assert_eq!(visited, order);
    for (i, id) in ids.into_iter().enumerate() {
        assert_eq!(
            world.get::<Position>(id).unwrap(),
            Some(&Position(10 + 2 * i as i32))
        );
    }
}

/// A component whose drop panics when told to.
struct Fragile(bool);

impl Drop for Fragile {
    fn drop(&mut self) {
        if self.0 {
            panic!("component drop");
        }
    }
}

/// Table columns registered on both sides of the fragile component.
fn fragile_world(fragile: ComponentOptions) -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .unwrap();
    builder.register_component::<Fragile>(fragile).unwrap();
    builder
        .register_component::<Rc<()>>(ComponentOptions::table())
        .unwrap();
    builder.build().unwrap()
}

fn positions_joined_with<T: 'static>(world: &mut World) -> Vec<(EntityId, i32)> {
    let mut query = world
        .prepare_query2::<Position, T>(QuerySpec::new(), QueryPolicy::Prepared)
        .unwrap();
    let mut seen = Vec::new();
    query
        .for_each_mut_read(world, QueryWindow::All, |entity, position, _| {
            seen.push((entity, position.0));
            Ok(())
        })
        .unwrap();
    seen.sort_unstable_by_key(|&(_, position)| position);
    seen
}

#[test]
fn a_component_drop_that_panics_during_despawn_leaves_the_table_consistent() {
    let mut world = fragile_world(ComponentOptions::table());
    let held = Rc::new(());
    let doomed = world
        .spawn_bundle((Position(1), Fragile(true), Rc::clone(&held)))
        .unwrap();
    let kept = world
        .spawn_bundle((Position(2), Fragile(false), Rc::clone(&held)))
        .unwrap();

    assert!(catch_unwind(AssertUnwindSafe(|| world.despawn(doomed))).is_err());
    assert_eq!(Rc::strong_count(&held), 2, "later columns are released too");
    assert_eq!(world.get::<Position>(doomed).unwrap(), None);
    assert_eq!(world.get::<Position>(kept).unwrap(), Some(&Position(2)));

    world.despawn(doomed).expect("despawn again");
    assert!(!world.is_alive(doomed));
    let later = world
        .spawn_bundle((Position(3), Fragile(false), Rc::clone(&held)))
        .unwrap();
    let expected = [(kept, 2), (later, 3)];
    assert_eq!(positions_joined_with::<Fragile>(&mut world), expected);
    assert_eq!(positions_joined_with::<Rc<()>>(&mut world), expected);
}

#[test]
fn a_component_drop_that_panics_during_deferred_removal_keeps_the_other_components() {
    for options in [ComponentOptions::table(), ComponentOptions::sparse()] {
        removal_survives_a_panicking_drop(fragile_world(options));
    }
}

fn removal_survives_a_panicking_drop(mut world: World) {
    let held = Rc::new(());
    let changed = world
        .spawn_bundle((Position(1), Fragile(true), Rc::clone(&held)))
        .unwrap();
    let kept = world
        .spawn_bundle((Position(2), Fragile(false), Rc::clone(&held)))
        .unwrap();
    let mut fragile = world
        .prepare_query1::<Fragile>(QuerySpec::new(), QueryPolicy::Membership)
        .unwrap();
    let count = fragile.iter(&mut world, QueryWindow::All).unwrap().count();
    assert_eq!(count, 2);

    let mut commands = world.commands().unwrap();
    commands.remove::<Fragile>(changed).unwrap();
    assert!(catch_unwind(AssertUnwindSafe(|| world.flush())).is_err());
    assert!(world.get::<Fragile>(changed).unwrap().is_none());
    assert_eq!(Rc::strong_count(&held), 3);
    let expected = [(changed, 1), (kept, 2)];
    assert_eq!(positions_joined_with::<Rc<()>>(&mut world), expected);
    let mut visited = Vec::new();
    fragile
        .for_each_mut(&mut world, QueryWindow::All, |entity, _| {
            visited.push(entity);
            Ok(())
        })
        .expect("the cached membership forgets the removed component");
    assert_eq!(visited, [kept]);

    world.insert(changed, Fragile(false)).unwrap();
    assert_eq!(positions_joined_with::<Fragile>(&mut world), expected);
}

#[test]
fn a_replaced_value_that_panics_inside_a_spawn_leaves_the_table_consistent() {
    for options in [ComponentOptions::table(), ComponentOptions::sparse()] {
        let mut world = fragile_world(options);
        let held = Rc::new(());
        // Cache the table transitions before triggering the panic during a deferred spawn.
        let kept = world
            .spawn_bundle((Position(1), Fragile(false), Rc::clone(&held)))
            .unwrap();
        let other = world.spawn_bundle((Position(0), Fragile(false))).unwrap();
        world.remove::<Fragile>(other).unwrap();
        world.insert(other, Rc::clone(&held)).unwrap();
        world.despawn(other).unwrap();

        let mut commands = world.commands().unwrap();
        let broken = commands.spawn_bundle((Position(2), Fragile(true))).unwrap();
        commands.insert(broken, Fragile(false)).unwrap();
        commands.insert(broken, Rc::clone(&held)).unwrap();
        assert!(catch_unwind(AssertUnwindSafe(|| world.flush())).is_err());
        assert_eq!(world.get::<Position>(broken).unwrap(), Some(&Position(2)));
        assert_eq!(world.get::<Rc<()>>(broken).unwrap(), None);

        let later = world
            .spawn_bundle((Position(3), Fragile(false), Rc::clone(&held)))
            .unwrap();
        world.insert(broken, Rc::clone(&held)).unwrap();
        let expected = [(kept, 1), (broken, 2), (later, 3)];
        assert_eq!(positions_joined_with::<Rc<()>>(&mut world), expected);
        assert_eq!(positions_joined_with::<Fragile>(&mut world), expected);

        // The same happens in a direct spawn, however often its bundle was spawned before.
        for panics in [false, false, false, true] {
            let bundle = (
                Position(4),
                Fragile(panics),
                Fragile(false),
                Rc::clone(&held),
            );
            match catch_unwind(AssertUnwindSafe(|| world.spawn_bundle(bundle))) {
                Ok(spawned) => world.despawn(spawned.unwrap()).unwrap(),
                Err(_) => assert!(panics),
            }
        }
        assert_eq!(positions_joined_with::<Rc<()>>(&mut world), expected);
        let fragile = positions_joined_with::<Fragile>(&mut world);
        assert_eq!((fragile.len(), fragile[3].1), (4, 4));
        world.despawn(fragile[3].0).unwrap();
        assert_eq!(positions_joined_with::<Fragile>(&mut world), expected);
    }
}

#[test]
fn deferred_spawns_fill_their_table_rows_in_any_order_of_components() {
    let mut builder = WorldBuilder::new();
    let table = ComponentOptions::table;
    builder.register_component::<Position>(table()).unwrap();
    builder.register_component::<Velocity>(table()).unwrap();
    builder.register_component::<Mass>(table()).unwrap();
    builder
        .register_component::<Fragile>(ComponentOptions::sparse())
        .unwrap();
    let mut world = builder.build().unwrap();
    let mut spawned = Vec::new();
    // Repeat each insertion order with the table transitions cached.
    for round in 0..3 {
        let mut commands = world.commands().unwrap();
        let (a, b, c) = (Position(round), Velocity(10 + round), Mass(20 + round));
        let ids = [
            commands.spawn_bundle((a, b)).unwrap(),
            commands
                .spawn_bundle((a, Fragile(false), c, b, Position(100 + round)))
                .unwrap(),
            commands.spawn_bundle((c, b, a)).unwrap(),
            commands.spawn_bundle((b, a, c)).unwrap(),
        ];
        commands.insert(ids[0], c).unwrap();
        world.flush().unwrap();
        for (at, id) in ids.into_iter().enumerate() {
            let position = Position(if at == 1 { 100 + round } else { round });
            assert_eq!(world.get::<Position>(id).unwrap(), Some(&position));
            assert_eq!(world.get::<Velocity>(id).unwrap(), Some(&b));
            assert_eq!(world.get::<Mass>(id).unwrap(), Some(&c));
        }
        // The first entity enters the final table last.
        spawned.extend([ids[1], ids[2], ids[3], ids[0]]);
    }
    let mut query = world
        .prepare_query2::<Mass, Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .unwrap();
    let rows = query.iter(&mut world, QueryWindow::All).unwrap();
    assert!(rows.map(|(entity, ..)| entity).eq(spawned));
}

/// A bundle that was spawned before gets its table row before its values are inserted.
#[test]
fn repeated_bundle_spawns_fill_complete_rows_or_leave_none() {
    struct Nested(i32);
    impl Bundle for Nested {
        fn write(self, writer: &mut BundleWriter<'_>) -> Result<(), WorldError> {
            (Velocity(self.0), Tracked(self.0)).write(writer)?;
            (Position(self.0), Mass(self.0)).write(writer)
        }
    }
    struct Tracked(#[allow(dead_code)] i32);
    struct Unregistered;

    let mut builder = WorldBuilder::new();
    let table = ComponentOptions::table;
    builder.register_component::<Position>(table()).unwrap();
    builder.register_component::<Velocity>(table()).unwrap();
    builder.register_component::<Mass>(table()).unwrap();
    builder
        .register_component::<Tracked>(ComponentOptions::sparse())
        .unwrap();
    let mut world = builder.build().unwrap();

    let (mut masses, mut pairs) = (Vec::new(), Vec::new());
    for round in 0..4 {
        let at = 10 * round;
        let full = (Mass(at), Tracked(at), Velocity(at), Position(at));
        let spawned = [
            world.spawn_bundle(full).unwrap(),
            world.spawn_bundle(Nested(at + 1)).unwrap(),
            // The second value replaces the first one.
            world
                .spawn_bundle((Position(-1), Mass(at + 2), Position(at + 2)))
                .unwrap(),
        ];
        for value in [at + 3, at + 4] {
            let failed = world.spawn_bundle((Position(value), Unregistered, Mass(value)));
            assert!(matches!(
                failed,
                Err(WorldError::UnregisteredComponent { .. })
            ));
            let pair = (Velocity(value), Position(value));
            pairs.push((world.spawn_bundle(pair).unwrap(), value));
        }
        masses.extend(spawned.into_iter().zip(at..));
        // The last rows of both tables move.
        world.despawn(masses.swap_remove(0).0).unwrap();
        world.despawn(pairs.swap_remove(0).0).unwrap();

        for &(entity, value) in &masses {
            let velocity = world.get::<Velocity>(entity).unwrap();
            let expected = (value % 10 != 2).then_some(Velocity(value));
            assert_eq!(velocity, expected.as_ref());
        }
        let mut velocities = world
            .prepare_query1::<Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        let velocities = velocities.iter(&mut world, QueryWindow::All).unwrap();
        let replaced = masses.iter().filter(|(_, value)| value % 10 == 2).count();
        assert_eq!(velocities.count(), masses.len() + pairs.len() - replaced);

        let positions = positions_joined_with::<Mass>(&mut world);
        assert_eq!(sorted(positions), sorted(masses.clone()));
        let mut query = world
            .prepare_query2::<Position, Velocity>(
                QuerySpec::new().without::<Mass>(),
                QueryPolicy::Prepared,
            )
            .unwrap();
        let read = query.iter(&mut world, QueryWindow::All).unwrap();
        let read = read.map(|(entity, position, velocity)| {
            assert_eq!(position.0, velocity.0);
            (entity, position.0)
        });
        let read: Vec<_> = read.collect();
        assert_eq!(sorted(read), sorted(pairs.clone()));
        assert_eq!(world.entity_ids().count(), masses.len() + pairs.len());
    }
}

fn sorted(mut rows: Vec<(EntityId, i32)>) -> Vec<(EntityId, i32)> {
    rows.sort();
    rows
}

#[test]
fn table_query2_mutates_both_components() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .expect("position");
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .expect("velocity");
    let mut world = builder.build().expect("build");
    let entity = world
        .spawn_bundle((Position(1), Velocity(2)))
        .expect("spawn");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, vel| {
            pos.0 += vel.0;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<Position>(entity).expect("get").map(|p| p.0),
        Some(3)
    );
}

#[test]
fn table_for_each2_mut_with_reversed_component_indices() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Mass>(ComponentOptions::table())
        .expect("mass");
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .expect("velocity");
    let mut world = builder.build().expect("build");

    let entity = world.spawn().expect("spawn");
    world.insert(entity, Mass(5)).expect("mass");
    world.insert(entity, Velocity(10)).expect("vel");

    let mut query = world
        .prepare_query2::<Velocity, Mass>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, vel, mass| {
            vel.0 += mass.0;
            mass.0 *= 2;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<Velocity>(entity).expect("vel").map(|v| v.0),
        Some(15)
    );
    assert_eq!(
        world.get::<Mass>(entity).expect("mass").map(|v| v.0),
        Some(10)
    );
}

#[test]
fn table_insert_replace_preserves_added_tick() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .expect("position");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");

    world.insert(entity, Position(1)).expect("add");
    let since_after_add = world.change_tick();
    world.insert(entity, Position(2)).expect("replace");

    let mut added_query = world
        .prepare_query1::<Position>(QuerySpec::new().added::<Position>(), QueryPolicy::Prepared)
        .expect("prepare added");
    let added: Vec<_> = added_query
        .iter(&mut world, QueryWindow::Since(since_after_add))
        .expect("added")
        .map(|(_, p)| p.0)
        .collect();
    assert!(added.is_empty());

    let mut changed_query = world
        .prepare_query1::<Position>(
            QuerySpec::new().changed::<Position>(),
            QueryPolicy::Prepared,
        )
        .expect("prepare changed");
    let changed: Vec<_> = changed_query
        .iter(&mut world, QueryWindow::Since(since_after_add))
        .expect("changed")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(changed, vec![2]);
}

#[test]
fn table_migration_moves_identity_and_ticks_without_cloning() {
    let clones = Rc::new(Cell::new(0));
    let drops = Rc::new(Cell::new(0));
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<IdentityTracked>(ComponentOptions::table())
        .expect("tracked");
    builder
        .register_component::<UnrelatedTable>(ComponentOptions::table())
        .expect("unrelated");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");

    world
        .insert(
            entity,
            IdentityTracked {
                token: Box::new(41),
                clones: Rc::clone(&clones),
                drops: Rc::clone(&drops),
            },
        )
        .expect("insert tracked");
    let identity = world
        .get::<IdentityTracked>(entity)
        .expect("get")
        .expect("present")
        .token
        .as_ref() as *const u64;
    let after_insert = world.change_tick();

    *world
        .get_mut::<IdentityTracked>(entity)
        .expect("get mut")
        .expect("present")
        .token = 42;
    let after_mutation = world.change_tick();

    world.insert(entity, UnrelatedTable).expect("add unrelated");
    assert_eq!(clones.get(), 0);
    assert_eq!(
        world
            .get::<IdentityTracked>(entity)
            .expect("get")
            .expect("present")
            .token
            .as_ref() as *const u64,
        identity
    );

    let mut added_query = world
        .prepare_query1::<IdentityTracked>(
            QuerySpec::new().added::<IdentityTracked>(),
            QueryPolicy::Prepared,
        )
        .expect("prepare added");
    let added_after_original_insert = added_query
        .iter(&mut world, QueryWindow::Since(after_insert))
        .expect("added query")
        .count();
    assert_eq!(added_after_original_insert, 0);
    let mut changed_query = world
        .prepare_query1::<IdentityTracked>(
            QuerySpec::new().changed::<IdentityTracked>(),
            QueryPolicy::Prepared,
        )
        .expect("prepare changed");
    let changed_after_original_insert = changed_query
        .iter(&mut world, QueryWindow::Since(after_insert))
        .expect("changed query")
        .count();
    assert_eq!(changed_after_original_insert, 1);
    let changed_by_migration = changed_query
        .iter(&mut world, QueryWindow::Since(after_mutation))
        .expect("changed query")
        .count();
    assert_eq!(changed_by_migration, 0);

    assert!(world
        .remove::<UnrelatedTable>(entity)
        .expect("remove unrelated")
        .is_some());
    assert_eq!(clones.get(), 0);
    assert_eq!(
        world
            .get::<IdentityTracked>(entity)
            .expect("get")
            .expect("present")
            .token
            .as_ref() as *const u64,
        identity
    );

    let removed = world
        .remove::<IdentityTracked>(entity)
        .expect("remove tracked")
        .expect("present");
    assert_eq!(removed.token.as_ref() as *const u64, identity);
    assert_eq!(*removed.token, 42);
    assert_eq!(clones.get(), 0);
    assert_eq!(drops.get(), 0);
    drop(removed);
    assert_eq!(drops.get(), 1);
}
