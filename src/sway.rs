// SPDX-License-Identifier: GPL-3.0-or-later
//! The part of Sway's IPC this program needs (see sway-ipc(7)).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;

const MAGIC: &[u8; 6] = b"i3-ipc";
const MAX_REPLY: usize = 64 << 20;
const SUBSCRIBE: u32 = 2;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const GET_VERSION: u32 = 7;
const EVENT_WORKSPACE: u32 = 0x8000_0000;
const EVENT_OUTPUT: u32 = 0x8000_0001;
const EVENT_WINDOW: u32 = 0x8000_0003;
const EVENT_SHUTDOWN: u32 = 0x8000_0006;

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// A layout position as fractions of this rectangle. Points on other
    /// monitors fall outside 0..1, which makes the scene look their way.
    pub fn relative(self, (x, y): (f64, f64)) -> (f32, f32) {
        (
            ((x - self.x) / self.width.max(1.0)) as f32,
            ((y - self.y) / self.height.max(1.0)) as f32,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Output {
    pub name: String,
    #[serde(default)]
    make: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    serial: Option<String>,
    #[serde(default)]
    pub active: bool,
    pub rect: Rect,
    #[serde(default = "one")]
    pub scale: f64,
    #[serde(default = "normal")]
    pub transform: String,
}

fn one() -> f64 {
    1.0
}

fn normal() -> String {
    "normal".into()
}

impl Output {
    pub fn identity(&self) -> String {
        [&self.make, &self.model, &self.serial]
            .map(|v| v.as_deref().unwrap_or("Unknown"))
            .join(" ")
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Node {
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    focused: bool,
    fullscreen_mode: u8,
    rect: Rect,
    current_workspace: Option<String>,
    nodes: Vec<Node>,
    floating_nodes: Vec<Node>,
}

impl Node {
    fn children(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().chain(&self.floating_nodes)
    }

    fn find(&self, test: &impl Fn(&Node) -> bool) -> Option<&Node> {
        if test(self) {
            return Some(self);
        }
        self.children().find_map(|n| n.find(test))
    }
}

/// What the window layout means for the wallpaper.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// Centre of the focused window, in layout coordinates.
    pub focus: Option<(f64, f64)>,
    /// Outputs a fullscreen window covers.
    pub covered: Vec<String>,
    /// A window is fullscreen across every output.
    pub all_covered: bool,
}

impl Layout {
    fn from_tree(root: &Node) -> Self {
        let is_window = |n: &Node| n.kind == "con" || n.kind == "floating_con";
        Self {
            focus: root.find(&|n| n.focused && is_window(n)).map(|n| n.rect.center()),
            covered: root
                .nodes
                .iter()
                .filter(|output| {
                    output
                        .nodes
                        .iter()
                        .filter(|ws| ws.name.is_some() && ws.name == output.current_workspace)
                        .any(|ws| {
                            ws.children()
                                .any(|c| c.find(&|n| n.fullscreen_mode == 1).is_some())
                        })
                })
                .filter_map(|output| output.name.clone())
                .collect(),
            all_covered: root.find(&|n| n.fullscreen_mode == 2).is_some(),
        }
    }

    pub fn covers(&self, output: &str) -> bool {
        self.all_covered || self.covered.iter().any(|o| o == output)
    }

    /// Whether fullscreen windows hide every one of these outputs, whether one
    /// window does it or each output has its own.
    pub fn covers_all<'a>(&self, outputs: impl IntoIterator<Item = &'a str>) -> bool {
        let mut outputs = outputs.into_iter().peekable();
        self.all_covered || (outputs.peek().is_some() && outputs.all(|o| self.covers(o)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Focus, geometry or fullscreen may have changed.
    Layout,
    Outputs,
    /// `swaymsg reload`, which also restarts swaybg.
    Reload,
    Shutdown,
}

fn classify(kind: u32, payload: &[u8]) -> Option<Event> {
    #[derive(Deserialize)]
    struct Change {
        #[serde(default)]
        change: String,
    }
    let change = serde_json::from_slice::<Change>(payload)
        .map(|c| c.change)
        .unwrap_or_default();
    match (kind, change.as_str()) {
        (EVENT_WORKSPACE, "reload") => Some(Event::Reload),
        // Terminals and browsers change titles constantly.
        (EVENT_WINDOW, "title" | "mark" | "urgent") | (EVENT_WORKSPACE, "urgent" | "rename") => None,
        (EVENT_WINDOW | EVENT_WORKSPACE, _) => Some(Event::Layout),
        (EVENT_OUTPUT, _) => Some(Event::Outputs),
        (EVENT_SHUTDOWN, _) => Some(Event::Shutdown),
        _ => None,
    }
}

fn write_message(w: &mut impl Write, kind: u32, payload: &[u8]) -> Result<()> {
    let mut m = Vec::with_capacity(14 + payload.len());
    m.extend_from_slice(MAGIC);
    m.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    m.extend_from_slice(&kind.to_ne_bytes());
    m.extend_from_slice(payload);
    w.write_all(&m)?;
    Ok(())
}

fn read_message(r: &mut impl Read) -> Result<(u32, Vec<u8>)> {
    let mut head = [0u8; 14];
    r.read_exact(&mut head)?;
    if &head[..6] != MAGIC {
        bail!("not a Sway IPC reply");
    }
    let word = |i: usize| u32::from_ne_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    let len = word(6) as usize;
    if len > MAX_REPLY {
        bail!("Sway IPC reply is too large");
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok((word(10), body))
}

pub struct Ipc(UnixStream);

impl Ipc {
    pub fn connect(path: &Path) -> Result<Self> {
        UnixStream::connect(path)
            .map(Self)
            .with_context(|| format!("connecting to Sway at {}", path.display()))
    }

    fn ask<T: DeserializeOwned>(&mut self, kind: u32, payload: &[u8]) -> Result<T> {
        write_message(&mut self.0, kind, payload)?;
        let (got, body) = read_message(&mut self.0)?;
        if got != kind {
            bail!("Sway answered request {kind} with {got}");
        }
        serde_json::from_slice(&body).context("unexpected reply from Sway")
    }

    pub fn outputs(&mut self) -> Result<Vec<Output>> {
        let mut all: Vec<Output> = self.ask(GET_OUTPUTS, b"")?;
        all.retain(|o| o.active);
        Ok(all)
    }

    pub fn layout(&mut self) -> Result<Layout> {
        Ok(Layout::from_tree(&self.ask(GET_TREE, b"")?))
    }

    pub fn version(&mut self) -> Result<(u32, u32)> {
        #[derive(Deserialize)]
        struct Version {
            major: u32,
            minor: u32,
        }
        let v: Version = self.ask(GET_VERSION, b"")?;
        Ok((v.major, v.minor))
    }

    pub fn subscribe(mut self) -> Result<Events> {
        #[derive(Deserialize)]
        struct Reply {
            success: bool,
        }
        let r: Reply = self.ask(SUBSCRIBE, br#"["window","workspace","output","shutdown"]"#)?;
        if !r.success {
            bail!("Sway refused the event subscription");
        }
        Ok(Events(self.0))
    }
}

pub struct Events(UnixStream);

impl Events {
    /// The next event that matters. An error means Sway has gone.
    pub fn next(&mut self) -> Result<Event> {
        loop {
            let (kind, body) = read_message(&mut self.0)?;
            if let Some(event) = classify(kind, &body) {
                return Ok(event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(json: &str) -> Layout {
        Layout::from_tree(&serde_json::from_str(json).unwrap())
    }

    const TREE: &str = r#"{"type":"root","nodes":[
      {"type":"output","name":"DP-1","current_workspace":"1","nodes":[
        {"type":"workspace","name":"1","nodes":[
          {"type":"con","focused":true,"rect":{"x":0,"y":20,"width":960,"height":1060}}]},
        {"type":"workspace","name":"2","nodes":[
          {"type":"con","fullscreen_mode":1}]}]},
      {"type":"output","name":"DP-2","current_workspace":"3","nodes":[
        {"type":"workspace","name":"3","fullscreen_mode":1,"nodes":[],"floating_nodes":[
          {"type":"floating_con","fullscreen_mode":FULL}]}]}]}"#;

    #[test]
    fn finds_focus_and_only_visible_fullscreen() {
        let l = layout(&TREE.replace("FULL", "1"));
        assert_eq!(l.focus, Some((480.0, 550.0)));
        assert_eq!(l.covered, ["DP-2"]);
        assert!(l.covers("DP-2") && !l.covers("DP-1"));
    }

    #[test]
    fn workspaces_are_not_fullscreen_windows() {
        // Sway reports fullscreen_mode 1 on ordinary workspaces.
        assert!(!layout(&TREE.replace("FULL", "0")).covers("DP-2"));
    }

    #[test]
    fn global_fullscreen_covers_everything() {
        let l = layout(&TREE.replace("FULL", "2"));
        assert!(l.covers("DP-1") && l.covers("DP-2"));
        assert!(l.covers_all(["DP-1", "DP-2"]) && l.covers_all([]));
    }

    #[test]
    fn every_output_can_be_covered_by_its_own_window() {
        // A laptop with one screen and a fullscreen window: nothing shows.
        let l = layout(&TREE.replace("FULL", "1"));
        assert!(l.covers_all(["DP-2"]));
        assert!(!l.covers_all(["DP-1", "DP-2"]), "DP-1 still shows");
        assert!(!l.covers_all([]), "no outputs are not covered outputs");
        assert!(!layout(&TREE.replace("FULL", "0")).covers_all(["DP-2"]));
    }

    #[test]
    fn positions_are_relative_to_the_output() {
        let r = Rect {
            x: 1920.0,
            y: 0.0,
            width: 1000.0,
            height: 500.0,
        };
        assert_eq!(r.relative((2420.0, 250.0)), (0.5, 0.5));
        assert!(r.relative((100.0, 250.0)).0 < 0.0);
    }

    #[test]
    fn messages_round_trip_and_reject_junk() {
        let mut wire = Vec::new();
        write_message(&mut wire, 4, b"{}").unwrap();
        assert_eq!(read_message(&mut wire.as_slice()).unwrap(), (4, b"{}".to_vec()));
        assert!(read_message(&mut &wire[..10]).is_err());
        wire[0] = b'x';
        assert!(read_message(&mut wire.as_slice()).is_err());
        let mut huge = MAGIC.to_vec();
        huge.extend_from_slice(&u32::MAX.to_ne_bytes());
        huge.extend_from_slice(&0u32.to_ne_bytes());
        assert!(read_message(&mut huge.as_slice()).is_err());
    }

    #[test]
    fn events_are_classified() {
        let c = |k, s: &str| classify(k, format!(r#"{{"change":"{s}"}}"#).as_bytes());
        assert_eq!(c(EVENT_WINDOW, "title"), None);
        assert_eq!(c(EVENT_WINDOW, "focus"), Some(Event::Layout));
        assert_eq!(c(EVENT_WORKSPACE, "reload"), Some(Event::Reload));
        assert_eq!(c(EVENT_OUTPUT, "unspecified"), Some(Event::Outputs));
        assert_eq!(c(EVENT_SHUTDOWN, "exit"), Some(Event::Shutdown));
    }
}
