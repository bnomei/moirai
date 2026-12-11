use moirai::component::ComponentOptions;
use moirai::query::{QueryPolicy, QuerySpec, QueryWindow};
use moirai::world::{DynamicBundle, WorldBuilder};
use std::cell::Cell;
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

#[test]
fn table_mutation_reports_the_first_missing_row_after_unwinding_despawn() {
    struct Fragile(bool);
    impl Drop for Fragile {
        fn drop(&mut self) {
            if self.0 {
                panic!("component drop");
            }
        }
    }
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Fragile>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .unwrap();
    let mut world = builder.build().unwrap();
    let first = world.spawn_bundle((Fragile(false), Position(1))).unwrap();
    let last = world.spawn_bundle((Fragile(true), Position(2))).unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| world.despawn(last))).is_err()
    );
    let spec =
        QuerySpec::new().exact_ids(vec![first, last], moirai::ExactIdPolicy::ErrorOnUnavailable);
    let mut query = world
        .prepare_query2::<Position, Fragile>(spec, QueryPolicy::Prepared)
        .unwrap();
    let tick = world.change_tick();
    let result = query.for_each_mut_read(&mut world, QueryWindow::All, |_, p, _| {
        p.0 += 10;
        Ok(())
    });
    assert!(
        matches!(result, Err(moirai::QueryError::TraversalAborted { entity, .. }) if entity == last)
    );
    assert_eq!(world.change_tick().raw(), tick.raw() + 2);
    assert_eq!(world.get::<Position>(first).unwrap(), Some(&Position(11)));
    assert_eq!(world.get::<Position>(last).unwrap(), Some(&Position(2)));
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
