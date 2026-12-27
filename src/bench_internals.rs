//! Helpers for benchmarking queries without a prepared plan. These require
//! `bench-internals` and may change without notice.

use crate::query::{QueryError, QueryParams, QuerySpec};
use crate::world::World;

/// Counts matches for a one-component query, including setup in the measurement.
pub fn adhoc_query1_count<T: 'static>(
    world: &mut World,
    spec: &QuerySpec,
) -> Result<usize, QueryError> {
    Ok(world.query::<T>(spec, QueryParams::new())?.count())
}

/// Counts matches for a two-component query, including setup in the measurement.
pub fn adhoc_query2_count<A: 'static, B: 'static>(
    world: &mut World,
    spec: &QuerySpec,
) -> Result<usize, QueryError> {
    Ok(world.query2::<A, B>(spec, QueryParams::new())?.count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::ComponentOptions;
    use crate::world::WorldBuilder;

    struct Position;
    struct Velocity;

    #[test]
    fn adhoc_count_seams_execute_both_query_shapes() {
        let mut builder = WorldBuilder::new();
        builder
            .register_component::<Position>(ComponentOptions::sparse())
            .expect("position");
        builder
            .register_component::<Velocity>(ComponentOptions::sparse())
            .expect("velocity");
        let mut world = builder.build().expect("world");
        let entity = world.spawn().expect("entity");
        world.insert(entity, Position).expect("position insert");
        world.insert(entity, Velocity).expect("velocity insert");

        let spec = QuerySpec::new();
        assert_eq!(adhoc_query1_count::<Position>(&mut world, &spec), Ok(1));
        assert_eq!(
            adhoc_query2_count::<Position, Velocity>(&mut world, &spec),
            Ok(1)
        );
    }
}
