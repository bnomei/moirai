/// Where registered component data is stored in the world.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum StorageKind {
    /// Per-entity sparse set; the default for tags and data components.
    Sparse,
    /// Column storage shared by entities in the same archetype.
    Table,
}

/// Registration-time storage, tag, and lifecycle event policy for one component.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct ComponentOptions {
    storage: StorageKind,
    is_tag: bool,
    pub(crate) lifecycle_events: Option<bool>,
}

impl ComponentOptions {
    /// Default sparse-set storage for ordinary data components.
    pub const fn sparse() -> Self {
        Self {
            storage: StorageKind::Sparse,
            is_tag: false,
            lifecycle_events: None,
        }
    }

    /// Archetype column storage for data components.
    pub const fn table() -> Self {
        Self {
            storage: StorageKind::Table,
            is_tag: false,
            lifecycle_events: None,
        }
    }

    /// Zero-sized marker component stored in sparse sets.
    pub const fn tag() -> Self {
        Self {
            storage: StorageKind::Sparse,
            is_tag: true,
            lifecycle_events: None,
        }
    }

    /// Overrides the [world default](crate::WorldBuilder::component_lifecycle_events)
    /// for both addition and removal notifications. This does not affect change
    /// ticks, query membership, or ordinary events.
    pub const fn with_lifecycle_events(mut self, enabled: bool) -> Self {
        self.lifecycle_events = Some(enabled);
        self
    }

    #[cfg(test)]
    pub(crate) const fn test_tag_table() -> Self {
        Self {
            storage: StorageKind::Table,
            is_tag: true,
            lifecycle_events: None,
        }
    }

    pub(crate) fn storage(self) -> StorageKind {
        self.storage
    }

    pub(crate) fn is_tag(self) -> bool {
        self.is_tag
    }
}
