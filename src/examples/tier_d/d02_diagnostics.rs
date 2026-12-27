//! # D02 — Count system runs
//!
//! **Goal:** use an `Observer` to count `SystemFinish` events during an update.
//!
//! ```
//! use moirai::diagnostics::{DiagnosticEvent, Observer};
//! use moirai::{stage, AppBuilder, System};
//! use std::cell::Cell;
//! use std::rc::Rc;
//!
//! struct CounterObserver(Rc<Cell<u32>>);
//! impl Observer for CounterObserver {
//!     fn observe(&mut self, event: DiagnosticEvent<'_>) {
//!         if matches!(event, DiagnosticEvent::SystemFinish { .. }) {
//!             self.0.set(self.0.get() + 1);
//!         }
//!     }
//! }
//!
//! let completed = Rc::new(Cell::new(0));
//! let mut builder = AppBuilder::new();
//! builder.observer(CounterObserver(Rc::clone(&completed)));
//! builder.add_system(System::new("work", stage::UPDATE, |_, _| {})).unwrap();
//! let mut app = builder.build().unwrap();
//! app.update(0.0).unwrap();
//!
//! assert_eq!(completed.get(), 1);
//! ```
//!
//! The app calls `observe` synchronously, so the count is ready as soon as
//! `update` returns.
//!
//! **Next:** [`d03_dense_entity_scratch`](super::d03_dense_entity_scratch).
