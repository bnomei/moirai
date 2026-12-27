//! Event channel storage, retention enforcement, and independent typed readers.
//!
//! [`EventStorage`] backs send/read/fork operations. [`EventReader`] tracks a private cursor and
//! clones payloads so multiple readers can observe the same channel independently.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::any::Any;
use core::marker::PhantomData;

use crate::entity::EntityId;
use crate::event::component::{LifecycleChannel, LifecycleKind};
use crate::event::registry::{EventId, EventRegistry, EventRetention};
use crate::operation::StageOperation;
use crate::world::{EventReadError, WorldError, WorldOwner};

pub(crate) struct EventStorage {
    channels: Vec<Channel>,
    dirty_frame_channels: [Vec<usize>; 2],
    /// Additions and removals by component.
    lifecycle: Vec<[LifecycleChannel; 2]>,
    /// Lifecycle channels with notifications since the last cleanup.
    dirty_lifecycle: Vec<(u32, LifecycleKind)>,
}

/// Source of one registered event.
enum Channel {
    Sent(EventChannel),
    Lifecycle(LifecycleKind, u32),
}

impl Channel {
    fn sent(&mut self) -> Option<&mut EventChannel> {
        match self {
            Self::Sent(channel) => Some(channel),
            Self::Lifecycle(..) => None,
        }
    }
}

/// What a channel retains: positions after `oldest_retained`, up to `active_len`.
pub(crate) struct Span {
    pub oldest_retained: u64,
    pub active_len: usize,
    pub closed: bool,
}

/// Retention and sequence state for one event channel.
pub(crate) struct EventChannel {
    /// Allocate on first send. Frame cleanup only touches the channel metadata.
    stored: Option<Box<dyn Any>>,
    active_len: usize,
    next_sequence: u64,
    oldest_retained: u64,
    retention: EventRetention,
    closed: bool,
    queued_for_frame_clear: bool,
}

/// The first `active_len` entries are readable, oldest first. Recycled entries retain
/// their payloads until overwritten or dropped with the channel.
type Entries<E> = VecDeque<EventEntry<E>>;

struct EventEntry<E> {
    sequence: u64,
    payload: E,
}

/// Small bounded queues overwrite the oldest payload immediately. Larger queues
/// recycle the evicted entry on the next send.
const REPLACE_AT_ONCE_MAX: usize = 16;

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
fn unreadable(index: usize) -> EventReadError {
    EventReadError::UnregisteredEvent {
        name: alloc::format!("event {index}"),
    }
}

impl EventStorage {
    pub fn from_registry(registry: &EventRegistry) -> Self {
        let mut lifecycle = Vec::<[LifecycleChannel; 2]>::new();
        let channels = registry.channels().map(|channel| match channel {
            Ok(retention) => Channel::Sent(EventChannel::new(retention)),
            Err((kind, component)) => {
                if lifecycle.len() <= component {
                    lifecycle.resize_with(component + 1, Default::default);
                }
                lifecycle[component][kind as usize].open();
                Channel::Lifecycle(kind, component as u32)
            }
        });
        Self {
            channels: channels.collect(),
            dirty_frame_channels: Default::default(),
            lifecycle,
            dirty_lifecycle: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn new(capacity: usize) -> Self {
        Self {
            channels: Vec::with_capacity(capacity),
            dirty_frame_channels: Default::default(),
            lifecycle: Vec::new(),
            dirty_lifecycle: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn ensure_channel(&mut self, index: usize, retention: EventRetention) {
        while self.channels.len() <= index {
            let channel = EventChannel::new(EventRetention::Manual);
            self.channels.push(Channel::Sent(channel));
        }
        let Channel::Sent(channel) = &mut self.channels[index] else {
            panic!("a lifecycle channel keeps its retention");
        };
        if channel.retention == retention {
            return;
        }
        if let EventRetention::Frame(previous) = channel.retention {
            if channel.queued_for_frame_clear {
                self.dirty_frame_channels[previous as usize].retain(|&i| i != index);
                channel.queued_for_frame_clear = false;
            }
        }
        channel.retention = retention;
        if let EventRetention::Frame(operation) = retention {
            if channel.active_len != 0 || channel.oldest_retained != channel.next_sequence {
                self.dirty_frame_channels[operation as usize].push(index);
                channel.queued_for_frame_clear = true;
            }
        }
    }

    #[inline]
    pub fn send<E: 'static>(&mut self, index: usize, event: E) -> Result<(), WorldError> {
        if let Some(channel) = self.admit(index) {
            channel.push(event);
            return Ok(());
        }
        Err(self.refusal(index))
    }

    /// Notifies readers of a component, unless its lifecycle events are disabled.
    #[inline(always)]
    pub(crate) fn notify(&mut self, kind: LifecycleKind, entity: EntityId, component: usize) {
        if let Some(channels) = self.lifecycle.get_mut(component) {
            if channels[kind as usize].notify(entity) {
                self.dirty_lifecycle.push((component as u32, kind));
            }
        }
    }

    /// Reserve one sequence number. The caller must push exactly one payload on success.
    // Avoid duplicating sequence and retention checks for every event type.
    #[inline(never)]
    fn admit(&mut self, index: usize) -> Option<&mut EventChannel> {
        let channel = self.channels.get_mut(index)?.sent()?;
        if channel.closed {
            return None;
        }
        let Some(sequence) = channel.next_sequence.checked_add(1) else {
            channel.closed = true;
            return None;
        };
        if let EventRetention::Frame(operation) = channel.retention {
            if !channel.queued_for_frame_clear {
                // Replacing a recycled payload can panic in Drop. Cleanup must still
                // advance the lag floor for this sequence, even if no entry was added.
                self.dirty_frame_channels[operation as usize].push(index);
                channel.queued_for_frame_clear = true;
            }
        }
        channel.next_sequence = sequence;
        Some(channel)
    }

    #[cold]
    #[inline(never)]
    fn refusal(&self, index: usize) -> WorldError {
        match self.channels.get(index) {
            Some(_) => WorldError::EventChannelClosed,
            None => WorldError::UnregisteredEvent {
                name: alloc::format!("event {index}"),
            },
        }
    }

    /// Reads the next event for a reader of this world, whose owner the caller has checked.
    pub fn read_next<'a, E: Clone + 'static>(
        &self,
        reader: &'a mut EventReader<E>,
    ) -> Result<Option<&'a E>, EventReadError> {
        let index = reader.event_id.index();
        let Some(channel) = self.channels.get(index) else {
            return Err(unreadable(index));
        };
        let span = self.span(channel);
        let Some(behind) = reader.cursor.checked_sub(span.oldest_retained) else {
            let dropped = span.oldest_retained - reader.cursor;
            reader.cursor = span.oldest_retained;
            return Err(EventReadError::Lagged { dropped });
        };
        if behind >= span.active_len as u64 {
            if span.closed {
                return Err(EventReadError::ChannelClosed);
            }
            return Ok(None);
        }
        let at = behind as usize;
        let found = match channel {
            Channel::Sent(channel) => channel.entries::<E>().map(|entries| {
                let entry = entries
                    .get(at)
                    .expect("active event position must be present");
                (entry.sequence, entry.payload.clone())
            }),
            &Channel::Lifecycle(kind, component) => {
                let channel = &self.lifecycle[component as usize][kind as usize];
                let event = channel.read(at, &reader.owner, component, kind);
                event.map(|event| (reader.cursor + 1, event))
            }
        };
        // Covariance can widen E after the reader binds to a channel.
        let Some((sequence, event)) = found else {
            return Err(unreadable(index));
        };
        let cached = reader
            .last_payload
            .get_or_insert_with(|| Box::new(None::<E>))
            .downcast_mut::<Option<E>>()
            .expect("a reader that found its channel has one type");
        // Emptied first, so a panic dropping the previous clone leaves nothing behind.
        drop(cached.take());
        reader.cursor = sequence;
        Ok(Some(cached.insert(event)))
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
        let cursor = match (channel, start) {
            (Channel::Sent(channel), EventReaderStart::OldestRetained) => channel
                .before_first_active::<E>()
                .unwrap_or(channel.oldest_retained),
            (Channel::Sent(channel), EventReaderStart::FromNow) => channel.next_sequence,
            (Channel::Lifecycle(..), start) => {
                let span = self.span(channel);
                let now = start == EventReaderStart::FromNow;
                span.oldest_retained + if now { span.active_len as u64 } else { 0 }
            }
        };
        Ok(EventReader {
            owner,
            event_id,
            cursor,
            last_payload: None,
            _marker: PhantomData,
        })
    }

    #[inline(always)]
    fn span(&self, channel: &Channel) -> Span {
        match channel {
            Channel::Sent(channel) => Span {
                oldest_retained: channel.oldest_retained,
                active_len: channel.active_len,
                closed: channel.closed,
            },
            &Channel::Lifecycle(kind, component) => {
                self.lifecycle[component as usize][kind as usize].span()
            }
        }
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
        match self.channels.get_mut(index) {
            Some(Channel::Sent(channel)) => {
                if channel.active_len == 0 {
                    channel.oldest_retained = next_sequence;
                }
                channel.next_sequence = next_sequence;
                channel.closed = closed;
            }
            Some(&mut Channel::Lifecycle(kind, component)) => {
                self.lifecycle[component as usize][kind as usize]
                    .set_state_for_test(next_sequence, closed);
            }
            None => {}
        }
    }

    pub fn clear_frame(&mut self, operation: StageOperation) {
        let sent = &mut self.dirty_frame_channels[operation as usize];
        for &index in sent.iter() {
            let channel = self.channels[index].sent();
            let channel = channel.expect("only sent events queue their channel");
            channel.active_len = 0;
            channel.oldest_retained = channel.next_sequence;
            channel.queued_for_frame_clear = false;
        }
        sent.clear();
        if operation == StageOperation::Update {
            for &(component, kind) in &self.dirty_lifecycle {
                self.lifecycle[component as usize][kind as usize].clear();
            }
            self.dirty_lifecycle.clear();
        }
    }
}

#[cold]
#[inline(never)]
fn new_entries<E: 'static>() -> Box<dyn Any> {
    Box::new(Entries::<E>::new())
}

impl EventChannel {
    fn new(retention: EventRetention) -> Self {
        Self {
            stored: None,
            active_len: 0,
            next_sequence: 0,
            oldest_retained: 0,
            retention,
            closed: false,
            queued_for_frame_clear: false,
        }
    }

    fn entries<E: 'static>(&self) -> Option<&Entries<E>> {
        self.stored.as_deref()?.downcast_ref()
    }

    #[inline(always)]
    fn entries_mut<E: 'static>(&mut self) -> &mut Entries<E> {
        self.stored
            .get_or_insert_with(new_entries::<E>)
            .downcast_mut()
            .expect("a channel holds one type of event")
    }

    #[inline]
    fn push<E: 'static>(&mut self, payload: E) {
        match self.retention {
            EventRetention::Bounded(capacity) => self.push_bounded(capacity, payload),
            _ => self.push_unbounded(payload),
        }
    }

    #[inline(never)]
    fn push_bounded<E: 'static>(&mut self, capacity: usize, payload: E) {
        let sequence = self.next_sequence;
        if self.active_len == capacity && (1..=REPLACE_AT_ONCE_MAX).contains(&capacity) {
            let entries = self.entries_mut::<E>();
            if capacity > 1 {
                entries.rotate_left(1);
            }
            let newest = &mut entries[capacity - 1];
            newest.payload = payload;
            newest.sequence = sequence;
            self.oldest_retained = entries[0].sequence.saturating_sub(1);
            return;
        }
        self.push_unbounded(payload);
        while self.active_len > capacity {
            self.entries_mut::<E>().rotate_left(1);
            self.active_len -= 1;
        }
        self.oldest_retained = self.before_first_active::<E>().unwrap_or(sequence);
    }

    /// Append or reuse an entry. The caller handles any retention limit.
    #[inline(always)]
    fn push_unbounded<E: 'static>(&mut self, payload: E) {
        let (sequence, at) = (self.next_sequence, self.active_len);
        let entries = self.entries_mut::<E>();
        if let Some(entry) = entries.get_mut(at) {
            entry.payload = payload;
            entry.sequence = sequence;
        } else {
            entries.push_back(EventEntry { sequence, payload });
        }
        self.active_len += 1;
    }

    /// The sequence before the oldest active entry.
    fn before_first_active<E: 'static>(&self) -> Option<u64> {
        let first = self.entries::<E>()?.front()?;
        (self.active_len != 0).then(|| first.sequence.saturating_sub(1))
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

    impl EventStorage {
        fn sent(&mut self, index: usize) -> &mut EventChannel {
            match &mut self.channels[index] {
                Channel::Sent(channel) => channel,
                Channel::Lifecycle(..) => panic!("event {index} is not sent"),
            }
        }
    }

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
            storage.send(99, Damage(1)),
            Err(WorldError::UnregisteredEvent { .. })
        ));

        storage.send(event_id.index(), Damage(1)).expect("one");

        let mut wrong = storage
            .create_reader::<Other>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("wrong reader");
        assert!(matches!(
            storage.read_next(&mut wrong),
            Err(EventReadError::UnregisteredEvent { .. })
        ));

        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        assert!(storage.read_next(&mut reader).expect("read").is_some());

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
        storage.send(event_id.index(), Damage(1)).expect("send");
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
            .send(event_id.index(), Damage(2))
            .expect("send after reader drop");
        let mut reader = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        for expected in [1, 2] {
            assert_eq!(
                storage.read_next(&mut reader).expect("read").map(|d| d.0),
                Some(expected)
            );
        }
    }

    #[test]
    fn send_rejects_closed_channel() {
        let mut builder = WorldBuilder::new();
        let event_id = builder
            .add_event::<Damage>(EventOptions::manual())
            .expect("register");
        let mut storage = EventStorage::new(1);
        storage.ensure_channel(event_id.index(), EventRetention::Manual);
        storage.send(event_id.index(), Damage(1)).expect("open");
        storage.sent(event_id.index()).closed = true;
        assert!(matches!(
            storage.send(event_id.index(), Damage(2)),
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
            storage.read_next(&mut reader),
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
    fn a_reader_finds_an_event_in_a_recycled_entry() {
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
        storage.send(event_id.index(), Damage(1)).expect("seed");
        storage.set_channel_state_for_test(event_id.index(), 6, false);
        storage.clear_frame(StageOperation::Update);
        storage
            .send(event_id.index(), Damage(2))
            .expect("replace recycled payload");

        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        let read = storage
            .read_next(&mut reader)
            .expect("read")
            .expect("retained event");
        assert_eq!(read.0, 2);

        storage.clear_frame(StageOperation::Update);
        storage.set_channel_state_for_test(event_id.index(), 7, false);
        assert_eq!(storage.sent(0).oldest_retained, 7);
        storage.set_channel_state_for_test(99, 8, false);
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");
        storage.send(event_id.index(), Damage(3)).expect("three");
        let mut reader = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("reader");
        for _ in 0..3 {
            assert!(storage.read_next(&mut reader).expect("read").is_some());
        }
        storage.send(event_id.index(), Damage(4)).expect("four");
        let mut reader = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("fresh");
        for expected in [1, 2, 3, 4] {
            assert_eq!(
                storage.read_next(&mut reader).expect("read").map(|d| d.0),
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
        storage.send(event_id.index(), Damage(42)).expect("send");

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
                .read_next(&mut reader_a)
                .expect("read a")
                .map(|d| d.0),
            Some(42)
        );
        assert_eq!(
            storage
                .read_next(&mut reader_b)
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");

        let mut parent = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("parent");
        let mut fork = storage.fork_reader(&owner, &parent).expect("fork");
        let _ = storage.read_next(&mut parent).expect("parent consumes one");

        assert_eq!(
            storage
                .read_next(&mut fork)
                .expect("fork first")
                .map(|d| d.0),
            Some(1)
        );
        assert_eq!(
            storage
                .read_next(&mut fork)
                .expect("fork second")
                .map(|d| d.0),
            Some(2)
        );
        assert_eq!(
            storage
                .read_next(&mut parent)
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
        storage.send(event_id.index(), Damage(10)).expect("one");
        storage.send(event_id.index(), Damage(20)).expect("two");

        let mut late = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        assert_eq!(
            storage.read_next(&mut late).expect("first").map(|d| d.0),
            Some(10)
        );
        assert_eq!(
            storage.read_next(&mut late).expect("second").map(|d| d.0),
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");
        storage.send(event_id.index(), Damage(3)).expect("three");
        let channel = storage.sent(event_id.index());
        assert_eq!(channel.active_len, 2);
        assert_eq!(channel.entries::<Damage>().map(VecDeque::len), Some(2));

        let mut late = storage
            .create_reader::<Damage>(owner.clone(), event_id, EventReaderStart::OldestRetained)
            .expect("late");
        assert_eq!(
            storage
                .read_next(&mut late)
                .expect("second retained")
                .map(|d| d.0),
            Some(2)
        );
        assert_eq!(
            storage
                .read_next(&mut late)
                .expect("third retained")
                .map(|d| d.0),
            Some(3)
        );
        assert!(storage.read_next(&mut late).expect("drain").is_none());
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");
        assert!(matches!(
            storage.read_next(&mut reader),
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
                .send(event_id.index(), Damage(value as u32))
                .expect("overflowing send");
        }

        let channel = storage.sent(event_id.index());
        assert_eq!(channel.active_len, capacity);
        assert_eq!(
            channel.entries::<Damage>().map(VecDeque::len),
            Some(capacity + 1)
        );
        let dropped = (total - capacity) as u64;
        assert_eq!(
            storage.read_next(&mut slow),
            Err(EventReadError::Lagged { dropped })
        );
        assert_eq!(
            storage
                .read_next(&mut slow)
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
                    .read_next(&mut oldest)
                    .expect("retained read")
                    .map(|event| event.0),
                Some(expected as u32)
            );
        }
        assert!(storage
            .read_next(&mut oldest)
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");
        storage.clear_frame(StageOperation::Update);

        assert!(matches!(
            storage.read_next(&mut existing),
            Err(EventReadError::Lagged { dropped: 2 })
        ));
        assert!(storage
            .read_next(&mut existing)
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
            .read_next(&mut late)
            .expect("starts at boundary")
            .is_none());
        storage.send(event_id.index(), Damage(3)).expect("three");
        assert_eq!(
            storage
                .read_next(&mut late)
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
            storage.send(event_id.index(), Damage(value)).expect("send");
        }
        let channel = storage.sent(event_id.index());
        assert_eq!(channel.active_len, 4);
        assert_eq!(channel.entries::<Damage>().map(VecDeque::len), Some(4));

        storage.clear_frame(StageOperation::Update);
        let channel = storage.sent(event_id.index());
        assert_eq!(channel.active_len, 0);
        assert_eq!(channel.entries::<Damage>().map(VecDeque::len), Some(4));

        storage.send(event_id.index(), Damage(9)).expect("reuse");
        let channel = storage.sent(event_id.index());
        assert_eq!(channel.active_len, 1);
        assert_eq!(channel.entries::<Damage>().map(VecDeque::len), Some(4));
        let first = channel.entries::<Damage>().and_then(VecDeque::front);
        assert_eq!(first.map(|entry| &entry.payload), Some(&Damage(9)));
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
        storage.send(event_id.index(), Damage(1)).expect("one");
        storage.send(event_id.index(), Damage(2)).expect("two");
        let mut slow = storage
            .create_reader::<Damage>(
                owner.clone(),
                event_id.clone(),
                EventReaderStart::OldestRetained,
            )
            .expect("slow");
        let _ = storage.read_next(&mut slow).expect("consume one");
        storage.send(event_id.index(), Damage(3)).expect("three");
        let mut fast = storage
            .create_reader::<Damage>(owner.clone(), event_id.clone(), EventReaderStart::FromNow)
            .expect("fast");
        storage.send(event_id.index(), Damage(4)).expect("four");
        assert_eq!(
            storage.read_next(&mut fast).expect("read").map(|d| d.0),
            Some(4)
        );
    }
}
