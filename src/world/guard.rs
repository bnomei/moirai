//! Run guard and per-system event access for schedule execution.
//!
//! [`RunGuard`] tracks whether the world is idle or running a stage operation and,
//! when present, which event channels the active system may emit or consume.

use crate::event::EventId;
use crate::operation::StageOperation;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::any::TypeId;

/// Channels a system declared. Emitted ones keep their event type, so a send finds its channel
/// without searching the registry.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct EventAccess {
    pub emitted: Vec<(TypeId, EventId)>,
    pub consumed: Vec<EventId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RunGuard {
    Idle,
    Running {
        operation: StageOperation,
        event_access: Option<Rc<EventAccess>>,
    },
}

impl RunGuard {
    /// The declared channel for events of type `ty` in the world that `owner` names.
    pub(crate) fn declared_emit(&self, ty: TypeId, owner: &super::WorldOwner) -> Option<&EventId> {
        let Self::Running {
            event_access: Some(access),
            ..
        } = self
        else {
            return None;
        };
        let (_, id) = access.emitted.iter().find(|(key, _)| *key == ty)?;
        id.has_owner(owner).then_some(id)
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    pub fn operation(&self) -> Option<StageOperation> {
        match self {
            Self::Idle => None,
            Self::Running { operation, .. } => Some(*operation),
        }
    }

    pub fn permits_emit(&self, event_id: &EventId) -> bool {
        match self {
            Self::Idle
            | Self::Running {
                event_access: None, ..
            } => true,
            Self::Running {
                event_access: Some(access),
                ..
            } => access.emitted.iter().any(|(_, id)| id == event_id),
        }
    }

    pub fn permits_consume(&self, event_id: &EventId) -> bool {
        match self {
            Self::Idle
            | Self::Running {
                event_access: None, ..
            } => true,
            Self::Running {
                event_access: Some(access),
                ..
            } => access.consumed.contains(event_id),
        }
    }
}
