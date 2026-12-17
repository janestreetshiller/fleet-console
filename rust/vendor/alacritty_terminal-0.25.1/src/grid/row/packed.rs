//! Termin8: keep append-only ASCII rows as bytes and style runs. Reading a
//! row expands it once. Arbitrary edits and reflow promote it to ordinary
//! cell storage, so selection, search, serialization and rendering agree.
use std::ops::{Deref, DerefMut};
use std::sync::OnceLock;

use super::{Cell, GridCell, Row};

#[derive(Clone, Debug)]
pub(super) enum Cells<T> {
    Full(Vec<T>),
    Packed(Box<Packed<T>>),
}

#[derive(Clone, Debug)]
pub(super) struct Packed<T> {
    columns: usize,
    blank: T,
    wrapped: bool,
    text: Vec<u8>,
    runs: Vec<(usize, T)>,
    expanded: OnceLock<Vec<T>>,
    expand: fn(&Packed<T>) -> Vec<T>,
}

impl<T> Default for Cells<T> {
    fn default() -> Self {
        Self::Full(Vec::new())
    }
}

impl<T> Cells<T> {
    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Full(cells) => cells.len(),
            Self::Packed(row) => row.columns,
        }
    }
}

impl<T> Deref for Cells<T> {
    type Target = Vec<T>;

    #[inline]
    fn deref(&self) -> &Vec<T> {
        match self {
            Self::Full(cells) => cells,
            Self::Packed(row) => row.expanded.get_or_init(|| (row.expand)(row)),
        }
    }
}

impl<T> DerefMut for Cells<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Vec<T> {
        if let Self::Packed(row) = self {
            *self = Self::Full(row.expanded.take().unwrap_or_else(|| (row.expand)(row)));
        }
        match self {
            Self::Full(cells) => cells,
            Self::Packed(_) => unreachable!(),
        }
    }
}

impl<T: GridCell> Packed<T> {
    pub(super) fn clear(&mut self, template: &T) {
        self.expanded.take();
        self.text.clear();
        self.runs.clear();
        self.blank.reset(template);
        self.wrapped = false;
    }
}

impl Packed<Cell> {
    fn materialize(&self) -> Vec<Cell> {
        let mut cells = Vec::with_capacity(self.columns);
        for (end, style) in &self.runs {
            for &byte in &self.text[cells.len()..*end] {
                cells.push(Cell {
                    c: char::from(byte),
                    ..style.clone()
                });
            }
        }
        cells.resize(self.columns, self.blank.clone());
        if self.wrapped {
            cells[self.columns - 1]
                .flags
                .insert(crate::term::cell::Flags::WRAPLINE);
        }
        cells
    }
}

impl Row<Cell> {
    pub(crate) fn packed(columns: usize) -> Self {
        let row = Packed {
            columns,
            blank: Cell::default(),
            wrapped: false,
            text: Vec::new(),
            runs: Vec::new(),
            expanded: OnceLock::new(),
            expand: Packed::materialize,
        };
        Self {
            inner: Cells::Packed(Box::new(row)),
            occ: 0,
        }
    }

    pub(crate) fn mark_wrapped(&mut self, column: crate::index::Column) {
        if let Cells::Packed(row) = &mut self.inner {
            if column.0 + 1 == row.columns && row.text.len() == row.columns {
                row.expanded.take();
                row.wrapped = true;
                return;
            }
        }
        self[column]
            .flags
            .insert(crate::term::cell::Flags::WRAPLINE);
    }

    /// Append an ASCII run from VTE (no C0 controls) to an untouched suffix.
    #[inline]
    pub fn append_ascii(&mut self, start: usize, text: &[u8], style: &Cell) -> bool {
        let Cells::Packed(row) = &mut self.inner else {
            return false;
        };
        if start != row.text.len()
            || text.len() > row.columns - start
            || style.extra.is_some()
            || text.contains(&0x7f)
        {
            return false;
        }
        debug_assert!(text.iter().all(|b| (0x20..0x7f).contains(b)));
        row.expanded.take();
        if row.text.capacity() == 0 {
            row.text.reserve(row.columns.min(80));
        }
        row.text.extend_from_slice(text);
        self.occ = row.text.len();
        if let Some((end, last)) = row.runs.last_mut() {
            if last.fg == style.fg && last.bg == style.bg && last.flags == style.flags {
                *end = self.occ;
                return true;
            }
        }
        row.runs.push((self.occ, style.clone()));
        true
    }
}

#[cfg(feature = "serde")]
impl<T: serde::Serialize> serde::Serialize for Cells<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.deref().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Cells<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::Full)
    }
}
