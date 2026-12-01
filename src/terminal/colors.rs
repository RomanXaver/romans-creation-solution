use alacritty_terminal::term::color::Colors;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use gpui_kit::{Hsla, Rgba};

use crate::theme;

const DIM_FACTOR: f32 = 0.66;

fn computed_rgb(index: u8) -> Rgb {
    if index >= 232 {
        let value = (index - 232) * 10 + 8;
        return Rgb {
            r: value,
            g: value,
            b: value,
        };
    }
    let cube = index - 16;
    let step = |value: u8| if value == 0 { 0 } else { value * 40 + 55 };
    Rgb {
        r: step(cube / 36),
        g: step(cube % 36 / 6),
        b: step(cube % 6),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub ansi: [Rgb; 16],
}

impl Palette {
    pub fn from_theme(palette: &theme::Palette) -> Self {
        Self {
            foreground: to_rgb(palette.text),
            background: to_rgb(palette.bg),
            cursor: to_rgb(palette.accent),
            ansi: theme::ansi_palette(palette).map(to_rgb),
        }
    }

    pub fn rgb_at(&self, index: usize) -> Rgb {
        match index {
            0..=15 => self.ansi[index],
            16..=255 => computed_rgb(index as u8),
            256 => self.foreground,
            257 => self.background,
            258 => self.cursor,
            259..=266 => dim(self.ansi[index - 259]),
            267 => self.foreground,
            268 => dim(self.foreground),
            _ => self.foreground,
        }
    }

    pub fn resolve(&self, color: Color, overrides: &Colors) -> Rgb {
        match color {
            Color::Spec(rgb) => rgb,
            Color::Named(named) => overrides[named].unwrap_or_else(|| self.rgb_at(named as usize)),
            Color::Indexed(index) => {
                overrides[index as usize].unwrap_or_else(|| self.rgb_at(index as usize))
            }
        }
    }

    pub fn is_default_background(color: Color) -> bool {
        matches!(color, Color::Named(NamedColor::Background))
    }
}

fn dim(rgb: Rgb) -> Rgb {
    let scale = |value: u8| (value as f32 * DIM_FACTOR) as u8;
    Rgb {
        r: scale(rgb.r),
        g: scale(rgb.g),
        b: scale(rgb.b),
    }
}

pub fn to_hsla(rgb: Rgb) -> Hsla {
    Rgba {
        r: rgb.r as f32 / 255.,
        g: rgb.g as f32 / 255.,
        b: rgb.b as f32 / 255.,
        a: 1.,
    }
    .into()
}

pub fn to_rgb(color: impl Into<Rgba>) -> Rgb {
    let color = color.into();
    let channel = |value: f32| (value * color.a * 255.).round() as u8;
    Rgb {
        r: channel(color.r),
        g: channel(color.g),
        b: channel(color.b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{ansi_palette, builtin_themes};

    fn rgb(r: u8, g: u8, b: u8) -> Rgb {
        Rgb { r, g, b }
    }

    fn palettes() -> Vec<theme::Palette> {
        builtin_themes()
            .into_iter()
            .flat_map(|entry| [Some(entry.light), entry.dark])
            .flatten()
            .collect()
    }

    fn terminal_palette(palette: &theme::Palette) -> Palette {
        Palette::from_theme(palette)
    }

    #[test]
    fn color_cube_maps_to_xterm_steps() {
        let palette = terminal_palette(&palettes()[0]);
        assert_eq!(palette.rgb_at(16), rgb(0, 0, 0));
        assert_eq!(palette.rgb_at(21), rgb(0, 0, 255));
        assert_eq!(palette.rgb_at(46), rgb(0, 255, 0));
        assert_eq!(palette.rgb_at(196), rgb(255, 0, 0));
        assert_eq!(palette.rgb_at(110), rgb(135, 175, 215));
        assert_eq!(palette.rgb_at(231), rgb(255, 255, 255));
    }

    #[test]
    fn grey_ramp_maps_to_24_steps() {
        let palette = terminal_palette(&palettes()[0]);
        assert_eq!(palette.rgb_at(232), rgb(8, 8, 8));
        assert_eq!(palette.rgb_at(244), rgb(128, 128, 128));
        assert_eq!(palette.rgb_at(255), rgb(238, 238, 238));
    }

    #[test]
    fn first_sixteen_follow_the_theme_ansi_palette() {
        for palette in palettes() {
            let terminal = terminal_palette(&palette);
            for (index, expected) in ansi_palette(&palette).into_iter().enumerate() {
                assert_eq!(terminal.rgb_at(index), to_rgb(expected), "color {index}");
            }
        }
    }

    #[test]
    fn default_colors_come_from_text_bg_and_accent() {
        for palette in palettes() {
            let terminal = terminal_palette(&palette);
            assert_eq!(terminal.foreground, to_rgb(palette.text));
            assert_eq!(terminal.background, to_rgb(palette.bg));
            assert_eq!(terminal.cursor, to_rgb(palette.accent));
        }
    }
}
