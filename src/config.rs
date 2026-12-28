// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::palette::{self, Palette};
use crate::scene;

pub const RANDOM: &str = "random";
/// The palette name that means a scene's own colours.
pub const NO_PALETTE: &str = "none";
/// The one scene that is not drawn in cells, and so takes no palette.
const UNPALETTED: &str = "eye";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnBattery {
    /// Hold the current picture still.
    #[default]
    Freeze,
    /// Remove it, so the wallpaper from the Sway config shows.
    Hide,
    /// Carry on as if plugged in.
    Run,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    #[default]
    Auto,
    Full,
    Light,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Layer {
    /// Pick the one that draws above swaybg and below bars on this Sway.
    #[default]
    Auto,
    Background,
    Bottom,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub scene: String,
    pub on_battery: OnBattery,
    pub pause_when_fullscreen: bool,
    pub follow_focus: bool,
    pub follow_pointer: bool,
    pub detail: Detail,
    pub layer: Layer,
    /// Draw one scene across the union of every monitor, so a creature can swim
    /// the whole desktop. Off by default: each monitor gets its own scene.
    pub span: bool,
    /// Span render resolution as a fraction of native device pixels: 1.0 is
    /// crisp, lower is coarser and cheaper (larger apparent glyphs).
    pub render_scale: f32,
    /// An optional `render_scale` override used while on battery.
    pub battery_render_scale: Option<f32>,
    /// Frames a second once nothing has moved the aim for a while; 0 never
    /// slows down.
    pub idle_fps: u32,
    /// The palette every scene is drawn in, unless `[scenes.NAME]` says
    /// otherwise. Unset, scenes keep their own colours.
    pub palette: Option<String>,
    /// Keyed by connector ("DP-1") or by "make model serial".
    pub output: BTreeMap<String, OutputConfig>,
    /// Settings for one scene, keyed by its name.
    pub scenes: BTreeMap<String, SceneConfig>,
    /// Palettes of your own, keyed by the name they are chosen by.
    pub palettes: BTreeMap<String, Palette>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneConfig {
    /// A palette's name, or "none" for the scene's own colours.
    pub palette: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputConfig {
    pub scene: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scene: "eye".into(),
            on_battery: OnBattery::default(),
            pause_when_fullscreen: true,
            follow_focus: true,
            follow_pointer: true,
            detail: Detail::default(),
            layer: Layer::default(),
            span: false,
            render_scale: 1.0,
            battery_render_scale: None,
            idle_fps: 12,
            palette: None,
            output: BTreeMap::new(),
            scenes: BTreeMap::new(),
            palettes: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        check_scene(&config.scene)?;
        for (name, output) in &config.output {
            check_scene(&output.scene).with_context(|| format!("output {name:?}"))?;
        }
        // The scenes take steps of at most a tenth of a second, so below ten
        // frames a second they would run in slow motion.
        if config.idle_fps != 0 && !(10..=60).contains(&config.idle_fps) {
            bail!(
                "idle_fps is {}; use 10 to 60, or 0 to never slow down",
                config.idle_fps
            );
        }
        if config.span && !config.output.is_empty() {
            eprintln!("glyphbg: [output.*] overrides are ignored while span = true");
        }
        let valid = |s: f32| s.is_finite() && (0.1..=1.0).contains(&s);
        if !valid(config.render_scale) {
            bail!("render_scale must be between 0.1 and 1.0");
        }
        if config.battery_render_scale.is_some_and(|s| !valid(s)) {
            bail!("battery_render_scale must be between 0.1 and 1.0");
        }
        if config.palettes.contains_key(NO_PALETTE) {
            bail!("a palette cannot be called {NO_PALETTE:?}: that name means a scene's own colours");
        }
        if let Some(name) = &config.palette {
            config.palette(name)?;
        }
        for (name, scene) in &config.scenes {
            if !scene::names().contains(&name.as_str()) {
                bail!("[scenes.{name}]: no scene called {name:?}; `glyphbg list` shows them all");
            }
            let palette = config
                .palette(&scene.palette)
                .with_context(|| format!("[scenes.{name}]"))?;
            if name == UNPALETTED && palette.is_some() {
                bail!("[scenes.{name}]: the {name} scene keeps its own colours");
            }
        }
        Ok(config)
    }

    /// The palette of this name: one of yours first, then one that comes with
    /// glyphbg. "none" is no palette.
    pub fn palette(&self, name: &str) -> Result<Option<Palette>> {
        if name == NO_PALETTE {
            return Ok(None);
        }
        match self
            .palettes
            .get(name)
            .cloned()
            .or_else(|| Palette::builtin(name))
        {
            Some(palette) => Ok(Some(palette)),
            None => {
                let mut known: Vec<&str> = palette::BUILTIN.to_vec();
                known.extend(self.palettes.keys().map(String::as_str));
                bail!(
                    "no palette called {name:?}; there are {} and {NO_PALETTE}",
                    known.join(", ")
                )
            }
        }
    }

    /// The palette a scene is drawn in: its own setting, or else the general one.
    pub fn palette_for(&self, scene: &str) -> Option<Palette> {
        if scene == UNPALETTED {
            return None;
        }
        let name = self
            .scenes
            .get(scene)
            .map(|s| &s.palette)
            .or(self.palette.as_ref())?;
        // Every name was looked up when the configuration was read.
        self.palette(name).ok().flatten()
    }

    /// The span render scale to use given the power state.
    pub fn render_scale_for(&self, on_battery: bool) -> f32 {
        match (on_battery, self.battery_render_scale) {
            (true, Some(s)) => s,
            _ => self.render_scale,
        }
    }

    /// A missing file means the defaults, unless it was asked for by name.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let file = match path {
            Some(p) => p.to_owned(),
            None => match default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Self::default()),
            },
        };
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", file.display()))
    }

    pub fn scene_for(&self, name: &str, identity: &str) -> &str {
        self.output
            .get(name)
            .or_else(|| self.output.get(identity))
            .map_or(&self.scene, |o| &o.scene)
    }
}

pub fn check_scene(name: &str) -> Result<()> {
    if name != RANDOM && !scene::names().contains(&name) {
        bail!("no scene called {name:?}; `glyphbg list` shows them all");
    }
    Ok(())
}

pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("glyphbg/config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_the_default() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn the_shipped_example_is_valid() {
        Config::parse(include_str!("../contrib/config.toml")).unwrap();
    }

    #[test]
    fn outputs_match_by_connector_then_identity() {
        let c = Config::parse(
            "scene = 'eye'\n[output.DP-1]\nscene = 'shark'\n[output.'Dell U2720Q ABC']\nscene = 'koi'",
        )
        .unwrap();
        assert_eq!(c.scene_for("DP-1", "Dell U2720Q ABC"), "shark");
        assert_eq!(c.scene_for("DP-2", "Dell U2720Q ABC"), "koi");
        assert_eq!(c.scene_for("eDP-1", "BOE 1 2"), "eye");
    }

    #[test]
    fn render_scale_defaults_validates_and_follows_power() {
        assert_eq!(Config::default().render_scale, 1.0);
        assert_eq!(Config::default().render_scale_for(true), 1.0);
        let c = Config::parse("render_scale = 0.75\nbattery_render_scale = 0.5").unwrap();
        assert_eq!(c.render_scale_for(false), 0.75);
        assert_eq!(c.render_scale_for(true), 0.5);
        // No battery override falls back to the normal scale.
        assert_eq!(
            Config::parse("render_scale = 0.8")
                .unwrap()
                .render_scale_for(true),
            0.8
        );
        assert!(Config::parse("render_scale = 0").is_err());
        assert!(Config::parse("render_scale = 1.5").is_err());
        assert!(Config::parse("battery_render_scale = 2").is_err());
    }

    #[test]
    fn a_palette_is_chosen_for_all_scenes_or_for_one() {
        let gruvbox = Palette::builtin("gruvbox");
        assert_eq!(Config::default().palette_for("ink"), None);

        let all = Config::parse("palette = 'gruvbox'").unwrap();
        assert_eq!(all.palette_for("ink"), gruvbox);
        assert_eq!(all.palette_for("shark"), gruvbox);
        assert_eq!(all.palette_for("eye"), None, "the eye is not drawn in cells");

        let one = Config::parse("[scenes.ink]\npalette = 'gruvbox'").unwrap();
        assert_eq!(one.palette_for("ink"), gruvbox);
        assert_eq!(one.palette_for("shark"), None);

        let but_one = Config::parse("palette = 'gruvbox-light'\n[scenes.ink]\npalette = 'none'").unwrap();
        assert_eq!(but_one.palette_for("ink"), None);
        assert_eq!(but_one.palette_for("shark"), Palette::builtin("gruvbox-light"));
    }

    #[test]
    fn your_own_palette_comes_first() {
        const MINE: &str = "bg = '#000000'\nfg = '#ffffff'\nred = '#ff0000'\nyellow = '#ffff00'\n\
                            green = '#00ff00'\naqua = '#00ffff'\nblue = '#0000ff'\npurple = '#ff00ff'";
        let c = Config::parse(&format!("palette = 'mine'\n[palettes.mine]\n{MINE}")).unwrap();
        assert_eq!(c.palette_for("ink").unwrap().ground(), 0);
        // One of yours may take the name of one that comes with glyphbg.
        let c = Config::parse(&format!("palette = 'gruvbox'\n[palettes.gruvbox]\n{MINE}")).unwrap();
        assert_eq!(c.palette_for("ink").unwrap().ground(), 0);
    }

    #[test]
    fn palette_mistakes_are_reported() {
        let error = |text: &str| format!("{:#}", Config::parse(text).unwrap_err());
        assert!(error("palette = 'nope'").contains("gruvbox, gruvbox-light and none"));
        assert!(error("[scenes.ink]\npalette = 'nope'").contains("[scenes.ink]"));
        assert!(error("[scenes.nope]\npalette = 'gruvbox'").contains("no scene called"));
        assert!(error("[scenes.eye]\npalette = 'gruvbox'").contains("keeps its own colours"));
        assert!(Config::parse("[scenes.eye]\npalette = 'none'").is_ok());
        assert!(error("[palettes.none]\nbg = '#000000'").contains("none"));
        assert!(error("[palettes.mine]\nbg = 'black'").contains("not a colour"));
        assert!(error("[scenes.ink]\ncolour = 'red'").contains("unknown field"));
    }

    #[test]
    fn idle_rate_is_bounded() {
        assert_eq!(Config::default().idle_fps, 12);
        assert_eq!(
            Config::parse("idle_fps = 0").unwrap().idle_fps,
            0,
            "0 turns it off"
        );
        // Ten a second is the scenes' longest step; slower would be slow motion.
        assert_eq!(Config::parse("idle_fps = 10").unwrap().idle_fps, 10);
        assert_eq!(Config::parse("idle_fps = 60").unwrap().idle_fps, 60);
        for bad in ["idle_fps = 9", "idle_fps = 1", "idle_fps = 61", "idle_fps = -5"] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(Config::parse("scene = 'nope'").is_err());
        assert!(Config::parse("[output.DP-1]\nscene = 'nope'").is_err());
        assert!(Config::parse("on_batery = 'hide'").is_err());
        assert!(Config::parse("on_battery = 'explode'").is_err());
        assert!(Config::parse("scene = 'random'").is_ok());
    }
}
