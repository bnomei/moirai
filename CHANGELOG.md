# Changelog

All notable public API changes to Moirai are documented here. The crate follows [Cargo SemVer](https://doc.rust-lang.org/cargo/reference/semver.html).

## 0.8.0 — 2026-12-28

### Breaking changes

- Moirai requires Rust 1.86 or later, up from 1.75. Type checks on stored values use trait
  upcasting, which older compilers do not support.

### Added

- The `unsafe-downcast` feature makes
  [type checks on stored values](README.md#faster-type-checks-with-unsafe-code) cheaper. It
  replaces a virtual call with an inline comparison and a pointer cast, and returns the same
  errors. The feature is off by default, and without it the crate still forbids unsafe code.

### Changed

- `World::get` and `World::get_mut` check the component type once instead of twice. These
  methods, `World::len_sparse` and resource access find their storage with less work.
- The [host benchmarks](README.md#performance) for access by entity ID and for resources
  took 1.8% to 18.0% less time than in 0.7.0, and 16.6% to 26.8% less with
  `unsafe-downcast`. Asking for a table component that the entity does not have takes up to
  1.3 ns longer.

## 0.7.0 — 2026-12-27

### Changed

- Prepared queries can read aligned sparse component pairs by row. Change filters scan
  ticks in batches, and `DeltaMembership` processes the change log without copying it.
- Repeated tuple spawns can fill their destination table directly. Deferred inserts reuse
  a queue per component type while preserving command order.
- Component lifecycle channels store packed entity IDs and reconstruct notifications
  when read.
- Compared with 0.6.0, the sparse host benchmarks took 21.6% less time for 1,024 active
  asteroids, 14.3% less with 1,024 active out of 4,096, and 31.8% less for the scheduled
  grass update.

## 0.6.0 — 2026-12-27

### Breaking changes

- `ComponentReader<'w, T>` now caches a table column and is invariant in `'w`. Code that
  shortened the world lifetime by coercing the reader no longer compiles. For helpers that
  borrow a reader, use `&ComponentReader<'_, T>` instead of `&'a ComponentReader<'a, T>`.
  If the helper returns a component reference, tie it to the world lifetime `'w`.

### Fixed

- Preparing queries with distinct exact-ID lists no longer grows the world's plan cache
  indefinitely. The cache retains the eight most recently inserted exact-ID plans.
  Eviction does not invalidate existing prepared queries or their cursors.

### Changed

- Queries use per-entity membership bits to test sparse components and tags in batches.
  Filtered mutations can visit rows in place. Added-only queries skip scans when none of
  the requested components gained rows in the change window.
- Sparse membership columns grow on demand. The first insert at a high entity slot can
  allocate and initialize a column through that slot. Budget for this when spawning many
  empty entities before attaching components.
- Deferred spawns reuse known archetype transitions to avoid moving the same row for each
  table component. Event channels store payloads in typed queues and reuse cleared entries.
- Resource access avoids redundant type checks. Query preparation, deferred inserts and
  resource initialization share more code across types to reduce embedded binary size.
- Compared with 0.5.0, the sparse host benchmarks took 21.4% less time for 1,024 active
  asteroids, 23.1% less with 1,024 active out of 4,096, and 14.0% less for the scheduled
  grass update. Rust 1.75 and `no_std + alloc` remain supported.

## 0.5.0 — 2026-12-23

### Added

- `World::reader::<T>()` resolves component storage once for repeated lookups by entity ID.
  Construction checks registration. `ComponentReader::get` checks each entity and returns
  the same value or entity error as `World::get` for the registered type.

### Changed

- Prepared one- and two-component queries reuse their `Membership` and `Result` ID buffers
  after structural changes. Smaller results retain capacity until the query is dropped.
- `World::get` and `World::get_mut` share storage lookup and error handling to reduce
  duplicated machine code across component types.

## 0.4.0 — 2026-12-23

### Added

- `WorldBuilder::component_lifecycle_events` sets the default for subsequent component and
  tag registrations. Notifications remain enabled by default. Override both add and remove
  channels with `ComponentOptions::with_lifecycle_events`, including for untyped tags via
  `WorldBuilder::register_tag_with_options`.
- Readers and declared system consumers report `WorldError::ComponentLifecycleEventsDisabled`
  and `BuildError::ComponentLifecycleEventsDisabled`, respectively, when the registered
  component has no lifecycle channels. Query tracking and ordinary events are unchanged.

### Fixed

- `DenseEntityScratch` keeps values at higher slots when a lower slot is accessed. Previously,
  inserting or reusing a lower slot could discard values, leave `len()` stale, and cause a
  later cleanup to panic.
- A component destructor that panics during despawn or deferred removal no longer leaves
  table columns out of sync. Deferred removal updates query membership and lifecycle readers
  before dropping the removed value.

### Changed

- Prepared queries reuse resolved columns and skip filters already satisfied by the storage
  layout. Mutations can visit rows directly when they need no further filtering or ID preflight.
- Schedule conditions keep their own change cursors and reuse resource slots. The runner
  skips building diagnostic events when no observer is listening.
- Worlds with at least 16 registered resource types build a type index. Smaller registries
  keep a linear scan. Deferred commands also reuse the component registry's type index.
- Despawn tracks candidate sparse stores per entity, and table moves avoid copying the
  archetype signature on every transition.

### Host benchmarks

| Selected workload | 0.3.0 | 0.4.0 | Time change |
| --- | ---: | ---: | ---: |
| Move 1,024 active asteroids and stage collision candidates | 23.89 µs | 10.51 µs | −56.0% |
| Update 1,024 visible grass entities every fixed step | 27.00 µs | 14.67 µs | −45.7% |
| Prepare a warm query for 256 exact IDs | 1.177 µs | 1.179 µs | +0.2% |
| Walk all 256 results of that query | 3.565 µs | 0.757 µs | −78.8% |
| Walk a prepared query for one exact ID | 67.34 ns | 49.84 ns | −26.0% |
| Run a prepared two-component query on an empty world | 48.34 ns | 41.34 ns | −14.5% |

The table compares fresh builds of both versions on one
x86-64 Linux core using Rust 1.100.1, the default Cargo bench profile and default features.
Each time is the median of 15 run medians, alternating version order, with Divan's OS timer,
40 samples per run and two iterations per sample. These timings measure individual operations,
not device frame rates. The 0.3.0 column comes from this run, not the earlier release's host.

- `queries`: `exact_id_query_construction` (256), `exact_id_query_full_exhaustion` (1 and 256)
  and `query2_empty_warm_plan` (zero extra selectors).
- `consumer_hot_paths`: `asteroid_movement_collision_steady` (no churn) and
  `grass_scheduled_fixed_cadence_with_local_cache` (period 1, phase 0). Both use two sparse
  components and all 1,024 entities. The grass workload includes the effect of retaining
  cached coefficients that 0.3.0 could discard.

## 0.3.0 — 2026-12-11

### Performance

Repeated queries over an explicit list of entity IDs now reuse the list and its duplicate checks.
Component reads also avoid redundant lookups, and wide registries index typed components at world build time.

| Selected workload | 0.2.0 | 0.3.0 | Less time |
| --- | ---: | ---: | ---: |
| Prepare a warm query for 256 exact IDs | 18.82 µs | 1.905 µs | 89.9% |
| Walk all 256 results of a prepared exact-ID query | 21.92 µs | 4.433 µs | 79.8% |
| Move 1,024 active asteroids and stage collision candidates, both components sparse, no churn | 60.57 µs | 28.16 µs | 53.5% |
| Update 1,024 visible grass entities every fixed step, both components sparse | 61.15 µs | 31.25 µs | 48.9% |

These are selected host workloads, not an overall speedup or a device frame-rate claim. For comparison,
walking a prepared query for **one** exact ID took 73.70 ns versus 71.95 ns (2.4% less time).
The unchanged `queries` (`exact_id_query`) and `consumer_hot_paths` (`asteroid_movement_collision_steady`,
`grass_scheduled_fixed_cadence_with_local_cache`) benchmarks ran on one x86-64 Linux core with Rust 1.100.1,
the default Cargo bench profile and default features. Times are medians of seven run medians, alternating
version order, with Divan's OS timer, 40 samples per run and two iterations per sample.

## 0.2.0 — 2026-12-10

### Added

- `World::entity_ids()` visits every committed live entity in slot order without allocating,
  including entities with no components. Deferred spawns and despawns become visible at flush.
- `System::try_new_typed` and `System::with_local_typed` retain an optional typed runtime
  cause that hosts can borrow with `App::fault_cause`. Existing string-returning constructors
  and `AppFault` diagnostics are unchanged. Both additions work with `no_std + alloc` on Rust 1.75.

## 0.1.2 — 2026-11-05

### Changed

- Share single-component query planning in a non-generic helper to reduce generated code,
  preserving typed component lookup, errors, and query-driver semantics.

### Fixed

- Restore strict Clippy compatibility on Rust 1.99.1 with slice filling and the current
  atomic update API in tests.
- Close production coverage gaps with behavioral tests for pending-state gates, update-plan
  rejection, error messages, and coalesced fixed-step fault cleanup; simplify a redundant
  nested fixed-plan check without changing execution behavior.

## 0.1.1 — 2026-07-20

### Added

- `AppBuilder::with_schedule_builder` for constructing an app from an exact caller-authored
  schedule without inserting standard stages or rewriting stage order and flush policy.

### Fixed

- Built-in stage labels now reject incompatible operations during authoring and compilation,
  preventing malformed fixed-update schedules from consuming fixed-step work without running it.

## 0.1.0 — 2026-07-14

First stable public release.

### Added

- Canonical `moirai::examples` Rustdoc lessons organized into ordered tiers, with stable runnable
  doctests covering world construction, scheduling, queries, constrained host data, and replay.
- Neutral `moirai::testkit` replay driver, snapshot capture, and partial failure reports (`feature = "testkit"`).
- Checked `Schedule::stage_id`/`stage_label` lookup around opaque `StageId` handles.
- Entity-only and runtime-component-id queries plus owner-bound `EntityScratch`.
- Query result cache, membership cache, and plan cache hot paths with steady-state allocation contracts.
- Typed event readers with payload pooling and frame/manual/bounded retention policies.
- Repository-wide verification script: `scripts/verify_all.sh`.

### Changed

- **Events:** registered payloads use one explicit `Clone + 'static` broadcast contract; every
  independent reader owns its cloned payload and frame events remain until their operation clears.
- **Schedule:** systems declare typed event emission/consumption roles, which are validated at build
  time and enforced during execution.
- **Facade:** `Bundle` is available at the crate root and in the prelude; `BundleWriter` remains in
  the advanced `moirai::world` namespace.
- **Queries:** `query`, `query2`, and `for_each_mut*` accept `&QuerySpec` to avoid per-call spec clones.
- **Schedule:** Set condition evaluation reuses per-set gate slots across updates.

### Removed

- Public test-only fault injection and inspection traits `WorldTestExt` and `ScheduleTestExt`;
  repository failure-path tests now use crate-internal test support.
- The accidentally public `schedule::RunContext` execution scratch type, which was not part of
  host authoring.

### Design choices

- Runtime schedule cycles are build errors, not panics.
- Embedded raw schedule pointers and host-specific profiler hooks are rejected by design.
- Public internals (allocator, registry storage, command queue internals) remain sealed; extension uses documented builders and handles.
