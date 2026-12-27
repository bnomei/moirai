use moirai::component::ComponentOptions;
use moirai::query::{ExactIdPolicy, QueryCursor, QueryError, QueryPolicy, QuerySpec, QueryWindow};
use moirai::world::{DynamicBundle, World, WorldBuilder};
use moirai::EntityId;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Position(i32);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Velocity(i32);

#[derive(Clone, Copy, Debug, PartialEq)]
struct TablePos(i32);

#[derive(Clone, Copy)]
struct Player;

#[derive(Clone, Copy)]
struct Enemy;

struct NonCloneSparse(i32);

struct NonCloneTable(i32);

#[test]
fn empty_sparse_driver_still_rejects_a_widened_prepared_type() {
    type General = for<'a> fn(&'a u8);
    type Static = fn(&'static u8);
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<General>(ComponentOptions::sparse())
        .unwrap();
    let mut world = builder.build().unwrap();
    let mut widened: moirai::PreparedQuery1<Static> = world
        .prepare_query1::<General>(QuerySpec::new(), QueryPolicy::Prepared)
        .unwrap();
    assert!(matches!(
        widened.iter(&mut world, QueryWindow::All),
        Err(QueryError::WrongStorageKind { .. })
    ));
}

#[test]
fn widened_queries_do_not_yield_previously_bound_columns() {
    type General = for<'a> fn(&'a u8);
    type Static = fn(&'static u8);

    for (storage, policy, filtered) in [
        (ComponentOptions::table(), QueryPolicy::Prepared, false),
        (ComponentOptions::table(), QueryPolicy::Membership, false),
        (ComponentOptions::sparse(), QueryPolicy::Membership, false),
        (ComponentOptions::sparse(), QueryPolicy::Membership, true),
    ] {
        let spec = || match filtered {
            true => QuerySpec::new().without::<Position>(),
            false => QuerySpec::new(),
        };
        let mut builder = WorldBuilder::new();
        builder.register_component::<General>(storage).unwrap();
        builder
            .register_component::<u8>(ComponentOptions::table())
            .unwrap();
        builder
            .register_component::<Position>(ComponentOptions::sparse())
            .unwrap();
        let mut world = builder.build().unwrap();
        let excluded = world.spawn_bundle((Position(1), 42u8)).unwrap();
        world.insert::<General>(excluded, |_| {}).unwrap();
        for _ in 0..3 {
            let id = world.spawn().unwrap();
            world.insert::<General>(id, |_| {}).unwrap();
            world.insert(id, 42u8).unwrap();
        }
        let mut q1 = world.prepare_query1::<General>(spec(), policy).unwrap();
        for prefix in [0, 1] {
            let mut it = q1.iter(&mut world, QueryWindow::All).unwrap();
            assert_eq!(it.by_ref().take(prefix).count(), prefix);
            let widened: moirai::Query1<'_, '_, Static> = it;
            assert_eq!(widened.count(), 0);
        }
        if policy == QueryPolicy::Membership {
            let mut widened: moirai::PreparedQuery1<Static> =
                world.prepare_query1::<General>(spec(), policy).unwrap();
            for _ in 0..3 {
                let read = widened.iter(&mut world, QueryWindow::All);
                assert_eq!(read.unwrap().count(), 0);
            }
        }
        let mut q2 = world.prepare_query2::<u8, General>(spec(), policy).unwrap();
        for prefix in [0, 1] {
            let mut it = q2.iter(&mut world, QueryWindow::All).unwrap();
            assert_eq!(it.by_ref().take(prefix).count(), prefix);
            let widened: moirai::Query2<'_, '_, u8, Static> = it;
            assert_eq!(widened.count(), 0);
        }
        let mut q2 = world.prepare_query2::<General, u8>(spec(), policy).unwrap();
        let it = q2.iter(&mut world, QueryWindow::All).unwrap();
        let widened: moirai::Query2<'_, '_, Static, u8> = it;
        assert_eq!(widened.count(), 0);
        let mut widened: moirai::PreparedQuery2<Static, u8> = q2;
        assert_eq!(
            widened.iter(&mut world, QueryWindow::All).unwrap().count(),
            0
        );
    }
}

#[test]
fn exhausted_query_stays_exhausted() {
    for options in [ComponentOptions::table(), ComponentOptions::sparse()] {
        let mut builder = WorldBuilder::new();
        builder.register_component::<Position>(options).unwrap();
        let mut world = builder.build().unwrap();
        let id = world.spawn().unwrap();
        world.insert(id, Position(1)).unwrap();
        let mut query = world
            .prepare_query1::<Position>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        let mut rows = query.iter(&mut world, QueryWindow::All).unwrap();
        assert_eq!(rows.next(), Some((id, &Position(1))));
        assert_eq!(rows.next(), None);
        assert_eq!(rows.next(), None);
    }
}

#[test]
fn exact_id_query2_applies_the_filters_its_columns_do_not_settle() {
    let mut world = sparse_world();
    let ids: Vec<_> = (0..4)
        .map(|value| {
            let id = world.spawn().unwrap();
            world.insert(id, Position(value)).unwrap();
            world.insert(id, Velocity(value * 10)).unwrap();
            id
        })
        .collect();
    world.insert(ids[1], Enemy).unwrap();
    world.despawn(ids[2]).unwrap();
    let spec = QuerySpec::new()
        .exact_ids(
            vec![ids[3], ids[2], ids[1], ids[0]],
            ExactIdPolicy::SkipUnavailable,
        )
        .without::<Enemy>();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared)
        .unwrap();
    let rows: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .unwrap()
        .map(|(id, position, velocity)| (id, position.0, velocity.0))
        .collect();
    assert_eq!(rows, [(ids[3], 3, 30), (ids[0], 0, 0)]);
}

#[test]
fn widened_table_read_stamps_only_a_mutable_column_acquired_before_it() {
    type General = for<'a> fn(&'a u8);
    type Static = fn(&'static u8);

    for mutable_first in [false, true] {
        let mut builder = WorldBuilder::new();
        if mutable_first {
            builder
                .register_component::<u8>(ComponentOptions::table())
                .unwrap();
        }
        builder
            .register_component::<General>(ComponentOptions::table())
            .unwrap();
        if !mutable_first {
            builder
                .register_component::<u8>(ComponentOptions::table())
                .unwrap();
        }
        let mut world = builder.build().unwrap();
        let id = world.spawn().unwrap();
        world.insert(id, 1u8).unwrap();
        world.insert::<General>(id, |_| {}).unwrap();
        let before = world.change_tick();
        let mut query: moirai::PreparedQuery2<u8, Static> = world
            .prepare_query2::<u8, General>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        let result = query.for_each_mut_read(&mut world, QueryWindow::All, |_, _, _| {
            panic!("a widened read cannot acquire the row")
        });
        assert!(matches!(result, Err(QueryError::TraversalAborted { entity, .. }) if entity == id));
        assert_eq!(world.change_tick().raw(), before.raw() + 1);
        let mut changed = world
            .prepare_query1::<u8>(QuerySpec::new().changed::<u8>(), QueryPolicy::Prepared)
            .unwrap();
        assert_eq!(
            changed
                .iter(&mut world, QueryWindow::Since(before))
                .unwrap()
                .count(),
            usize::from(mutable_first)
        );
    }
}

#[test]
fn widened_table_mutation_stamps_columns_up_to_the_first_that_does_not_fit() {
    type General = for<'a> fn(&'a u8);
    type Static = fn(&'static u8);
    type Visit = fn(&mut World) -> Result<(), QueryError>;

    let one: Visit = |world| {
        let mut query: moirai::PreparedQuery1<Static> = world
            .prepare_query1::<General>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        query.for_each_mut(world, QueryWindow::All, |_, _| panic!("cannot bind"))
    };
    let both: Visit = |world| {
        let mut query: moirai::PreparedQuery2<u8, Static> = world
            .prepare_query2::<u8, General>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        query.for_each_mut_mut(world, QueryWindow::All, |_, _, _| panic!("cannot bind"))
    };
    let read: Visit = |world| {
        let mut query: moirai::PreparedQuery2<Static, u8> = world
            .prepare_query2::<General, u8>(QuerySpec::new(), QueryPolicy::Prepared)
            .unwrap();
        query.for_each_mut_read(world, QueryWindow::All, |_, _, _| panic!("cannot bind"))
    };
    let (table, sparse) = (ComponentOptions::table(), ComponentOptions::sparse());
    // The widened column is always reached and marked. The byte is marked only when the visit
    // mutates it and acquires it first.
    for (visit, byte_storage, byte_first, byte_marked) in [
        (one, table, true, 0),
        (both, table, true, 1),
        (both, table, false, 0),
        (both, sparse, false, 1),
        (read, table, true, 0),
        (read, sparse, false, 0),
    ] {
        let mut builder = WorldBuilder::new();
        if byte_first {
            builder.register_component::<u8>(byte_storage).unwrap();
        }
        builder.register_component::<General>(table).unwrap();
        if !byte_first {
            builder.register_component::<u8>(byte_storage).unwrap();
        }
        let mut world = builder.build().unwrap();
        let mut first = None;
        for _ in 0..2 {
            let id = world.spawn().unwrap();
            world.insert(id, 1u8).unwrap();
            world.insert::<General>(id, |_| {}).unwrap();
            first.get_or_insert(id);
        }
        let before = world.change_tick();
        let result = visit(&mut world);
        assert!(
            matches!(result, Err(QueryError::TraversalAborted { entity, .. }) if Some(entity) == first)
        );
        assert_eq!(world.change_tick().raw(), before.raw() + 1);
        let marked = world
            .prepare_query1::<General>(QuerySpec::new().changed::<General>(), QueryPolicy::Prepared)
            .unwrap()
            .iter(&mut world, QueryWindow::Since(before))
            .unwrap()
            .count();
        assert_eq!(marked, 1);
        let marked = world
            .prepare_query1::<u8>(QuerySpec::new().changed::<u8>(), QueryPolicy::Prepared)
            .unwrap()
            .iter(&mut world, QueryWindow::Since(before))
            .unwrap()
            .count();
        assert_eq!(marked, byte_marked);
    }
}

fn sparse_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::sparse())
        .expect("register position");
    builder
        .register_component::<Velocity>(ComponentOptions::sparse())
        .expect("register velocity");
    builder
        .register_component::<Enemy>(ComponentOptions::sparse())
        .expect("register enemy");
    builder.build().expect("build")
}

fn mixed_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::sparse())
        .expect("register position");
    builder
        .register_component::<TablePos>(ComponentOptions::table())
        .expect("register table pos");
    builder.build().expect("build")
}

fn tag_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::sparse())
        .expect("register position");
    builder
        .register_component::<Player>(ComponentOptions::tag())
        .expect("register player");
    builder.build().expect("build")
}

#[test]
fn exact_id_duplicates_are_rejected_before_reads_mutation_or_cursor_progress() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("position");
    world.insert(entity, Velocity(2)).expect("velocity");
    let spec = QuerySpec::new().exact_ids(vec![entity, entity], ExactIdPolicy::SkipUnavailable);

    assert!(matches!(
        world.prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared),
        Err(QueryError::DuplicateExactId { entity: duplicate }) if duplicate == entity
    ));
    assert!(matches!(
        world.prepare_query2::<Position, Velocity>(spec.clone(), QueryPolicy::Prepared),
        Err(QueryError::DuplicateExactId { entity: duplicate }) if duplicate == entity
    ));

    let cursor = QueryCursor::from_spec_start::<Position>(&mut world, &spec).expect("cursor");
    let before = cursor.since();
    assert!(matches!(
        world.prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared),
        Err(QueryError::DuplicateExactId { entity: duplicate }) if duplicate == entity
    ));
    assert_eq!(cursor.since(), before);

    let one_calls = 0;
    let one = world.prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared);
    assert!(matches!(one,
        Err(QueryError::DuplicateExactId { entity: duplicate }) if duplicate == entity
    ));
    let two_calls = 0;
    let two = world.prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared);
    assert!(matches!(two,
        Err(QueryError::DuplicateExactId { entity: duplicate }) if duplicate == entity
    ));
    assert_eq!((one_calls, two_calls), (0, 0));
    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        1
    );
    assert_eq!(
        world
            .get::<Velocity>(entity)
            .expect("get")
            .expect("present")
            .0,
        2
    );
}

#[test]
fn exact_id_duplicate_candidates_follow_second_occurrence_and_current_liveness() {
    let mut world = sparse_world();
    let live = world.spawn().unwrap();
    world.insert(live, Position(1)).unwrap();
    let stale = world.spawn().unwrap();
    world.despawn(stale).unwrap();
    let a = world.commands().unwrap().spawn().unwrap();
    let b = world.commands().unwrap().spawn().unwrap();
    let spec = QuerySpec::new().exact_ids(
        vec![stale, a, b, stale, live, b, b, a],
        ExactIdPolicy::SkipUnavailable,
    );
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .unwrap();
    assert_eq!(query.iter(&mut world, QueryWindow::All).unwrap().count(), 1);

    // Both repeated reservations become live, but neither matches the component filter.
    world.flush().unwrap();
    assert!(matches!(query.iter(&mut world, QueryWindow::All),
        Err(QueryError::DuplicateExactId { entity }) if entity == b));
    world.despawn(b).unwrap();
    assert!(matches!(query.iter(&mut world, QueryWindow::All),
        Err(QueryError::DuplicateExactId { entity }) if entity == a));
    world.despawn(a).unwrap();
    let ids: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .unwrap()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, [live]);
}

#[test]
fn exact_id_wrong_owner_and_first_missing_precede_an_earlier_live_duplicate() {
    let mut world = sparse_world();
    let live = world.spawn().unwrap();
    world.insert(live, Position(1)).unwrap();
    let nonmatching = world.spawn().unwrap();
    let stale = world.spawn().unwrap();
    world.despawn(stale).unwrap();
    let foreign = sparse_world().spawn().unwrap();

    let spec = QuerySpec::new().exact_ids(
        vec![live, live, nonmatching, stale, foreign],
        ExactIdPolicy::ErrorOnUnavailable,
    );
    assert!(matches!(
        world.prepare_query1::<Position>(spec, QueryPolicy::Prepared),
        Err(QueryError::WrongOwner)
    ));
    let spec = QuerySpec::new().exact_ids(
        vec![live, live, nonmatching, stale],
        ExactIdPolicy::ErrorOnUnavailable,
    );
    assert!(
        matches!(world.prepare_query1::<Position>(spec, QueryPolicy::Prepared),
        Err(QueryError::MissingExactId { entity }) if entity == nonmatching)
    );
}

#[test]
fn query1_returns_all_entities_with_component() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    let c = world.spawn().expect("spawn c");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(b, Position(2)).expect("insert b");
    world.insert(c, Velocity(9)).expect("insert c");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![1, 2]);
}

#[test]
fn query_respects_without_list() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(a, Enemy).expect("mark enemy a");
    world.insert(b, Position(2)).expect("insert b");

    let spec = QuerySpec::new().without::<Enemy>();
    let mut query = world
        .prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![2]);

    let strict = spec
        .changed::<Position>()
        .exact_ids(vec![b, a], ExactIdPolicy::ErrorOnUnavailable);
    assert!(
        matches!(world.prepare_query1::<Position>(strict.clone(), QueryPolicy::Prepared),
        Err(QueryError::MissingExactId { entity }) if entity == a)
    );
    world.remove::<Enemy>(a).unwrap();
    let mut query = world
        .prepare_query1::<Position>(strict, QueryPolicy::Prepared)
        .unwrap();
    assert!(query
        .iter(&mut world, QueryWindow::All)
        .unwrap()
        .map(|(id, _)| id)
        .eq([b, a]));
    let since = world.change_tick();
    world.insert(a, Position(3)).unwrap();
    assert!(query
        .iter(&mut world, QueryWindow::Since(since))
        .unwrap()
        .map(|(id, _)| id)
        .eq([a]));
    world.insert(b, Enemy).unwrap();
    assert!(
        matches!(query.iter(&mut world, QueryWindow::Since(since)), Err(QueryError::MissingExactId { entity }) if entity == b)
    );
}

#[test]
fn strict_exact_ids_are_checked_again_after_each_kind_of_change() {
    let mut builder = WorldBuilder::new();
    let silent = |options: ComponentOptions| options.with_lifecycle_events(false);
    builder
        .register_component::<Position>(silent(ComponentOptions::sparse()))
        .unwrap();
    builder
        .register_component::<TablePos>(silent(ComponentOptions::table()))
        .unwrap();
    builder
        .register_component::<Player>(silent(ComponentOptions::tag()))
        .unwrap();
    let mut world = builder.build().unwrap();
    let [a, b] = [1, 2].map(|i| world.spawn_bundle((Position(i), TablePos(i))).unwrap());
    let spec = QuerySpec::new()
        .with::<TablePos>()
        .without_tag::<Player>()
        .exact_ids(vec![b, a], ExactIdPolicy::ErrorOnUnavailable);
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .unwrap();
    let mut expect = |world: &mut World, unavailable: Option<EntityId>| {
        // Asking again must not change the answer.
        for _ in 0..2 {
            match query.iter(world, QueryWindow::All) {
                Ok(read) => {
                    assert_eq!(unavailable, None);
                    assert!(read.map(|(id, _)| id).eq([b, a]));
                }
                Err(error) => {
                    let entity = unavailable.expect("every id is available");
                    assert_eq!(error, QueryError::MissingExactId { entity });
                }
            }
        }
    };

    expect(&mut world, None);
    world.remove::<TablePos>(a).unwrap();
    expect(&mut world, Some(a));
    world.insert(a, TablePos(3)).unwrap();
    expect(&mut world, None);
    world.commands().unwrap().insert(b, Player).unwrap();
    expect(&mut world, None);
    world.flush().unwrap();
    expect(&mut world, Some(b));
    world.commands().unwrap().remove::<Player>(b).unwrap();
    world.flush().unwrap();
    expect(&mut world, None);
    world.remove::<Position>(b).unwrap();
    expect(&mut world, Some(b));
    world.insert(b, Position(4)).unwrap();
    expect(&mut world, None);
    world.despawn(a).unwrap();
    expect(&mut world, Some(a));
}

#[test]
fn query2_returns_intersection() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    let c = world.spawn().expect("spawn c");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(a, Velocity(10)).expect("insert vel a");
    world.insert(b, Position(2)).expect("insert b");
    world.insert(c, Velocity(3)).expect("insert vel c");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, p, v)| (p.0, v.0))
        .collect();
    assert_eq!(matches, vec![(1, 10)]);
}

#[test]
fn non_clone_components_cover_prepared_policies_cursor_and_mutation_surfaces() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<NonCloneSparse>(ComponentOptions::sparse())
        .expect("sparse");
    builder
        .register_component::<NonCloneTable>(ComponentOptions::table())
        .expect("table");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");
    world
        .insert(entity, NonCloneSparse(1))
        .expect("insert sparse");
    world
        .insert(entity, NonCloneTable(2))
        .expect("insert table");

    let spec = QuerySpec::new();
    let mut membership = world
        .prepare_query1::<NonCloneSparse>(spec.clone(), QueryPolicy::Membership)
        .expect("membership");
    let mut result = world
        .prepare_query1::<NonCloneSparse>(spec.clone(), QueryPolicy::Result)
        .expect("result");
    let mut pair_membership = world
        .prepare_query2::<NonCloneSparse, NonCloneTable>(spec.clone(), QueryPolicy::Membership)
        .expect("pair membership");
    let mut pair_result = world
        .prepare_query2::<NonCloneSparse, NonCloneTable>(spec.clone(), QueryPolicy::Result)
        .expect("pair result");

    assert_eq!(
        membership
            .iter(&mut world, QueryWindow::All)
            .expect("membership query")
            .map(|(_, value)| value.0)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        result
            .iter(&mut world, QueryWindow::All)
            .expect("result query")
            .count(),
        1
    );
    assert_eq!(
        pair_membership
            .iter(&mut world, QueryWindow::All)
            .expect("pair membership query")
            .count(),
        1
    );
    assert_eq!(
        pair_result
            .iter(&mut world, QueryWindow::All)
            .expect("pair result query")
            .count(),
        1
    );

    membership
        .for_each_mut(&mut world, QueryWindow::All, |_, value| {
            value.0 += 10;
            Ok(())
        })
        .expect("mutate sparse");
    pair_result
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, sparse, table| {
            sparse.0 += table.0;
            table.0 += 1;
            Ok(())
        })
        .expect("mutate pair");

    assert_eq!(
        world
            .get::<NonCloneSparse>(entity)
            .expect("get")
            .expect("present")
            .0,
        13
    );
    assert_eq!(
        world
            .get::<NonCloneTable>(entity)
            .expect("get")
            .expect("present")
            .0,
        3
    );

    let mut cursor_builder = WorldBuilder::new();
    cursor_builder
        .register_component::<NonCloneSparse>(ComponentOptions::sparse())
        .expect("cursor component");
    let mut cursor_world = cursor_builder.build().expect("cursor world");
    let cursor_entity = cursor_world.spawn().expect("cursor entity");
    cursor_world
        .insert(cursor_entity, NonCloneSparse(5))
        .expect("cursor value");
    let added_spec = QuerySpec::new().added::<NonCloneSparse>();
    let mut start_cursor =
        QueryCursor::from_spec_start::<NonCloneSparse>(&mut cursor_world, &added_spec)
            .expect("start");
    let mut cursor_query = cursor_world
        .prepare_query1::<NonCloneSparse>(added_spec.clone(), QueryPolicy::Prepared)
        .expect("prepare cursor query");
    assert_eq!(
        cursor_query
            .iter(&mut cursor_world, QueryWindow::Cursor(&mut start_cursor))
            .expect("query")
            .count(),
        1
    );
    let mut now_cursor =
        QueryCursor::from_spec_now::<NonCloneSparse>(&mut cursor_world, &added_spec).expect("now");
    assert_eq!(
        cursor_query
            .iter(&mut cursor_world, QueryWindow::Cursor(&mut now_cursor))
            .expect("query")
            .count(),
        0
    );
}

#[test]
fn query2_mixed_table_and_sparse_components() {
    let mut world = mixed_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    world.insert(a, Position(1)).expect("insert sparse a");
    world.insert(a, TablePos(10)).expect("insert table a");
    world.insert(b, TablePos(20)).expect("insert table b");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, TablePos>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, p, t)| (p.0, t.0))
        .collect();
    assert_eq!(matches, vec![(1, 10)]);
}

#[test]
fn table_component_insert_get_query() {
    let mut world = mixed_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, TablePos(42)).expect("insert");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query1::<TablePos>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, t)| t.0)
        .collect();
    assert_eq!(matches, vec![42]);
}

#[test]
fn query_with_tag_filter() {
    let mut world = tag_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(b, Position(2)).expect("insert b");
    world.insert(a, Player).expect("tag player");

    let spec = QuerySpec::new().with_tag::<Player>();
    let mut query = world
        .prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![1]);

    let strict = spec.exact_ids(vec![a, b], ExactIdPolicy::ErrorOnUnavailable);
    assert!(matches!(
        world.prepare_query1::<Position>(strict, QueryPolicy::Prepared),
        Err(QueryError::MissingExactId { entity }) if entity == b
    ));
    let excluded = QuerySpec::new()
        .without_tag::<Player>()
        .exact_ids(vec![b, a], ExactIdPolicy::ErrorOnUnavailable);
    assert!(
        matches!(world.prepare_query1::<Position>(excluded, QueryPolicy::Prepared),
        Err(QueryError::MissingExactId { entity }) if entity == a)
    );
}

#[test]
fn query_skips_despawned_entities() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(b, Position(2)).expect("insert b");
    world.despawn(a).expect("despawn a");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![2]);
}

#[test]
fn query_added_filters_by_tick() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    world.insert(a, Position(1)).expect("insert a");
    let since_after_a = world.change_tick();

    let b = world.spawn().expect("spawn b");
    world.insert(b, Position(2)).expect("insert b");

    let spec = QuerySpec::new().added::<Position>();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::Since(since_after_a))
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![2]);
}

#[test]
fn every_way_to_add_a_component_opens_its_added_window() {
    for storage in [ComponentOptions::sparse, ComponentOptions::table] {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Position>(ComponentOptions::sparse())
            .unwrap();
        builder.register_component::<TablePos>(storage()).unwrap();
        let player = builder
            .register_component::<Player>(ComponentOptions::tag())
            .unwrap();
        let mut world = builder.build().unwrap();
        let mut values = world
            .prepare_query1::<Position>(QuerySpec::new().added::<TablePos>(), QueryPolicy::Prepared)
            .unwrap();
        let mut tags = world
            .prepare_query1::<Position>(QuerySpec::new().added::<Player>(), QueryPolicy::Prepared)
            .unwrap();

        for way in 0..6 {
            let mut target = world.spawn_bundle((Position(way),)).unwrap();
            let since = world.change_tick();
            match way {
                0 => {
                    world.insert(target, TablePos(way)).unwrap();
                    world.insert(target, Player).unwrap();
                }
                1 => {
                    target = world
                        .spawn_bundle((Player, TablePos(way), Position(way)))
                        .unwrap();
                }
                2 => {
                    let mut bundle = DynamicBundle::new();
                    bundle.push(&world, Position(way)).unwrap();
                    bundle.push(&world, TablePos(way)).unwrap();
                    bundle.push_tag(&player).unwrap();
                    target = world.spawn_bundle(bundle).unwrap();
                }
                3 => {
                    world.insert(target, TablePos(way)).unwrap();
                    world.add_tag(target, &player).unwrap();
                }
                4 => {
                    let mut commands = world.commands().unwrap();
                    commands.insert(target, TablePos(way)).unwrap();
                    commands.insert(target, Player).unwrap();
                    world.flush().unwrap();
                }
                _ => {
                    let mut bundle = DynamicBundle::new();
                    bundle.push_tag(&player).unwrap();
                    bundle.push(&world, TablePos(way)).unwrap();
                    let mut commands = world.commands().unwrap();
                    commands.insert_bundle(target, bundle).unwrap();
                    world.flush().unwrap();
                }
            }
            // Neither replacing the value nor other writes may close or reopen the window.
            let now = world.change_tick();
            world.insert(target, TablePos(-1)).unwrap();
            world.insert(target, Position(-1)).unwrap();
            for query in [&mut values, &mut tags] {
                for (window, expected) in [(since, vec![target]), (now, Vec::new())] {
                    let read = query.iter(&mut world, QueryWindow::Since(window)).unwrap();
                    let found: Vec<_> = read.map(|(id, _)| id).collect();
                    assert_eq!(found, expected, "way {way}");
                }
            }
        }
    }
}

#[test]
fn query_changed_filters_by_tick() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    world.insert(a, Position(1)).expect("insert a");
    let since_after_insert = world.change_tick();

    world
        .get_mut::<Position>(a)
        .expect("get mut")
        .expect("present")
        .0 = 5;

    let spec = QuerySpec::new().changed::<Position>();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::Since(since_after_insert))
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![5]);
}

#[test]
fn query_unregistered_component_returns_error() {
    let mut world = sparse_world();
    let spec = QuerySpec::new();
    assert!(matches!(
        world.prepare_query1::<TablePos>(spec, QueryPolicy::Prepared),
        Err(QueryError::UnregisteredComponent { .. })
    ));
}

#[test]
fn query2_skips_entities_missing_second_component() {
    let mut world = sparse_world();
    let matched = world.spawn().expect("matched");
    let partial = world.spawn().expect("partial");
    world.insert(matched, Position(1)).expect("pos matched");
    world.insert(matched, Velocity(2)).expect("vel matched");
    world.insert(partial, Position(3)).expect("pos partial");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, pos, vel)| (pos.0, vel.0))
        .collect();
    assert_eq!(matches, vec![(1, 2)]);
}

#[test]
fn query_exact_ids_preserves_order() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    let c = world.spawn().expect("spawn c");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(b, Position(2)).expect("insert b");
    world.insert(c, Position(3)).expect("insert c");

    let spec = QuerySpec::new().exact_ids(vec![c, a], ExactIdPolicy::SkipUnavailable);
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(entity, p)| (entity, p.0))
        .collect();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].1, 3);
    assert_eq!(matches[1].1, 1);
    assert_eq!(matches[0].0, c);
    assert_eq!(matches[1].0, a);
}

#[test]
fn for_each_mut_updates_table_components() {
    let mut world = mixed_world();
    let a = world.spawn().expect("spawn");
    world.insert(a, TablePos(5)).expect("insert");

    let mut query = world
        .prepare_query1::<TablePos>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut(&mut world, QueryWindow::All, |_, pos| {
            pos.0 *= 2;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<TablePos>(a).expect("get").expect("present").0,
        10
    );
}

#[test]
fn for_each2_mut_updates_sparse_and_table_components() {
    let mut world = mixed_world();
    let a = world.spawn().expect("spawn");
    world.insert(a, Position(1)).expect("insert sparse");
    world.insert(a, TablePos(10)).expect("insert table");

    let mut query = world
        .prepare_query2::<Position, TablePos>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, table| {
            pos.0 += table.0;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<Position>(a).expect("get").expect("present").0,
        11
    );
}

#[test]
fn for_each_mut_updates_sparse_components() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn");
    world.insert(a, Position(1)).expect("insert");

    let mut query = world
        .prepare_query1::<Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut(&mut world, QueryWindow::All, |_, pos| {
            pos.0 += 10;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<Position>(a).expect("get").expect("present").0,
        11
    );
}

#[test]
fn for_each2_mut_updates_both_components() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn");
    world.insert(a, Position(1)).expect("insert");
    world.insert(a, Velocity(2)).expect("insert");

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
        world.get::<Position>(a).expect("get").expect("present").0,
        3
    );
}

#[test]
fn duplicate_mutable_component_is_rejected() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn");
    world.insert(a, Position(1)).expect("insert");

    let mut query = world
        .prepare_query2::<Position, Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    assert!(matches!(
        query.for_each_mut_mut(&mut world, QueryWindow::All, |_, _, _| { Ok(()) }),
        Err(QueryError::DuplicateMutableComponent { .. })
    ));
}

#[test]
fn query_exact_ids_error_on_unavailable() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn a");
    let missing = world.spawn().expect("spawn missing");
    world.insert(a, Position(1)).expect("insert a");
    world.insert(missing, Position(2)).expect("insert second");
    let spec = QuerySpec::new().exact_ids(vec![missing, a], ExactIdPolicy::ErrorOnUnavailable);
    let mut query = world
        .prepare_query1::<Position>(spec.clone(), QueryPolicy::Prepared)
        .expect("prepare");
    let mut seen = Vec::new();
    query
        .for_each_mut(&mut world, QueryWindow::All, |id, _| {
            seen.push(id);
            Ok(())
        })
        .expect("ordered batch");
    assert_eq!(seen, [missing, a]);
    world.despawn(missing).expect("despawn");

    assert!(
        matches!(query.for_each_mut(&mut world, QueryWindow::All, |_, _| panic!("invalid batch")), Err(QueryError::MissingExactId { entity }) if entity == missing)
    );
    assert!(matches!(
        world.prepare_query1::<Position>(spec, QueryPolicy::Prepared),
        Err(QueryError::MissingExactId { .. })
    ));
}

#[test]
fn current_temporal_pair_skips_reads_and_writes_until_a_new_change() {
    let mut world = sparse_world();
    let id = world.spawn().unwrap();
    world.insert(id, Position(1)).unwrap();
    world.insert(id, Velocity(2)).unwrap();
    let spec = QuerySpec::new().changed::<Velocity>();
    let mut cursor = QueryCursor::from_spec2_now::<Position, Velocity>(&mut world, &spec).unwrap();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared)
        .unwrap();
    let tick = world.change_tick();
    assert_eq!(
        query
            .iter(&mut world, QueryWindow::cursor(&mut cursor))
            .unwrap()
            .next(),
        None
    );
    query
        .for_each_mut_read(&mut world, QueryWindow::cursor(&mut cursor), |_, _, _| {
            panic!("no change")
        })
        .unwrap();
    assert_eq!(world.change_tick(), tick);
    world.get_mut::<Velocity>(id).unwrap().unwrap().0 += 1;
    let rows: Vec<_> = query
        .iter(&mut world, QueryWindow::cursor(&mut cursor))
        .unwrap()
        .map(|(id, _, v)| (id, v.0))
        .collect();
    assert_eq!(rows, [(id, 3)]);
}

#[test]
fn query_rejects_non_tag_with_tag_filter() {
    let mut world = sparse_world();
    let spec = QuerySpec::new().with_tag::<Position>();
    assert!(matches!(
        world.prepare_query1::<Position>(spec, QueryPolicy::Prepared),
        Err(QueryError::WrongStorageKind { .. })
    ));
}

#[test]
fn query_cursor_from_spec_without_testkit() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("insert");

    let spec = QuerySpec::new().added::<Position>();
    let mut cursor = QueryCursor::from_spec_start::<Position>(&mut world, &spec).expect("cursor");
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    assert!(query
        .iter(&mut world, QueryWindow::Cursor(&mut cursor))
        .expect("query")
        .next()
        .is_some());
}

#[test]
fn query_cursor_rejects_an_exact_id_spec_with_a_different_policy() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("insert");

    let skip_spec = QuerySpec::new().exact_ids(vec![entity], ExactIdPolicy::SkipUnavailable);
    let mut cursor =
        QueryCursor::from_spec_start::<Position>(&mut world, &skip_spec).expect("cursor");
    let error_spec = QuerySpec::new().exact_ids(vec![entity], ExactIdPolicy::ErrorOnUnavailable);

    let mut query = world
        .prepare_query1::<Position>(error_spec, QueryPolicy::Prepared)
        .expect("prepare");
    assert!(matches!(
        query.iter(&mut world, QueryWindow::Cursor(&mut cursor)),
        Err(QueryError::WrongQuery { .. })
    ));
}

#[test]
fn query_effects_rejects_commands_while_idle() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("insert");

    let mut query = world
        .prepare_query1::<Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    let result = query.for_each_mut_with_effects(&mut world, QueryWindow::All, |_, _, effects| {
        let _ = effects.commands()?;
        Ok(())
    });
    assert!(matches!(result, Err(QueryError::BorrowConflict { .. })));
}

#[test]
fn explicit_without_excludes_domain_marker_without_magic_name() {
    let mut world = sparse_world();
    let a = world.spawn().expect("spawn");
    let b = world.spawn().expect("spawn");
    world.insert(a, Position(1)).expect("insert");
    world.insert(a, Enemy).expect("enemy");
    world.insert(b, Position(2)).expect("insert");

    let spec = QuerySpec::new().without::<Enemy>();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![2]);
}

fn reverse_sparse_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Velocity>(ComponentOptions::sparse())
        .expect("register velocity");
    builder
        .register_component::<Position>(ComponentOptions::sparse())
        .expect("register position");
    builder.build().expect("build")
}

fn table_only_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<TablePos>(ComponentOptions::table())
        .expect("register");
    builder.build().expect("build")
}

fn table_pair_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .expect("position");
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .expect("velocity");
    builder.build().expect("build")
}

#[test]
fn for_each2_mut_table_primary_sparse_second() {
    let mut world = mixed_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, TablePos(10)).expect("table");
    world.insert(entity, Position(1)).expect("sparse");

    let mut query = world
        .prepare_query2::<TablePos, Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, table, pos| {
            pos.0 += table.0;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        11
    );
}

#[test]
fn for_each2_mut_sparse_pair_when_second_registered_first() {
    let mut world = reverse_sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(3)).expect("pos");
    world.insert(entity, Velocity(4)).expect("vel");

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
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        7
    );
}

#[test]
fn membership_policy_mutates_table_primary() {
    let mut world = table_only_world();
    let a = world.spawn().expect("a");
    let b = world.spawn().expect("b");
    world.insert(a, TablePos(1)).expect("a");
    world.insert(b, TablePos(2)).expect("b");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query1::<TablePos>(spec, QueryPolicy::Membership)
        .expect("prepare membership");

    query
        .for_each_mut(&mut world, QueryWindow::All, |_, pos| {
            pos.0 *= 10;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world.get::<TablePos>(a).expect("get").expect("present").0,
        10
    );
    assert_eq!(
        world.get::<TablePos>(b).expect("get").expect("present").0,
        20
    );
}

#[test]
fn result_policy_mutates_query1() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(5)).expect("insert");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query1::<Position>(spec, QueryPolicy::Result)
        .expect("prepare result");

    query
        .for_each_mut(&mut world, QueryWindow::All, |_, pos| {
            pos.0 += 1;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        6
    );
}

#[test]
fn membership_policy_mutates_query2() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("pos");
    world.insert(entity, Velocity(2)).expect("vel");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Membership)
        .expect("prepare membership");

    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, vel| {
            pos.0 += vel.0;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        3
    );
}

#[test]
fn membership_policy_query2_skips_entities_missing_second() {
    let mut world = sparse_world();
    let pos_only = world.spawn().expect("a");
    let both = world.spawn().expect("b");
    world.insert(pos_only, Position(1)).expect("a");
    world.insert(both, Position(2)).expect("b");
    world.insert(both, Velocity(9)).expect("b");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Membership)
        .expect("prepare membership");

    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, _| {
            pos.0 += 100;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(pos_only)
            .expect("get")
            .expect("present")
            .0,
        1
    );
    assert_eq!(
        world
            .get::<Position>(both)
            .expect("get")
            .expect("present")
            .0,
        102
    );
}

#[test]
fn for_each2_mut_table_table_pair_updates_both() {
    let mut world = table_pair_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("pos");
    world.insert(entity, Velocity(2)).expect("vel");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, vel| {
            pos.0 *= 10;
            vel.0 += 5;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        10
    );
    assert_eq!(
        world
            .get::<Velocity>(entity)
            .expect("get")
            .expect("present")
            .0,
        7
    );
}

fn reverse_table_pair_world() -> World {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .expect("velocity");
    builder
        .register_component::<Position>(ComponentOptions::table())
        .expect("position");
    builder.build().expect("build")
}

#[test]
fn for_each2_mut_table_table_reverse_column_order() {
    let mut world = reverse_table_pair_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(2)).expect("pos");
    world.insert(entity, Velocity(3)).expect("vel");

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
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        5
    );
}

#[test]
fn result_policy_mutates_query2() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("pos");
    world.insert(entity, Velocity(4)).expect("vel");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Result)
        .expect("prepare result");

    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, vel| {
            pos.0 += vel.0;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(entity)
            .expect("get")
            .expect("present")
            .0,
        5
    );
}

#[test]
fn query_changed_filter_returns_mutated_components() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("insert");
    let since = world.change_tick();
    world
        .get_mut::<Position>(entity)
        .expect("mut")
        .expect("present")
        .0 = 9;

    let mut query = world
        .prepare_query1::<Position>(
            QuerySpec::new().changed::<Position>(),
            QueryPolicy::Prepared,
        )
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::Since(since))
        .expect("query")
        .map(|(_, p)| p.0)
        .collect();
    assert_eq!(matches, vec![9]);
}

#[test]
fn for_each_mut_table_primary_updates_values() {
    let mut world = table_only_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, TablePos(3)).expect("insert");

    let mut query = world
        .prepare_query1::<TablePos>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut(&mut world, QueryWindow::All, |_, pos| {
            pos.0 *= 4;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<TablePos>(entity)
            .expect("get")
            .expect("present")
            .0,
        12
    );
}

#[test]
fn prepared_query2_mutation_skips_entities_missing_second() {
    let mut world = sparse_world();
    let pos_only = world.spawn().expect("a");
    let both = world.spawn().expect("b");
    world.insert(pos_only, Position(1)).expect("a");
    world.insert(both, Position(2)).expect("b");
    world.insert(both, Velocity(9)).expect("b");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    query
        .for_each_mut_mut(&mut world, QueryWindow::All, |_, pos, _| {
            pos.0 += 100;
            Ok(())
        })
        .expect("mutate");

    assert_eq!(
        world
            .get::<Position>(pos_only)
            .expect("get")
            .expect("present")
            .0,
        1
    );
    assert_eq!(
        world
            .get::<Position>(both)
            .expect("get")
            .expect("present")
            .0,
        102
    );
}

// If the callback fails or panics, only rows visited up to and including that call get stamped.
#[test]
fn query2_mutation_visits_and_stamps_only_matching_rows_in_every_storage_pairing() {
    use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum End {
        Through,
        Fails,
        Panics,
    }

    fn changed<T: 'static>(world: &mut World, since: moirai::ChangeTick) -> Vec<moirai::EntityId> {
        let mut query = world
            .prepare_query1::<T>(QuerySpec::new().changed::<T>(), QueryPolicy::Prepared)
            .unwrap();
        let rows = query.iter(world, QueryWindow::Since(since)).unwrap();
        let mut ids: Vec<_> = rows.map(|(id, _)| id).collect();
        ids.sort();
        ids
    }

    let (sparse, table) = (ComponentOptions::sparse, ComponentOptions::table);
    for case in 0..96 {
        let filtered = case >= 48;
        let end = [End::Through, End::Fails, End::Panics][case % 48 / 16];
        let (second_drives, mutate_second) = (case & 4 != 0, case & 8 != 0);
        let mut builder = WorldBuilder::new();
        let first = if case & 1 == 0 { sparse() } else { table() };
        let second = if case & 2 == 0 { sparse() } else { table() };
        builder.register_component::<Position>(first).unwrap();
        builder.register_component::<Velocity>(second).unwrap();
        // A third column spreads the matching rows over two archetypes.
        builder.register_component::<TablePos>(table()).unwrap();
        builder
            .register_component::<Player>(ComponentOptions::tag())
            .unwrap();
        let mut world = builder.build().unwrap();
        // The smaller population spans two full 32-row batches and a partial batch.
        let ids: Vec<_> = (0..180)
            .map(|i| {
                let id = world.spawn().unwrap();
                // The smaller population drives, and half of its rows lack the other component.
                let (few, many) = (i % 2 == 0, i % 4 != 0);
                let (first, second) = if second_drives {
                    (many, few)
                } else {
                    (few, many)
                };
                if first {
                    world.insert(id, Position(i)).unwrap();
                }
                if second {
                    world.insert(id, Velocity(100 + i)).unwrap();
                }
                if i % 5 == 0 {
                    world.insert(id, TablePos(i)).unwrap();
                }
                if i % 3 == 0 {
                    world.insert(id, Player).unwrap();
                }
                id
            })
            .collect();
        let spec = if filtered {
            QuerySpec::new().without_tag::<Player>()
        } else {
            QuerySpec::new()
        };
        let mut query = world
            .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Prepared)
            .unwrap();

        let before = world.change_tick();
        let mut visited = Vec::new();
        let mut visit = |id, position: &mut Position, velocity: i32| {
            position.0 += velocity;
            visited.push(id);
            match end {
                End::Fails if visited.len() == 2 => Err(QueryError::WrongOwner),
                End::Panics if visited.len() == 2 => resume_unwind(Box::new(())),
                _ => Ok(()),
            }
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            if mutate_second {
                query.for_each_mut_mut(&mut world, QueryWindow::All, |id, a, b| visit(id, a, b.0))
            } else {
                query.for_each_mut_read(&mut world, QueryWindow::All, |id, a, b| visit(id, a, b.0))
            }
        }));
        let seen = match result {
            Ok(Ok(())) => End::Through,
            Ok(Err(_)) => End::Fails,
            Err(_) => End::Panics,
        };
        assert_eq!(seen, end, "case {case}");

        let ticks = world.change_tick().raw() - before.raw();
        assert_eq!(ticks, visited.len() as u64, "case {case}");
        visited.sort();
        let matching: Vec<_> = (0..180)
            .filter(|i| i % 4 == 2 && !(filtered && i % 3 == 0))
            .map(|i| ids[i])
            .collect();
        if end == End::Through {
            assert_eq!(visited, matching, "case {case}");
        }
        assert_eq!(
            changed::<Position>(&mut world, before),
            visited,
            "case {case}"
        );
        let stamped = if mutate_second { &visited[..] } else { &[] };
        assert_eq!(
            changed::<Velocity>(&mut world, before),
            stamped,
            "case {case}"
        );
        for (i, &id) in (0..).zip(&ids) {
            let moved = visited.contains(&id);
            assert!(!moved || matching.contains(&id), "case {case}");
            if let Some(position) = world.get::<Position>(id).unwrap() {
                assert_eq!(
                    position.0,
                    if moved { 100 + 2 * i } else { i },
                    "case {case}"
                );
            }
        }
    }
}

#[test]
fn query2_table_primary_uses_table_traversal() {
    let mut world = table_only_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, TablePos(7)).expect("insert");

    let mut query = world
        .prepare_query2::<TablePos, TablePos>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, a, b)| (a.0, b.0))
        .collect();
    assert_eq!(matches, vec![(7, 7)]);
}

#[test]
fn prepared_table_reads_find_refilled_signatures_in_their_original_order() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Position>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Velocity>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Enemy>(ComponentOptions::table())
        .unwrap();
    builder
        .register_component::<Player>(ComponentOptions::table())
        .unwrap();
    let mut world = builder.build().unwrap();
    let place = |world: &mut World, mask: i32| {
        let id = world.spawn().unwrap();
        if mask & 1 != 0 {
            world.insert(id, Velocity(mask)).unwrap();
        }
        if mask & 2 != 0 {
            world.insert(id, Enemy).unwrap();
        }
        if mask & 4 != 0 {
            world.insert(id, Player).unwrap();
        }
        world.insert(id, Position(mask)).unwrap();
        id
    };
    for mask in 0..8 {
        let id = place(&mut world, mask);
        world.despawn(id).unwrap();
    }
    let mut query = world
        .prepare_query2::<Position, Position>(QuerySpec::new(), QueryPolicy::Prepared)
        .unwrap();
    assert_eq!(
        query.iter(&mut world, QueryWindow::All).unwrap().next(),
        None
    );
    let last = place(&mut world, 7);
    let middle = place(&mut world, 3);
    assert!(query
        .iter(&mut world, QueryWindow::All)
        .unwrap()
        .map(|(id, a, b)| (id, a.0, b.0))
        .eq([(middle, 3, 3), (last, 7, 7)]));
}

#[test]
fn query2_membership_policy_materializes_members() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("pos");
    world.insert(entity, Velocity(2)).expect("vel");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Membership)
        .expect("prepare membership");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, _, vel)| vel.0)
        .collect();
    assert_eq!(matches, vec![2]);
}

#[test]
fn query2_result_policy_materializes_results() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(3)).expect("pos");
    world.insert(entity, Velocity(4)).expect("vel");

    let spec = QuerySpec::new();
    let mut query = world
        .prepare_query2::<Position, Velocity>(spec, QueryPolicy::Result)
        .expect("prepare result");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, pos, _)| pos.0)
        .collect();
    assert_eq!(matches, vec![3]);
}

#[test]
fn query2_iterator_skips_entities_missing_second_component() {
    let mut world = sparse_world();
    let pos_only = world.spawn().expect("a");
    let both = world.spawn().expect("b");
    world.insert(pos_only, Position(1)).expect("a");
    world.insert(both, Position(2)).expect("b");
    world.insert(both, Velocity(9)).expect("b");

    let mut query = world
        .prepare_query2::<Position, Velocity>(QuerySpec::new(), QueryPolicy::Prepared)
        .expect("prepare");
    let matches: Vec<_> = query
        .iter(&mut world, QueryWindow::All)
        .expect("query2")
        .map(|(_, pos, _)| pos.0)
        .collect();
    assert_eq!(matches, vec![2]);
}

#[test]
fn query_spec_rejects_overlapping_tag_filters() {
    let mut world = tag_world();
    let spec = QuerySpec::new()
        .with_tag::<Player>()
        .without_tag::<Player>();
    assert!(matches!(
        world.prepare_query1::<Position>(spec, QueryPolicy::Prepared),
        Err(QueryError::ConflictingFilters { .. })
    ));
}

#[test]
#[cfg(feature = "testkit")]
fn delta_membership_refreshes_after_topology_change() {
    let mut world = sparse_world();
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Position(1)).expect("insert");
    let mut query = world
        .prepare_query1::<Position>(QuerySpec::new(), QueryPolicy::DeltaMembership)
        .expect("prepare delta membership");
    assert_eq!(
        query
            .iter(&mut world, QueryWindow::All)
            .expect("initial")
            .count(),
        1
    );
    world.remove::<Position>(entity).expect("remove");
    assert_eq!(
        query
            .iter(&mut world, QueryWindow::All)
            .expect("refreshed")
            .count(),
        0
    );
}

#[test]
fn filters_and_change_windows_agree_with_a_scan_in_every_policy_and_storage() {
    struct Slowed(#[allow(dead_code)] i32);
    struct Late(#[allow(dead_code)] i32);

    // Padding puts the filter bits on either side of a word boundary or entirely beyond it.
    let layouts = [(0, false), (0, true), (61, false), (61, true), (70, false)];
    for (padding, table) in layouts {
        let storage = || match table {
            true => ComponentOptions::table(),
            false => ComponentOptions::sparse(),
        };
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Position>(ComponentOptions::sparse())
            .unwrap();
        for index in 0..padding {
            builder.register_tag(&format!("padding {index}")).unwrap();
        }
        builder.register_component::<TablePos>(storage()).unwrap();
        builder.register_component::<Slowed>(storage()).unwrap();
        builder
            .register_component::<Late>(ComponentOptions::sparse())
            .unwrap();
        let player = builder
            .register_component::<Player>(ComponentOptions::tag())
            .unwrap();
        let mut world = builder.build().unwrap();
        let (mut ids, mut bare) = (Vec::new(), Vec::new());
        // Exercise full filter batches and a partial final batch.
        for index in 0..90 {
            let id = world
                .spawn_bundle((Position(index), TablePos(index)))
                .unwrap();
            ids.push(id);
            if index % 3 == 0 {
                bare.push(world.spawn_bundle((Position(index),)).unwrap());
            }
        }

        let filtered = || {
            QuerySpec::new()
                .without::<Slowed>()
                .with::<Late>()
                .with_tag::<Player>()
        };
        let changed = || QuerySpec::new().without::<Slowed>().changed::<TablePos>();
        let added = || QuerySpec::new().added::<Slowed>();
        let either = || QuerySpec::new().changed::<Slowed>().changed::<TablePos>();
        let mut listed = Vec::new();
        for policy in [
            ExactIdPolicy::SkipUnavailable,
            ExactIdPolicy::ErrorOnUnavailable,
        ] {
            let spec = QuerySpec::new()
                .changed::<TablePos>()
                .exact_ids(ids.iter().rev().copied().collect(), policy);
            let query = world.prepare_query1::<Position>(spec, QueryPolicy::Prepared);
            listed.push(query.unwrap());
        }
        let mut filters = Vec::new();
        let mut unslowed = Vec::new();
        let mut windows = Vec::new();
        for policy in [
            QueryPolicy::Prepared,
            QueryPolicy::Membership,
            QueryPolicy::DeltaMembership,
            QueryPolicy::Result,
        ] {
            filters.push(
                world
                    .prepare_query2::<Position, TablePos>(filtered(), policy)
                    .unwrap(),
            );
            let spec = QuerySpec::new().without::<Slowed>();
            unslowed.push(world.prepare_query1::<Position>(spec, policy).unwrap());
            if policy != QueryPolicy::Result {
                let changes = world
                    .prepare_query2::<Position, TablePos>(changed(), policy)
                    .unwrap();
                let driver = world.prepare_query1::<TablePos>(changed(), policy).unwrap();
                let additions = world.prepare_query1::<Position>(added(), policy).unwrap();
                let eithers = world.prepare_query1::<Position>(either(), policy).unwrap();
                windows.push((changes, driver, additions, eithers));
            }
        }

        for step in 0..60_usize {
            let since = world.change_tick();
            let mut touched = Vec::new();
            let mut slowed = Vec::new();
            for (index, &id) in ids.iter().enumerate() {
                match (index * 7 + step * 5) % 11 {
                    0 if world.get::<Slowed>(id).unwrap().is_none() => {
                        world.insert(id, Slowed(1)).unwrap();
                        slowed.push(id);
                    }
                    0 => drop(world.remove::<Slowed>(id).unwrap()),
                    1 => drop(world.insert(id, Late(1)).unwrap()),
                    2 => drop(world.remove::<Late>(id).unwrap()),
                    3 => drop(world.add_tag(id, &player).unwrap()),
                    4 => {
                        world.commands().unwrap().remove::<Player>(id).unwrap();
                        world.flush().unwrap();
                    }
                    5 => {
                        world.get_mut::<TablePos>(id).unwrap().unwrap().0 += 1;
                        touched.push(id);
                    }
                    _ => {}
                }
            }
            let sorted = |mut found: Vec<_>| {
                found.sort();
                found
            };
            let free = |world: &World, id| world.get::<Slowed>(id).unwrap().is_none();
            let expected: Vec<_> = ids
                .iter()
                .copied()
                .filter(|&id| {
                    free(&world, id)
                        && world.get::<Late>(id).unwrap().is_some()
                        && world.has_tag(id, &player).unwrap()
                })
                .collect();
            for query in &mut filters {
                let read = query.iter(&mut world, QueryWindow::All).unwrap();
                let read: Vec<_> = read.map(|(id, a, b)| (id, a.0, b.0)).collect();
                // Switching from next to for_each must preserve the rest of the current batch.
                for polled in [1, 2, step] {
                    let mut rows = query.iter(&mut world, QueryWindow::All).unwrap();
                    let mut ids: Vec<_> = rows.by_ref().take(polled).map(|row| row.0).collect();
                    rows.for_each(|row| ids.push(row.0));
                    assert!(ids.iter().eq(read.iter().map(|row| &row.0)));
                }
                let mut written = Vec::new();
                query
                    .for_each_mut_read(&mut world, QueryWindow::All, |id, a, b| {
                        written.push((id, a.0, b.0));
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(written, read);
                assert_eq!(sorted(read.iter().map(|row| row.0).collect()), expected);
            }

            let all = ids.iter().chain(&bare).copied();
            let expected = sorted(all.filter(|&id| free(&world, id)).collect());
            for query in &mut unslowed {
                let read = query.iter(&mut world, QueryWindow::All).unwrap();
                let read: Vec<_> = read.map(|(id, value)| (id, value.0)).collect();
                let mut written = Vec::new();
                query
                    .for_each_mut(&mut world, QueryWindow::All, |id, value| {
                        written.push((id, value.0));
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(written, read);
                assert_eq!(sorted(read.iter().map(|row| row.0).collect()), expected);
            }

            let window = || QueryWindow::Since(since);
            let expected: Vec<_> = touched.iter().rev().copied().collect();
            for query in &mut listed {
                let read = query.iter(&mut world, window()).unwrap();
                assert_eq!(read.map(|(id, _)| id).collect::<Vec<_>>(), expected);
                let mut written = Vec::new();
                query
                    .for_each_mut(&mut world, window(), |id, _| {
                        written.push(id);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(written, expected);
            }

            let moved = sorted(slowed.iter().chain(&touched).copied().collect());
            touched.retain(|&id| free(&world, id));
            for (changes, driver, additions, eithers) in &mut windows {
                let read = changes.iter(&mut world, window()).unwrap();
                assert_eq!(sorted(read.map(|(id, ..)| id).collect()), touched);
                let mut rows = changes.iter(&mut world, window()).unwrap();
                let first = usize::from(rows.next().is_some());
                assert_eq!(first + rows.by_ref().count(), touched.len());
                assert!(rows.next().is_none());
                let mut polled = Vec::new();
                for (id, _) in driver.iter(&mut world, window()).unwrap() {
                    polled.push(id);
                }
                assert_eq!(sorted(polled), touched);
                let mut written = Vec::new();
                driver
                    .for_each_mut(&mut world, window(), |id, _| {
                        written.push(id);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(sorted(written), touched);
                let read = eithers.iter(&mut world, window()).unwrap();
                assert_eq!(sorted(read.map(|(id, _)| id).collect()), moved);
                let mut written = Vec::new();
                eithers
                    .for_each_mut(&mut world, window(), |id, _| {
                        written.push(id);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(sorted(written), moved);
                let read = additions.iter(&mut world, window()).unwrap();
                assert_eq!(sorted(read.map(|(id, _)| id).collect()), slowed);
                let mut written = Vec::new();
                additions
                    .for_each_mut(&mut world, window(), |id, _| {
                        written.push(id);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(sorted(written), slowed);
            }
        }
    }
}

/// Runs of changed rows start, end and span anywhere in the groups that a scan tests together.
/// The changed store holds its rows in the order of the queried one, or in reverse.
#[test]
fn change_windows_find_every_run_of_changed_rows_in_storage_order() {
    fn rows<T: 'static>(world: &mut World, spec: QuerySpec, window: QueryWindow) -> Vec<EntityId> {
        let query = world.prepare_query1::<T>(spec, QueryPolicy::Prepared);
        let mut found = Vec::new();
        for (id, _) in query.unwrap().iter(world, window).unwrap() {
            found.push(id);
        }
        found
    }

    let cases = [false, true].into_iter().flat_map(|table| {
        let lens = [1, 7, 8, 9, 33, 40, 100].into_iter();
        lens.flat_map(move |len| [(table, len, false), (table, len, true)])
    });
    for (table, len, reversed) in cases {
        let mut builder = WorldBuilder::new();
        let storage = || match table {
            true => ComponentOptions::table(),
            false => ComponentOptions::sparse(),
        };
        builder.register_component::<Position>(storage()).unwrap();
        builder.register_component::<Velocity>(storage()).unwrap();
        builder
            .register_component::<Enemy>(ComponentOptions::sparse())
            .unwrap();
        let mut world = builder.build().unwrap();
        let mut ids: Vec<_> = (0..len)
            .map(|at| world.spawn_bundle((Position(at),)).unwrap())
            .collect();
        for id in ids.iter().step_by(5) {
            world.insert(*id, Enemy).unwrap();
        }
        if reversed {
            ids.reverse();
        }
        for id in &ids {
            world.insert(*id, Velocity(0)).unwrap();
        }
        let changed = || QuerySpec::new().changed::<Velocity>();
        let free = || changed().without::<Enemy>();
        let own_order = rows::<Velocity>(&mut world, QuerySpec::new(), QueryWindow::All);
        let order = rows::<Position>(&mut world, QuerySpec::new(), QueryWindow::All);
        assert_eq!((own_order.len(), order.len()), (ids.len(), ids.len()));

        let len = ids.len();
        let runs = [
            (0, 1),
            (0, 8),
            (5, 8),
            (8, 8),
            (8, 32),
            (3, 64),
            (len - 1, 1),
        ];
        for (start, count) in runs.into_iter().chain([(0, 0), (0, len)]) {
            let since = world.change_tick();
            let run = &ids[start.min(len)..(start + count).min(len)];
            for id in run.iter().rev() {
                world.get_mut::<Velocity>(*id).unwrap().unwrap().0 += 1;
            }
            let window = || QueryWindow::Since(since);
            let touched = |order: &[EntityId]| -> Vec<EntityId> {
                order
                    .iter()
                    .copied()
                    .filter(|id| run.contains(id))
                    .collect()
            };
            let mut expected = touched(&own_order);
            assert_eq!(rows::<Velocity>(&mut world, changed(), window()), expected);
            expected = touched(&order);
            assert_eq!(rows::<Position>(&mut world, changed(), window()), expected);

            let mut query = world
                .prepare_query1::<Position>(changed(), QueryPolicy::Prepared)
                .unwrap();
            for polled in [0, 1, 9] {
                let mut read = query.iter(&mut world, window()).unwrap();
                let mut found: Vec<_> = read.by_ref().take(polled).map(|row| row.0).collect();
                read.for_each(|(id, _)| found.push(id));
                assert_eq!(found, expected);
            }

            expected.retain(|id| world.get::<Enemy>(*id).unwrap().is_none());
            assert_eq!(rows::<Position>(&mut world, free(), window()), expected);
            let mut written = Vec::new();
            world
                .prepare_query1::<Position>(free(), QueryPolicy::Prepared)
                .unwrap()
                .for_each_mut(&mut world, window(), |id, _| {
                    written.push(id);
                    Ok(())
                })
                .unwrap();
            assert_eq!(written, expected);
        }
    }
}

#[test]
fn filters_match_storage_after_a_destructor_panics() {
    use std::panic::{catch_unwind, AssertUnwindSafe};

    struct Bomb(bool);
    impl Drop for Bomb {
        fn drop(&mut self) {
            assert!(!core::mem::take(&mut self.0), "bomb");
        }
    }

    for deferred in [false, true] {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Bomb>(ComponentOptions::sparse())
            .unwrap();
        builder
            .register_component::<Position>(ComponentOptions::sparse())
            .unwrap();
        let mut world = builder.build().unwrap();
        let id = world.spawn_bundle((Bomb(true), Position(1))).unwrap();
        let failed = catch_unwind(AssertUnwindSafe(|| {
            if deferred {
                world.commands().unwrap().remove::<Bomb>(id).unwrap();
                world.flush().unwrap();
            } else {
                world.despawn(id).unwrap();
            }
        }));
        assert!(failed.is_err());
        assert!(world.get::<Bomb>(id).unwrap().is_none());

        for policy in [QueryPolicy::Prepared, QueryPolicy::Membership] {
            for (spec, found) in [
                (QuerySpec::new().without::<Bomb>(), 1),
                (QuerySpec::new().with::<Bomb>(), 0),
            ] {
                let mut query = world.prepare_query1::<Position>(spec, policy).unwrap();
                assert_eq!(
                    query.iter(&mut world, QueryWindow::All).unwrap().count(),
                    found
                );
            }
        }
        world.despawn(id).unwrap();
        assert_eq!(world.entity_ids().count(), 0);
    }
}
