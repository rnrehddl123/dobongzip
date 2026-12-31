//! How wide the columns of the classic list are, the way Explorer does it: every column has its own width, and is made wider or narrower
//! at its right edge. If all of them together are wider than the window, the list scrolls sideways.

use crate::config::{ColumnWidths, Config};
use crate::content::Column;
use crate::gfx::Rect;
use crate::shelf::LINE;

/// So much belongs to the name as long as nobody has given it a width.
pub const LEAST_NAME: f32 = 180.0;

/// How narrow and how wide somebody can make a column. In a wide window the name fills what the others leave, and has to be able to
/// keep that.
pub fn limits(column: Column) -> (f32, f32) {
    if column == Column::Name { (110.0, 4000.0) } else { (48.0, 600.0) }
}

/// The ones that a folder or an archive has, the name first.
pub fn own_columns(is_archive: bool) -> impl Iterator<Item = Column> {
    Column::ALL.into_iter().filter(move |column| is_archive || !column.is_extra())
}

/// The name is always there.
pub fn is_hidden(column: Column, config: &Config) -> bool {
    column != Column::Name && config.hidden_columns & 1 << column as u32 != 0
}

/// Until somebody has made it wider or narrower. The name takes what is left.
pub fn usual_width(column: Column) -> f32 {
    match column {
        Column::Name => 0.0,
        Column::Size | Column::Packed => 84.0,
        Column::Ratio => 64.0,
        Column::Modified => 126.0,
        Column::Method => 104.0,
        Column::Crc => 82.0,
    }
}

/// The width that somebody has given it.
fn own_width(column: Column, widths: &ColumnWidths) -> Option<f32> {
    let (least, most) = limits(column);
    Some(widths.0[column as usize]).filter(|width| *width != 0).map(|width| (width as f32).clamp(least, most))
}

/// One that is as wide as usual is not worth writing down.
fn set_width(widths: &mut ColumnWidths, column: Column, width: f32) {
    let (least, most) = limits(column);
    let width = width.clamp(least, most);
    widths.0[column as usize] = if width == usual_width(column) { 0 } else { width as u16 };
}

/// The places of these columns in a row. As long as nobody has given the name a width, it takes what the others leave of `room`.
pub fn lay_out(room: f32, columns: &[Column], widths: &ColumnWidths) -> Vec<(Column, Rect)> {
    let width_of = |column| own_width(column, widths).unwrap_or_else(|| usual_width(column));
    let others: f32 = columns.iter().filter(|column| **column != Column::Name).map(|column| width_of(*column)).sum();
    let name = own_width(Column::Name, widths).unwrap_or_else(|| (room - others).max(LEAST_NAME));
    let mut x = 0.0;
    let place = |column: &Column| {
        let w = if *column == Column::Name { name } else { width_of(*column) };
        let rect = Rect::new(x, 0.0, w, LINE);
        x = rect.right();
        (*column, rect)
    };
    columns.iter().map(place).collect()
}

/// Where the last of them ends.
pub fn total(columns: &[(Column, Rect)]) -> f32 {
    columns.last().map_or(0.0, |(_, place)| place.right())
}

/// A column whose right edge follows the mouse. All others keep their widths, and those on its right move along.
pub struct Resizing {
    pub column: Column,
    /// Where the mouse was when it began, and the width of the column then.
    pub from: f32,
    pub width: f32,
    /// How wide the name was then.
    pub name: f32,
    pub before: ColumnWidths,
}

impl Resizing {
    pub fn widths(&self, mouse: f32) -> ColumnWidths {
        let mut widths = self.before;
        let width = (self.width + mouse - self.from).round();
        if width == self.width.round() {
            return widths;
        }
        if own_width(Column::Name, &widths).is_none() {
            // It would give way to the others, and the edge would not stay at the mouse. Rounded up, it could be too wide for the window.
            set_width(&mut widths, Column::Name, self.name.floor());
        }
        set_width(&mut widths, self.column, width);
        widths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Column::*;

    fn widths(room: f32, is_archive: bool, own: [u16; 7]) -> Vec<f32> {
        let columns: Vec<_> = own_columns(is_archive).collect();
        let places = lay_out(room, &columns, &ColumnWidths(own));
        assert!(places.windows(2).all(|pair| pair[0].1.right() == pair[1].1.x) && places[0].1.x == 0.0);
        assert_eq!(places.iter().map(|(column, _)| *column).collect::<Vec<_>>(), columns);
        places.iter().map(|(_, place)| place.w).collect()
    }

    #[test]
    fn the_name_fills_the_window_until_somebody_gives_it_a_width() {
        const OTHERS: f32 = 84.0 + 84.0 + 64.0 + 126.0 + 104.0 + 82.0;
        assert_eq!(widths(1026.0, true, [0; 7]), [1026.0 - OTHERS, 84.0, 84.0, 64.0, 126.0, 104.0, 82.0]);
        assert_eq!(widths(626.0, false, [0; 7]), [416.0, 84.0, 126.0]);
        // Nothing goes away in a narrow window. The list is wider than that instead.
        for room in [0.0, 300.0, 626.0] {
            assert_eq!(widths(room, true, [0; 7]), [LEAST_NAME, 84.0, 84.0, 64.0, 126.0, 104.0, 82.0]);
        }
        for room in 200..1400 {
            let sum: f32 = widths(room as f32, true, [0; 7]).iter().sum();
            assert_eq!(sum, (room as f32).max(LEAST_NAME + OTHERS));
        }
        // A width of its own does not depend on the window.
        for room in [300.0, 1026.0, 3000.0] {
            assert_eq!(widths(room, false, [250, 0, 0, 0, 90, 0, 0]), [250.0, 84.0, 90.0]);
        }
        // Whatever is written there makes sense in the end. Version 1.10 has written nothing for the name, and at most 400 for others.
        assert_eq!(widths(1026.0, false, [5, 1, 0, 0, 65_000, 0, 0]), [110.0, 48.0, 600.0]);
        assert_eq!(widths(1026.0, false, [0, 400, 0, 0, 0, 0, 0]), [500.0, 400.0, 126.0]);
    }

    #[test]
    fn only_one_column_changes_its_width() {
        let resizing = |column, width, before| Resizing { column, from: 500.0, width, name: 482.6, before: ColumnWidths(before) };
        let size = resizing(Size, 84.0, [0, 0, 0, 0, 90, 0, 0]);
        assert_eq!(size.widths(540.0).0, [482, 124, 0, 0, 90, 0, 0]);
        // Back at its place, nothing has happened at all.
        assert_eq!([500.0, 500.4].map(|mouse| size.widths(mouse)), [size.before; 2]);
        assert_eq!((size.widths(-3000.0).0[1], size.widths(3000.0).0[1]), (48, 600));
        // The usual width is not written down, and a name that has a width keeps it.
        assert_eq!(resizing(Size, 124.0, [300, 124, 0, 0, 0, 0, 0]).widths(460.0).0, [300, 0, 0, 0, 0, 0, 0]);
        let name = resizing(Name, 482.6, [0; 7]);
        assert_eq!([400.0, 0.0, 9000.0].map(|mouse| name.widths(mouse).0[0]), [383, 110, 4000]);
    }
}
