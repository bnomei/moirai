//! Run guard and per-system event access for schedule execution.
//!
//! [`RunGuard`] tracks whether the world is idle or running a stage operation and,
//! when present, which event channels the active system may emit or consume.

use crate::event::EventId;
use crate::operation::StageOperation;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::any::TypeId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EventAccess {
    SingleEmit(TypeId, EventId),
    Lists {
        emitted: Vec<EventId>,
        consumed: Vec<EventId>,
    },
}

impl Default for EventAccess {
    fn default() -> Self {
        Self::new(Vec::new(), Vec::new())
    }
}

impl EventAccess {
    pub fn new(emitted: Vec<EventId>, consumed: Vec<EventId>) -> Self {
        Self::Lists { emitted, consumed }
    }

    pub fn can_emit(&self, event_id: &EventId) -> bool {
        match self {
            Self::SingleEmit(_, id) => id == event_id,
            Self::Lists { emitted, .. } => emitted.contains(event_id),
        }
    }

    pub fn can_consume(&self, event_id: &EventId) -> bool {
        match self {
            Self::SingleEmit(..) => false,
            Self::Lists { consumed, .. } => consumed.contains(event_id),
        }
    }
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
    pub(crate) fn single_emit(&self, ty: TypeId, owner: &super::WorldOwner) -> Option<&EventId> {
        let Self::Running {
            event_access: Some(access),
            ..
        } = self
        else {
            return None;
        };
        match access.as_ref() {
            EventAccess::SingleEmit(key, id) if *key == ty && id.has_owner(owner) => Some(id),
            _ => None,
        }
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
            } => access.can_emit(event_id),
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
            } => access.can_consume(event_id),
        }
    }
}
