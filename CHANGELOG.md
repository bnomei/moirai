# Changelog

All notable public API changes to Moirai are documented here. The crate follows [Cargo SemVer](https://doc.rust-lang.org/cargo/reference/semver.html).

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
