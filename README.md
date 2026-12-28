# Moirai

[![Crates.io Version](https://img.shields.io/crates/v/moirai-for-games)](https://crates.io/crates/moirai-for-games)
[![Crates.io Downloads](https://img.shields.io/crates/d/moirai-for-games)](https://crates.io/crates/moirai-for-games)
[![CI](https://img.shields.io/github/actions/workflow/status/bnomei/moirai/ci.yml?branch=main&label=CI)](https://github.com/bnomei/moirai/actions/workflows/ci.yml)
[![docs.rs](https://img.shields.io/docsrs/moirai-for-games)](https://docs.rs/moirai-for-games)
[![MSRV](https://img.shields.io/badge/MSRV-1.86-blue)](https://www.rust-lang.org)
[![License](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

Moirai is a small, deterministic, single-threaded entity-component-system library for constrained
and headless games. It combines checked world construction, validated schedules, prepared queries,
typed events, fixed-step execution, diagnostics, and replay support in a `no_std + alloc` crate.

**Single-threaded** · **`no_std + alloc` by default** · **zero runtime dependencies** ·
**checked schedules** · **deterministic replay**

## Performance

Moirai 0.8 speeds up access outside queries: reading or writing one component by entity
ID, and reading or writing a resource. The optional
[`unsafe-downcast`](#faster-type-checks-with-unsafe-code) feature makes the type check in
each access cheaper.

| Workload | 0.7.0 | 0.8.0 | 0.8.0 with `unsafe-downcast` |
| --- | ---: | ---: | ---: |
| Read 64 sparse components by entity ID | 509 ns | 475 ns (−6.6%) | 424 ns (−16.6%) |
| Read 64 table components by entity ID | 632 ns | 518 ns (−18.0%) | 482 ns (−23.6%) |
| Write 64 sparse components by entity ID | 587 ns | 545 ns (−7.2%) | 472 ns (−19.7%) |
| Write 64 table components by entity ID | 716 ns | 650 ns (−9.2%) | 584 ns (−18.4%) |
| Read four resources | 17.6 ns | 16.3 ns (−7.0%) | 12.8 ns (−26.8%) |
| Write four resources | 23.9 ns | 23.4 ns (−1.8%) | 18.5 ns (−22.4%) |

The times are from x86-64 Linux. Each is the median of 15 run medians, alternating builds,
using Rust 1.101.0. Prepared queries run about as fast as in 0.7.0. To run the same
workloads on your host, with `--features unsafe-downcast` for the last column:

```bash
cargo bench --bench runtime_support -- --sample-count 200 --sample-size 2000 by_id four_types
```

## When Moirai fits

Use Moirai when you want an ECS that is:

- deterministic across entity allocation, schedule order, queries, events, and replay;
- explicit about component storage, system dependencies, event retention, and fixed-step policy;
- validated before execution for invalid schemas, missing dependencies, and schedule cycles;
- explicit about owner-scoped handles that reject cross-world or cross-schedule use;
- usable without `std`, threads, reflection, or an engine runtime; and
- designed for constrained devices while still supporting headless verification.

Moirai owns ECS data and execution. Your host owns input, rendering, audio, networking,
persistence, and platform integration. The crate does not require a particular game engine or
async runtime.

## Quickstart

### Prerequisites

- Rust 1.86 or later

Add Moirai to your project:

```bash
cargo add moirai-for-games --rename moirai
```

This writes a dependency entry like:

```toml
[dependencies]
moirai = { package = "moirai-for-games", version = "0.8" }
```

### Run your first app

Create an application with one resource and one update system:

```rust
use moirai::prelude::*;
use moirai::stage;

#[derive(Debug, PartialEq)]
struct Counter(u32);

let mut builder = AppBuilder::new();
builder.insert_resource(Counter(0));
builder
    .add_system(System::new("increment", stage::UPDATE, |world, _dt| {
        world
            .resource_mut::<Counter>()
            .expect("registered resource")
            .expect("seeded resource")
            .0 += 1;
    }))
    .expect("valid system");

let mut app = builder.build().expect("valid app");
app.update(1.0 / 60.0).expect("update");

assert_eq!(app.world().world_tick().raw(), 1);
assert_eq!(app.world().resource::<Counter>().unwrap(), Some(&Counter(1)));
```

`AppBuilder` validates the world and schedule together. `App::update` advances the world tick and
runs the built-in update stages in their checked order.

## How execution works

The standard builder separates application construction from execution:

```text
AppBuilder
├─ WorldBuilder: components, resources, events, initial data
└─ ScheduleBuilder: stages, systems, sets, conditions, ordering
          │
          └─ build validates ownership and execution contracts
                         │
                         ▼
                        App
        ┌────────────────┴────────────────┐
        ▼                                 ▼
App::update(delta)                 App::render(delta)
Startup once                       Render stages
FixedUpdate 0..n
Update stages
Final command flush                No command flush
Clear Update frame events          Clear Render frame events
```

The standard schedule contains `Startup`, `FixedUpdate`, `Update`, and `Render`. Startup runs once;
fixed steps run only when configured; update and render are separate host operations. Deferred
commands apply at configured flush boundaries, so structural changes never invalidate a running
system body.

## Core capabilities

| Area | What Moirai provides |
| --- | --- |
| World model | World-owned generational entity IDs, resources, sparse and table components, tags, bundles, and deferred commands |
| Scheduling | Checked stages, system sets, explicit ordering, conditions, fixed-step policy, update plans, and runtime enable/disable handles |
| Queries | Typed queries, exact-ID policy, prepared membership/result policies, change windows, cursors, and deferred query effects |
| Events | Typed broadcasts with frame, manual, or bounded retention, plus optional component addition and removal events |
| State and time | Checked state transitions, world/change ticks, fixed-step metadata, and debt policy |
| Constrained hosts | `no_std + alloc`, Q16.16 fixed-point values, dense entity scratch storage, and no runtime dependencies |
| Verification | Structured diagnostics plus optional deterministic replay reports and exact host snapshots |

Opaque entity, component, event, stage, system, and query handles remain scoped to the
world or schedule that created them. Cross-owner use returns an error instead of indexing unrelated
state.

### Read one component across known entities

If a collision pass already produced a list of entity IDs, resolve the component once
before walking the list. Use `world.get::<T>(id)` for a single lookup or a query when
you need to find the matching entities first.

```rust
use moirai::{EntityId, World, WorldError};

struct Health(u32);

fn total_health(world: &World, ids: &[EntityId]) -> Result<u64, WorldError> {
    let health = world.reader::<Health>()?;
    let mut total = 0;
    for &id in ids {
        if let Some(value) = health.get(id)? {
            total += u64::from(value.0);
        }
    }
    Ok(total)
}
```

Creating a reader checks registration even for an empty list. Each read checks the ID
and returns `None` for a missing value. Tags carry no value, so use `world.has_tag` for
membership. Finish using the reader and its references before mutating the world.

The reader caches the last table column it visited. If a helper takes a reader
by reference, use `&ComponentReader<'_, Health>` so the borrow of the reader can be
shorter than its borrow of the world.

### Choose which components emit lifecycle events

By default, Moirai retains `ComponentAdded` and `ComponentRemoved` events until Update cleanup,
even if no reader has opened yet. If your game only watches a few components, set the default
before registration and enable notifications for just those components:

```rust
use moirai::{ComponentOptions, WorldBuilder};

struct Position(i32, i32);
struct Inactive;

let mut builder = WorldBuilder::new();
builder.component_lifecycle_events(false);
builder.register_component::<Position>(ComponentOptions::table()).unwrap();
builder.register_component::<Inactive>(ComponentOptions::tag().with_lifecycle_events(true)).unwrap();
let world = builder.build().unwrap();
```

With `AppBuilder`, use `app.world_builder()` for the same settings. To silence just one
component, keep the default and use `.with_lifecycle_events(false)`. Untyped tags inherit
the default through `register_tag`; use `register_tag_with_options` for an override.

Each registration fixes its policy. Disabled components allocate neither channel. Opening an
add or remove reader returns `WorldError::ComponentLifecycleEventsDisabled`, and declaring
a disabled channel in a system fails schedule construction. Ordinary events, query membership,
and added/changed filters still work. [Lesson B03](src/examples/tier_b/b03_typed_events.rs)
shows how to read the retained events.

## Learn through tiered examples

The 17 lessons in [`moirai::examples`](https://docs.rs/moirai-for-games/latest/moirai/examples/index.html)
run as doctests. To try them all, run `cargo test --doc --all-features` in the repository.

| Tier | Focus | Lessons |
| --- | --- | ---: |
| **A** | World and application foundations: resources, components, bundles, tags, deferred commands | 4 |
| **B** | Scheduled behavior: ordering, state transitions, typed events, fixed timestep | 4 |
| **C** | Prepared queries, filters, change cursors, and controlled side effects | 4 |
| **D** | System locals, diagnostics, dense scratch data, Q16 values, deterministic replay | 5 |

Start with [A01: Run your first app](https://docs.rs/moirai-for-games/latest/moirai/examples/tier_a/a01_first_app/index.html)
and follow each lesson's **Next** link. The final replay lesson requires the `testkit` feature and is
included in docs.rs builds.

## Features

Moirai has no default Cargo features.

| Feature | Purpose |
| --- | --- |
| `std` | Implements `std::error::Error` for library errors |
| `testkit` | Replay a fixed number of steps, compare snapshots and metrics, and inspect partial results on failure |
| `unsafe-downcast` | [Faster type checks](#faster-type-checks-with-unsafe-code) for small CPUs, using one module of unsafe code |
| `bench-internals` | Unstable helpers for this repository's benchmarks |

Check the default `no_std + alloc` build:

```bash
cargo check --no-default-features
```

Run the replay lesson and testkit tests:

```bash
cargo test --features testkit
```

### Faster type checks with unsafe code

Moirai stores components and resources as trait objects and checks their type before each
use. By default the check is a virtual call, and the crate forbids unsafe code. The
`unsafe-downcast` feature keeps each type ID beside its value instead, compares it inline
and casts the pointer:

```toml
[dependencies]
moirai = { package = "moirai-for-games", version = "0.8", features = ["unsafe-downcast"] }
```

The API stays the same, and a wrong type is still refused. All unsafe code is in
[`src/downcast.rs`](src/downcast.rs), and CI runs the tests of that code under
[Miri](https://github.com/rust-lang/miri). The feature is meant for in-order CPUs with
small caches, such as a Cortex-M7, where each virtual call may wait for memory.

## Stability and boundaries

The public Rust API follows [Cargo's SemVer compatibility rules](https://doc.rust-lang.org/cargo/reference/semver.html).
Before 1.0, minor releases may revise public contracts; patch releases should preserve them unless
the changelog documents a required correction.

Moirai deliberately remains single-threaded. It forbids unsafe code unless you enable
`unsafe-downcast`, which allows it in one module. It does not expose allocator, registry,
storage-engine, command-queue, or schedule-runner internals. Host snapshots used by
`testkit` are explicit application types—Moirai does not reflect or serialize a type-erased world.

## Development

Run the standard public checks:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features --locked
RUSTDOCFLAGS="-D warnings" cargo doc --package moirai-for-games --no-deps --all-features --locked
```

The complete repository gate also checks the feature matrix, production source coverage, MSRV,
benchmark compilation, and the publishable package:

```bash
scripts/verify_all.sh
```

The complete gate requires a current Rust toolchain plus the Rust 1.86 toolchain,
`cargo-llvm-cov`, and [UV](https://docs.astral.sh/uv/).

## Reference and next steps

- [API reference](https://docs.rs/moirai-for-games)
- [Tiered executable examples](https://docs.rs/moirai-for-games/latest/moirai/examples/index.html)
- [Crates.io package](https://crates.io/crates/moirai-for-games)
- [Changelog](CHANGELOG.md)

## License

MIT — see [LICENSE](./LICENSE).
