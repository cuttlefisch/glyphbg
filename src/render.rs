// SPDX-License-Identifier: GPL-3.0-or-later
//! One renderer process: one scene on one monitor.
//!
//! It takes orders as lines on stdin ("aim X Y", "run", "freeze") and exits when
//! stdin closes, so it can't outlive the supervisor. It prints "ready" once the
//! first frame is on its way. A scene at rest sleeps until something changes.

use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use rustix::time::{ClockId, clock_gettime};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1, wp_fractional_scale_v1,
};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::{Config, Detail, Layer, OnBattery};
use crate::palette::Palette;
use crate::scene::{Scene, Slot};

pub struct Options {
    /// The monitor to draw on; without a name, the first one the compositor
    /// announces. A locker that runs one program a monitor announces just one.
    pub output: Option<String>,
    pub scene: String,
    pub detail: Detail,
    pub layer: Layer,
    pub frozen: bool,
    pub pointer: bool,
    /// The time between frames once the aim has been still for a while.
    pub idle: Option<Duration>,
    /// Draw in these colours instead of the scene's own.
    pub palette: Option<Palette>,
    /// Render resolution as a fraction of the monitor's own pixels (0.1..=1.0).
    pub scale: f32,
    /// Draw as a screensaver: by itself, with nobody sending orders.
    pub saver: Option<Saver>,
}

/// What a screensaver does for itself. Behind a screen locker there is no
/// supervisor to say where to look or when the power changes, and no mouse, so
/// the aim drifts on its own and the power source is looked at now and then.
#[derive(Clone, Debug, PartialEq)]
pub struct Saver {
    /// Hold the picture still while on battery.
    pub rest_on_battery: bool,
    /// Where the power supplies are read from.
    pub power: PathBuf,
    /// The time between looks at them.
    pub check: Duration,
}

/// How often a screensaver looks at the power source. Nothing wakes it for a
/// change, and a few seconds late costs nothing either way.
pub const POWER_CHECK: Duration = Duration::from_secs(5);

impl Saver {
    fn rests(&self) -> bool {
        self.rest_on_battery && crate::power::on_battery(&self.power)
    }
}

impl Options {
    /// A screensaver of `scene`, or of the configured scene, with the
    /// configuration's palette, detail and render scale. It holds still on
    /// battery unless the configuration says to carry on there: a lock screen
    /// has nothing else to show, so `hide` holds still too.
    pub fn screensaver(config: &Config, scene: Option<String>, power: PathBuf, check: Duration) -> Self {
        let scene = scene.unwrap_or_else(|| config.scene.clone());
        let on_battery = crate::power::on_battery(&power);
        Self {
            output: None,
            palette: config.palette_for(&scene),
            scene,
            detail: config.detail,
            layer: Layer::Background,
            frozen: false,
            pointer: false,
            idle: idle_gap(config.idle_fps),
            scale: config.render_scale_for(on_battery),
            saver: Some(Saver {
                rest_on_battery: config.on_battery != OnBattery::Run,
                power,
                check,
            }),
        }
    }
}

/// Where a screensaver's aim is after this long: a slow curve that keeps clear
/// of the edges and takes a quarter of an hour to come round to where it began.
/// Most scenes stop once they have caught up with what they watch; this gives
/// them something that never stops. Across and down are a quarter turn out of
/// step, so the aim never turns back in both at the same moment, which is the
/// only time it would stand still.
pub fn drift(elapsed: Duration) -> (f32, f32) {
    let angle = |period: f32| elapsed.as_secs_f32() / period * std::f32::consts::TAU;
    (0.5 + 0.38 * angle(37.0).sin(), 0.5 + 0.34 * angle(23.0).cos())
}

/// How long the aim must hold still before a scene is slowed to the idle rate.
/// A scene keeps reacting to a move for about 115 frames, which is four seconds
/// at its slowest pace; the idle rate must not cut into that.
pub const IDLE_AFTER: Duration = Duration::from_secs(5);

/// The idle rate as a time between frames; 0 means there is none.
pub fn idle_gap(fps: u32) -> Option<Duration> {
    (fps > 0).then(|| Duration::from_secs(1) / fps)
}

/// The time from one frame to the next: the scene's own pace, or the idle
/// rate's when that is slower and nothing has moved the aim for a while.
pub fn frame_gap(pace: Duration, still_for: Duration, idle: Option<Duration>) -> Duration {
    match idle {
        Some(gap) if still_for >= IDLE_AFTER => pace.max(gap),
        _ => pace,
    }
}

/// Picture coarseness: one drawn pixel per this many of the monitor's.
pub const SCALES: [f32; 4] = [1.0, 1.5, 2.0, 3.0];

/// The size to draw at for a monitor of this logical size.
///
/// `density` is how many of the monitor's pixels there are to a logical one,
/// times the render scale: at 1.5 a 1280-wide monitor is drawn 1920 wide, one
/// pixel for each of its own, and the viewport shows that 1280 wide again.
/// Drawn at the logical size instead, the compositor has to stretch the picture
/// and the glyphs go soft. `coarse` is the governor's: a pixel drawn for that
/// many of the monitor's. Rounded as the fractional-scale protocol says.
fn buffer_size((w, h): (i32, i32), density: f64, coarse: f32) -> (i32, i32) {
    let side = |logical: i32| ((f64::from(logical) * density / f64::from(coarse)).round() as i32).max(1);
    (side(w), side(h))
}
const LIGHT: usize = 2;

/// Coarsens the picture when drawing takes too much of the frame time, and
/// refines it again once there has been plenty of room for a while.
pub struct Governor {
    fixed: Option<usize>,
    level: usize,
    cost: f32,
    timed: u32,
    easy: u32,
}

impl Governor {
    pub fn new(detail: Detail) -> Self {
        let fixed = match detail {
            Detail::Auto => None,
            Detail::Full => Some(0),
            Detail::Light => Some(LIGHT),
        };
        Self {
            fixed,
            level: fixed.unwrap_or(0),
            cost: 0.0,
            timed: 0,
            easy: 0,
        }
    }

    /// Begin coarse and refine upward instead of starting fine. A surface that
    /// appears all at once — a screensaver behind a screen locker — would
    /// otherwise draw its first frames at full detail and then visibly drop a
    /// level once the governor found them too slow; a coarse→fine refinement
    /// reads far better than that fine→coarse stutter on a sudden fullscreen.
    /// No effect when the detail is fixed.
    pub fn ease_in(&mut self) {
        if self.fixed.is_none() {
            self.level = LIGHT;
        }
    }

    /// How coarse to draw now: one pixel for this many of the monitor's.
    pub fn coarse(&self) -> f32 {
        SCALES[self.level]
    }

    /// Record one frame's CPU time. Returns whether the level changed.
    pub fn weigh(&mut self, spent: Duration, budget: Duration) -> bool {
        if self.fixed.is_some() {
            return false;
        }
        let (spent, budget) = (spent.as_secs_f32(), budget.as_secs_f32());
        self.timed += 1;
        self.cost += (spent - self.cost) * (1.0 / self.timed as f32).max(0.08);
        if self.timed < 6 {
            return false;
        }
        let at = |level: usize| self.cost * (SCALES[self.level] / SCALES[level]).powi(2);
        let last = SCALES.len() - 1;
        let next = if self.cost > 0.6 * budget && self.level < last {
            (self.level + 1..last)
                .find(|&l| at(l) <= 0.4 * budget)
                .unwrap_or(last)
        } else if self.level > 0 && at(self.level - 1) < 0.25 * budget {
            self.easy += 1;
            if self.easy <= 600 {
                return false;
            }
            self.level - 1
        } else {
            self.easy = 0;
            return false;
        };
        (self.level, self.cost, self.timed, self.easy) = (next, 0.0, 0, 0);
        true
    }
}

/// A shared-memory frame.
struct Frame {
    // Dropped before the mapping it points into; see Drop.
    slot: Option<Slot>,
    pixels: *mut u32,
    bytes: usize,
    buffer: wl_buffer::WlBuffer,
    busy: bool,
}

impl Frame {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, index: usize, w: i32, h: i32) -> Result<Self> {
        let bytes = w as usize * h as usize * 4;
        let fd: OwnedFd = memfd_create("glyphbg", MemfdFlags::CLOEXEC)?;
        ftruncate(&fd, bytes as u64)?;
        // SAFETY: a fresh mapping of a file we just sized; nothing else uses it.
        let pixels = unsafe {
            mmap(
                std::ptr::null_mut(),
                bytes,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )?
        }
        .cast::<u32>();
        let pool = shm.create_pool(fd.as_fd(), bytes as i32, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, qh, index);
        pool.destroy();
        // SAFETY: the mapping holds w*h pixels and outlives the slot (see Drop).
        let slot = unsafe { Slot::new(pixels, w, h)? };
        Ok(Self {
            slot: Some(slot),
            pixels,
            bytes,
            buffer,
            busy: false,
        })
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        self.slot = None;
        self.buffer.destroy();
        // SAFETY: mapped in Frame::new, and the slot that used it is gone.
        let _ = unsafe { munmap(self.pixels.cast(), self.bytes) };
    }
}

#[derive(Default)]
struct Globals {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    /// Each output with its name and its whole-number scale.
    outputs: Vec<(wl_output::WlOutput, Option<String>, i32)>,
}

struct State {
    globals: Globals,
    follow_pointer: bool,
    /// The output this renderer draws on, once chosen.
    ours: Option<wl_output::WlOutput>,
    /// The scale the compositor asks this surface to be drawn at, when it says.
    preferred: Option<f64>,
    /// Logical size of the monitor, once known.
    size: Option<(i32, i32)>,
    resized: bool,
    closed: bool,
    frame_pending: bool,
    frames: Vec<Frame>,
    /// Where the supervisor, and the mouse while it is over us, point.
    aim: Option<(f32, f32)>,
    pointer: Option<(f32, f32)>,
    mouse: Option<wl_pointer::WlPointer>,
    /// There may be something new to draw.
    awake: bool,
    /// When the aim last moved.
    moved: Instant,
}

impl State {
    fn target(&self) -> (f32, f32) {
        self.pointer.or(self.aim).unwrap_or((0.6, 0.4))
    }

    fn point(&mut self, x: f64, y: f64) {
        if let Some((w, h)) = self.size {
            self.pointer = Some(((x / f64::from(w)) as f32, (y / f64::from(h)) as f32));
            self.stir();
        }
    }

    /// How many of the monitor's pixels there are to a logical one: what the
    /// compositor asks for, which may be a fraction, or else the output's own
    /// whole-number scale.
    fn density(&self) -> f64 {
        let whole = self
            .globals
            .outputs
            .iter()
            .find(|o| Some(&o.0) == self.ours.as_ref());
        self.preferred
            .unwrap_or_else(|| whole.map_or(1.0, |o| f64::from(o.2.max(1))))
    }

    /// The aim moved: draw, and at full speed.
    fn stir(&mut self) {
        self.awake = true;
        self.moved = Instant::now();
    }
}

#[derive(Debug, PartialEq)]
enum Order {
    Aim(f32, f32),
    Run,
    Freeze,
}

fn parse_order(line: &str) -> Option<Order> {
    let mut words = line.split_ascii_whitespace();
    let order = match words.next()? {
        "run" => Order::Run,
        "freeze" => Order::Freeze,
        "aim" => {
            let mut number = || words.next()?.parse::<f32>().ok().filter(|n| n.is_finite());
            Order::Aim(number()?, number()?)
        }
        _ => return None,
    };
    words.next().is_none().then_some(order)
}

pub fn cpu_time() -> Duration {
    let t = clock_gettime(ClockId::ThreadCPUTime);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

pub fn run(options: Options) -> Result<()> {
    // The wallpaper never competes with real work.
    let _ = rustix::process::nice(5);
    let mut scene = Scene::open(&options.scene)?;
    scene.set_palette(options.palette.as_ref());
    let mut governor = Governor::new(options.detail);
    // A screensaver appears all at once behind a locker, so it eases in from a
    // coarse picture rather than drawing fine and then dropping a level.
    if options.saver.is_some() {
        governor.ease_in();
    }

    let connection = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = connection.new_event_queue::<State>();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = State {
        globals: Globals::default(),
        follow_pointer: options.pointer,
        ours: None,
        preferred: None,
        size: None,
        resized: false,
        closed: false,
        frame_pending: false,
        frames: Vec::new(),
        aim: None,
        pointer: None,
        mouse: None,
        awake: true,
        moved: Instant::now(),
    };
    // Once for the globals, once for the output names.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let output = match &options.output {
        Some(wanted) => state
            .globals
            .outputs
            .iter()
            .find(|(_, name, _)| name.as_ref() == Some(wanted))
            .map(|(o, _, _)| o.clone())
            .with_context(|| format!("no output called {wanted:?}"))?,
        None => {
            let first = state.globals.outputs.first();
            first.context("the compositor announces no monitor")?.0.clone()
        }
    };
    state.ours = Some(output.clone());
    let compositor = state.globals.compositor.clone().context("no wl_compositor")?;
    let shm = state.globals.shm.clone().context("no wl_shm")?;
    let shell = state
        .globals
        .layer_shell
        .clone()
        .context("the compositor has no layer-shell")?;

    let surface = compositor.create_surface(&qh, ());
    let viewport = state
        .globals
        .viewporter
        .as_ref()
        .map(|v| v.get_viewport(&surface, &qh, ()));
    // Kept for as long as the surface: it is how the compositor tells the scale.
    let _fraction = state
        .globals
        .fractional
        .as_ref()
        .map(|f| f.get_fractional_scale(&surface, &qh, ()));
    let layer = match options.layer {
        Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
        Layer::Auto | Layer::Background => zwlr_layer_shell_v1::Layer::Background,
    };
    let layer_surface = shell.get_layer_surface(&surface, Some(&output), layer, "glyphbg".into(), &qh, ());
    layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::all());
    layer_surface.set_size(0, 0);
    layer_surface.set_exclusive_zone(-1);
    if !options.pointer {
        let nothing = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&nothing));
        nothing.destroy();
    }
    surface.commit();

    // A screensaver takes no orders: whatever its standard input is, and a
    // locker may well close it, is left alone.
    let stdin = std::io::stdin();
    if options.saver.is_none() {
        rustix::io::ioctl_fionbio(&stdin, true)?;
    }
    let mut input = Vec::new();
    let mut frozen = options.frozen || options.saver.as_ref().is_some_and(Saver::rests);
    let began = Instant::now();
    let mut checked = began;
    let mut drawn = false;
    // When the last frame was started.
    let mut last: Option<Instant> = None;

    while !state.closed {
        queue.dispatch_pending(&mut state)?;
        if let Some(saver) = &options.saver
            && saver.rest_on_battery
            && checked.elapsed() >= saver.check
        {
            checked = Instant::now();
            frozen = saver.rests();
        }
        // Worked out afresh each time round, so a move ends an idle wait early.
        let gap = frame_gap(scene.pace(), state.moved.elapsed(), options.idle);
        let next = last.map_or_else(Instant::now, |t| t + gap);

        if state.resized
            && let Some((w, h)) = state.size
        {
            state.resized = false;
            let coarse = match viewport {
                Some(_) if w >= 640 && h >= 360 => governor.coarse(),
                _ => 1.0,
            };
            // Without a viewport the buffer is shown as it is, a pixel to a
            // logical one, so it cannot be any other size.
            let density = match viewport {
                Some(_) => state.density() * f64::from(options.scale.clamp(0.1, 1.0)),
                None => 1.0,
            };
            let (bw, bh) = buffer_size((w, h), density, coarse);
            if let Some(v) = &viewport {
                v.set_destination(w, h);
            }
            state.frames.clear();
            for i in 0..2 {
                state.frames.push(Frame::new(&shm, &qh, i, bw, bh)?);
            }
            // Even a frozen picture has to fill the new size.
            drawn = false;
        }

        let due = !state.frames.is_empty()
            && !state.frame_pending
            && (!drawn || (!frozen && state.awake && Instant::now() >= next));
        if due && let Some(i) = state.frames.iter().position(|f| !f.busy) {
            let started = Instant::now();
            let cpu = cpu_time();
            let (x, y) = match options.saver {
                Some(_) => drift(began.elapsed()),
                None => state.target(),
            };
            // A drifting aim is never caught up with for good.
            state.awake = scene.aim(x, y) || options.saver.is_some();
            if state.awake || !drawn {
                let frame = &mut state.frames[i];
                let slot = frame.slot.as_mut().context("frame without a slot")?;
                let mut bounds = scene.render(slot);
                if !drawn {
                    let (w, h) = (i32::MAX, i32::MAX);
                    bounds = crate::scene::Bounds { x: 0, y: 0, w, h };
                }
                if !bounds.is_empty() {
                    surface.attach(Some(&frame.buffer), 0, 0);
                    surface.damage_buffer(bounds.x, bounds.y, bounds.w, bounds.h);
                    surface.frame(&qh, ());
                    surface.commit();
                    frame.busy = true;
                    state.frame_pending = true;
                }
                last = Some(started);
                if drawn && governor.weigh(cpu_time().saturating_sub(cpu), scene.pace()) {
                    state.resized = true;
                }
                if !drawn {
                    drawn = true;
                    state.awake = true;
                    connection.flush()?;
                    let mut out = std::io::stdout();
                    let _ = writeln!(out, "ready").and_then(|()| out.flush());
                }
            }
            if state.resized {
                continue;
            }
        }

        // Again, now that a frame may just have been drawn.
        let next = last.map_or_else(Instant::now, |t| t + gap);
        let animating = !frozen && state.awake && !state.frame_pending && !state.frames.is_empty();
        let wait = match animating {
            // Waiting for a buffer is ended by its release event instead.
            true => Some(match state.frames.iter().any(|f| !f.busy) {
                true => next.saturating_duration_since(Instant::now()),
                false => Duration::from_secs(1),
            }),
            // Nothing else wakes a resting screensaver to look at the power.
            false => options
                .saver
                .as_ref()
                .filter(|saver| saver.rest_on_battery)
                .map(|saver| saver.check.saturating_sub(checked.elapsed())),
        };
        let timeout = wait.map(|wait| Timespec {
            tv_sec: wait.as_secs() as _,
            tv_nsec: wait.subsec_nanos() as _,
        });

        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut flags = PollFlags::IN;
        match connection.flush() {
            Ok(()) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock =>
            {
                flags |= PollFlags::OUT;
            }
            Err(e) => return Err(e.into()),
        }
        let (wayland_ready, orders_ready) = {
            let fd = guard.connection_fd();
            let mut fds = vec![PollFd::new(&fd, flags)];
            if options.saver.is_none() {
                fds.push(PollFd::new(&stdin, PollFlags::IN));
            }
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            let any = PollFlags::IN | PollFlags::HUP | PollFlags::ERR;
            let ready = |fd: Option<&PollFd>| fd.is_some_and(|fd| fd.revents().intersects(any));
            (ready(fds.first()), ready(fds.get(1)))
        };
        if wayland_ready {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        } else {
            drop(guard);
        }
        if orders_ready {
            let mut buf = [0u8; 1024];
            match rustix::io::read(&stdin, &mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => input.extend_from_slice(&buf[..n]),
                Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            while let Some(end) = input.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = input.drain(..=end).collect();
                match std::str::from_utf8(&line).ok().and_then(parse_order) {
                    Some(Order::Aim(x, y)) => {
                        // The supervisor repeats the aim after every layout
                        // event; only a new one counts as a move.
                        if state.aim != Some((x, y)) {
                            state.moved = Instant::now();
                        }
                        state.aim = Some((x, y));
                        state.awake = true;
                    }
                    Some(Order::Run) => {
                        frozen = false;
                        state.moved = Instant::now();
                    }
                    Some(Order::Freeze) => frozen = true,
                    None => bail!("bad order: {:?}", String::from_utf8_lossy(&line)),
                }
            }
        }
    }
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        let g = &mut state.globals;
        if interface == wl_compositor::WlCompositor::interface().name && version >= 4 {
            g.compositor = Some(registry.bind(name, 4, qh, ()));
        } else if interface == wl_shm::WlShm::interface().name {
            g.shm = Some(registry.bind(name, 1, qh, ()));
        } else if interface == zwlr_layer_shell_v1::ZwlrLayerShellV1::interface().name {
            g.layer_shell = Some(registry.bind(name, 1, qh, ()));
        } else if interface == wp_viewporter::WpViewporter::interface().name {
            g.viewporter = Some(registry.bind(name, 1, qh, ()));
        } else if interface == wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1::interface().name {
            g.fractional = Some(registry.bind(name, 1, qh, ()));
        } else if interface == wl_output::WlOutput::interface().name && version >= 4 {
            g.outputs.push((registry.bind(name, 4, qh, ()), None, 1));
        } else if interface == wl_seat::WlSeat::interface().name && version >= 3 && state.follow_pointer {
            registry.bind::<wl_seat::WlSeat, _, _>(name, 3, qh, ());
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(o) = state.globals.outputs.iter_mut().find(|(o, _, _)| o == output) else {
            return;
        };
        match event {
            wl_output::Event::Name { name } => o.1 = Some(name),
            wl_output::Event::Scale { factor } if o.2 != factor => {
                o.2 = factor;
                // Ours, with no finer word from the compositor: draw to it.
                if state.ours.as_ref() == Some(output) && state.preferred.is_none() {
                    state.resized = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // In 120ths, so that every scale a compositor offers is a whole number.
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let before = state.density();
            state.preferred = Some(f64::from(scale) / 120.0);
            // Often only what the output's own scale already said.
            if state.density() != before {
                state.resized = true;
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        // Mice come and go, so this can be sent many times.
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(c),
        } = event
        else {
            return;
        };
        if !c.contains(wl_seat::Capability::Pointer) {
            if let Some(mouse) = state.mouse.take() {
                mouse.release();
            }
            state.pointer = None;
            state.stir();
        } else if state.mouse.is_none() {
            state.mouse = Some(seat.get_pointer(qh, ()));
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x: x,
                surface_y: y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x: x,
                surface_y: y,
                ..
            } => state.point(x, y),
            wl_pointer::Event::Leave { .. } => {
                state.pointer = None;
                state.stir();
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                surface.ack_configure(serial);
                let ok = (1..=16384).contains(&width)
                    && (1..=16384).contains(&height)
                    && u64::from(width) * u64::from(height) <= 1 << 25;
                if !ok {
                    eprintln!("glyphbg: can't draw a {width}x{height} output");
                    state.closed = true;
                    return;
                }
                let size = Some((width as i32, height as i32));
                if state.size != size {
                    state.size = size;
                    state.resized = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(f) = state.frames.get_mut(*index)
            && f.buffer == *buffer
        {
            f.busy = false;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.frame_pending = false;
    }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: wp_viewporter::WpViewporter);
delegate_noop!(State: wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);
delegate_noop!(State: wp_viewport::WpViewport);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_surface::WlSurface);

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Duration = Duration::from_millis(20);

    #[test]
    fn the_screensaver_aim_drifts_and_keeps_inside_the_picture() {
        let at = |tenths: u64| drift(Duration::from_millis(100 * tenths));
        let apart = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).hypot(a.1 - b.1);
        // Over half an hour, which is twice round the whole curve.
        for tenths in 0..18_000 {
            let (x, y) = at(tenths);
            assert!((0.1..=0.9).contains(&x) && (0.1..=0.9).contains(&y), "({x}, {y})");
            // A drift, not a dart: under an eighth of the picture a second.
            assert!(apart(at(tenths), at(tenths + 1)) < 0.0125, "at {tenths}");
            // It slows where it turns, but never stands still: in any second
            // it crosses more than a cell of a 1280-wide monitor, where a
            // scene takes four seconds to catch up with a still aim and stop.
            let covered: f32 = (0..10).map(|i| apart(at(tenths + i), at(tenths + i + 1))).sum();
            assert!(covered > 7.0 / 1280.0, "{covered} at {tenths}");
        }
    }

    #[test]
    fn a_screensaver_takes_its_settings_from_the_configuration() {
        let config = Config::parse(
            "scene = 'ink'\ndetail = 'light'\nidle_fps = 10\n\
             render_scale = 0.5\nbattery_render_scale = 0.25\n\
             [scenes.ink]\npalette = 'gruvbox'",
        )
        .unwrap();
        let power = tempfile::tempdir().unwrap();
        let root = || power.path().to_owned();
        let supply = |name: &str, file: &str, text: &str| {
            std::fs::create_dir_all(power.path().join(name)).unwrap();
            std::fs::write(power.path().join(name).join(file), text).unwrap();
        };

        let o = Options::screensaver(&config, None, root(), POWER_CHECK);
        assert_eq!((o.scene.as_str(), o.output.as_deref()), ("ink", None));
        assert_eq!((o.detail, o.scale, o.idle), (Detail::Light, 0.5, idle_gap(10)));
        assert!(o.palette.is_some() && o.palette == config.palette("gruvbox").unwrap());
        assert!(!o.pointer && !o.frozen);
        let saver = o.saver.unwrap();
        assert!(saver.rest_on_battery && !saver.rests(), "mains: it moves");

        // Another scene is drawn in what the configuration gives that scene.
        let o = Options::screensaver(&config, Some("castle".into()), root(), POWER_CHECK);
        assert_eq!((o.scene.as_str(), o.palette), ("castle", None));

        supply("AC", "type", "Mains");
        supply("AC", "online", "0");
        supply("BAT0", "type", "Battery");
        supply("BAT0", "status", "Discharging");
        let o = Options::screensaver(&config, None, root(), POWER_CHECK);
        assert_eq!(o.scale, 0.25);
        assert!(o.saver.unwrap().rests(), "battery: it holds still");

        // Told to carry on there, it does; `hide` has nothing to show instead.
        for (on_battery, rests) in [("run", false), ("hide", true), ("freeze", true)] {
            let config = Config::parse(&format!("on_battery = '{on_battery}'")).unwrap();
            let saver = Options::screensaver(&config, None, root(), POWER_CHECK)
                .saver
                .unwrap();
            assert_eq!(saver.rests(), rests, "{on_battery}");
        }
    }

    #[test]
    fn orders() {
        assert_eq!(parse_order("aim 0.5 -1.25\n"), Some(Order::Aim(0.5, -1.25)));
        assert_eq!(parse_order("run"), Some(Order::Run));
        assert_eq!(parse_order("freeze"), Some(Order::Freeze));
        for bad in ["", "aim", "aim 1", "aim nan 0", "aim 1 2 3", "run now", "dance"] {
            assert_eq!(parse_order(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn idle_rate_waits_for_the_scene_to_finish_reacting() {
        let pace = Duration::from_millis(36);
        let idle = idle_gap(12);
        assert_eq!(idle, Some(Duration::from_secs(1) / 12));
        assert_eq!(idle_gap(0), None);
        // The slowest rate the configuration allows is the scenes' longest step.
        assert_eq!(idle_gap(10), Some(Duration::from_millis(100)));
        // Full speed until the aim has been still for IDLE_AFTER, then the idle rate.
        assert_eq!(frame_gap(pace, Duration::ZERO, idle), pace);
        assert_eq!(frame_gap(pace, IDLE_AFTER - Duration::from_millis(1), idle), pace);
        assert_eq!(frame_gap(pace, IDLE_AFTER, idle), idle.unwrap());
        // Never faster than the scene asks for, and never slowed without a rate.
        assert_eq!(frame_gap(pace, IDLE_AFTER, idle_gap(60)), pace);
        assert_eq!(frame_gap(pace, IDLE_AFTER * 9, None), pace);
        // A scene reacts to a move for about 115 frames, at 36 ms at its slowest.
        assert!(IDLE_AFTER > pace * 115);
    }

    #[test]
    fn a_monitor_is_drawn_in_its_own_pixels() {
        // A pixel to a logical one where they are the same thing.
        assert_eq!(buffer_size((1920, 1080), 1.0, 1.0), (1920, 1080));
        // A 2560x1440 panel at 1.5 is 1707x960 to Sway; drawn 1707 wide it was
        // stretched by half again, which is what made scaled monitors soft.
        assert_eq!(buffer_size((1707, 960), 1.5, 1.0), (2561, 1440));
        assert_eq!(buffer_size((1280, 720), 2.0, 1.0), (2560, 1440));
        // A render scale of a half brings a doubled monitor back to what it was.
        assert_eq!(buffer_size((1280, 720), 2.0 * 0.5, 1.0), (1280, 720));
        // The governor coarsens from there, whatever the monitor's scale.
        assert_eq!(buffer_size((1280, 720), 1.5, 1.5), (1280, 720));
        assert_eq!(buffer_size((1920, 1080), 1.0, 3.0), (640, 360));
        // Halves round away from nothing, and nothing is never the answer.
        assert_eq!(buffer_size((801, 601), 1.25, 1.0), (1001, 751));
        assert_eq!(buffer_size((3, 3), 0.1, 3.0), (1, 1));
    }

    #[test]
    fn governor_leaves_a_fast_machine_alone() {
        let mut g = Governor::new(Detail::Auto);
        assert!((0..1000).all(|_| !g.weigh(Duration::from_millis(2), BUDGET)));
        assert_eq!(g.level, 0);
    }

    #[test]
    fn governor_coarsens_and_then_refines() {
        let mut g = Governor::new(Detail::Auto);
        assert!((0..6).any(|_| g.weigh(Duration::from_millis(19), BUDGET)));
        assert_eq!(g.level, 2, "skips to the first level that is cheap enough");
        assert!((0..700).any(|_| g.weigh(Duration::from_micros(500), BUDGET)));
        assert_eq!(g.level, 1);
    }

    #[test]
    fn governor_respects_a_fixed_level() {
        let mut g = Governor::new(Detail::Full);
        assert!((0..100).all(|_| !g.weigh(BUDGET * 2, BUDGET)));
        assert_eq!(Governor::new(Detail::Light).level, LIGHT);
    }

    #[test]
    fn ease_in_starts_an_auto_governor_coarse_but_leaves_a_fixed_one() {
        // Auto normally begins fine (level 0); eased in, it begins coarse so a
        // screensaver never drops a level in view.
        let mut g = Governor::new(Detail::Auto);
        assert_eq!(g.level, 0);
        g.ease_in();
        assert_eq!(g.level, LIGHT);
        // It can still coarsen further, and later refine back toward fine.
        assert!((0..6).any(|_| g.weigh(BUDGET * 2, BUDGET)));
        assert!(g.level > LIGHT);
        // A fixed detail is left exactly where it was.
        for fixed in [Detail::Full, Detail::Light] {
            let before = Governor::new(fixed).level;
            let mut g = Governor::new(fixed);
            g.ease_in();
            assert_eq!(g.level, before);
        }
    }
}
