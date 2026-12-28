// SPDX-License-Identifier: GPL-3.0-or-later
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::scene;

pub const RANDOM: &str = "random";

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
    /// Keyed by connector ("DP-1") or by "make model serial".
    pub output: BTreeMap<String, OutputConfig>,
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
            output: BTreeMap::new(),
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
        Ok(config)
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
