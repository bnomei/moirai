//! Run guard and per-system event access for schedule execution.
//!
//! [`RunGuard`] tracks whether the world is idle or running a stage operation and,
//! when present, which event channels the active system may emit or consume.

use crate::event::EventId;
use crate::operation::StageOperation;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::any::TypeId;

/// A system's declared channels. Sends resolve by type; readers already carry a channel ID.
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
        /// `None` for a system that declared no events.
        event_access: Option<Rc<EventAccess>>,
    },
}

impl RunGuard {
    /// Reject stale channel IDs if a callback replaced the world.
    #[inline(always)]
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
            Self::Idle => true,
            Self::Running { event_access, .. } => event_access
                .as_ref()
                .is_some_and(|access| access.emitted.iter().any(|(_, id)| id == event_id)),
        }
    }

    #[inline(always)]
    pub fn permits_consume(&self, event_id: &EventId) -> bool {
        match self {
            Self::Idle => true,
            Self::Running { event_access, .. } => event_access
                .as_ref()
                .is_some_and(|access| access.consumed.contains(event_id)),
        }
    }
}
