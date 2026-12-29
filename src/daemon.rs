// SPDX-License-Identifier: GPL-3.0-or-later
//! The supervisor: watches Sway, the power supply and the CLI, and keeps one
//! renderer process per monitor in the state they call for.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};

use crate::config::{Config, Layer, OnBattery, RANDOM, check_scene};
use crate::control::{self, Reply, Request};
use crate::power;
use crate::scene;
use crate::span::{self, OutputGeom};
use crate::sway::{Event, Ipc, Layout, Output};

/// Sway sends several events for one action; look once they settle.
const SETTLE: Duration = Duration::from_millis(30);
/// After a reload swaybg restarts, and may land on top of us.
const RELOAD_SETTLE: Duration = Duration::from_millis(700);
const MAX_CRASHES: u32 = 3;
const HEALTHY_AFTER: Duration = Duration::from_secs(10);

enum Msg {
    Sway(Event),
    SwayGone,
    Power(bool),
    Control(Request, Sender<Reply>),
    RendererReady(u64),
    RendererGone(u64),
}

/// What a monitor should be showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Show {
    Moving,
    Still,
    Nothing,
}

fn wanted(config: &Config, on_battery: bool, paused: bool, covered: bool) -> Show {
    match (on_battery, config.on_battery) {
        (true, OnBattery::Hide) => Show::Nothing,
        (true, OnBattery::Freeze) => Show::Still,
        _ if paused || (covered && config.pause_when_fullscreen) => Show::Still,
        _ => Show::Moving,
    }
}

fn step(current: &str, by: isize) -> &'static str {
    let all = scene::names();
    let at = all.iter().position(|n| *n == current).unwrap_or(0) as isize;
    all[(at + by).rem_euclid(all.len() as isize) as usize]
}

fn resolve(name: &str, salt: usize) -> String {
    if name != RANDOM {
        return name.to_owned();
    }
    let all = scene::names();
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() as usize / 1000);
    all[(seed + salt * 17) % all.len()].to_owned()
}

struct Renderer {
    id: u64,
    child: Child,
    stdin: ChildStdin,
    started: Instant,
    moving: bool,
}

impl Renderer {
    fn tell(&mut self, line: std::fmt::Arguments) {
        // A renderer that has died is dealt with when its RendererGone arrives.
        let _ = self.stdin.write_fmt(format_args!("{line}\n"));
    }

    fn set_moving(&mut self, moving: bool) {
        if self.moving != moving {
            self.moving = moving;
            self.tell(format_args!("{}", if moving { "run" } else { "freeze" }));
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Monitor {
    output: Output,
    scene: String,
    /// Chosen from the CLI, so a config reload doesn't undo it.
    chosen: bool,
    renderer: Option<Renderer>,
    /// The renderer being replaced, kept until the new one has drawn.
    outgoing: Option<Renderer>,
    crashes: u32,
    /// The render scale the live renderer was started with; a change restarts it.
    scale: f32,
}

/// The one renderer that draws a single scene across every monitor.
struct Span {
    scene: String,
    /// Chosen from the CLI, so a config reload doesn't undo it.
    chosen: bool,
    renderer: Option<Renderer>,
    crashes: u32,
    /// The output geometry the live renderer was built for; a change rebuilds it.
    outputs: Vec<OutputGeom>,
    /// The render scale the live renderer was built for; a change rebuilds it.
    scale: f32,
}

struct Daemon {
    config: Config,
    config_path: Option<PathBuf>,
    layer: Layer,
    sway: Ipc,
    monitors: BTreeMap<String, Monitor>,
    /// Set when the configuration asks for span mode, instead of `monitors`.
    span: Option<Span>,
    layout: Layout,
    on_battery: bool,
    paused: bool,
    next_id: u64,
    tx: Sender<Msg>,
}

pub fn run(config_path: Option<PathBuf>, sway_socket: &Path) -> Result<()> {
    let config = Config::load(config_path.as_deref())?;
    let socket = control::socket_path(sway_socket)?;
    let listener = control::listen(&socket)?;
    let mut sway = Ipc::connect(sway_socket)?;
    let layer = effective_layer(config.layer, sway.version()?);
    let mut events = Ipc::connect(sway_socket)?.subscribe()?;

    let (tx, rx) = mpsc::channel();
    let send = tx.clone();
    std::thread::spawn(move || {
        while let Ok(event) = events.next() {
            if send.send(Msg::Sway(event)).is_err() {
                return;
            }
        }
        let _ = send.send(Msg::SwayGone);
    });

    let power = power::Monitor::from_env();
    let on_battery = power.on_battery();
    let send = tx.clone();
    std::thread::spawn(move || {
        let mut last = on_battery;
        loop {
            power.wait();
            let now = power.on_battery();
            if now != last {
                last = now;
                if send.send(Msg::Power(now)).is_err() {
                    return;
                }
            }
        }
    });

    let send = tx.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = serve(stream, &send);
        }
    });

    let span = config.span.then(|| Span {
        scene: resolve(&config.scene, 0),
        chosen: false,
        renderer: None,
        crashes: 0,
        outputs: Vec::new(),
        scale: 1.0,
    });
    let mut daemon = Daemon {
        layout: sway.layout()?,
        config,
        config_path,
        layer,
        sway,
        monitors: BTreeMap::new(),
        span,
        on_battery,
        paused: false,
        next_id: 0,
        tx,
    };
    daemon.sync_outputs()?;
    let result = daemon.main_loop(&rx);
    let _ = std::fs::remove_file(&socket);
    result
}

fn serve(mut stream: std::os::unix::net::UnixStream, tx: &Sender<Msg>) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let request = control::read_line(&stream)?;
    let (reply_tx, reply_rx) = mpsc::channel();
    tx.send(Msg::Control(request, reply_tx))?;
    let reply = reply_rx.recv_timeout(Duration::from_secs(4))?;
    control::write_line(&mut stream, &reply)
}

/// Before 1.10, Sway drew the newest surface of a layer underneath the others.
/// There, "background" would hide behind swaybg, while "bottom" sits above it
/// and still below the bars. Newer versions draw the newest on top, so there
/// "bottom" would cover the bars and "background" is right.
fn effective_layer(configured: Layer, version: (u32, u32)) -> Layer {
    match configured {
        Layer::Auto if version < (1, 10) => Layer::Bottom,
        Layer::Auto => Layer::Background,
        chosen => chosen,
    }
}

impl Daemon {
    fn main_loop(&mut self, rx: &Receiver<Msg>) -> Result<()> {
        let mut layout_due: Option<Instant> = None;
        let mut reload_due: Option<Instant> = None;
        loop {
            let due = [layout_due, reload_due].into_iter().flatten().min();
            let msg = match due {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
            };
            match msg {
                Ok(Msg::Sway(Event::Layout)) => {
                    layout_due.get_or_insert(Instant::now() + SETTLE);
                }
                Ok(Msg::Sway(Event::Outputs)) => {
                    self.sync_outputs()?;
                    layout_due.get_or_insert(Instant::now() + SETTLE);
                }
                Ok(Msg::Sway(Event::Reload)) => reload_due = Some(Instant::now() + RELOAD_SETTLE),
                Ok(Msg::Sway(Event::Shutdown) | Msg::SwayGone) => return Ok(()),
                Ok(Msg::Power(on_battery)) => {
                    self.on_battery = on_battery;
                    self.apply();
                }
                Ok(Msg::Control(Request::Quit, reply)) => {
                    let _ = reply.send(Reply {
                        ok: true,
                        text: "stopping".into(),
                    });
                    // Let the CLI hear that before the process goes.
                    std::thread::sleep(Duration::from_millis(50));
                    return Ok(());
                }
                Ok(Msg::Control(request, reply)) => {
                    let _ = reply.send(match self.handle(request) {
                        Ok(text) => Reply { ok: true, text },
                        Err(e) => Reply {
                            ok: false,
                            text: format!("{e:#}"),
                        },
                    });
                }
                Ok(Msg::RendererReady(id)) => {
                    for m in self.monitors.values_mut() {
                        if m.renderer.as_ref().is_some_and(|r| r.id == id) {
                            m.outgoing = None;
                        }
                    }
                }
                Ok(Msg::RendererGone(id)) => self.renderer_gone(id),
                Err(RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    if reload_due.is_some_and(|t| t <= now) {
                        reload_due = None;
                        if let Err(e) = self.reload() {
                            eprintln!("glyphbg: keeping the old configuration: {e:#}");
                            self.restart_all();
                        }
                    }
                    if layout_due.is_some_and(|t| t <= now) {
                        layout_due = None;
                        self.layout = self.sway.layout()?;
                        self.apply();
                        self.aim_all();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }

    fn sync_outputs(&mut self) -> Result<()> {
        let outputs = self.sway.outputs()?;
        if self.span.is_some() {
            let geoms = span::geoms(&outputs);
            let span = self.span.as_mut().unwrap();
            // Any change to the union or an output's placement rebuilds the
            // canvas and every viewport, so restart the one renderer.
            if geoms != span.outputs {
                span.outputs = geoms;
                span.renderer = None;
            }
            self.apply();
            self.aim_span();
            return Ok(());
        }
        self.monitors
            .retain(|name, _| outputs.iter().any(|o| &o.name == name));
        for (i, output) in outputs.into_iter().enumerate() {
            match self.monitors.get_mut(&output.name) {
                Some(m) => m.output = output,
                None => {
                    let configured = self.config.scene_for(&output.name, &output.identity());
                    let scene = resolve(configured, i);
                    self.monitors.insert(
                        output.name.clone(),
                        Monitor {
                            output,
                            scene,
                            chosen: false,
                            renderer: None,
                            outgoing: None,
                            crashes: 0,
                            scale: 1.0,
                        },
                    );
                }
            }
        }
        self.apply();
        self.aim_all();
        Ok(())
    }

    /// In span mode fullscreen only counts when it hides every output: a window
    /// that is fullscreen on one of several leaves the scene moving on the rest.
    fn span_covered(&self) -> bool {
        self.span.as_ref().is_some_and(|span| {
            self.layout
                .covers_all(span.outputs.iter().map(|o| o.name.as_str()))
        })
    }

    /// Bring every monitor to the state it should be in.
    fn apply(&mut self) {
        if self.span.is_some() {
            let covered = self.span_covered();
            let show = wanted(&self.config, self.on_battery, self.paused, covered);
            let moving = show == Show::Moving;
            let scale = self.render_scale();
            let span = self.span.as_mut().unwrap();
            let cur = span.scale;
            let mut spawn = false;
            match show {
                Show::Nothing => span.renderer = None,
                _ => match span.renderer.as_mut() {
                    // A render-scale change (e.g. going on battery) rebuilds the canvas.
                    Some(_) if cur != scale => {
                        span.renderer = None;
                        spawn = span.crashes < MAX_CRASHES;
                    }
                    Some(r) => r.set_moving(moving),
                    None => spawn = span.crashes < MAX_CRASHES,
                },
            }
            if spawn {
                self.start_span(moving);
            }
            return;
        }
        let names: Vec<String> = self.monitors.keys().cloned().collect();
        let scale = self.render_scale();
        for name in names {
            let covered = self.layout.covers(&name);
            let show = wanted(&self.config, self.on_battery, self.paused, covered);
            let Some(m) = self.monitors.get_mut(&name) else {
                continue;
            };
            // A frozen picture stays as it is: it is not worth a new renderer.
            let rescale = m.scale != scale && show == Show::Moving;
            match (show, &mut m.renderer) {
                (Show::Nothing, _) => {
                    m.renderer = None;
                    m.outgoing = None;
                }
                // A render-scale change (going on battery, say) needs new buffers.
                (_, Some(_)) if rescale && m.crashes < MAX_CRASHES => self.start(&name, show == Show::Moving),
                (_, Some(r)) => r.set_moving(show == Show::Moving),
                (_, None) if m.crashes < MAX_CRASHES => self.start(&name, show == Show::Moving),
                _ => {}
            }
        }
    }

    fn start(&mut self, name: &str, moving: bool) {
        self.next_id += 1;
        let id = self.next_id;
        let scale = self.render_scale();
        let Some(m) = self.monitors.get_mut(name) else {
            return;
        };
        let how = Start { moving, scale, id };
        match spawn(&self.config, self.layer, name, &m.scene, how, &self.tx) {
            Ok(renderer) => {
                // If the last swap never finished, its old renderer goes now.
                m.outgoing = m.renderer.replace(renderer);
                m.scale = scale;
                self.aim(name);
            }
            Err(e) => {
                eprintln!("glyphbg: {name}: {e:#}");
                m.crashes = MAX_CRASHES;
            }
        }
    }

    /// The render scale for the current power state.
    fn render_scale(&self) -> f32 {
        self.config.render_scale_for(self.on_battery)
    }

    fn start_span(&mut self, moving: bool) {
        self.next_id += 1;
        let id = self.next_id;
        let scale = self.render_scale();
        let scene = self.span.as_ref().unwrap().scene.clone();
        let how = Start { moving, scale, id };
        match spawn_span(&self.config, self.layer, &scene, how, &self.tx) {
            Ok(renderer) => {
                let span = self.span.as_mut().unwrap();
                span.renderer = Some(renderer);
                span.scale = scale;
                self.aim_span();
            }
            Err(e) => {
                eprintln!("glyphbg: span: {e:#}");
                self.span.as_mut().unwrap().crashes = MAX_CRASHES;
            }
        }
    }

    fn restart(&mut self, name: &str) {
        let covered = self.layout.covers(name);
        let show = wanted(&self.config, self.on_battery, self.paused, covered);
        if show != Show::Nothing {
            self.start(name, show == Show::Moving);
        }
    }

    fn restart_span(&mut self) {
        if let Some(span) = self.span.as_mut() {
            span.renderer = None;
        }
        let covered = self.span_covered();
        let show = wanted(&self.config, self.on_battery, self.paused, covered);
        if show != Show::Nothing {
            self.start_span(show == Show::Moving);
        }
    }

    fn restart_all(&mut self) {
        let names: Vec<String> = self.monitors.keys().cloned().collect();
        for name in names {
            self.restart(&name);
        }
    }

    fn renderer_gone(&mut self, id: u64) {
        if self.span.is_some() {
            let span = self.span.as_mut().unwrap();
            if span.renderer.as_ref().is_some_and(|r| r.id == id) {
                let healthy = span
                    .renderer
                    .as_ref()
                    .is_some_and(|r| r.started.elapsed() > HEALTHY_AFTER);
                span.renderer = None;
                span.crashes = if healthy { 1 } else { span.crashes + 1 };
                if span.crashes >= MAX_CRASHES {
                    eprintln!(
                        "glyphbg: span scene {:?} keeps failing, giving up on it",
                        span.scene
                    );
                }
            }
            // An unplugged monitor also ends the renderer, so take stock.
            if self.sync_outputs().is_err() {
                let _ = self.tx.send(Msg::SwayGone);
            }
            return;
        }
        let Some(m) = self
            .monitors
            .values_mut()
            .find(|m| m.renderer.as_ref().is_some_and(|r| r.id == id))
        else {
            return;
        };
        let healthy = m
            .renderer
            .as_ref()
            .is_some_and(|r| r.started.elapsed() > HEALTHY_AFTER);
        m.renderer = None;
        m.crashes = if healthy { 1 } else { m.crashes + 1 };
        let name = &m.output.name;
        if m.crashes >= MAX_CRASHES {
            eprintln!(
                "glyphbg: {name}: scene {:?} keeps failing, giving up on it",
                m.scene
            );
        }
        // An unplugged monitor also ends its renderer, so check what is left.
        if self.sync_outputs().is_err() {
            let _ = self.tx.send(Msg::SwayGone);
        }
    }

    fn aim_all(&mut self) {
        if self.span.is_some() {
            self.aim_span();
            return;
        }
        let names: Vec<String> = self.monitors.keys().cloned().collect();
        for name in names {
            self.aim(&name);
        }
    }

    fn aim(&mut self, name: &str) {
        if !self.config.follow_focus {
            return;
        }
        if let (Some(focus), Some(m)) = (self.layout.focus, self.monitors.get_mut(name)) {
            let (x, y) = m.output.rect.relative(focus);
            if let Some(r) = &mut m.renderer {
                r.tell(format_args!("aim {x:.4} {y:.4}"));
            }
        }
    }

    /// Point the span renderer at the focused window, in union coordinates.
    fn aim_span(&mut self) {
        if !self.config.follow_focus {
            return;
        }
        let Some(focus) = self.layout.focus else {
            return;
        };
        let Some(span) = self.span.as_mut() else {
            return;
        };
        if let Some((x, y)) = span::aim(&span.outputs, focus)
            && let Some(r) = &mut span.renderer
        {
            r.tell(format_args!("aim {x:.4} {y:.4}"));
        }
    }

    fn reload(&mut self) -> Result<()> {
        let config = Config::load(self.config_path.as_deref())?;
        self.layer = effective_layer(config.layer, self.sway.version()?);
        let flip = config.span != self.span.is_some();
        self.config = config;
        if flip {
            // Switching modes: drop everything and rebuild from scratch.
            self.monitors.clear();
            self.span = self.config.span.then(|| Span {
                scene: resolve(&self.config.scene, 0),
                chosen: false,
                renderer: None,
                crashes: 0,
                outputs: Vec::new(),
                scale: 1.0,
            });
            return self.sync_outputs();
        }
        if self.span.is_some() {
            {
                let scene = if self.config.scene == RANDOM {
                    None
                } else {
                    Some(resolve(&self.config.scene, 0))
                };
                let span = self.span.as_mut().unwrap();
                span.crashes = 0;
                if let (false, Some(s)) = (span.chosen, scene) {
                    span.scene = s;
                }
            }
            self.apply();
            self.restart_span();
            return Ok(());
        }
        for (i, m) in self.monitors.values_mut().enumerate() {
            m.crashes = 0;
            let configured = self.config.scene_for(&m.output.name, &m.output.identity());
            if !m.chosen && configured != RANDOM {
                m.scene = resolve(configured, i);
            }
        }
        self.apply();
        self.restart_all();
        Ok(())
    }

    fn change(&mut self, output: Option<&str>, pick: impl Fn(&str, usize) -> String) -> Result<String> {
        if self.span.is_some() {
            let mut report = {
                let span = self.span.as_mut().unwrap();
                span.scene = pick(&span.scene, 0);
                span.chosen = true;
                span.crashes = 0;
                format!("span: {}", span.scene)
            };
            if output.is_some() {
                report.push_str(" (--output is ignored in span mode)");
            }
            self.restart_span();
            return Ok(report);
        }
        let names: Vec<String> = match output {
            Some(o) if self.monitors.contains_key(o) => vec![o.to_owned()],
            Some(o) => bail!("no active output called {o:?}"),
            None => self.monitors.keys().cloned().collect(),
        };
        let mut report = Vec::new();
        for (i, name) in names.iter().enumerate() {
            if let Some(m) = self.monitors.get_mut(name) {
                m.scene = pick(&m.scene, i);
                m.chosen = true;
                m.crashes = 0;
                report.push(format!("{name}: {}", m.scene));
            }
            self.restart(name);
        }
        Ok(report.join("\n"))
    }

    fn handle(&mut self, request: Request) -> Result<String> {
        match request {
            Request::Set { scene, output } => {
                check_scene(&scene)?;
                self.change(output.as_deref(), |_, i| resolve(&scene, i))
            }
            Request::Next { output } => self.change(output.as_deref(), |s, _| step(s, 1).to_owned()),
            Request::Prev { output } => self.change(output.as_deref(), |s, _| step(s, -1).to_owned()),
            Request::Pause => Ok(self.pause(true)),
            Request::Resume => Ok(self.pause(false)),
            Request::Toggle => Ok(self.pause(!self.paused)),
            Request::Reload => self.reload().map(|()| "reloaded".into()),
            Request::Status => Ok(self.status()),
            Request::Quit => bail!("handled by the main loop"),
        }
    }

    fn pause(&mut self, paused: bool) -> String {
        self.paused = paused;
        self.apply();
        match (paused, self.on_battery, self.config.on_battery) {
            (true, ..) => "paused",
            (false, false, _) | (false, true, OnBattery::Run) => "running",
            _ => "running again once the charger is connected",
        }
        .into()
    }

    fn status(&self) -> String {
        let mut lines = vec![format!(
            "power: {}{}",
            if self.on_battery { "battery" } else { "mains" },
            if self.paused { " (paused)" } else { "" }
        )];
        if let Some(span) = &self.span {
            let state = match &span.renderer {
                Some(r) if r.moving => "moving",
                Some(_) => "still",
                None if span.crashes >= MAX_CRASHES => "failed",
                None => "hidden",
            };
            lines.push(format!("span: {} ({state})", span.scene));
            return lines.join("\n");
        }
        for (name, m) in &self.monitors {
            let state = match &m.renderer {
                Some(r) if r.moving => "moving",
                Some(_) => "still",
                None if m.crashes >= MAX_CRASHES => "failed",
                None => "hidden",
            };
            lines.push(format!("{name}: {} ({state})", m.scene));
        }
        lines.join("\n")
    }
}

fn layer_name(layer: Layer) -> String {
    use clap::ValueEnum;
    layer
        .to_possible_value()
        .map(|v| v.get_name().to_owned())
        .unwrap_or_default()
}

fn detail_name(detail: crate::config::Detail) -> String {
    use clap::ValueEnum;
    detail
        .to_possible_value()
        .map(|v| v.get_name().to_owned())
        .unwrap_or_default()
}

fn spawn(
    config: &Config,
    layer: Layer,
    output: &str,
    scene: &str,
    Start { moving, scale, id }: Start,
    tx: &Sender<Msg>,
) -> Result<Renderer> {
    let mut command = this_program();
    command
        .arg("render")
        .args(["--scale", &format!("{scale}")])
        .args(["--output", output, "--scene", scene])
        .args(["--detail", &detail_name(config.detail)])
        .args(["--layer", &layer_name(layer)]);
    if !moving {
        command.arg("--frozen");
    }
    if config.follow_pointer {
        command.arg("--pointer");
    }
    command.args(["--idle-fps", &config.idle_fps.to_string()]);
    if let Some(palette) = config.palette_for(scene) {
        command.args(["--palette", &palette.to_arg()]);
    }
    spawn_renderer(command, moving, id, tx)
}

/// How a renderer is to be started.
struct Start {
    moving: bool,
    /// Render resolution as a fraction of the monitor's own pixels.
    scale: f32,
    id: u64,
}

/// This same program, to run again as a renderer.
///
/// Through /proc, not by its path: once an upgrade has replaced the file, the
/// path names another build, or nothing at all (`current_exe()` then ends in
/// " (deleted)"), and no renderer could be started until the wallpaper itself
/// was. The link still leads to the program that is running.
fn this_program() -> Command {
    let mut command = Command::new("/proc/self/exe");
    // Under its usual name in `ps`.
    command.arg0(std::env::args_os().next().unwrap_or_else(|| "glyphbg".into()));
    command
}

fn spawn_span(
    config: &Config,
    layer: Layer,
    scene: &str,
    Start { moving, scale, id }: Start,
    tx: &Sender<Msg>,
) -> Result<Renderer> {
    let mut command = this_program();
    command
        .arg("span")
        .args(["--scene", scene])
        .args(["--layer", &layer_name(layer)])
        .args(["--scale", &format!("{scale}")])
        .args(["--detail", &detail_name(config.detail)]);
    if !moving {
        command.arg("--frozen");
    }
    if config.follow_pointer {
        command.arg("--pointer");
    }
    command.args(["--idle-fps", &config.idle_fps.to_string()]);
    if let Some(palette) = config.palette_for(scene) {
        command.args(["--palette", &palette.to_arg()]);
    }
    spawn_renderer(command, moving, id, tx)
}

fn spawn_renderer(mut command: Command, moving: bool, id: u64, tx: &Sender<Msg>) -> Result<Renderer> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting a renderer")?;
    let stdin = child.stdin.take().context("renderer has no stdin")?;
    let stdout = child.stdout.take().context("renderer has no stdout")?;
    let tx = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line == "ready" {
                let _ = tx.send(Msg::RendererReady(id));
            }
        }
        let _ = tx.send(Msg::RendererGone(id));
    });
    Ok(Renderer {
        id,
        child,
        stdin,
        started: Instant::now(),
        moving,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_policy() {
        let with = |on_battery| Config {
            on_battery,
            ..Config::default()
        };
        assert_eq!(wanted(&with(OnBattery::Freeze), true, false, false), Show::Still);
        assert_eq!(wanted(&with(OnBattery::Hide), true, false, false), Show::Nothing);
        assert_eq!(wanted(&with(OnBattery::Run), true, false, false), Show::Moving);
        for policy in [OnBattery::Freeze, OnBattery::Hide, OnBattery::Run] {
            assert_eq!(wanted(&with(policy), false, false, false), Show::Moving);
        }
    }

    #[test]
    fn pausing_and_fullscreen() {
        let mut c = Config::default();
        assert_eq!(wanted(&c, false, true, false), Show::Still);
        assert_eq!(wanted(&c, false, false, true), Show::Still);
        c.pause_when_fullscreen = false;
        assert_eq!(wanted(&c, false, false, true), Show::Moving);
    }

    #[test]
    fn span_freezes_only_when_every_output_is_covered() {
        // Span mode feeds `Layout::covers_all` as the `covered` flag: a window
        // fullscreen on one output among several must not freeze the scene.
        let c = Config::default();
        assert_eq!(wanted(&c, false, false, false), Show::Moving);
        assert_eq!(wanted(&c, false, false, true), Show::Still);
    }

    #[test]
    fn stepping_wraps() {
        let all = scene::names();
        let (first, last) = (all[0], all[all.len() - 1]);
        assert_eq!(step(last, 1), first);
        assert_eq!(step(first, -1), last);
    }

    #[test]
    fn random_resolves_to_a_real_scene() {
        for salt in 0..100 {
            assert!(scene::names().contains(&resolve(RANDOM, salt).as_str()));
        }
        assert_eq!(resolve("koi", 3), "koi");
    }

    #[test]
    fn layer_depends_on_the_sway_version() {
        assert_eq!(effective_layer(Layer::Auto, (1, 9)), Layer::Bottom);
        assert_eq!(effective_layer(Layer::Auto, (1, 10)), Layer::Background);
        assert_eq!(effective_layer(Layer::Auto, (2, 0)), Layer::Background);
        assert_eq!(effective_layer(Layer::Bottom, (1, 11)), Layer::Bottom);
    }
}
