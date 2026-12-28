// SPDX-License-Identifier: GPL-3.0-or-later
//! A mixer for the terminal: outputs, apps and microphones, each with its own
//! level. It drives `pactl`, so it works with PipeWire and PulseAudio alike.

use std::io::{BufRead, BufReader, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::{cursor, execute, queue, terminal};
use serde::Deserialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const STEP: i64 = 5;
const FINE: i64 = 1;
/// One action makes the sound server send several events.
const SETTLE: Duration = Duration::from_millis(40);
const RETRY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Output,
    App,
    Input,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Output, Self::App, Self::Input];

    fn heading(self) -> &'static str {
        match self {
            Self::Output => "OUTPUTS",
            Self::App => "APPS",
            Self::Input => "MICROPHONES",
        }
    }

    /// The name `pactl` uses in its commands.
    fn noun(self) -> &'static str {
        match self {
            Self::Output => "sink",
            Self::App => "sink-input",
            Self::Input => "source",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: Kind,
    index: u32,
    /// What `set-default-*` wants; empty for apps.
    device: String,
    label: String,
    percent: i64,
    muted: bool,
    default: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Raw {
    index: u32,
    name: Option<String>,
    description: Option<String>,
    mute: bool,
    volume: serde_json::Map<String, serde_json::Value>,
    properties: serde_json::Map<String, serde_json::Value>,
}

impl Raw {
    fn property(&self, key: &str) -> Option<String> {
        let text = clean(self.properties.get(key)?.as_str()?);
        (!text.is_empty() && text != "(null)").then_some(text)
    }

    /// The loudest channel, as a percentage.
    fn percent(&self) -> i64 {
        self.volume
            .values()
            .filter_map(|c| {
                c.get("value_percent")?
                    .as_str()?
                    .trim()
                    .strip_suffix('%')?
                    .parse()
                    .ok()
            })
            .max()
            .unwrap_or(0)
    }

    fn entry(self, kind: Kind, default: Option<&str>) -> Option<Entry> {
        let device = self.name.clone().unwrap_or_default();
        // Every output has a monitor source, which isn't a microphone.
        let monitor =
            device.ends_with(".monitor") || self.property("device.class").as_deref() == Some("monitor");
        if kind == Kind::Input && monitor {
            return None;
        }
        let label = match kind {
            Kind::App => {
                let app = self
                    .property("application.name")
                    .or_else(|| self.property("application.process.binary"))
                    .or_else(|| self.property("node.name"))
                    .unwrap_or_else(|| "Unknown app".into());
                match self.property("media.name") {
                    Some(media) if media != app => format!("{app}: {media}"),
                    _ => app,
                }
            }
            _ => self
                .description
                .as_deref()
                .map(clean)
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| clean(&device)),
        };
        Some(Entry {
            kind,
            index: self.index,
            percent: self.percent(),
            muted: self.mute,
            default: kind != Kind::App && default == Some(&device),
            device: if kind == Kind::App { String::new() } else { device },
            label,
        })
    }
}

/// Titles come from web pages and media files, so drop anything a terminal
/// could take for a command, or that would reorder the line.
fn clean(text: &str) -> String {
    let safe: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}')
        })
        .collect();
    safe.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn pactl() -> Command {
    let mut c = Command::new("pactl");
    // With a decimal comma, as in Spanish, pactl writes invalid JSON.
    if let Some(all) = std::env::var_os("LC_ALL").filter(|v| !v.is_empty()) {
        c.env("LC_CTYPE", all);
    }
    c.env_remove("LC_ALL").env("LC_NUMERIC", "C").stdin(Stdio::null());
    c
}

fn query(args: &[&str]) -> Result<String> {
    let out = pactl()
        .arg("--format=json")
        .args(args)
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                anyhow::anyhow!("pactl is not installed (package pulseaudio-utils or libpulse)")
            }
            _ => e.into(),
        })?;
    if !out.status.success() {
        bail!("no sound server is answering");
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse(info: &str, lists: [&str; 3]) -> Result<Vec<Entry>> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Info {
        default_sink_name: Option<String>,
        default_source_name: Option<String>,
    }
    let info: Info = serde_json::from_str(info).context("unexpected output from pactl")?;
    let mut all = Vec::new();
    for (kind, text) in Kind::ALL.into_iter().zip(lists) {
        let raw: Vec<Raw> = serde_json::from_str(text).context("unexpected output from pactl")?;
        let default = match kind {
            Kind::Output => info.default_sink_name.as_deref(),
            Kind::Input => info.default_source_name.as_deref(),
            Kind::App => None,
        };
        all.extend(raw.into_iter().filter_map(|r| r.entry(kind, default)));
    }
    Ok(all)
}

fn load() -> Result<Vec<Entry>> {
    parse(
        &query(&["info"])?,
        [
            &query(&["list", "sinks"])?,
            &query(&["list", "sink-inputs"])?,
            &query(&["list", "sources"])?,
        ],
    )
}

/// The change that moves `from` towards `to` without passing `max`. A level
/// already beyond `max` can only go down.
fn allowed(from: i64, to: i64, max: i64) -> i64 {
    to.clamp(0, max.max(from)) - from
}

/// Cut or pad to an exact number of terminal columns.
fn fit(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    let cut = text.width() > width;
    let room = if cut { width.saturating_sub(1) } else { width };
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > room {
            break;
        }
        out.push(c);
        used += w;
    }
    if cut && width > 0 {
        out.push('~');
        used += 1;
    }
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(used)));
    out
}

fn meter(percent: i64, width: usize) -> String {
    let full = (percent.clamp(0, 100) as usize * width + 50) / 100;
    "#".repeat(full) + &"-".repeat(width - full)
}

/// Column positions: marker, label, bar, level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Columns {
    label: usize,
    bar: usize,
}

const MARKER: usize = 3;
const LEVEL: usize = 6;

impl Columns {
    fn new(width: usize) -> Self {
        let room = width.saturating_sub(MARKER + LEVEL + 4);
        let label = (room / 2).clamp(room.min(8), 40);
        Self {
            label,
            bar: room - label,
        }
    }

    fn bar_start(self) -> usize {
        MARKER + self.label + 2
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Blank,
    Heading(Kind),
    Entry(usize),
    Nothing(Kind),
}

fn rows(entries: &[Entry]) -> Vec<Row> {
    let mut rows = Vec::new();
    for kind in Kind::ALL {
        if !rows.is_empty() {
            rows.push(Row::Blank);
        }
        rows.push(Row::Heading(kind));
        let before = rows.len();
        rows.extend(
            (0..entries.len())
                .filter(|i| entries[*i].kind == kind)
                .map(Row::Entry),
        );
        if rows.len() == before {
            rows.push(Row::Nothing(kind));
        }
    }
    rows
}

fn nothing(kind: Kind) -> &'static str {
    match kind {
        Kind::App => "nothing is playing",
        _ => "none",
    }
}

fn level(e: &Entry) -> String {
    if e.muted {
        "mute".into()
    } else {
        format!("{}%", e.percent)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Volume(i64),
    Mute,
    Default,
}

impl Action {
    fn command(self, e: &Entry, max: i64) -> Option<Vec<String>> {
        let (noun, index) = (e.kind.noun(), e.index.to_string());
        Some(match self {
            Self::Volume(to) => {
                let change = allowed(e.percent, to, max);
                if change == 0 {
                    return None;
                }
                // Relative, so the balance between channels survives.
                vec![format!("set-{noun}-volume"), index, format!("{change:+}%")]
            }
            Self::Mute => vec![format!("set-{noun}-mute"), index, "toggle".into()],
            Self::Default if e.kind == Kind::App || e.default => return None,
            Self::Default => vec![format!("set-default-{noun}"), e.device.clone()],
        })
    }
}

struct App {
    entries: Vec<Entry>,
    error: Option<String>,
    selected: usize,
    scroll: usize,
    size: (usize, usize),
    max: i64,
}

impl App {
    fn refresh(&mut self) {
        match load() {
            Ok(entries) => self.replace(entries),
            Err(e) => {
                self.entries.clear();
                self.error = Some(format!("{e:#}"));
            }
        }
    }

    /// Stay on the same app or device when others come and go.
    fn replace(&mut self, entries: Vec<Entry>) {
        let now = self.entries.get(self.selected).map(|e| (e.kind, e.index));
        self.entries = entries;
        self.error = None;
        self.selected = self
            .entries
            .iter()
            .position(|e| Some((e.kind, e.index)) == now)
            .unwrap_or_else(|| self.selected.min(self.entries.len().saturating_sub(1)));
    }

    fn act(&mut self, action: Action) {
        let Some(e) = self.entries.get(self.selected) else {
            return;
        };
        let Some(args) = action.command(e, self.max) else {
            return;
        };
        // The entry may have just gone; the refresh shows what is left.
        let _ = pactl()
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        self.refresh();
    }

    fn nudge(&mut self, by: i64) {
        if let Some(e) = self.entries.get(self.selected) {
            self.act(Action::Volume(e.percent + by));
        }
    }

    /// Returns false to quit.
    fn key(&mut self, key: KeyEvent) -> bool {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let step = if shift { FINE } else { STEP };
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return false,
            KeyCode::Esc | KeyCode::Char('q') => return false,
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.entries.len().saturating_sub(1));
            }
            KeyCode::Left => self.nudge(-step),
            KeyCode::Right => self.nudge(step),
            KeyCode::Char('h' | '-') => self.nudge(-STEP),
            KeyCode::Char('l' | '+' | '=') => self.nudge(STEP),
            KeyCode::Char('H') => self.nudge(-FINE),
            KeyCode::Char('L') => self.nudge(FINE),
            KeyCode::Char(c @ '0'..='9') => {
                let tens = i64::from(c as u8 - b'0');
                self.act(Action::Volume(if tens == 0 { 100 } else { tens * 10 }));
            }
            KeyCode::Char('m' | ' ') => self.act(Action::Mute),
            KeyCode::Char('d') | KeyCode::Enter => self.act(Action::Default),
            _ => {}
        }
        true
    }

    fn mouse(&mut self, mouse: MouseEvent) {
        let line = (mouse.row as usize).checked_sub(TOP).map(|r| r + self.scroll);
        let Some(Row::Entry(i)) = line
            .filter(|_| (mouse.row as usize) < TOP + self.body())
            .and_then(|l| rows(&self.entries).get(l).copied())
        else {
            return;
        };
        let columns = Columns::new(self.size.0);
        let (x, start) = (mouse.column as usize, columns.bar_start());
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {
                let dragging = matches!(mouse.kind, MouseEventKind::Drag(_));
                if dragging && i != self.selected {
                    return;
                }
                self.selected = i;
                if columns.bar > 0 && (start..start + columns.bar).contains(&x) {
                    let to = ((x - start + 1) * 100 / columns.bar) as i64;
                    self.act(Action::Volume(to));
                } else if x > start + columns.bar && !dragging {
                    self.act(Action::Mute);
                }
            }
            MouseEventKind::ScrollUp => {
                self.selected = i;
                self.nudge(STEP);
            }
            MouseEventKind::ScrollDown => {
                self.selected = i;
                self.nudge(-STEP);
            }
            _ => {}
        }
    }

    /// Lines available between the title and the key help.
    fn body(&self) -> usize {
        self.size.1.saturating_sub(TOP + 1)
    }

    fn keep_visible(&mut self, rows: &[Row]) {
        let at = rows
            .iter()
            .position(|r| *r == Row::Entry(self.selected))
            .unwrap_or(0);
        let body = self.body().max(1);
        // Show the heading with the first entry below it.
        let top = if at > 0 && matches!(rows[at - 1], Row::Heading(_)) {
            at - 1
        } else {
            at
        };
        self.scroll = self
            .scroll
            .min(top)
            .max((at + 1).saturating_sub(body))
            .min(rows.len().saturating_sub(body));
    }

    fn draw(&mut self, out: &mut impl Write) -> Result<()> {
        let width = self.size.0;
        let rows = rows(&self.entries);
        self.keep_visible(&rows);
        queue!(out, terminal::BeginSynchronizedUpdate, cursor::MoveTo(0, 0))?;
        queue!(
            out,
            SetAttribute(Attribute::Bold),
            Print(fit(" MIXER", width)),
            SetAttribute(Attribute::Reset)
        )?;
        for y in 1..TOP {
            queue!(
                out,
                cursor::MoveTo(0, y as u16),
                terminal::Clear(terminal::ClearType::UntilNewLine)
            )?;
        }
        for y in 0..self.body() {
            queue!(out, cursor::MoveTo(0, (TOP + y) as u16), ResetColor)?;
            match (&self.error, rows.get(y + self.scroll)) {
                (Some(e), _) if y == 0 => queue!(
                    out,
                    SetForegroundColor(Color::Red),
                    Print(fit(&format!(" {e}"), width))
                )?,
                (Some(_), _) | (None, None | Some(Row::Blank)) => queue!(out, Print(fit("", width)))?,
                (None, Some(Row::Heading(kind))) => {
                    queue!(
                        out,
                        SetForegroundColor(Color::Cyan),
                        Print(fit(&format!(" {}", kind.heading()), width))
                    )?;
                }
                (None, Some(Row::Nothing(kind))) => queue!(
                    out,
                    SetForegroundColor(Color::DarkGrey),
                    Print(fit(&format!("   {}", nothing(*kind)), width))
                )?,
                (None, Some(Row::Entry(i))) => self.draw_entry(out, *i)?,
            }
        }
        let help = " up/down select   left/right level   m mute   d default   q close";
        queue!(
            out,
            cursor::MoveTo(0, self.size.1.saturating_sub(1) as u16),
            SetForegroundColor(Color::DarkGrey),
            Print(fit(help, width)),
            ResetColor,
            terminal::EndSynchronizedUpdate
        )?;
        out.flush()?;
        Ok(())
    }

    fn draw_entry(&self, out: &mut impl Write, i: usize) -> Result<()> {
        let e = &self.entries[i];
        let columns = Columns::new(self.size.0);
        let chosen = i == self.selected;
        let marker = format!(
            "{}{} ",
            if chosen { '>' } else { ' ' },
            if e.default { '*' } else { ' ' }
        );
        if chosen {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        queue!(
            out,
            Print(marker),
            Print(fit(&e.label, columns.label)),
            SetAttribute(Attribute::Reset),
            Print(" [")
        )?;
        let colour = match (e.muted, e.percent) {
            (true, _) => Color::DarkGrey,
            (false, ..=100) => Color::Green,
            _ => Color::Red,
        };
        queue!(
            out,
            SetForegroundColor(colour),
            Print(meter(e.percent, columns.bar)),
            ResetColor
        )?;
        queue!(out, Print("]"), Print(format!("{:>LEVEL$} ", level(e))))?;
        Ok(())
    }
}

/// The title and the blank line under it.
const TOP: usize = 2;

enum Msg {
    Terminal(Event),
    TerminalGone,
    Changed,
    ServerGone,
}

/// Puts the terminal back however the mixer ends.
struct Screen;

impl Screen {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let screen = Self;
        execute!(
            std::io::stdout(),
            terminal::EnterAlternateScreen,
            EnableMouseCapture,
            cursor::Hide,
            terminal::SetTitle("Mixer")
        )?;
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            std::io::stdout(),
            cursor::Show,
            DisableMouseCapture,
            terminal::LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

struct Watcher(Child);

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Report changes made anywhere, including new and closed apps.
fn watch(tx: &Sender<Msg>) -> Result<Watcher> {
    let mut command = pactl();
    command
        .arg("subscribe")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Closing the window kills us before Watcher can clean up.
    let end_with_us = || {
        Ok(rustix::process::set_parent_process_death_signal(Some(
            rustix::process::Signal::TERM,
        ))?)
    };
    // SAFETY: it makes one system call and allocates nothing.
    unsafe { command.pre_exec(end_with_us) };
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().context("pactl has no stdout")?;
    let tx = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            // Our own queries show up as clients; reacting to them would loop.
            let line = String::from_utf8_lossy(&line);
            if !line.contains(" client ") && tx.send(Msg::Changed).is_err() {
                return;
            }
        }
        let _ = tx.send(Msg::ServerGone);
    });
    Ok(Watcher(child))
}

fn print_once() -> Result<()> {
    let entries = load()?;
    let mut out = std::io::stdout().lock();
    for row in rows(&entries) {
        match row {
            Row::Blank => writeln!(out)?,
            Row::Heading(kind) => writeln!(out, "{}", kind.heading())?,
            Row::Nothing(kind) => writeln!(out, "  {}", nothing(kind))?,
            Row::Entry(i) => {
                let e = &entries[i];
                writeln!(
                    out,
                    "{} {:>5}  {}",
                    if e.default { '*' } else { ' ' },
                    level(e),
                    e.label
                )?;
            }
        }
    }
    Ok(())
}

pub fn run(max: i64) -> Result<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return print_once();
    }
    let (columns, lines) = terminal::size()?;
    let mut app = App {
        entries: Vec::new(),
        error: None,
        selected: 0,
        scroll: 0,
        size: (columns.into(), lines.into()),
        max,
    };
    let (tx, rx) = mpsc::channel();
    let mut watcher = watch(&tx).ok();
    app.refresh();
    let _screen = Screen::enter()?;
    let send = tx.clone();
    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            if send.send(Msg::Terminal(event)).is_err() {
                return;
            }
        }
        let _ = send.send(Msg::TerminalGone);
    });
    let mut out = std::io::stdout();
    // Look again shortly: Sway may resize the window as it opens, before the
    // thread above is ready to be told.
    let mut due: Option<Instant> = Some(Instant::now() + Duration::from_millis(150));
    loop {
        let (columns, lines) = terminal::size()?;
        let size = (columns.into(), lines.into());
        if size != app.size {
            app.size = size;
            queue!(out, terminal::Clear(terminal::ClearType::All))?;
        }
        app.draw(&mut out)?;
        let msg = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(t) => rx.recv_timeout(t.saturating_duration_since(Instant::now())),
        };
        match msg {
            Ok(Msg::Terminal(Event::Key(key))) if key.kind != KeyEventKind::Release => {
                if !app.key(key) {
                    return Ok(());
                }
            }
            Ok(Msg::Terminal(Event::Mouse(mouse))) => app.mouse(mouse),
            Ok(Msg::Terminal(_)) => {}
            Ok(Msg::Changed) => {
                due.get_or_insert(Instant::now() + SETTLE);
            }
            Ok(Msg::ServerGone) => {
                watcher = None;
                app.refresh();
                due = Some(Instant::now() + RETRY);
            }
            Err(RecvTimeoutError::Timeout) => {
                if watcher.is_none() {
                    watcher = watch(&tx).ok();
                }
                app.refresh();
                due = watcher.is_none().then(|| Instant::now() + RETRY);
            }
            Ok(Msg::TerminalGone) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = r#"{"default_sink_name":"hdmi","default_source_name":"mic"}"#;
    const SINKS: &str = r#"[
      {"index":1,"name":"speakers","description":"Built-in Audio","mute":true,
       "volume":{"front-left":{"value":1,"value_percent":"40%","db":"-24 dB"},
                 "front-right":{"value":1,"value_percent":"65%","db":"-11 dB"}}},
      {"index":2,"name":"hdmi","description":"Dell","mute":false,
       "volume":{"mono":{"value_percent":"130%"}}}]"#;
    const APPS: &str = r#"[
      {"index":9,"mute":false,"volume":{"mono":{"value_percent":"50%"}},
       "properties":{"application.name":"Firefox","media.name":"A\u001b]0;pwned\u0007 \u202etitle\n here"}},
      {"index":10,"properties":{}}]"#;
    const SOURCES: &str = r#"[
      {"index":3,"name":"speakers.monitor","description":"Monitor of Built-in Audio"},
      {"index":4,"name":"mic","description":"Webcam","volume":{"mono":{"value_percent":"20%"}}}]"#;

    fn entries() -> Vec<Entry> {
        parse(INFO, [SINKS, APPS, SOURCES]).unwrap()
    }

    fn app(size: (usize, usize)) -> App {
        App {
            entries: entries(),
            error: None,
            selected: 0,
            scroll: 0,
            size,
            max: 100,
        }
    }

    #[test]
    fn reads_pactl() {
        let e = entries();
        assert_eq!(e.len(), 5, "the monitor source is left out");
        assert_eq!((e[0].percent, e[0].muted, e[0].default), (65, true, false));
        assert_eq!((e[1].percent, e[1].default), (130, true));
        assert_eq!((e[4].label.as_str(), e[4].default), ("Webcam", true));
        assert_eq!(e[3].label, "Unknown app");
        assert!(parse("{}", ["[]", "[]", "[]"]).unwrap().is_empty());
        assert!(parse("", ["[]", "[]", "[]"]).is_err());
    }

    #[test]
    fn titles_cannot_control_the_terminal() {
        assert_eq!(entries()[2].label, "Firefox: A]0;pwned title here");
        let mut out = Vec::new();
        app((80, 24)).draw(&mut out).unwrap();
        assert!(!String::from_utf8(out).unwrap().contains("\u{1b}]"));
    }

    #[test]
    fn levels_stay_within_the_limit() {
        assert_eq!(allowed(98, 103, 100), 2);
        assert_eq!(allowed(3, -2, 100), -3);
        assert_eq!(allowed(130, 135, 100), 0, "no louder than it already is");
        assert_eq!(allowed(130, 125, 100), -5);
        assert_eq!(allowed(98, 103, 150), 5);
    }

    #[test]
    fn actions_become_pactl_commands() {
        let e = entries();
        let cmd = |a: Action, i: usize| a.command(&e[i], 100).map(|c| c.join(" "));
        assert_eq!(cmd(Action::Volume(70), 0).unwrap(), "set-sink-volume 1 +5%");
        assert_eq!(cmd(Action::Volume(45), 2).unwrap(), "set-sink-input-volume 9 -5%");
        assert_eq!(cmd(Action::Volume(50), 2), None);
        assert_eq!(cmd(Action::Mute, 4).unwrap(), "set-source-mute 4 toggle");
        assert_eq!(cmd(Action::Default, 0).unwrap(), "set-default-sink speakers");
        assert_eq!(cmd(Action::Default, 1), None, "already the default");
        assert_eq!(cmd(Action::Default, 2), None, "apps have no default");
    }

    #[test]
    fn text_fits_its_column() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abc~");
        assert_eq!(fit("日本語", 4).width(), 4);
        assert_eq!(fit("abc", 0), "");
        assert_eq!(meter(50, 10), "#####-----");
        assert_eq!(meter(150, 4), "####");
    }

    #[test]
    fn every_line_is_exactly_as_wide_as_the_terminal() {
        for width in 16..160 {
            let c = Columns::new(width);
            assert_eq!(MARKER + c.label + 2 + c.bar + 1 + LEVEL + 1, width);
        }
    }

    #[test]
    fn draws_at_any_size() {
        for w in 0..60 {
            for h in 0..20 {
                let mut a = app((w, h));
                a.selected = 4;
                a.draw(&mut Vec::new()).unwrap();
            }
        }
    }

    #[test]
    fn selection_follows_its_entry() {
        let mut a = app((80, 24));
        a.selected = 2;
        let mut fewer = entries();
        fewer.remove(0);
        a.replace(fewer);
        assert_eq!(a.entries[a.selected].label, "Firefox: A]0;pwned title here");
        a.replace(Vec::new());
        assert_eq!(a.selected, 0);
    }

    #[test]
    fn scrolls_to_the_selection() {
        let mut a = app((80, TOP + 1 + 3));
        let all = rows(&a.entries);
        for i in 0..5 {
            a.selected = i;
            a.keep_visible(&all);
            let shown = &all[a.scroll..(a.scroll + 3).min(all.len())];
            assert!(shown.contains(&Row::Entry(i)));
        }
    }
}
