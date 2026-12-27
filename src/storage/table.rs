//! Typed and erased component table columns.
//!
//! Each [`TypedTableColumn`] is a dense value column with parallel added/changed tick arrays.
//! [`ErasedTableColumn`] supports archetype migration without monomorphizing over every component.

use alloc::vec::Vec;
use core::any::{Any, TypeId};

use crate::time::ChangeTick;

/// Column operations used while relocating entities between archetype tables.
pub(crate) trait ErasedTableColumn: Any {
    fn type_id(&self) -> TypeId;
    /// Swap-removes a valid row and its ticks before dropping the detached value.
    /// `output`, when supplied, must be an empty `Option<T>` of this column's component type;
    /// it receives the value instead of dropping it.
    fn remove_row(&mut self, row: usize, output: Option<&mut dyn Any>);
    /// Transfers a valid row and both ticks to a column of the same component type, without
    /// dropping the value or marking it newly added or changed.
    fn move_row_to(&mut self, row: usize, destination: &mut dyn ErasedTableColumn);
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// Splits row-aligned ticks from the component's `Vec<T>` for [`put`].
    fn parts(&mut self) -> (&mut Ticks, &mut dyn Any);
    fn mark_changed(&mut self, row: usize, tick: ChangeTick);
    fn added_tick(&self, row: usize) -> Option<ChangeTick>;
    fn changed_tick(&self, row: usize) -> Option<ChangeTick>;
    /// The added or changed tick of every row.
    fn ticks(&self, added: bool) -> &[u64];
}

/// Dense component column inside one archetype table.
pub(crate) struct TypedTableColumn<T: 'static> {
    data: Vec<T>,
    ticks: Ticks,
}

/// Added and changed ticks, kept row-aligned with values by table columns and sparse sets.
#[derive(Default)]
pub(crate) struct Ticks {
    pub added: Vec<u64>,
    pub changed: Vec<u64>,
}

impl Ticks {
    pub fn of(&self, added: bool) -> &[u64] {
        if added {
            &self.added
        } else {
            &self.changed
        }
    }

    #[inline(never)]
    fn swap_remove(&mut self, row: usize) {
        self.added.swap_remove(row);
        self.changed.swap_remove(row);
    }

    #[inline(always)]
    fn move_row_to(&mut self, row: usize, destination: &mut Self) {
        destination.added.push(self.added.swap_remove(row));
        destination.changed.push(self.changed.swap_remove(row));
    }

    /// Marks a row changed, initializing its added tick when both stored ticks are zero.
    /// A row beyond the current ticks appends one entry to each tick vector.
    #[inline]
    pub fn stamp(&mut self, row: usize, tick: ChangeTick) {
        let tick = tick.raw();
        if row >= self.added.len() {
            self.added.push(tick);
            self.changed.push(tick);
            return;
        }
        if self.added[row] == 0 && self.changed[row] == 0 {
            self.added[row] = tick;
        }
        self.changed[row] = tick;
    }
}

/// Replaces an existing row or appends a value when `row` is out of bounds.
/// `values` must be a `Vec<T>`; callers keep row metadata aligned with the write.
pub(crate) fn put<T: 'static>(values: &mut dyn Any, row: usize, value: T) -> Option<T> {
    let values = values
        .downcast_mut::<Vec<T>>()
        .expect("values match the registered component type");
    match values.get_mut(row) {
        Some(stored) => Some(core::mem::replace(stored, value)),
        None => {
            values.push(value);
            None
        }
    }
}

/// Row-aligned value and changed-tick slices shared by table and sparse query visitors.
/// Access does not stamp changes unless `stamp` is used;
/// callers of `rows`, `row`, and `get` own the query's change-detection policy.
pub(crate) struct Cells<'a, T> {
    data: &'a mut [T],
    changed: &'a mut [u64],
}

impl<'a, T> Cells<'a, T> {
    /// Restricts changed ticks to the value rows; panics if there are too few ticks.
    pub(crate) fn new(data: &'a mut [T], changed: &'a mut [u64]) -> Self {
        let changed = &mut changed[..data.len()];
        Self { data, changed }
    }

    /// Every value in row order, with its changed tick.
    pub(crate) fn rows(self) -> impl Iterator<Item = (&'a mut T, &'a mut u64)> {
        self.data.iter_mut().zip(self.changed)
    }

    /// The value at `row`, with its changed tick.
    pub(crate) fn row(&mut self, row: usize) -> Option<(&mut T, &mut u64)> {
        Some((self.data.get_mut(row)?, self.changed.get_mut(row)?))
    }

    /// The value at `row`, leaving its changed tick alone.
    pub(crate) fn get(&mut self, row: usize) -> Option<&mut T> {
        self.data.get_mut(row)
    }

    /// The value at `row`, marked changed at `tick`.
    pub(crate) fn stamp(&mut self, row: usize, tick: ChangeTick) -> Option<&mut T> {
        let value = self.data.get_mut(row)?;
        self.changed[row] = tick.raw();
        Some(value)
    }
}

impl<T: 'static> TypedTableColumn<T> {
    pub fn new() -> Self {
        Self {
            data: Vec::new(),
            ticks: Ticks::default(),
        }
    }

    pub(crate) fn values(&self) -> &[T] {
        &self.data
    }

    pub(crate) fn value_and_changed_mut(&mut self, row: usize) -> Option<(&mut T, &mut u64)> {
        Some((self.data.get_mut(row)?, &mut self.ticks.changed[row]))
    }

    pub(crate) fn cells(&mut self) -> Cells<'_, T> {
        Cells::new(&mut self.data, &mut self.ticks.changed)
    }
}

impl<T: 'static> ErasedTableColumn for TypedTableColumn<T> {
    fn type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }

    fn remove_row(&mut self, row: usize, output: Option<&mut dyn Any>) {
        let value = self.data.swap_remove(row);
        self.ticks.swap_remove(row);
        if let Some(output) = output {
            *output
                .downcast_mut::<Option<T>>()
                .expect("table column type mismatch") = Some(value);
        }
    }

    fn move_row_to(&mut self, row: usize, destination: &mut dyn ErasedTableColumn) {
        let destination = destination
            .as_any_mut()
            .downcast_mut::<TypedTableColumn<T>>()
            .expect("table column type mismatch");
        destination.data.push(self.data.swap_remove(row));
        self.ticks.move_row_to(row, &mut destination.ticks);
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn parts(&mut self) -> (&mut Ticks, &mut dyn Any) {
        (&mut self.ticks, &mut self.data)
    }

    fn mark_changed(&mut self, row: usize, tick: ChangeTick) {
        self.ticks.changed[row] = tick.raw();
    }

    fn added_tick(&self, row: usize) -> Option<ChangeTick> {
        self.ticks.added.get(row).copied().map(ChangeTick::from_raw)
    }

    fn changed_tick(&self, row: usize) -> Option<ChangeTick> {
        self.ticks
            .changed
            .get(row)
            .copied()
            .map(ChangeTick::from_raw)
    }

    fn ticks(&self, added: bool) -> &[u64] {
        self.ticks.of(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Score(i32);

    impl TypedTableColumn<Score> {
        fn replace_value(&mut self, row: usize, value: Score, tick: ChangeTick) -> Option<Score> {
            let (ticks, values) = self.parts();
            ticks.stamp(row, tick);
            put(values, row, value)
        }
    }

    #[test]
    fn type_id_reports_component_type() {
        let column = TypedTableColumn::<Score>::new();
        assert_eq!(ErasedTableColumn::type_id(&column), TypeId::of::<Score>());
    }

    #[test]
    fn replace_value_appends_when_row_is_out_of_range() {
        let mut column = TypedTableColumn::<Score>::new();
        let tick = ChangeTick::from_raw(3);
        assert!(column.replace_value(4, Score(7), tick).is_none());
        assert_eq!(column.values(), [Score(7)]);
    }

    #[test]
    fn replace_value_refreshes_added_tick_for_unstamped_rows() {
        let mut column = TypedTableColumn::<Score>::new();
        let tick = ChangeTick::from_raw(8);
        assert_eq!(column.replace_value(0, Score(1), ChangeTick::ZERO), None);
        assert_eq!(column.replace_value(0, Score(2), tick), Some(Score(1)));
        assert_eq!(column.added_tick(0), Some(tick));
    }

    #[test]
    fn stamp_row_marks_added_for_fresh_rows() {
        let mut column = TypedTableColumn::<Score>::new();
        let first = ChangeTick::from_raw(1);
        assert_eq!(column.replace_value(0, Score(1), first), None);
        let second = ChangeTick::from_raw(2);
        assert_eq!(column.replace_value(0, Score(2), second), Some(Score(1)));
        assert_eq!(column.added_tick(0), Some(first));
        assert_eq!(column.changed_tick(0), Some(second));
    }
}
