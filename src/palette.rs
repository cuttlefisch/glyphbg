// SPDX-License-Identifier: GPL-3.0-or-later
//! Colour palettes: a scene drawn in a theme's colours instead of its own.
//!
//! A scene gives every character cell a colour. A palette keeps what that
//! colour says and changes how it is said:
//!
//! - how **bright** it is becomes how far it stands out from the background,
//!   so the dark the scenes are drawn on becomes the theme's background, and
//!   that background shows, exactly, wherever no glyph is drawn;
//! - its **hue** picks the theme's colour of that name: red for red, blue for
//!   blue, and a mix of the two neighbours for anything between;
//! - how **grey** it is becomes how much of the theme's foreground is in it.

use std::fmt::Write as _;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// A colour, written `#rrggbb`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl FromStr for Rgb {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let hex = text.strip_prefix('#').unwrap_or(text);
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("{text:?} is not a colour; write it like #282828");
        }
        let part = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0);
        Ok(Self(part(0), part(2), part(4)))
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(serde::de::Error::custom)
    }
}

impl Rgb {
    fn mix(self, other: Self, t: f32) -> Self {
        let m = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8;
        Self(m(self.0, other.0), m(self.1, other.1), m(self.2, other.2))
    }

    fn packed(self) -> u32 {
        u32::from(self.0) << 16 | u32::from(self.1) << 8 | u32::from(self.2)
    }
}

/// A theme: its background and foreground, and its colour for each hue.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Palette {
    /// What shows where a scene draws nothing: most of the picture.
    pub bg: Rgb,
    /// What a scene's white and greys become.
    pub fg: Rgb,
    pub red: Rgb,
    /// Left out, it is halfway between red and yellow.
    pub orange: Option<Rgb>,
    pub yellow: Rgb,
    pub green: Rgb,
    pub aqua: Rgb,
    pub blue: Rgb,
    pub purple: Rgb,
}

/// The palettes that come with glyphbg.
pub const BUILTIN: [&str; 2] = ["gruvbox", "gruvbox-light"];

const fn rgb(hex: u32) -> Rgb {
    Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

impl Palette {
    pub fn builtin(name: &str) -> Option<Self> {
        // Gruvbox, by Pavel Pertsev: the medium-contrast background of each
        // mode with that mode's own accent colours.
        let (bg, fg, hues) = match name {
            "gruvbox" => (
                0x282828,
                0xebdbb2,
                [
                    0xfb4934, 0xfe8019, 0xfabd2f, 0xb8bb26, 0x8ec07c, 0x83a598, 0xd3869b,
                ],
            ),
            "gruvbox-light" => (
                0xfbf1c7,
                0x3c3836,
                [
                    0x9d0006, 0xaf3a03, 0xb57614, 0x79740e, 0x427b58, 0x076678, 0x8f3f71,
                ],
            ),
            _ => return None,
        };
        let [red, orange, yellow, green, aqua, blue, purple] = hues.map(rgb);
        Some(Self {
            bg: rgb(bg),
            fg: rgb(fg),
            red,
            orange: Some(orange),
            yellow,
            green,
            aqua,
            blue,
            purple,
        })
    }

    fn orange(&self) -> Rgb {
        self.orange.unwrap_or_else(|| self.red.mix(self.yellow, 0.5))
    }

    /// The theme's colour for a hue in degrees. Its six colours sit where a
    /// terminal's do, every sixty degrees from red, with orange between red
    /// and yellow; a hue between two of them is a mix of the two.
    fn hue(&self, degrees: f32) -> Rgb {
        let stops = [
            (0.0, self.red),
            (30.0, self.orange()),
            (60.0, self.yellow),
            (120.0, self.green),
            (180.0, self.aqua),
            (240.0, self.blue),
            (300.0, self.purple),
            (360.0, self.red),
        ];
        let h = degrees.rem_euclid(360.0);
        let i = stops
            .iter()
            .rposition(|(at, _)| *at <= h)
            .unwrap_or(0)
            .min(stops.len() - 2);
        let ((from, a), (to, b)) = (stops[i], stops[i + 1]);
        a.mix(b, (h - from) / (to - from))
    }

    /// The colour a glyph is drawn in, for a scene colour with channels 0 to 1.
    pub fn map(&self, [r, g, b]: [f32; 3]) -> Rgb {
        let (high, low) = (r.max(g).max(b).clamp(0.0, 1.0), r.min(g).min(b).max(0.0));
        if high <= 0.0 {
            return self.bg;
        }
        let spread = high - low;
        let colour = if spread <= 0.0 {
            self.fg
        } else {
            let hue = 60.0
                * if high == r {
                    (g - b) / spread
                } else if high == g {
                    2.0 + (b - r) / spread
                } else {
                    4.0 + (r - g) / spread
                };
            // As grey as the scene's colour was.
            self.fg.mix(self.hue(hue), spread / high)
        };
        self.bg.mix(colour, high)
    }

    /// `map` for every colour the engine can give a cell: six bits a channel,
    /// red highest, each entry 0xRRGGBB.
    pub fn table(&self) -> Box<[u32]> {
        // A cell's channel is a multiple of four, up to 252.
        let level = |bits: u32| (bits & 63) as f32 * 4.0 / 252.0;
        (0..1u32 << 18)
            .map(|i| self.map([level(i >> 12), level(i >> 6), level(i)]).packed())
            .collect()
    }

    pub fn ground(&self) -> u32 {
        self.bg.packed()
    }

    /// The nine colours as one word, for the renderer's command line.
    pub fn to_arg(&self) -> String {
        let all = [
            self.bg,
            self.fg,
            self.red,
            self.orange(),
            self.yellow,
            self.green,
            self.aqua,
            self.blue,
            self.purple,
        ];
        let mut out = String::new();
        for (i, c) in all.iter().enumerate() {
            let _ = write!(
                out,
                "{}{:02x}{:02x}{:02x}",
                if i > 0 { "," } else { "" },
                c.0,
                c.1,
                c.2
            );
        }
        out
    }

    /// The reverse of `to_arg`.
    pub fn from_arg(text: &str) -> Result<Self> {
        let all: Vec<Rgb> = text
            .split(',')
            .map(str::parse)
            .collect::<Result<_>>()
            .context("a palette is nine colours")?;
        let [bg, fg, red, orange, yellow, green, aqua, blue, purple] = all[..] else {
            bail!("a palette is nine colours, not {}", all.len());
        };
        Ok(Self {
            bg,
            fg,
            red,
            orange: Some(orange),
            yellow,
            green,
            aqua,
            blue,
            purple,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gruvbox() -> Palette {
        Palette::builtin("gruvbox").unwrap()
    }

    #[test]
    fn colours_are_read_and_refused() {
        assert_eq!("#282828".parse::<Rgb>().unwrap(), Rgb(0x28, 0x28, 0x28));
        assert_eq!("FE8019".parse::<Rgb>().unwrap(), Rgb(0xfe, 0x80, 0x19));
        for bad in ["", "#28282", "#2828288", "#28282g", "red", "#é8282"] {
            assert!(bad.parse::<Rgb>().is_err(), "{bad}");
        }
    }

    #[test]
    fn every_builtin_exists() {
        for name in BUILTIN {
            assert!(Palette::builtin(name).is_some(), "{name}");
        }
        assert!(Palette::builtin("nope").is_none());
        // The colours gruvbox's own documentation gives for dark mode.
        let p = gruvbox();
        assert_eq!((p.bg, p.fg), (Rgb(0x28, 0x28, 0x28), Rgb(0xeb, 0xdb, 0xb2)));
        assert_eq!(
            p.to_arg(),
            "282828,ebdbb2,fb4934,fe8019,fabd2f,b8bb26,8ec07c,83a598,d3869b"
        );
    }

    #[test]
    fn nothing_drawn_is_the_background() {
        let p = gruvbox();
        assert_eq!(p.map([0.0, 0.0, 0.0]), p.bg);
        // And the first entry of the table is that same nothing.
        assert_eq!(p.table()[0], p.ground());
        assert_eq!(p.ground(), 0x282828);
    }

    #[test]
    fn a_pure_hue_is_the_theme_colour_of_that_name() {
        let p = gruvbox();
        assert_eq!(p.map([1.0, 0.0, 0.0]), p.red);
        assert_eq!(p.map([1.0, 0.5, 0.0]), p.orange.unwrap());
        assert_eq!(p.map([1.0, 1.0, 0.0]), p.yellow);
        assert_eq!(p.map([0.0, 1.0, 0.0]), p.green);
        assert_eq!(p.map([0.0, 1.0, 1.0]), p.aqua);
        assert_eq!(p.map([0.0, 0.0, 1.0]), p.blue);
        assert_eq!(p.map([1.0, 0.0, 1.0]), p.purple);
        // Between two names, a mix of the two.
        assert_eq!(p.map([0.0, 0.5, 1.0]), p.aqua.mix(p.blue, 0.5));
        assert_eq!(p.map([1.0, 0.0, 0.5]), p.purple.mix(p.red, 0.5));
    }

    #[test]
    fn grey_is_the_foreground_and_dim_is_nearer_the_background() {
        let p = gruvbox();
        assert_eq!(p.map([1.0, 1.0, 1.0]), p.fg);
        assert_eq!(p.map([0.5, 0.5, 0.5]), p.bg.mix(p.fg, 0.5));
        assert_eq!(p.map([0.5, 0.0, 0.0]), p.bg.mix(p.red, 0.5));
        // Half grey, half red: halfway between the foreground and red.
        assert_eq!(p.map([1.0, 0.5, 0.5]), p.fg.mix(p.red, 0.5));
        // Out of range is held, not wrapped.
        assert_eq!(p.map([2.0, 0.0, -1.0]), p.red);
    }

    #[test]
    fn a_light_theme_draws_dark_on_light() {
        let p = Palette::builtin("gruvbox-light").unwrap();
        let (dim, bright) = (p.map([0.1, 0.1, 0.1]), p.map([0.9, 0.9, 0.9]));
        assert!(
            dim.0 > bright.0,
            "what a scene draws brightest is darkest on a light ground"
        );
    }

    #[test]
    fn the_table_is_laid_out_as_the_engine_reads_it() {
        let p = gruvbox();
        let table = p.table();
        assert_eq!(table.len(), 64 * 64 * 64);
        // A cell's strongest red, green and blue: 63 in that channel alone.
        assert_eq!(table[63 << 12], p.red.packed());
        assert_eq!(table[63 << 6], p.green.packed());
        assert_eq!(table[63], p.blue.packed());
        assert_eq!(table[(63 << 12) | (63 << 6) | 63], p.fg.packed());
    }

    #[test]
    fn a_palette_survives_the_command_line() {
        for name in BUILTIN {
            let p = Palette::builtin(name).unwrap();
            assert_eq!(Palette::from_arg(&p.to_arg()).unwrap(), p);
        }
        let mut custom = gruvbox();
        custom.orange = None;
        let back = Palette::from_arg(&custom.to_arg()).unwrap();
        assert_eq!(back.orange, Some(custom.red.mix(custom.yellow, 0.5)));
        assert!(Palette::from_arg("282828,ebdbb2").is_err());
        assert!(Palette::from_arg("282828,ebdbb2,fb4934,fe8019,fabd2f,b8bb26,8ec07c,83a598,zzzzzz").is_err());
    }

    #[test]
    fn a_palette_is_read_from_toml() {
        let text = "bg = '#000000'\nfg = '#ffffff'\nred = '#ff0000'\nyellow = '#ffff00'\n\
                    green = '#00ff00'\naqua = '#00ffff'\nblue = '#0000ff'\npurple = '#ff00ff'";
        let p: Palette = toml::from_str(text).unwrap();
        assert_eq!(p.orange, None);
        assert_eq!(p.map([1.0, 0.5, 0.0]), Rgb(255, 128, 0));
        assert!(toml::from_str::<Palette>(&text.replace("#00ff00", "green")).is_err());
        assert!(toml::from_str::<Palette>(&format!("{text}\npink = '#ff00aa'")).is_err());
        assert!(
            toml::from_str::<Palette>("bg = '#000000'").is_err(),
            "colours are missing"
        );
    }
}
