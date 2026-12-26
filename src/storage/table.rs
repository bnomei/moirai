//! Typed and erased component table columns.
//!
//! Each [`TypedTableColumn`] is a dense value column with parallel added/changed tick arrays.
//! [`ErasedTableColumn`] supports archetype migration without monomorphizing over every component.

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
    fn get_value(&self, row: usize) -> Option<&dyn Any>;
    fn mark_changed(&mut self, row: usize, tick: ChangeTick);
    fn added_tick(&self, row: usize) -> Option<ChangeTick>;
    fn changed_tick(&self, row: usize) -> Option<ChangeTick>;
    /// The added or changed tick of every row.
    fn ticks(&self, added: bool) -> &[u64];
}

/// Dense component column inside one archetype table.
pub(crate) struct TypedTableColumn<T: 'static> {
    data: alloc::vec::Vec<T>,
    added: alloc::vec::Vec<u64>,
    changed: alloc::vec::Vec<u64>,
}

/// Row-aligned value and changed-tick slices shared by table and sparse query visitors.
/// Construct with equal-length slices. Access does not stamp changes unless `stamp` is used;
/// callers of `rows`, `row`, and `get` own the query's change-detection policy.
pub(crate) struct Cells<'a, T> {
    data: &'a mut [T],
    changed: &'a mut [u64],
}

impl<'a, T> Cells<'a, T> {
    pub(crate) fn new(data: &'a mut [T], changed: &'a mut [u64]) -> Self {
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
            data: alloc::vec::Vec::new(),
            added: alloc::vec::Vec::new(),
            changed: alloc::vec::Vec::new(),
        }
    }

    pub(crate) fn values(&self) -> &[T] {
        &self.data
    }

    pub(crate) fn replace_value(&mut self, row: usize, value: T, tick: ChangeTick) -> Option<T> {
        if row >= self.data.len() {
            let raw = tick.raw();
            self.data.push(value);
            self.added.push(raw);
            self.changed.push(raw);
            return None;
        }
        let replaced = core::mem::replace(&mut self.data[row], value);
        let fresh = self.added[row] == 0 && self.changed[row] == 0;
        self.stamp_row(row, tick, fresh);
        Some(replaced)
    }

    pub(crate) fn value_and_changed_mut(&mut self, row: usize) -> Option<(&mut T, &mut u64)> {
        Some((self.data.get_mut(row)?, &mut self.changed[row]))
    }

    pub(crate) fn cells(&mut self) -> Cells<'_, T> {
        Cells::new(&mut self.data, &mut self.changed)
    }

    fn stamp_row(&mut self, row: usize, tick: ChangeTick, is_new: bool) {
        let raw = tick.raw();
        if is_new {
            self.added[row] = raw;
        }
        self.changed[row] = raw;
    }
}

impl<T: 'static> ErasedTableColumn for TypedTableColumn<T> {
    fn type_id(&self) -> TypeId {
        TypeId::of::<T>()
    }

    fn remove_row(&mut self, row: usize, output: Option<&mut dyn Any>) {
        let value = self.data.swap_remove(row);
        self.added.swap_remove(row);
        self.changed.swap_remove(row);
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
        destination.added.push(self.added.swap_remove(row));
        destination.changed.push(self.changed.swap_remove(row));
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn get_value(&self, row: usize) -> Option<&dyn Any> {
        self.data.get(row).map(|value| value as &dyn Any)
    }

    fn mark_changed(&mut self, row: usize, tick: ChangeTick) {
        self.changed[row] = tick.raw();
    }

    fn added_tick(&self, row: usize) -> Option<ChangeTick> {
        self.added.get(row).copied().map(ChangeTick::from_raw)
    }

    fn changed_tick(&self, row: usize) -> Option<ChangeTick> {
        self.changed.get(row).copied().map(ChangeTick::from_raw)
    }

    fn ticks(&self, added: bool) -> &[u64] {
        if added {
            &self.added
        } else {
            &self.changed
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Score(i32);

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
        assert_eq!(column.data.len(), 1);
        assert_eq!(
            column
                .get_value(0)
                .and_then(|value| value.downcast_ref::<Score>()),
            Some(&Score(7))
        );
    }

    #[test]
    fn replace_value_refreshes_added_tick_for_unstamped_rows() {
        let mut column = TypedTableColumn::<Score>::new();
        let tick = ChangeTick::from_raw(8);
        assert_eq!(column.replace_value(0, Score(1), ChangeTick::ZERO), None);
        assert_eq!(column.replace_value(0, Score(2), tick), Some(Score(1)));
        assert_eq!(column.added[0], tick.raw());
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
