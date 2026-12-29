//! Shapes of the user interface: how round and how high things are, and which effects they have. Colors are in `theme`.

use crate::gfx::{Canvas, Color, Rect};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiStyle {
    /// Radius of buttons, text fields and everything else of about that size.
    pub control: f32,
    /// Buttons that only show a symbol, and tabs.
    pub tool: f32,
    /// Rows of menus and lists, the chosen one of several segments, tooltips.
    pub item: f32,
    /// Check boxes, and pictures as small as those.
    pub mark: f32,
    /// Labels such as "ZIP".
    pub chip: f32,
    /// Pictures of a gallery, and the ground of symbols.
    pub tile: f32,
    /// The large card with the files.
    pub card: f32,
    pub menu: f32,
    /// Bars with tools, messages, the places of the start page.
    pub panel: f32,
    pub dialog: f32,
    /// Cards in front of a picture or film, and where files can be dropped.
    pub offer: f32,
    /// A few words in the middle of the window.
    pub pill: f32,
    /// Height of a row in a menu, as long as there is enough room.
    pub menu_row: f32,
    /// Height of an option, and of the heading above some of them.
    pub option_row: f32,
    pub option_head: f32,
    pub shadows: bool,
    pub gradients: bool,
    /// Borders are one pixel wide on every screen.
    pub hairlines: bool,
    /// Nothing changes its size or place on its own.
    pub static_mode: bool,
    /// A page may go over like a sheet of paper, for whoever has chosen that. This is not something that happens on its own.
    pub page_turns: bool,
}

impl UiStyle {
    pub const DEFAULT: UiStyle = UiStyle {
        control: 9.0,
        tool: 8.0,
        item: 7.0,
        mark: 5.0,
        chip: 6.0,
        tile: 10.0,
        card: 12.0,
        menu: 11.0,
        panel: 13.0,
        dialog: 14.0,
        offer: 16.0,
        pill: 17.0,
        menu_row: 34.0,
        option_row: 52.0,
        option_head: 40.0,
        shadows: true,
        gradients: true,
        hairlines: false,
        static_mode: false,
        page_turns: true,
    };

    /// Flat, with more in less space.
    pub const CLASSIC: UiStyle = UiStyle {
        control: 4.0,
        tool: 4.0,
        item: 3.0,
        mark: 3.0,
        chip: 3.0,
        tile: 4.0,
        card: 4.0,
        menu: 6.0,
        panel: 6.0,
        dialog: 8.0,
        offer: 8.0,
        pill: 4.0,
        menu_row: 26.0,
        option_row: 44.0,
        option_head: 34.0,
        shadows: false,
        gradients: false,
        hairlines: true,
        static_mode: true,
        page_turns: true,
    };

    /// The same two for whoever has turned off animations in Windows.
    pub const STILL: UiStyle = UiStyle { static_mode: true, page_turns: false, ..UiStyle::DEFAULT };
    pub const STILL_CLASSIC: UiStyle = UiStyle { static_mode: true, page_turns: false, ..UiStyle::CLASSIC };

    pub fn shadow(&self, c: &Canvas, rect: Rect, radius: f32, blur: f32, opacity: f32) {
        if self.shadows {
            c.shadow(rect, radius, blur, opacity);
        }
    }

    /// From one color to another between two points, or all of it in the `flat` one.
    #[allow(clippy::too_many_arguments)]
    pub fn blend(&self, c: &Canvas, rect: Rect, radius: f32, from: (f32, f32), to: (f32, f32), colors: [Color; 2], flat: Color) {
        if self.gradients {
            c.gradient(rect, radius, from, to, &[(0.0, colors[0]), (1.0, colors[1])]);
        } else {
            c.fill(rect, radius, flat);
        }
    }

    /// Width of a border.
    pub fn edge(&self, c: &Canvas) -> f32 {
        if self.hairlines { 1.0 / c.scale } else { 1.0 }
    }

    /// How much larger or smaller something gets under the mouse.
    pub fn grow(&self, by: f32) -> f32 {
        if self.static_mode { 0.0 } else { by }
    }
}

impl Default for &'static UiStyle {
    fn default() -> Self {
        &UiStyle::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What lies in something else must not be rounder than that, or it would stick out at the corners.
    #[test]
    fn small_things_are_not_rounder_than_what_they_lie_in() {
        for style in [UiStyle::DEFAULT, UiStyle::CLASSIC, UiStyle::STILL, UiStyle::STILL_CLASSIC] {
            for (inner, outer) in [
                (style.mark, style.item),
                (style.item, style.control),
                (style.item, style.menu),
                (style.item, style.panel),
                (style.control, style.dialog),
                (style.tool, style.panel),
                (style.tile, style.panel),
                (style.panel, style.offer),
            ] {
                assert!(inner <= outer, "{inner} in {outer} of {style:?}");
            }
            // A row still has room for its letters.
            assert!(style.menu_row >= 18.0);
        }
    }
}
