use moirai::component::{ComponentOptions, RegistrationError};
use moirai::event::{EventOptions, EventReaderStart};
use moirai::query::{QueryPolicy, QuerySpec, QueryWindow};
use moirai::world::{World, WorldBuilder, WorldError};
use std::rc::Rc;

#[derive(Clone, Copy)]
#[allow(dead_code)]
struct Health(i32);

#[test]
fn lifecycle_policy_is_fixed_at_registration_and_skips_disabled_channels() {
    struct Inactive;
    let mut builder = WorldBuilder::new();
    let quiet = ComponentOptions::table().with_lifecycle_events(false);
    let health = builder
        .register_component_named::<Health>(Some("hp"), quiet)
        .unwrap();
    builder.component_lifecycle_events(false);
    assert_eq!(
        builder
            .register_component_named::<Health>(Some("hp"), ComponentOptions::table())
            .unwrap(),
        health
    );
    let hidden = builder.register_tag("hidden").unwrap();
    assert_eq!(
        builder
            .add_event::<u8>(EventOptions::manual())
            .unwrap()
            .index(),
        0
    );
    let tag = builder
        .register_component::<Inactive>(ComponentOptions::tag().with_lifecycle_events(true))
        .unwrap();
    builder
        .register_tag_with_options(
            "tracked",
            ComponentOptions::tag().with_lifecycle_events(true),
        )
        .unwrap();
    builder.component_lifecycle_events(true);
    assert!(matches!(
        builder.register_tag("hidden"),
        Err(RegistrationError::LayoutConflict { .. })
    ));
    assert!(matches!(
        builder.register_component_named::<Health>(Some("hp"), ComponentOptions::table()),
        Err(RegistrationError::LayoutConflict { .. })
    ));
    assert!(matches!(
        builder
            .register_component::<Inactive>(ComponentOptions::tag().with_lifecycle_events(false)),
        Err(RegistrationError::LayoutConflict { .. })
    ));
    assert_eq!(
        builder
            .add_event::<u16>(EventOptions::manual())
            .unwrap()
            .index(),
        5
    );

    let mut world = builder.build().unwrap();
    let id = world.spawn().unwrap();
    world.insert(id, Health(1)).unwrap();
    world.add_tag(id, &hidden).unwrap();
    world.add_tag(id, &tag).unwrap();
    world.send(7u8).unwrap();
    world.despawn(id).unwrap();
    let start = EventReaderStart::OldestRetained;
    let mut adds = world.on_add_reader::<Inactive>(start).unwrap();
    let mut removes = world.on_remove_reader::<Inactive>(start).unwrap();
    let mut ordinary = world.event_reader::<u8>(start).unwrap();
    assert_eq!(world.read_event(&mut adds).unwrap().unwrap().entity, id);
    assert_eq!(world.read_event(&mut removes).unwrap().unwrap().entity, id);
    assert_eq!(world.read_event(&mut ordinary).unwrap(), Some(&7));
    let Err(error) = world.on_add_reader::<Health>(start) else {
        panic!("unexpected reader")
    };
    #[cfg(feature = "std")]
    assert!(error.to_string().contains("Health"));
    assert!(matches!(
        error,
        WorldError::ComponentLifecycleEventsDisabled { .. }
    ));
    assert!(matches!(
        world.on_remove_reader::<Health>(EventReaderStart::FromNow),
        Err(WorldError::ComponentLifecycleEventsDisabled { .. })
    ));
}

#[test]
fn disabled_notifications_preserve_query_membership_and_ticks() {
    for storage in [ComponentOptions::sparse(), ComponentOptions::table()] {
        let mut builder = WorldBuilder::new();
        builder
            .component_lifecycle_events(false)
            .register_component::<Health>(storage)
            .unwrap();
        let mut world = builder.build().unwrap();
        let mut queries = [
            QueryPolicy::Prepared,
            QueryPolicy::Membership,
            QueryPolicy::DeltaMembership,
            QueryPolicy::Result,
        ]
        .map(|policy| {
            world
                .prepare_query1::<Health>(QuerySpec::new(), policy)
                .unwrap()
        });
        let [mut added, mut changed] = [
            QuerySpec::new().added::<Health>(),
            QuerySpec::new().changed::<Health>(),
        ]
        .map(|spec| {
            world
                .prepare_query1::<Health>(spec, QueryPolicy::DeltaMembership)
                .unwrap()
        });
        let before = world.change_tick();
        let id = world.spawn_bundle((Health(3),)).unwrap();
        assert_eq!(
            added
                .iter(&mut world, QueryWindow::Since(before))
                .unwrap()
                .count(),
            1
        );
        let inserted = world.change_tick();
        world.insert(id, Health(5)).unwrap();
        assert_eq!(
            added
                .iter(&mut world, QueryWindow::Since(inserted))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            changed
                .iter(&mut world, QueryWindow::Since(inserted))
                .unwrap()
                .count(),
            1
        );
        let mut check = |world: &mut World, expected| {
            for query in &mut queries {
                assert_eq!(
                    query.iter(world, QueryWindow::All).unwrap().count(),
                    expected
                );
            }
        };
        check(&mut world, 1);
        world.commands().unwrap().remove::<Health>(id).unwrap();
        world.flush().unwrap();
        check(&mut world, 0);
        world.commands().unwrap().insert(id, Health(4)).unwrap();
        world.flush().unwrap();
        check(&mut world, 1);
        world.despawn(id).unwrap();
        check(&mut world, 0);
    }
}

#[test]
fn component_added_emitted_after_commit() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let mut reader = world
        .on_add_reader::<Health>(EventReaderStart::OldestRetained)
        .expect("reader");

    let entity = world.spawn().expect("spawn");
    world.insert(entity, Health(3)).expect("insert");

    let event = world.read_event(&mut reader).expect("read").expect("event");
    assert_eq!(event.entity, entity);
}

#[test]
fn deferred_insert_emits_after_flush() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let mut reader = world
        .on_add_reader::<Health>(EventReaderStart::OldestRetained)
        .expect("reader");

    let entity = world
        .commands()
        .expect("commands")
        .spawn()
        .expect("reserve");
    world
        .commands()
        .expect("commands")
        .insert(entity, Health(9))
        .expect("queue");
    world.flush().expect("flush");

    let event = world.read_event(&mut reader).expect("read").expect("event");
    assert_eq!(event.entity, entity);
    assert!(world.is_alive(entity));
}

#[test]
fn replacement_does_not_emit_second_add() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let mut reader = world
        .on_add_reader::<Health>(EventReaderStart::OldestRetained)
        .expect("reader");

    let entity = world.spawn().expect("spawn");
    world.insert(entity, Health(1)).expect("first");
    world.insert(entity, Health(2)).expect("replace");
    let mut commands = world.commands().expect("commands");
    commands.insert(entity, Health(3)).expect("queue replace");
    world.flush().expect("flush");

    assert!(world.read_event(&mut reader).expect("one").is_some());
    assert!(world.read_event(&mut reader).expect("two").is_none());
    let health = world.get::<Health>(entity).expect("get").expect("present");
    assert_eq!(health.0, 3);
}

#[test]
fn deferred_remove_of_absent_sparse_component_emits_nothing() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let mut remove_reader = world
        .on_remove_reader::<Health>(EventReaderStart::OldestRetained)
        .expect("reader");

    let entity = world
        .commands()
        .expect("commands")
        .spawn()
        .expect("reserve");
    world
        .commands()
        .expect("commands")
        .remove::<Health>(entity)
        .expect("queue");
    world.flush().expect("flush");

    assert!(world
        .read_event(&mut remove_reader)
        .expect("read")
        .is_none());
}

#[test]
fn late_lifecycle_reader_observes_all_additions_in_order() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");

    let first = world.spawn().expect("first spawn");
    world.insert(first, Health(1)).expect("first insert");
    let second = world.spawn().expect("second spawn");
    world.insert(second, Health(2)).expect("second insert");

    let mut reader = world
        .on_add_reader::<Health>(EventReaderStart::OldestRetained)
        .expect("late reader");
    assert_eq!(
        world
            .read_event(&mut reader)
            .expect("first read")
            .expect("first event")
            .entity,
        first
    );
    assert_eq!(
        world
            .read_event(&mut reader)
            .expect("second read")
            .expect("second event")
            .entity,
        second
    );
}

#[test]
fn a_registry_wider_than_a_machine_word_reports_and_releases_every_component() {
    struct Wide<const N: usize>(#[allow(dead_code)] Rc<()>);

    let mut builder = WorldBuilder::new();
    macro_rules! register {
        ($($n:literal)*) => { $(
            builder.register_component::<Wide<$n>>(ComponentOptions::sparse()).expect("register");
        )* };
    }
    register!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33 34);
    register!(35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64 65 66);
    let mut world = builder.build().expect("build");
    let mut added = world
        .on_add_reader::<Wide<65>>(EventReaderStart::FromNow)
        .expect("added");
    let mut removed = world
        .on_remove_reader::<Wide<66>>(EventReaderStart::FromNow)
        .expect("removed");

    let held = Rc::new(());
    let value = || Rc::clone(&held);
    let entity = world
        .spawn_bundle((Wide::<0>(value()), Wide::<62>(value()), Wide::<65>(value())))
        .expect("bundle");
    world
        .insert(entity, Wide::<63>(value()))
        .expect("last single index");
    world.insert(entity, Wide::<66>(value())).expect("insert");
    world.insert(entity, Wide::<61>(value())).expect("insert");
    let mut commands = world.commands().expect("commands");
    commands.insert(entity, Wide::<64>(value())).expect("queue");
    commands.remove::<Wide<61>>(entity).expect("queue");
    world.flush().expect("flush");
    assert!(world.get::<Wide<64>>(entity).expect("get").is_some());
    assert!(world.get::<Wide<61>>(entity).expect("get").is_none());
    assert_eq!(
        world
            .read_event(&mut added)
            .expect("read")
            .map(|e| e.entity),
        Some(entity)
    );
    assert_eq!(Rc::strong_count(&held), 7);

    world.despawn(entity).expect("despawn");
    assert_eq!(Rc::strong_count(&held), 1);
    assert_eq!(
        world
            .read_event(&mut removed)
            .expect("read")
            .map(|e| e.entity),
        Some(entity)
    );

    let reused = world.spawn().expect("reuse");
    assert!(world.get::<Wide<63>>(reused).expect("get").is_none());
    assert!(world.get::<Wide<66>>(reused).expect("get").is_none());
}
