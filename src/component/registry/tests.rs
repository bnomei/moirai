use core::any::TypeId;
use core::mem::{align_of, size_of};

use super::*;
use crate::component::{ComponentOptions, StorageKind};
use crate::world::WorldOwner;
use rstest::rstest;

struct Marker;
struct Position {
    _x: i32,
    _y: i32,
}
struct DroppingTag(#[allow(dead_code)] String);

macro_rules! array_types {
    ($($len:literal)*) => { [$(TypeId::of::<[(); $len]>()),*] };
}

#[test]
fn sealed_directory_distinguishes_colliding_hits_and_misses() {
    // With two typed entries the directory has eight buckets. Any seventeen distinct
    // types supply three sharing a home bucket, on any toolchain.
    let ids = array_types!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16);
    let group = (0..8)
        .map(|bucket| {
            ids.iter()
                .copied()
                .filter(|&id| type_bits(id) & 7 == bucket)
                .collect::<Vec<_>>()
        })
        .find(|group| group.len() >= 3)
        .unwrap();
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_inner(
            &owner,
            "a",
            Some(group[0]),
            ComponentOptions::sparse(),
            0,
            1,
        )
        .unwrap();
    for i in 1..7 {
        registry
            .register_untyped(&owner, &format!("tag{i}"), ComponentOptions::tag())
            .unwrap();
    }
    let mut registry = registry.seal();
    assert_eq!(registry.directory.0.len(), 4);
    assert_eq!(registry.index_of_type(group[0]), Some(0));
    assert_eq!(registry.index_of_type(group[1]), None);
    registry
        .register_inner(
            &owner,
            "b",
            Some(group[1]),
            ComponentOptions::sparse(),
            0,
            1,
        )
        .unwrap();
    let mut registry = registry.seal();
    assert_eq!(registry.directory.0.len(), 8);
    assert_eq!(registry.index_of_type(group[0]), Some(0));
    assert_eq!(registry.index_of_type(group[1]), Some(7));
    assert_eq!(registry.likely(type_bits(group[1])), Some(7));
    assert_eq!(registry.index_of_type(group[2]), None);
    let marker = registry
        .register_typed::<Marker>(&owner, None, ComponentOptions::tag())
        .unwrap();
    // Registration drops the directory, and a scan still finds every type.
    assert_eq!(registry.directory.0.len(), 0);
    assert_eq!(registry.index_of_type(group[1]), Some(7));
    assert_eq!(registry.likely(type_bits(group[1])), Some(7));
    assert_eq!(registry.index_of_type(group[2]), None);
    assert_eq!(registry.likely(type_bits(group[2])), None);
    assert_eq!(marker.index(), 8);
    assert_eq!(registry.seal().id_of::<Marker>(&owner), Some(marker));
}

#[test]
fn registries_too_large_for_the_directory_still_find_their_types() {
    let wanted = TypeId::of::<Marker>();
    for len in [usize::from(u16::MAX), usize::from(u16::MAX) + 1] {
        let type_at = |index: usize| (index == len - 1).then_some(wanted);
        let directory = TypeDirectory::new(len, &type_at);
        assert_eq!(directory.search(wanted, len, type_at), Some(len - 1));
        assert_eq!(
            directory.likely(type_bits(wanted)).is_some(),
            len == usize::from(u16::MAX)
        );
    }
}

#[test]
fn directory_tags_find_every_registered_type() {
    let ids = array_types!(
        0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19
        20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39
    );
    for len in 0..=ids.len() {
        let directory = TypeDirectory::new(len, &|index| Some(ids[index]));
        for (index, &id) in ids[..len].iter().enumerate() {
            assert_eq!(directory.likely(type_bits(id)), Some(index));
        }
        for &id in &ids[len..] {
            assert!(directory
                .likely(type_bits(id))
                .is_none_or(|index| index < len));
        }
    }
}

#[rstest]
fn first_registration_succeeds() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let id = registry
        .register_typed::<Position>(&owner, None, ComponentOptions::sparse())
        .expect("first registration");
    assert_eq!(id.index(), 0);
}

#[rstest]
fn untyped_repeat_reuses_its_id_among_distinct_tags() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let first = registry
        .register_untyped(&owner, "first", ComponentOptions::tag())
        .expect("first");
    let second = registry
        .register_untyped(&owner, "second", ComponentOptions::tag())
        .expect("second");
    assert_ne!(first, second);
    assert_eq!(
        registry.register_untyped(&owner, "second", ComponentOptions::tag()),
        Ok(second)
    );
    assert_eq!(registry.len(), 2);
}

#[rstest]
fn exact_repeat_is_idempotent() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let first = registry
        .register_typed::<Position>(&owner, None, ComponentOptions::sparse())
        .expect("first");
    let second = registry
        .register_typed::<Position>(&owner, None, ComponentOptions::sparse())
        .expect("repeat");
    assert_eq!(first, second);
    assert_eq!(registry.len(), 1);
}

#[rstest]
fn first_conflicting_entry_determines_error() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("pos"), ComponentOptions::sparse())
        .unwrap();
    registry
        .register_typed::<Marker>(&owner, Some("marker"), ComponentOptions::tag())
        .unwrap();
    assert_eq!(
        registry.register_typed::<Marker>(&owner, Some("pos"), ComponentOptions::tag()),
        Err(RegistrationError::NameConflict {
            name: "pos".into(),
            existing: "pos".into(),
            requested: "pos".into(),
        })
    );
    assert_eq!(
        registry.register_typed::<Position>(&owner, Some("marker"), ComponentOptions::sparse()),
        Err(RegistrationError::TypeConflict {
            name: "marker".into(),
            existing: "pos".into(),
            requested: "marker".into(),
        })
    );
    assert_eq!(registry.len(), 2);
}

#[rstest]
fn conflicting_options_fail_without_mutation() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, None, ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Position>(&owner, None, ComponentOptions::table())
        .expect_err("conflict");
    assert!(matches!(err, RegistrationError::TypeConflict { .. }));
    assert_eq!(registry.len(), 1);
}

#[rstest]
fn same_name_different_type_fails() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("shared"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Marker>(&owner, Some("shared"), ComponentOptions::tag())
        .expect_err("name conflict");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn typed_non_zst_tag_fails() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let err = registry
        .register_typed::<Position>(&owner, None, ComponentOptions::tag())
        .expect_err("invalid tag");
    assert!(matches!(err, RegistrationError::InvalidTag { .. }));
}

#[rstest]
fn untyped_registration_requires_tag_options() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let err = registry
        .register_untyped(&owner, "marker", ComponentOptions::sparse())
        .expect_err("untyped sparse");
    assert!(matches!(err, RegistrationError::LayoutConflict { .. }));
}

#[rstest]
fn dropping_tag_fails() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let err = registry
        .register_typed::<DroppingTag>(&owner, None, ComponentOptions::tag())
        .expect_err("dropping tag");
    assert!(matches!(err, RegistrationError::InvalidTag { .. }));
}

#[rstest]
fn component_id_rejects_foreign_owner() {
    let owner_a = WorldOwner::new();
    let owner_b = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let id = registry
        .register_typed::<Marker>(&owner_a, None, ComponentOptions::tag())
        .expect("register");
    assert!(matches!(
        id.validate_owner(&owner_b),
        Err(RegistrationError::LayoutConflict { .. })
    ));
}

#[rstest]
fn storage_kind_and_lookup_helpers() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let sparse = registry
        .register_typed::<Position>(&owner, Some("pos"), ComponentOptions::sparse())
        .expect("sparse");
    let tag = registry
        .register_typed::<Marker>(&owner, Some("marker"), ComponentOptions::tag())
        .expect("tag");

    assert_eq!(registry.storage_kind(&sparse), Some(StorageKind::Sparse));
    assert_eq!(registry.storage_kind(&tag), Some(StorageKind::Sparse));
    assert_eq!(registry.is_tag(&tag), Some(true));
    assert!(registry.entry_is_tag(tag.index()));
    assert_eq!(
        registry.index_of_type(core::any::TypeId::of::<Position>()),
        Some(sparse.index())
    );
    assert_eq!(registry.id_of::<Position>(&owner), Some(sparse.clone()));
    assert_eq!(registry.component_name(&sparse), "pos");
    assert_eq!(
        registry.component_name(&ComponentId::new(owner, 99)),
        "<unknown component>"
    );
}

#[rstest]
fn tag_table_storage_is_rejected() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let err = registry
        .register_typed::<Marker>(&owner, None, ComponentOptions::test_tag_table())
        .expect_err("tag table");
    assert!(matches!(err, RegistrationError::UnsupportedStorage { .. }));
}

#[rstest]
fn untyped_tag_table_storage_is_rejected() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    let err = registry
        .register_untyped(&owner, "marker", ComponentOptions::test_tag_table())
        .expect_err("untyped tag table");
    assert!(matches!(err, RegistrationError::UnsupportedStorage { .. }));
}

#[rstest]
fn layout_conflict_reports_detail() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("pos"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Position>(&owner, Some("other"), ComponentOptions::sparse())
        .expect_err("layout");
    assert!(matches!(err, RegistrationError::TypeConflict { .. }));
}

#[rstest]
fn layout_conflict_reports_existing_and_requested_layout() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("pos"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_inner(
            &owner,
            "pos-alias",
            Some(TypeId::of::<Position>()),
            ComponentOptions::sparse(),
            size_of::<Position>() + 1,
            align_of::<Position>(),
        )
        .expect_err("layout");
    let size = size_of::<Position>();
    let align = align_of::<Position>();
    let type_id = Some(TypeId::of::<Position>());
    let detail = format!(
        "existing=pos:{size}x{align} {type_id:?} Sparse; \
         requested=pos-alias:{}x{align} {type_id:?} Sparse",
        size + 1
    );
    assert_eq!(
        err,
        RegistrationError::LayoutConflict {
            name: "pos-alias".into(),
            detail,
        }
    );
}

#[rstest]
fn type_conflict_detects_same_type_different_name() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("first"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Position>(&owner, Some("second"), ComponentOptions::sparse())
        .expect_err("type");
    assert!(matches!(err, RegistrationError::TypeConflict { .. }));
}

#[rstest]
fn name_conflict_detects_same_name_different_type() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("shared"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Marker>(&owner, Some("shared"), ComponentOptions::tag())
        .expect_err("name");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn type_conflict_with_renamed_repeat() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("a"), ComponentOptions::sparse())
        .expect("first");
    let err = registry
        .register_typed::<Position>(&owner, Some("b"), ComponentOptions::sparse())
        .expect_err("rename");
    assert!(matches!(err, RegistrationError::TypeConflict { .. }));
}

#[rstest]
fn name_conflict_detects_matching_name_with_different_tag_kind() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("shared"), ComponentOptions::sparse())
        .expect("sparse");
    let err = registry
        .register_inner(
            &owner,
            "shared",
            Some(TypeId::of::<Marker>()),
            ComponentOptions::tag(),
            0,
            1,
        )
        .expect_err("tag");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn type_conflict_same_type_different_storage_kind() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("velocity"), ComponentOptions::sparse())
        .expect("sparse");
    let err = registry
        .register_inner(
            &owner,
            "velocity",
            Some(TypeId::of::<Position>()),
            ComponentOptions::table(),
            size_of::<Position>(),
            align_of::<Position>(),
        )
        .expect_err("storage");
    assert!(matches!(err, RegistrationError::TypeConflict { .. }));
}

#[rstest]
fn name_conflict_untyped_same_tag_kind_different_size() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_inner(&owner, "shared", None, ComponentOptions::tag(), 0, 1)
        .expect("tag");
    let err = registry
        .register_inner(&owner, "shared", None, ComponentOptions::tag(), 8, 8)
        .expect_err("size");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn name_conflict_untyped_same_tag_kind_different_align() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_inner(&owner, "shared", None, ComponentOptions::tag(), 0, 1)
        .expect("tag");
    let err = registry
        .register_inner(&owner, "shared", None, ComponentOptions::tag(), 0, 4)
        .expect_err("align");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn name_conflict_untyped_sparse_and_tag_share_name() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_inner(&owner, "shared", None, ComponentOptions::tag(), 0, 1)
        .expect("tag");
    let err = registry
        .register_inner(&owner, "shared", None, ComponentOptions::sparse(), 0, 1)
        .expect_err("sparse");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn name_conflict_same_name_different_storage_on_name_branch() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("shared"), ComponentOptions::sparse())
        .expect("sparse");
    let err = registry
        .register_inner(
            &owner,
            "shared",
            Some(TypeId::of::<Marker>()),
            ComponentOptions::table(),
            size_of::<Marker>(),
            align_of::<Marker>(),
        )
        .expect_err("storage");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[rstest]
fn name_conflict_detects_matching_name_with_different_layout() {
    let owner = WorldOwner::new();
    let mut registry = ComponentRegistry::new();
    registry
        .register_typed::<Position>(&owner, Some("shared"), ComponentOptions::sparse())
        .expect("sparse");
    let err = registry
        .register_inner(
            &owner,
            "shared",
            Some(TypeId::of::<Marker>()),
            ComponentOptions::sparse(),
            size_of::<Marker>(),
            align_of::<Marker>(),
        )
        .expect_err("layout");
    assert!(matches!(err, RegistrationError::NameConflict { .. }));
}

#[test]
fn directory_without_memory_stays_empty_and_finds_nothing() {
    let directory = TypeDirectory::filled(usize::MAX, core::iter::empty());
    assert!(directory.0.is_empty());
    assert_eq!(directory.likely(type_bits(TypeId::of::<u8>())), None);
}
