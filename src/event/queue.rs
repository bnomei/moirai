//! Event channel storage, retention enforcement, and independent typed readers.
//!
//! [`EventStorage`] backs send/read/fork operations. [`EventReader`] tracks a private cursor and
//! clones payloads so multiple readers can observe the same channel independently.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::any::Any;
use core::marker::PhantomData;
#[cfg(test)]
use core::mem;

use crate::event::registry::{EventId, EventRetention};
use crate::operation::StageOperation;
use crate::world::{EventReadError, WorldError, WorldOwner};

#[allow(dead_code)]
pub(crate) struct EventStorage {
    channels: Vec<EventChannel>,
    dirty_frame_channels: [Vec<usize>; 2],
}

struct EventChannel {
    entries: EventEntries,
    active_len: usize,
    next_sequence: u64,
    oldest_retained: u64,
    retention: EventRetention,
    closed: bool,
    queued_for_frame_clear: bool,
}

struct EventEntry {
    sequence: u64,
    payload: Box<dyn Any>,
}

enum EventEntries {
    Linear(Vec<EventEntry>),
    Ring(VecDeque<EventEntry>),
}

const LINEAR_BOUNDED_CAPACITY_MAX: usize = 16;

/// Explicit reader cursor policy when creating an [`EventReader`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EventReaderStart {
    /// Begin at the oldest payload still retained by the channel.
    OldestRetained,
    /// Begin after the current channel tail, skipping prior history.
    FromNow,
}

/// Independent typed event reader whose reads own cloned payloads.
///
/// Forked readers replay from their own cursor without advancing the parent.
pub struct EventReader<E> {
    owner: WorldOwner,
    pub(crate) event_id: EventId,
    cursor: u64,
    // A reader can be widened after a read. The box must drop the concrete clone.
    last_payload: Option<Box<dyn Any>>,
    _marker: PhantomData<E>,
}

#[cold]
#[inline(never)]
fn no_channel(index: usize) -> WorldError {
    WorldError::UnregisteredEvent {
        name: alloc::format!("event {index}"),
    }
}

impl EventStorage {
    pub fn from_retentions(retentions: impl Iterator<Item = EventRetention>) -> Self {
        Self {
            channels: retentions.map(EventChannel::new).collect(),
            dirty_frame_channels: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self {
            channels: Vec::with_capacity(capacity),
            dirty_frame_channels: Default::default(),
        }
    }

    #[cfg(test)]
    pub fn ensure_channel(&mut self, index: usize, retention: EventRetention) {
        while self.channels.len() <= index {
            self.channels
                .push(EventChannel::new(EventRetention::Manual));
        }
        let channel = &mut self.channels[index];
        if channel.retention == retention {
            return;
        }
        if let EventRetention::Frame(previous) = channel.retention {
            if channel.queued_for_frame_clear {
                self.dirty_frame_channels[previous as usize].retain(|&i| i != index);
                channel.queued_for_frame_clear = false;
            }
        }
        channel.set_retention(retention);
        if let EventRetention::Frame(operation) = retention {
            if channel.active_len != 0 || channel.oldest_retained != channel.next_sequence {
                self.dirty_frame_channels[operation as usize].push(index);
                channel.queued_for_frame_clear = true;
            }
        }
    }

    pub fn send<E: Clone + 'static>(
        &mut self,
        event_id: &EventId,
        event: E,
    ) -> Result<(), WorldError> {
        self.send_at(event_id.index(), event)
    }

    pub(crate) fn send_at<E: Clone + 'static>(
        &mut self,
        index: usize,
        event: E,
    ) -> Result<(), WorldError> {
        let Some(channel) = self.channels.get_mut(index) else {
            return Err(no_channel(index));
        };
        if channel.closed {
            return Err(WorldError::EventChannelClosed);
        }
        let sequence = match channel.next_sequence.checked_add(1) {
            Some(sequence) => sequence,
            None => {
                channel.closed = true;
                return Err(WorldError::EventChannelClosed);
            }
        };
        let capacity = match channel.retention {
            EventRetention::Bounded(capacity) => Some(capacity),
            EventRetention::Manual => None,
            EventRetention::Frame(operation) => {
                if !channel.queued_for_frame_clear {
                    // Replacing a recycled payload can panic in Drop. Cleanup must still
                    // advance the lag floor for this sequence, even if no entry was added.
                    self.dirty_frame_channels[operation as usize].push(index);
                    channel.queued_for_frame_clear = true;
                }
                None
            }
        };
        channel.next_sequence = sequence;
        match capacity {
            Some(capacity) => channel.push_bounded(capacity, sequence, event),
            None => channel.push_event(sequence, event),
        }
        Ok(())
    }

    pub fn read_next<'a, E: Clone + 'static>(
        &self,
        owner: &WorldOwner,
        reader: &'a mut EventReader<E>,
    ) -> Result<Option<&'a E>, EventReadError> {
        reader.validate_owner(owner)?;
        if !reader.event_id.has_owner(owner) {
            return Err(EventReadError::OwnerMismatch {
                name: alloc::format!("event {}", reader.event_id.index()),
            });
        }
        let channel = self.channels.get(reader.event_id.index()).ok_or_else(|| {
            EventReadError::UnregisteredEvent {
                name: alloc::format!("event {}", reader.event_id.index()),
            }
        })?;
        let cursor = reader.cursor;
        if cursor < channel.oldest_retained {
            let dropped = channel.oldest_retained - cursor;
            reader.cursor = channel.oldest_retained;
            return Err(EventReadError::Lagged { dropped });
        }
        let position = channel.position_after(cursor);
        let Some(position) = position else {
            if channel.closed {
                return Err(EventReadError::ChannelClosed);
            }
            return Ok(None);
        };
        let entry = channel
            .entries
            .get(position)
            .expect("active event position must be present");
        let sequence = entry.sequence;
        let event = entry
            .payload
            .downcast_ref::<E>()
            .ok_or_else(|| EventReadError::UnregisteredEvent {
                name: alloc::format!("event {}", reader.event_id.index()),
            })?
            .clone();
        // Take the box first so a panic dropping the previous clone leaves the cache empty.
        reader.last_payload = Some(match reader.last_payload.take() {
            Some(mut payload) => match payload.downcast_mut::<E>() {
                Some(slot) => {
                    *slot = event;
                    payload
                }
                None => Box::new(event),
            },
            None => Box::new(event),
        });
        reader.cursor = sequence;
        Ok(reader
            .last_payload
            .as_deref()
            .and_then(|p| p.downcast_ref()))
    }

    pub fn create_reader<E: Clone + 'static>(
        &self,
        owner: WorldOwner,
        event_id: EventId,
        start: EventReaderStart,
    ) -> Result<EventReader<E>, WorldError> {
        event_id
            .validate_owner(&owner)
            .map_err(map_registration_owner_error)?;
        let channel =
            self.channels
                .get(event_id.index())
                .ok_or_else(|| WorldError::UnregisteredEvent {
                    name: alloc::format!("event {}", event_id.index()),
                })?;
        let cursor = match start {
            EventReaderStart::OldestRetained => channel
                .first_active()
                .map(|entry| entry.sequence.saturating_sub(1))
                .unwrap_or(channel.oldest_retained),
            EventReaderStart::FromNow => channel.next_sequence,
        };
        Ok(EventReader {
            owner,
            event_id,
            cursor,
            last_payload: None,
            _marker: PhantomData,
        })
    }

    pub fn fork_reader<E: Clone + 'static>(
        &self,
        owner: &WorldOwner,
        reader: &EventReader<E>,
    ) -> Result<EventReader<E>, WorldError> {
        if let Err(error) = reader.validate_owner(owner) {
            return Err(map_read_owner_error(error));
        }
        reader
            .event_id
            .validate_owner(owner)
            .map_err(map_registration_owner_error)?;
        if reader.event_id.index() >= self.channels.len() {
            return Err(WorldError::UnregisteredEvent {
                name: alloc::format!("event {}", reader.event_id.index()),
            });
        }
        Ok(EventReader {
            owner: reader.owner.clone(),
            event_id: reader.event_id.clone(),
            cursor: reader.cursor,
            last_payload: None,
            _marker: PhantomData,
        })
    }

    #[cfg(test)]
    pub(crate) fn clear_channels_for_test(&mut self) {
        for list in &mut self.dirty_frame_channels {
            list.clear();
        }
        self.channels.clear();
    }

    #[cfg(test)]
    pub(crate) fn set_channel_state_for_test(
        &mut self,
        index: usize,
        next_sequence: u64,
        closed: bool,
    ) {
        if let Some(channel) = self.channels.get_mut(index) {
            if channel.active_len == 0 {
                channel.oldest_retained = next_sequence;
            }
            channel.next_sequence = next_sequence;
            channel.closed = closed;
        }
    }

    pub fn clear_frame(&mut self, operation: StageOperation) {
        for index in self.dirty_frame_channels[operation as usize].drain(..) {
            let channel = &mut self.channels[index];
            channel.recycle_payloads();
            channel.oldest_retained = channel.next_sequence;
            channel.queued_for_frame_clear = false;
        }
    }
}

impl EventChannel {
    fn new(retention: EventRetention) -> Self {
        Self {
            entries: EventEntries::new(retention),
            active_len: 0,
            next_sequence: 0,
            oldest_retained: 0,
            retention,
            closed: false,
            queued_for_frame_clear: false,
        }
    }

    fn enforce_capacity(&mut self, capacity: usize) {
        while self.active_len > capacity {
            self.entries.recycle_oldest();
            self.active_len -= 1;
        }
        self.refresh_oldest_retained();
    }

    #[inline(never)]
    fn push_bounded<E: 'static>(&mut self, capacity: usize, sequence: u64, event: E) {
        if capacity != 0 && capacity <= LINEAR_BOUNDED_CAPACITY_MAX && self.active_len == capacity {
            self.entries
                .overwrite_oldest_linear(self.active_len, sequence, event);
        } else {
            self.push_event(sequence, event);
        }
        self.enforce_capacity(capacity);
    }

    #[inline(always)]
    fn push_event<E: 'static>(&mut self, sequence: u64, event: E) {
        if let Some(entry) = self.entries.get_mut(self.active_len) {
            if let Some(slot) = entry.payload.downcast_mut::<E>() {
                *slot = event;
                entry.sequence = sequence;
                self.active_len += 1;
                return;
            }
        }
        self.push_payload(sequence, Box::new(event));
    }

    /// Kept untyped and out of line. Channels reuse their payloads once they have grown.
    #[inline(never)]
    fn push_payload(&mut self, sequence: u64, payload: Box<dyn Any>) {
        if let Some(entry) = self.entries.get_mut(self.active_len) {
            entry.payload = payload;
            entry.sequence = sequence;
        } else {
            self.entries.push(EventEntry { sequence, payload });
        }
        self.active_len += 1;
    }

    fn recycle_payloads(&mut self) {
        self.active_len = 0;
    }

    fn refresh_oldest_retained(&mut self) {
        self.oldest_retained = self
            .first_active()
            .map(|entry| entry.sequence.saturating_sub(1))
            .unwrap_or(self.next_sequence);
    }

    fn first_active(&self) -> Option<&EventEntry> {
        (self.active_len != 0)
            .then(|| self.entries.first())
            .flatten()
    }

    fn position_after(&self, sequence: u64) -> Option<usize> {
        let offset = sequence.checked_sub(self.oldest_retained)?;
        let position = usize::try_from(offset).ok()?;
        (position < self.active_len).then_some(position)
    }

    #[cfg(test)]
    fn set_retention(&mut self, retention: EventRetention) {
        self.entries.reconfigure(retention);
        self.retention = retention;
    }
}

impl EventEntries {
    fn new(retention: EventRetention) -> Self {
        if Self::uses_ring(retention) {
            Self::Ring(VecDeque::new())
        } else {
            Self::Linear(Vec::new())
        }
    }

    fn uses_ring(retention: EventRetention) -> bool {
        matches!(
            retention,
            EventRetention::Bounded(capacity) if capacity > LINEAR_BOUNDED_CAPACITY_MAX
        )
    }

    #[cfg(test)]
    fn reconfigure(&mut self, retention: EventRetention) {
        let wants_ring = Self::uses_ring(retention);
        if matches!(self, Self::Ring(_)) == wants_ring {
            return;
        }
        *self = match mem::replace(self, Self::Linear(Vec::new())) {
            Self::Linear(entries) => Self::Ring(VecDeque::from(entries)),
            Self::Ring(entries) => Self::Linear(entries.into_iter().collect()),
        };
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        match self {
            Self::Linear(entries) => entries.len(),
            Self::Ring(entries) => entries.len(),
        }
    }

    fn first(&self) -> Option<&EventEntry> {
        match self {
            Self::Linear(entries) => entries.first(),
            Self::Ring(entries) => entries.front(),
        }
    }

    fn get(&self, index: usize) -> Option<&EventEntry> {
        match self {
            Self::Linear(entries) => entries.get(index),
            Self::Ring(entries) => entries.get(index),
        }
    }

    fn get_mut(&mut self, index: usize) -> Option<&mut EventEntry> {
        match self {
            Self::Linear(entries) => entries.get_mut(index),
            Self::Ring(entries) => entries.get_mut(index),
        }
    }

    fn push(&mut self, entry: EventEntry) {
        match self {
            Self::Linear(entries) => entries.push(entry),
            Self::Ring(entries) => entries.push_back(entry),
        }
    }

    fn recycle_oldest(&mut self) {
        match self {
            Self::Linear(entries) => {
                let entry = entries.remove(0);
                entries.push(entry);
            }
            Self::Ring(entries) => entries.rotate_left(1),
        }
    }

    fn overwrite_oldest_linear<E: 'static>(&mut self, active_len: usize, sequence: u64, event: E) {
        let Self::Linear(entries) = self else {
            unreachable!("small bounded event channels use linear storage");
        };
        entries[..active_len].rotate_left(1);
        let entry = &mut entries[active_len - 1];
        if let Some(slot) = entry.payload.downcast_mut::<E>() {
            *slot = event;
        } else {
            entry.payload = Box::new(event);
        }
        entry.sequence = sequence;
    }
}

impl<E: Clone + 'static> EventReader<E> {
    /// Creates a sibling reader sharing this channel with an independent cursor.
    pub fn fork(&mut self, world: &mut crate::world::World) -> Result<Self, WorldError> {
        world.fork_event_reader(self)
    }

    pub(crate) fn validate_owner(&self, owner: &WorldOwner) -> Result<(), EventReadError> {
        if self.owner.same(owner) {
            Ok(())
        } else {
            Err(EventReadError::OwnerMismatch {
                name: alloc::string::String::from("event reader"),
            })
        }
    }
}

fn map_read_owner_error(error: EventReadError) -> WorldError {
    match error {
        EventReadError::OwnerMismatch { name } => WorldError::UnregisteredEvent { name },
        EventReadError::UnregisteredEvent { name } => WorldError::UnregisteredEvent { name },
        EventReadError::Lagged { .. } | EventReadError::ChannelClosed => {
            WorldError::UnregisteredEvent {
                name: alloc::string::String::from("invalid reader state"),
            }
        }
    }
}

fn map_registration_owner_error(
    error: crate::event::registry::EventRegistrationError,
) -> WorldError {
    match error {
        crate::event::registry::EventRegistrationError::TypeConflict { name, .. } => {
            WorldError::UnregisteredEvent { name }
        }
        crate::event::registry::EventRegistrationError::InvalidCapacity => {
            WorldError::UnregisteredEvent {
                name: alloc::string::String::from("invalid event capacity"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::String;

    use super::*;
    use crate::event::EventOptions;
    use crate::world::WorldBuilder;

    #[derive(Clone, Debug, PartialEq)]
    struct Damage(u32);

    #[derive(Clone, Debug, PartialEq)]
    struct Other(u32);

    #[test]
    fn storage_send_read_fork_and_map_errors() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);

        assert!(matches!(
            storage.send(&EventId::new(owner.clone(), 99), Damage(1)),
            Err(WorldError::UnregisteredEvent { .. })
        ));

        storage.send(&event_id, Damage(1)).expect("one");

        let mut wrong = storage
            .create_reader::<Other>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("wrong reader");
        assert!(matches!(
            storage.read_next(&owner, &mut wrong),
            Err(EventReadError::UnregisteredEvent { .. })
        ));

        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        assert!(storage
            .read_next(&owner, &mut reader)
            .expect("read")
            .is_some());

        let other_owner = WorldOwner::new();
        assert!(matches!(
            storage.fork_reader(&other_owner, &reader),
            Err(WorldError::UnregisteredEvent { .. })
        ));
        assert!(matches!(
            map_read_owner_error(EventReadError::OwnerMismatch {
                name: String::from("reader")
            }),
            WorldError::UnregisteredEvent { .. }
        ));
        assert!(matches!(
            map_registration_owner_error(
                crate::event::registry::EventRegistrationError::TypeConflict {
                    name: String::from("Damage"),
                    existing: String::from("a"),
                    requested: String::from("b"),
                }
            ),
            WorldError::UnregisteredEvent { .. }
        ));
        assert!(matches!(
            map_registration_owner_error(
                crate::event::registry::EventRegistrationError::InvalidCapacity
            ),
            WorldError::UnregisteredEvent { .. }
        ));
    }

    #[test]
    fn dropping_last_reader_does_not_clear_frame_payloads() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(
            event_id.index(),
            EventRetention::Frame(StageOperation::Update),
        );
        storage.send(&event_id, Damage(1)).expect("send");
        {
            let _reader = storage
                .create_reader::<Damage>(
                    owner.clone(),
                    event_id.clone(),
                    EventReaderStart::OldestRetained,
                )
                .expect("reader");
        }
        storage
            .send(&event_id, Damage(2))
            .expect("send after reader drop");
        let mut reader = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        for expected in [1, 2] {
            assert_eq!(
                storage
                    .read_next(&owner, &mut reader)
                    .expect("read")
                    .map(|d| d.0),
                Some(expected)
            );
        }
    }

    #[test]
    fn send_rejects_closed_channel_and_recycles_wrong_payload_type() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Other(9)).expect("warm pool");
        storage.send(&event_id, Damage(1)).expect("typed reuse");
        storage.channels[event_id.index()].closed = true;
        assert!(matches!(
            storage.send(&event_id, Damage(2)),
            Err(WorldError::EventChannelClosed)
        ));
    }

    #[test]
    fn create_reader_and_read_next_reject_unregistered_channel() {
        let owner = WorldOwner::new();
        let storage = EventStorage::new(0);
        let bogus = EventId::new(owner.clone(), 0);
        assert!(matches!(
            storage.create_reader::<Damage>(
                owner.clone(),
                bogus.clone(),
                EventReaderStart::OldestRetained
            ),
            Err(WorldError::UnregisteredEvent { .. })
        ));
        let mut reader = EventReader::<Damage> {
            owner: owner.clone(),
            event_id: bogus,
            cursor: 0,
            last_payload: None,
            _marker: PhantomData,
        };
        assert!(matches!(
            storage.read_next(&owner, &mut reader),
            Err(EventReadError::UnregisteredEvent { .. })
        ));
    }

    #[test]
    fn map_read_owner_error_covers_lagged_and_closed() {
        assert!(matches!(
            map_read_owner_error(EventReadError::Lagged { dropped: 2 }),
            WorldError::UnregisteredEvent { .. }
        ));
        assert!(matches!(
            map_read_owner_error(EventReadError::ChannelClosed),
            WorldError::UnregisteredEvent { .. }
        ));
    }

    #[test]
    fn read_next_rejects_event_id_owner_mismatch() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(1)).expect("send");

        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        reader.event_id = EventId::new(WorldOwner::new(), event_id.index() as u32);
        assert!(matches!(
            storage.read_next(&owner, &mut reader),
            Err(EventReadError::OwnerMismatch { name })
                if name == alloc::format!("event {}", event_id.index())
        ));
    }

    #[test]
    fn storage_reuse_and_entry_variants_cover_all_layout_paths() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(
            event_id.index(),
            EventRetention::Frame(StageOperation::Update),
        );
        storage.send(&event_id, Damage(1)).expect("seed");
        storage.set_channel_state_for_test(event_id.index(), 6, false);
        storage.clear_frame(StageOperation::Update);
        storage
            .send(&event_id, Other(2))
            .expect("replace recycled type");

        let mut reader = storage
            .create_reader::<Other>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        reader.last_payload = Some(Box::new(Damage(9)));
        let read = storage
            .read_next(&owner, &mut reader)
            .expect("read")
            .expect("retained event");
        assert_eq!(read.0, 2);

        storage.clear_frame(StageOperation::Update);
        storage.set_channel_state_for_test(event_id.index(), 7, false);
        assert_eq!(storage.channels[0].oldest_retained, 7);
        storage.set_channel_state_for_test(99, 8, false);

        let mut channel = EventChannel::new(EventRetention::Bounded(2));
        channel.push_event(0, Damage(1));
        channel.push_event(1, Damage(2));
        channel.push_event(2, Other(3));
        assert!(channel.position_after(u64::MAX).is_none());

        let mut ring = EventEntries::new(EventRetention::Bounded(LINEAR_BOUNDED_CAPACITY_MAX + 1));
        ring.push(EventEntry {
            sequence: 0,
            payload: Box::new(Damage(1)),
        });
        assert!(ring.get_mut(0).is_some());
        ring.recycle_oldest();

        let mut linear = EventEntries::new(EventRetention::Manual);
        linear.push(EventEntry {
            sequence: 0,
            payload: Box::new(Damage(4)),
        });
        linear.recycle_oldest();
    }

    #[test]
    #[should_panic(expected = "small bounded event channels use linear storage")]
    fn linear_overwrite_invariant_rejects_ring_storage() {
        let mut ring = EventEntries::new(EventRetention::Bounded(LINEAR_BOUNDED_CAPACITY_MAX + 1));
        ring.overwrite_oldest_linear(1, 1, Damage(1));
    }

    #[test]
    fn fork_reader_rejects_unregistered_channel() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        let reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        storage.clear_channels_for_test();
        assert!(matches!(
            storage.fork_reader(&owner, &reader),
            Err(WorldError::UnregisteredEvent { name })
                if name == alloc::format!("event {}", event_id.index())
        ));
    }

    #[test]
    fn reader_progress_does_not_clear_frame_payloads() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(
            event_id.index(),
            EventRetention::Frame(StageOperation::Update),
        );
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");
        storage.send(&event_id, Damage(3)).expect("three");
        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        for _ in 0..3 {
            assert!(storage
                .read_next(&owner, &mut reader)
                .expect("read")
                .is_some());
        }
        storage.send(&event_id, Damage(4)).expect("four");
        let mut reader = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("fresh");
        for expected in [1, 2, 3, 4] {
            assert_eq!(
                storage
                    .read_next(&owner, &mut reader)
                    .expect("read")
                    .map(|d| d.0),
                Some(expected)
            );
        }
    }

    #[test]
    fn map_read_owner_error_covers_unregistered_event() {
        assert!(matches!(
            map_read_owner_error(EventReadError::UnregisteredEvent {
                name: String::from("Damage")
            }),
            WorldError::UnregisteredEvent { name }
                if name == "Damage"
        ));
    }

    #[test]
    fn two_readers_both_observe_same_manual_event() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(42)).expect("send");

        let mut reader_a = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader a");
        let mut reader_b = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("reader b");

        assert_eq!(
            storage
                .read_next(&owner, &mut reader_a)
                .expect("read a")
                .map(|d| d.0),
            Some(42)
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut reader_b)
                .expect("read b")
                .map(|d| d.0),
            Some(42)
        );
    }

    #[test]
    fn forked_reader_replays_independently_of_parent() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");

        let mut parent = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("parent");
        let mut fork = storage.fork_reader(&owner, &parent).expect("fork");
        let _ = storage
            .read_next(&owner, &mut parent)
            .expect("parent consumes one");

        assert_eq!(
            storage
                .read_next(&owner, &mut fork)
                .expect("fork first")
                .map(|d| d.0),
            Some(1)
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut fork)
                .expect("fork second")
                .map(|d| d.0),
            Some(2)
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut parent)
                .expect("parent second")
                .map(|d| d.0),
            Some(2)
        );
    }

    #[test]
    fn late_oldest_retained_reader_receives_all_manual_events_in_order() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(10)).expect("one");
        storage.send(&event_id, Damage(20)).expect("two");

        let mut late = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        assert_eq!(
            storage
                .read_next(&owner, &mut late)
                .expect("first")
                .map(|d| d.0),
            Some(10)
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut late)
                .expect("second")
                .map(|d| d.0),
            Some(20)
        );
    }

    #[test]
    fn bounded_retention_without_reader_keeps_latest_events() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::bounded(2).expect("bounded"))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Bounded(2));
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");
        storage.send(&event_id, Damage(3)).expect("three");
        let channel = &storage.channels[event_id.index()];
        assert_eq!(channel.active_len, 2);
        assert_eq!(channel.entries.len(), 2);

        let mut late = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        assert_eq!(
            storage
                .read_next(&owner, &mut late)
                .expect("second retained")
                .map(|d| d.0),
            Some(2)
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut late)
                .expect("third retained")
                .map(|d| d.0),
            Some(3)
        );
        assert!(storage
            .read_next(&owner, &mut late)
            .expect("drain")
            .is_none());
    }

    #[test]
    fn bounded_retention_reports_lag_for_slow_reader() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::bounded(1).expect("bounded"))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Bounded(1));
        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");
        assert!(matches!(
            storage.read_next(&owner, &mut reader),
            Err(EventReadError::Lagged { dropped: 1 })
        ));
    }

    fn assert_ring_overflow_order_and_lag(capacity: usize, total: usize) {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::bounded(capacity).expect("bounded"))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Bounded(capacity));
        let mut slow = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("slow reader");

        for value in 0..total {
            storage
                .send(&event_id, Damage(value as u32))
                .expect("overflowing send");
        }

        let channel = &storage.channels[event_id.index()];
        assert!(matches!(&channel.entries, EventEntries::Ring(_)));
        assert_eq!(channel.active_len, capacity);
        assert_eq!(channel.entries.len(), capacity + 1);
        let dropped = (total - capacity) as u64;
        assert_eq!(
            storage.read_next(&owner, &mut slow),
            Err(EventReadError::Lagged { dropped })
        );
        assert_eq!(
            storage
                .read_next(&owner, &mut slow)
                .expect("slow reader catches up")
                .map(|event| event.0),
            Some((total - capacity) as u32)
        );

        let mut oldest = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("oldest retained reader");
        for expected in (total - capacity)..total {
            assert_eq!(
                storage
                    .read_next(&owner, &mut oldest)
                    .expect("retained read")
                    .map(|event| event.0),
                Some(expected as u32)
            );
        }
        assert!(storage
            .read_next(&owner, &mut oldest)
            .expect("retained events drained")
            .is_none());
    }

    #[test]
    fn ring_capacity_17_preserves_order_and_exact_lag_after_repeated_overflow() {
        assert_ring_overflow_order_and_lag(17, 100);
    }

    #[test]
    fn ring_capacity_256_preserves_order_and_exact_lag_after_repeated_overflow() {
        assert_ring_overflow_order_and_lag(256, 1_024);
    }

    #[test]
    fn frame_clear_reports_lag_and_resets_oldest_reader_start() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(
            event_id.index(),
            EventRetention::Frame(StageOperation::Update),
        );
        let mut existing = storage
            .create_reader::<Damage>(owner.clone(), event_id.clone(), EventReaderStart::FromNow)
            .expect("existing");
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");
        storage.clear_frame(StageOperation::Update);

        assert!(matches!(
            storage.read_next(&owner, &mut existing),
            Err(EventReadError::Lagged { dropped: 2 })
        ));
        assert!(storage
            .read_next(&owner, &mut existing)
            .expect("caught up")
            .is_none());

        let mut late = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("late");
        assert!(storage
            .read_next(&owner, &mut late)
            .expect("starts at boundary")
            .is_none());
        storage.send(&event_id, Damage(3)).expect("three");
        assert_eq!(
            storage
                .read_next(&owner, &mut late)
                .expect("new frame")
                .map(|event| event.0),
            Some(3)
        );
    }

    #[test]
    fn frame_clear_keeps_entry_slots_for_reuse() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::frame(StageOperation::Update))
            .expect("register");
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(
            event_id.index(),
            EventRetention::Frame(StageOperation::Update),
        );
        for value in 0..4 {
            storage.send(&event_id, Damage(value)).expect("send");
        }
        let channel = &storage.channels[event_id.index()];
        assert_eq!(channel.active_len, 4);
        assert_eq!(channel.entries.len(), 4);

        storage.clear_frame(StageOperation::Update);
        let channel = &storage.channels[event_id.index()];
        assert_eq!(channel.active_len, 0);
        assert_eq!(channel.entries.len(), 4);

        storage.send(&event_id, Damage(9)).expect("reuse");
        let channel = &storage.channels[event_id.index()];
        assert_eq!(channel.active_len, 1);
        assert_eq!(channel.entries.len(), 4);
        assert_eq!(
            channel
                .entries
                .first()
                .and_then(|entry| entry.payload.downcast_ref::<Damage>()),
            Some(&Damage(9))
        );
    }

    #[test]
    fn entry_storage_adapts_to_retention_without_losing_active_events() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(1)).expect("first");
        storage.send(&event_id, Damage(2)).expect("second");
        assert!(matches!(
            &storage.channels[event_id.index()].entries,
            EventEntries::Linear(_)
        ));

        storage.ensure_channel(
            event_id.index(),
            EventRetention::Bounded(LINEAR_BOUNDED_CAPACITY_MAX + 1),
        );
        let channel = &storage.channels[event_id.index()];
        assert!(matches!(&channel.entries, EventEntries::Ring(_)));
        assert_eq!(channel.active_len, 2);
        assert_eq!(
            channel
                .entries
                .get(0)
                .and_then(|entry| entry.payload.downcast_ref::<Damage>()),
            Some(&Damage(1))
        );

        storage.ensure_channel(
            event_id.index(),
            EventRetention::Bounded(LINEAR_BOUNDED_CAPACITY_MAX),
        );
        let channel = &storage.channels[event_id.index()];
        assert!(matches!(&channel.entries, EventEntries::Linear(_)));
        assert_eq!(channel.active_len, 2);
        assert_eq!(
            channel
                .entries
                .get(1)
                .and_then(|entry| entry.payload.downcast_ref::<Damage>()),
            Some(&Damage(2))
        );
    }

    #[test]
    fn from_now_reader_skips_manual_history() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let owner = builder.owner_for_test();
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(&event_id, Damage(1)).expect("one");
        storage.send(&event_id, Damage(2)).expect("two");
        let mut slow = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("slow");
        let _ = storage.read_next(&owner, &mut slow).expect("consume one");
        storage.send(&event_id, Damage(3)).expect("three");
        let mut fast = storage
            .create_reader::<Damage>(owner.clone(), event_id.clone(), EventReaderStart::FromNow)
            .expect("fast");
        storage.send(&event_id, Damage(4)).expect("four");
        assert_eq!(
            storage
                .read_next(&owner, &mut fast)
                .expect("read")
                .map(|d| d.0),
            Some(4)
        );
    }
}
