use moirai::component::ComponentOptions;
use moirai::world::{WorldBuilder, WorldError};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Health(i32);

#[test]
fn sparse_world_vertical_slice() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register health");
    let mut world = builder.build().expect("build world");

    let a = world.spawn().expect("spawn a");
    let b = world.spawn().expect("spawn b");
    assert!(world.insert(a, Health(10)).expect("insert a").is_none());
    assert!(world.insert(b, Health(20)).expect("insert b").is_none());
    assert_eq!(
        world.get::<Health>(a).expect("get a").map(|h| h.0),
        Some(10)
    );

    assert_eq!(
        world.insert(a, Health(15)).expect("replace a").map(|h| h.0),
        Some(10)
    );
    assert_eq!(world.len_sparse::<Health>().expect("len"), 2);

    world.despawn(a).expect("despawn a");
    assert!(!world.is_alive(a));
    assert_eq!(
        world.get::<Health>(a),
        Err(WorldError::StaleEntity { entity: a })
    );

    let c = world.spawn().expect("spawn c");
    assert!(world.is_alive(c));
    assert!(world.insert(c, Health(99)).expect("insert c").is_none());
    assert_eq!(
        world.get::<Health>(c).expect("get c").map(|h| h.0),
        Some(99)
    );
    assert_eq!(
        world.get::<Health>(a),
        Err(WorldError::StaleEntity { entity: a })
    );
    assert_eq!(
        world.get::<Health>(b).expect("get b").map(|h| h.0),
        Some(20)
    );
}

#[test]
fn stale_and_unregistered_targets_do_not_change_storage() {
    let mut builder = WorldBuilder::new();
    builder
        .register_component::<Health>(ComponentOptions::sparse())
        .expect("register");
    let mut world = builder.build().expect("build");
    let entity = world.spawn().expect("spawn");
    world.insert(entity, Health(1)).expect("seed component");
    world.despawn(entity).expect("despawn");
    let before = world.len_sparse::<Health>().expect("len");
    assert_eq!(
        world.insert(entity, Health(2)),
        Err(WorldError::StaleEntity { entity })
    );
    assert_eq!(
        world.remove::<Health>(entity),
        Err(WorldError::StaleEntity { entity })
    );
    // A dead entity is reported before an unknown type.
    assert_eq!(
        world.insert(entity, 0_u8),
        Err(WorldError::StaleEntity { entity })
    );
    let live = world.spawn().expect("spawn");
    let unregistered = WorldError::UnregisteredComponent { name: "u8".into() };
    assert_eq!(world.insert(live, 0_u8), Err(unregistered.clone()));
    assert_eq!(world.remove::<u8>(live), Err(unregistered));
    assert_eq!(world.len_sparse::<Health>().expect("len after"), before);
}

#[test]
fn len_sparse_refuses_components_without_a_sparse_value() {
    struct InTable;
    struct Marked;
    struct Unknown;

    let mut builder = WorldBuilder::new();
    builder
        .register_component::<InTable>(ComponentOptions::table())
        .expect("table");
    builder
        .register_component::<Marked>(ComponentOptions::tag())
        .expect("tag");
    let world = builder.build().expect("world");
    assert!(matches!(
        world.len_sparse::<InTable>(),
        Err(WorldError::WrongStorageKind { .. })
    ));
    assert!(matches!(
        world.len_sparse::<Marked>(),
        Err(WorldError::WrongStorageKind { .. })
    ));
    assert!(matches!(
        world.len_sparse::<Unknown>(),
        Err(WorldError::UnregisteredComponent { .. })
    ));
}
