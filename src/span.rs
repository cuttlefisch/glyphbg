// SPDX-License-Identifier: GPL-3.0-or-later
//! Span mode: one engine scene rendered across every monitor at once.
//!
//! The daemon starts a single span renderer (the hidden `glyphbg span`). It
//! builds one device-resolution canvas over the union of all outputs' logical
//! rectangles, lets the real engine render the whole-desktop scene into it, and
//! presents each output a `wp_viewport` crop of that one shared buffer. The
//! compositor applies each output's own scale and transform, so the picture is
//! crisp on fractional-scale panels and oriented correctly on rotated ones, with
//! no bespoke scaling or rotation code here.
//!
//! Like the per-monitor renderer it takes orders on stdin ("aim X Y", "run",
//! "freeze"), exits when stdin closes, and prints "ready" once the first frame
//! is on its way.

use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use wayland_client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_pointer, wl_region, wl_registry, wl_seat, wl_shm,
    wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::wp::viewporter::client::{wp_viewport, wp_viewporter};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::config::Layer;
use crate::scene::{Scene, Slot, write_png};
use crate::sway::{Ipc, Output, Rect};

pub struct Options {
    pub scene: String,
    pub layer: Layer,
    pub frozen: bool,
    pub pointer: bool,
    /// Render resolution as a fraction of native device pixels (0.1..=1.0).
    pub scale: f32,
}

// ---------------------------------------------------------------------------
// Pure geometry (unit-tested; no Wayland, no Sway).
// ---------------------------------------------------------------------------

/// A Sway output transform. Only the rotation matters to the union geometry;
/// the compositor applies the whole transform when it presents each surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transform {
    Normal,
    Rot90,
    Rot180,
    Rot270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

impl Transform {
    pub fn parse(s: &str) -> Self {
        match s {
            "90" => Self::Rot90,
            "180" => Self::Rot180,
            "270" => Self::Rot270,
            "flipped" => Self::Flipped,
            "flipped-90" => Self::Flipped90,
            "flipped-180" => Self::Flipped180,
            "flipped-270" => Self::Flipped270,
            _ => Self::Normal,
        }
    }
}

/// One output's place in the global logical layout.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputGeom {
    pub name: String,
    pub rect: Rect,
    pub scale: f64,
    pub transform: Transform,
}

/// The outputs a Sway reply describes, as span geometry.
pub fn geoms(outputs: &[Output]) -> Vec<OutputGeom> {
    outputs
        .iter()
        .map(|o| OutputGeom {
            name: o.name.clone(),
            rect: o.rect,
            scale: o.scale,
            transform: Transform::parse(&o.transform),
        })
        .collect()
}

/// The union of every output's logical rectangle, plus the render scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Union {
    pub minx: f64,
    pub miny: f64,
    /// Logical width and height of the whole desktop.
    pub wl: f64,
    pub hl: f64,
    /// The highest output scale: the resolution the canvas renders at.
    pub smax: f64,
}

impl Union {
    pub fn of(geoms: &[OutputGeom]) -> Option<Union> {
        let first = geoms.first()?;
        let (mut minx, mut miny) = (first.rect.x, first.rect.y);
        let (mut maxx, mut maxy) = (first.rect.x + first.rect.width, first.rect.y + first.rect.height);
        let mut smax = 1.0_f64;
        for g in geoms {
            minx = minx.min(g.rect.x);
            miny = miny.min(g.rect.y);
            maxx = maxx.max(g.rect.x + g.rect.width);
            maxy = maxy.max(g.rect.y + g.rect.height);
            smax = smax.max(g.scale);
        }
        Some(Union {
            minx,
            miny,
            wl: maxx - minx,
            hl: maxy - miny,
            smax,
        })
    }

    /// The whole canvas size, in device pixels.
    pub fn canvas(&self) -> (i32, i32) {
        (
            (self.wl * self.smax).round() as i32,
            (self.hl * self.smax).round() as i32,
        )
    }

    /// The output's device sub-rectangle in the canvas, exact (for the viewport
    /// source rectangle): x, y, width, height.
    pub fn source(&self, g: &OutputGeom) -> (f64, f64, f64, f64) {
        (
            (g.rect.x - self.minx) * self.smax,
            (g.rect.y - self.miny) * self.smax,
            g.rect.width * self.smax,
            g.rect.height * self.smax,
        )
    }

    /// The same sub-rectangle snapped to whole device pixels and clamped to the
    /// canvas (for damage and buffer reads).
    pub fn device_rect(&self, g: &OutputGeom, canvas: (i32, i32)) -> (i32, i32, i32, i32) {
        let (sx, sy, sw, sh) = self.source(g);
        let x0 = (sx.floor() as i32).clamp(0, canvas.0);
        let y0 = (sy.floor() as i32).clamp(0, canvas.1);
        let x1 = ((sx + sw).ceil() as i32).clamp(0, canvas.0);
        let y1 = ((sy + sh).ceil() as i32).clamp(0, canvas.1);
        (x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    /// A global layout point as a fraction of the union, for the engine's aim.
    pub fn aim(&self, (x, y): (f64, f64)) -> (f32, f32) {
        (
            ((x - self.minx) / self.wl.max(1.0)) as f32,
            ((y - self.miny) / self.hl.max(1.0)) as f32,
        )
    }
}

/// A global layout point as a span aim, or None without outputs.
pub fn aim(geoms: &[OutputGeom], focus: (f64, f64)) -> Option<(f32, f32)> {
    Union::of(geoms).map(|u| u.aim(focus))
}

/// The overlap of two device-pixel rectangles (x, y, width, height).
pub fn intersect(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> Option<(i32, i32, i32, i32)> {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = (a.0 + a.2).min(b.0 + b.2);
    let y1 = (a.1 + a.3).min(b.1 + b.3);
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

/// Reject a union canvas that is too small or too large to render.
fn check_canvas((w, h): (i32, i32)) -> Result<()> {
    if !(16..=32767).contains(&w) || !(16..=32767).contains(&h) {
        bail!("the union canvas is {w}x{h}, outside 16..32767");
    }
    if u64::from(w as u32) * u64::from(h as u32) > 1 << 26 {
        bail!("the union canvas {w}x{h} is too large to render");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The renderer.
// ---------------------------------------------------------------------------

/// One device-resolution shared-memory canvas the engine renders into.
struct Canvas {
    // Dropped before the mapping it points into; see Drop.
    slot: Option<Slot>,
    pixels: *mut u32,
    bytes: usize,
    buffer: wl_buffer::WlBuffer,
    /// Surfaces still showing this canvas (released by the compositor on swap).
    pending: u32,
    /// Has had a full frame since the last rebuild, so its pixels are coherent.
    primed: bool,
}

impl Canvas {
    fn new(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, index: usize, w: i32, h: i32) -> Result<Self> {
        let bytes = w as usize * h as usize * 4;
        let fd: OwnedFd = memfd_create("glyphbg-span", MemfdFlags::CLOEXEC)?;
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
            pending: 0,
            primed: false,
        })
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.slot = None;
        self.buffer.destroy();
        // SAFETY: mapped in Canvas::new, and the slot that used it is gone.
        let _ = unsafe { munmap(self.pixels.cast(), self.bytes) };
    }
}

/// One output's window onto the shared canvas.
struct Out {
    geom: OutputGeom,
    surface: wl_surface::WlSurface,
    viewport: wp_viewport::WpViewport,
    /// This output's device sub-rectangle in the canvas.
    dev: (i32, i32, i32, i32),
    size: Option<(i32, i32)>,
    closed: bool,
}

impl Out {
    fn ready(&self) -> bool {
        !self.closed && self.size.is_some()
    }
}

#[derive(Default)]
struct Globals {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
}

struct State {
    globals: Globals,
    follow_pointer: bool,
    union: Union,
    outs: Vec<Out>,
    canvases: Vec<Canvas>,
    /// Where the supervisor, and the mouse while it is over us, point.
    aim: Option<(f32, f32)>,
    pointer: Option<(f32, f32)>,
    /// The output the pointer last entered, so Motion knows whose surface it is.
    on: Option<usize>,
    mouse: Option<wl_pointer::WlPointer>,
    /// There may be something new to draw.
    awake: bool,
    /// Rebuild every surface's picture from scratch (first frame, resume).
    refresh: bool,
    /// Frame callbacks still outstanding this tick.
    awaited: u32,
}

impl State {
    fn target(&self) -> (f32, f32) {
        self.pointer.or(self.aim).unwrap_or((0.6, 0.4))
    }

    /// Point the scene at a surface-local position, in union coordinates.
    fn point(&mut self, out: usize, x: f64, y: f64) {
        if let Some(o) = self.outs.get(out) {
            let gx = o.geom.rect.x + x;
            let gy = o.geom.rect.y + y;
            self.pointer = Some(self.union.aim((gx, gy)));
            self.awake = true;
        }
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

pub fn run(options: Options, sway_socket: &Path) -> Result<()> {
    // The wallpaper never competes with real work.
    let _ = rustix::process::nice(5);

    // The world geometry comes straight from Sway, in logical coordinates.
    let outputs = Ipc::connect(sway_socket)?.outputs()?;
    let geoms = geoms(&outputs);
    let mut union = Union::of(&geoms).context("Sway reports no active outputs")?;
    // A render scale below 1 coarsens the whole canvas; the viewport upscales
    // each output's crop back to its logical size, so the picture stays full
    // screen, just cheaper and chunkier.
    union.smax *= f64::from(options.scale.clamp(0.1, 1.0));
    let canvas_size = union.canvas();
    check_canvas(canvas_size)?;

    let mut scene = Scene::open(&options.scene)?;

    let connection = Connection::connect_to_env().context("connecting to Wayland")?;
    let mut queue = connection.new_event_queue::<State>();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = State {
        globals: Globals::default(),
        follow_pointer: options.pointer,
        union,
        outs: Vec::new(),
        canvases: Vec::new(),
        aim: None,
        pointer: None,
        on: None,
        mouse: None,
        awake: true,
        refresh: true,
        awaited: 0,
    };
    // Once for the globals, once for the output names.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let compositor = state.globals.compositor.clone().context("no wl_compositor")?;
    let shm = state.globals.shm.clone().context("no wl_shm")?;
    let shell = state
        .globals
        .layer_shell
        .clone()
        .context("the compositor has no layer-shell")?;
    let viewporter = state
        .globals
        .viewporter
        .clone()
        .context("the compositor has no wp_viewporter; span mode needs it")?;
    let layer = match options.layer {
        Layer::Bottom => zwlr_layer_shell_v1::Layer::Bottom,
        Layer::Auto | Layer::Background => zwlr_layer_shell_v1::Layer::Background,
    };

    // One Background surface per output we can match to a Sway output, each a
    // viewport onto this output's slice of the shared canvas.
    let bound: Vec<(wl_output::WlOutput, String)> = state
        .globals
        .outputs
        .iter()
        .filter_map(|(o, n)| n.clone().map(|n| (o.clone(), n)))
        .collect();
    for g in &geoms {
        let Some((wl_out, _)) = bound.iter().find(|(_, n)| *n == g.name) else {
            continue;
        };
        let index = state.outs.len();
        let surface = compositor.create_surface(&qh, ());
        let viewport = viewporter.get_viewport(&surface, &qh, ());
        let layer_surface =
            shell.get_layer_surface(&surface, Some(wl_out), layer, "glyphbg".into(), &qh, index);
        layer_surface.set_anchor(zwlr_layer_surface_v1::Anchor::all());
        layer_surface.set_size(0, 0);
        layer_surface.set_exclusive_zone(-1);
        if !options.pointer {
            let nothing = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&nothing));
            nothing.destroy();
        }
        surface.commit();
        let dev = union.device_rect(g, canvas_size);
        state.outs.push(Out {
            geom: g.clone(),
            surface,
            viewport,
            dev,
            size: None,
            closed: false,
        });
    }
    if state.outs.is_empty() {
        bail!("could not match any Wayland output to a Sway output");
    }

    for i in 0..2 {
        state
            .canvases
            .push(Canvas::new(&shm, &qh, i, canvas_size.0, canvas_size.1)?);
    }

    let stdin = std::io::stdin();
    rustix::io::ioctl_fionbio(&stdin, true)?;
    let mut input = Vec::new();
    let mut frozen = options.frozen;
    let mut drawn = false;
    let mut redraw = false;
    let mut next = Instant::now();
    let mut closed = false;

    while !closed {
        queue.dispatch_pending(&mut state)?;
        if !state.outs.is_empty() && state.outs.iter().all(|o| o.closed) {
            break;
        }

        if state.refresh {
            state.refresh = false;
            redraw = true;
            for c in &mut state.canvases {
                c.primed = false;
            }
            state.awake = true;
        }

        let due = state.awaited == 0
            && state.outs.iter().any(Out::ready)
            && (!drawn || redraw || (!frozen && state.awake && Instant::now() >= next));
        if due && let Some(ci) = state.canvases.iter().position(|c| c.pending == 0) {
            let started = Instant::now();
            let (x, y) = state.target();
            state.awake = scene.aim(x, y);
            let force = !drawn || redraw || !state.canvases[ci].primed;
            if state.awake || force {
                let bounds = {
                    let slot = state.canvases[ci]
                        .slot
                        .as_mut()
                        .context("canvas without a slot")?;
                    scene.render(slot)
                };
                let changed = (bounds.x, bounds.y, bounds.w, bounds.h);
                let buffer = state.canvases[ci].buffer.clone();
                let mut committed = 0;
                for o in state.outs.iter().filter(|o| o.ready()) {
                    let region = if force {
                        Some(o.dev)
                    } else if bounds.is_empty() {
                        None
                    } else {
                        intersect(changed, o.dev)
                    };
                    o.surface.attach(Some(&buffer), 0, 0);
                    if let Some((dx, dy, dw, dh)) = region {
                        o.surface.damage_buffer(dx, dy, dw, dh);
                    }
                    o.surface.frame(&qh, ());
                    o.surface.commit();
                    committed += 1;
                }
                state.canvases[ci].pending += committed;
                state.canvases[ci].primed = true;
                state.awaited += committed;
                redraw = false;
                next = started + scene.pace();
                if !drawn {
                    drawn = true;
                    state.awake = true;
                    connection.flush()?;
                    let mut out = std::io::stdout();
                    let _ = writeln!(out, "ready").and_then(|()| out.flush());
                }
            }
        }

        let animating = !frozen && state.awake && state.awaited == 0 && !state.canvases.is_empty();
        let timeout = animating.then(|| {
            // Waiting for a buffer is ended by its release event instead.
            let wait = match state.canvases.iter().any(|c| c.pending == 0) {
                true => next.saturating_duration_since(Instant::now()),
                false => Duration::from_secs(1),
            };
            Timespec {
                tv_sec: wait.as_secs() as _,
                tv_nsec: wait.subsec_nanos() as _,
            }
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
            let mut fds = [PollFd::new(&fd, flags), PollFd::new(&stdin, PollFlags::IN)];
            match poll(&mut fds, timeout.as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
            let any = PollFlags::IN | PollFlags::HUP | PollFlags::ERR;
            (fds[0].revents().intersects(any), fds[1].revents().intersects(any))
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
                        state.aim = Some((x, y));
                        state.awake = true;
                    }
                    Some(Order::Run) => frozen = false,
                    Some(Order::Freeze) => frozen = true,
                    None => bail!("bad order: {:?}", String::from_utf8_lossy(&line)),
                }
            }
        }
        closed = !state.outs.is_empty() && state.outs.iter().all(|o| o.closed);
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
        } else if interface == wl_output::WlOutput::interface().name && version >= 4 {
            g.outputs.push((registry.bind(name, 4, qh, ()), None));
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
        if let wl_output::Event::Name { name } = event
            && let Some(o) = state.globals.outputs.iter_mut().find(|(o, _)| o == output)
        {
            o.1 = Some(name);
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
            state.awake = true;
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
                surface,
                surface_x: x,
                surface_y: y,
                ..
            } => {
                state.on = state.outs.iter().position(|o| o.surface == surface);
                if let Some(i) = state.on {
                    state.point(i, x, y);
                }
            }
            wl_pointer::Event::Motion {
                surface_x: x,
                surface_y: y,
                ..
            } => {
                // The pointer stays on whichever surface last sent Enter.
                if let Some(i) = state.on {
                    state.point(i, x, y);
                }
            }
            wl_pointer::Event::Leave { .. } => {
                state.pointer = None;
                state.on = None;
                state.awake = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, usize> for State {
    fn event(
        state: &mut Self,
        surface: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        &index: &usize,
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
                let Some(o) = state.outs.get_mut(index) else {
                    return;
                };
                let size = (width.max(1) as i32, height.max(1) as i32);
                let (sx, sy, sw, sh) = state.union.source(&o.geom);
                o.viewport.set_source(sx, sy, sw, sh);
                o.viewport.set_destination(size.0, size.1);
                o.size = Some(size);
                // Treat any (re)configure, including one after resume, as a cue
                // to repaint the whole picture.
                state.refresh = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {
                if let Some(o) = state.outs.get_mut(index) {
                    o.closed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(c) = state.canvases.get_mut(index)
            && c.buffer == *buffer
        {
            c.pending = c.pending.saturating_sub(1);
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
        state.awaited = state.awaited.saturating_sub(1);
    }
}

delegate_noop!(State: wl_compositor::WlCompositor);
delegate_noop!(State: wl_region::WlRegion);
delegate_noop!(State: wl_shm_pool::WlShmPool);
delegate_noop!(State: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(State: wp_viewporter::WpViewporter);
delegate_noop!(State: wp_viewport::WpViewport);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_surface::WlSurface);

// ---------------------------------------------------------------------------
// Offscreen snapshot (the L2 test tool; needs no Wayland).
// ---------------------------------------------------------------------------

/// Parse a layout spec: `name:x,y,w,h[,scale[,transform]]` entries, `;`-joined.
pub fn parse_layout(spec: &str) -> Result<Vec<OutputGeom>> {
    let mut out = Vec::new();
    for entry in spec.split(';').map(str::trim).filter(|e| !e.is_empty()) {
        let (name, rest) = entry.split_once(':').context("layout entry needs name:...")?;
        let f: Vec<&str> = rest.split(',').collect();
        if f.len() < 4 {
            bail!("layout entry {entry:?} needs at least name:x,y,w,h");
        }
        let n = |i: usize| -> Result<f64> { f[i].trim().parse().context("number") };
        out.push(OutputGeom {
            name: name.trim().to_owned(),
            rect: Rect {
                x: n(0)?,
                y: n(1)?,
                width: n(2)?,
                height: n(3)?,
            },
            scale: f.get(4).map(|s| s.trim().parse()).transpose()?.unwrap_or(1.0),
            transform: f
                .get(5)
                .map(|s| Transform::parse(s.trim()))
                .unwrap_or(Transform::Normal),
        });
    }
    if out.is_empty() {
        bail!("empty layout");
    }
    Ok(out)
}

/// Rotate/flip a sub-image the way the compositor would present it on a panel.
fn oriented(src: &[u32], w: i32, h: i32, t: Transform) -> (Vec<u32>, i32, i32) {
    let (w, h) = (w as usize, h as usize);
    let at = |x: usize, y: usize| src[y * w + x];
    let (dw, dh) = match t {
        Transform::Rot90 | Transform::Rot270 | Transform::Flipped90 | Transform::Flipped270 => (h, w),
        _ => (w, h),
    };
    let mut dst = vec![0u32; dw * dh];
    for y in 0..h {
        for x in 0..w {
            // Optional horizontal flip first, then rotation.
            let (fx, fy) = match t {
                Transform::Flipped | Transform::Flipped90 | Transform::Flipped180 | Transform::Flipped270 => {
                    (w - 1 - x, y)
                }
                _ => (x, y),
            };
            let (dx, dy) = match t {
                Transform::Normal | Transform::Flipped => (fx, fy),
                Transform::Rot90 | Transform::Flipped90 => (h - 1 - fy, fx),
                Transform::Rot180 | Transform::Flipped180 => (w - 1 - fx, h - 1 - fy),
                Transform::Rot270 | Transform::Flipped270 => (fy, w - 1 - fx),
            };
            dst[dy * dw + dx] = at(x, y);
        }
    }
    (dst, dw as i32, dh as i32)
}

/// Render the span scene offscreen and write the whole union PNG plus each
/// output's viewport crop (source-rect + transform applied in software).
pub fn snapshot(
    scene_name: &str,
    geoms: &[OutputGeom],
    ticks: u32,
    at: (f32, f32),
    dir: &Path,
) -> Result<Vec<PathBuf>> {
    let union = Union::of(geoms).context("empty layout")?;
    let canvas_size = union.canvas();
    check_canvas(canvas_size)?;
    let (w, h) = canvas_size;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;

    let mut scene = Scene::open(scene_name)?;
    let mut pixels = vec![0u32; w as usize * h as usize];
    // SAFETY: `pixels` is w*h, is not resized, and outlives the slot.
    let mut slot = unsafe { Slot::new(pixels.as_mut_ptr(), w, h)? };
    scene.render(&mut slot);
    for _ in 0..ticks {
        scene.aim(at.0, at.1);
        scene.render(&mut slot);
    }
    drop(slot);

    let mut written = Vec::new();
    let union_path = dir.join("union.png");
    write_png(&mut pixels, w, h, &union_path)?;
    written.push(union_path);

    for g in geoms {
        let (rx, ry, rw, rh) = union.device_rect(g, canvas_size);
        if rw < 16 || rh < 16 {
            continue;
        }
        let mut sub = vec![0u32; (rw * rh) as usize];
        for y in 0..rh {
            let s = ((ry + y) * w + rx) as usize;
            let d = (y * rw) as usize;
            sub[d..d + rw as usize].copy_from_slice(&pixels[s..s + rw as usize]);
        }
        let (mut view, vw, vh) = oriented(&sub, rw, rh, g.transform);
        let path = dir.join(format!("{}.png", g.name));
        write_png(&mut view, vw, vh, &path)?;
        written.push(path);
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom(name: &str, x: f64, y: f64, w: f64, h: f64, scale: f64) -> OutputGeom {
        OutputGeom {
            name: name.into(),
            rect: Rect {
                x,
                y,
                width: w,
                height: h,
            },
            scale,
            transform: Transform::Normal,
        }
    }

    #[test]
    fn union_spans_every_output() {
        let g = [
            geom("A", 0.0, 0.0, 1564.0, 1043.0, 1.0),
            geom("B", 1564.0, 0.0, 1920.0, 1080.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        assert_eq!((u.minx, u.miny), (0.0, 0.0));
        assert_eq!((u.wl, u.hl), (3484.0, 1080.0));
        assert_eq!(u.smax, 1.0);
        assert_eq!(u.canvas(), (3484, 1080));
    }

    #[test]
    fn smax_is_the_highest_scale_and_scales_the_canvas() {
        let g = [
            geom("A", 0.0, 0.0, 1000.0, 1000.0, 1.44),
            geom("B", 1000.0, 0.0, 1000.0, 1000.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        assert_eq!(u.smax, 1.44);
        assert_eq!(u.canvas(), (2880, 1440));
    }

    #[test]
    fn offsets_and_negative_origins_are_handled() {
        let g = [
            geom("A", -500.0, -200.0, 500.0, 400.0, 1.0),
            geom("B", 0.0, 0.0, 800.0, 600.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        assert_eq!((u.minx, u.miny), (-500.0, -200.0));
        assert_eq!((u.wl, u.hl), (1300.0, 800.0));
        // B's source starts at its offset from the union origin.
        assert_eq!(u.device_rect(&g[1], u.canvas()), (500, 200, 800, 600));
    }

    #[test]
    fn source_rect_is_the_device_sub_rect() {
        let g = [
            geom("A", 0.0, 0.0, 1000.0, 1000.0, 2.0),
            geom("B", 1000.0, 0.0, 1000.0, 1000.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        assert_eq!(u.source(&g[0]), (0.0, 0.0, 2000.0, 2000.0));
        assert_eq!(u.source(&g[1]), (2000.0, 0.0, 2000.0, 2000.0));
        assert_eq!(u.device_rect(&g[1], u.canvas()), (2000, 0, 2000, 2000));
    }

    #[test]
    fn aim_normalizes_to_the_union() {
        let g = [
            geom("A", 0.0, 0.0, 1000.0, 500.0, 1.0),
            geom("B", 1000.0, 0.0, 1000.0, 500.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        assert_eq!(u.aim((1000.0, 250.0)), (0.5, 0.5));
        assert_eq!(u.aim((0.0, 0.0)), (0.0, 0.0));
        assert_eq!(u.aim((2000.0, 500.0)), (1.0, 1.0));
    }

    #[test]
    fn damage_intersects_and_translates() {
        // A damage box straddling the seam shows up on both outputs' sub-rects.
        let a = (1900, 100, 200, 100); // changed pixels in canvas coords
        let left = (0, 0, 2000, 1000);
        let right = (2000, 0, 2000, 1000);
        assert_eq!(intersect(a, left), Some((1900, 100, 100, 100)));
        assert_eq!(intersect(a, right), Some((2000, 100, 100, 100)));
        // Disjoint boxes do not overlap.
        assert_eq!(intersect((0, 0, 10, 10), (100, 100, 10, 10)), None);
    }

    #[test]
    fn render_scale_shrinks_the_canvas_but_not_the_aim() {
        let g = [geom("A", 0.0, 0.0, 2000.0, 1000.0, 1.0)];
        let mut u = Union::of(&g).unwrap();
        u.smax *= 0.5;
        assert_eq!(u.canvas(), (1000, 500));
        assert_eq!(u.source(&g[0]), (0.0, 0.0, 1000.0, 500.0));
        // Aim is in logical fractions, so a coarser canvas does not move it.
        assert_eq!(u.aim((1000.0, 500.0)), (0.5, 0.5));
    }

    #[test]
    fn a_single_output_degenerates_to_itself() {
        let g = [geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0)];
        let u = Union::of(&g).unwrap();
        assert_eq!(u.canvas(), (1920, 1080));
        assert_eq!(u.device_rect(&g[0], u.canvas()), (0, 0, 1920, 1080));
        assert_eq!(u.aim((960.0, 540.0)), (0.5, 0.5));
    }

    #[test]
    fn layout_spec_parses() {
        let g = parse_layout("eDP-1:0,0,1564,1043,1.44;DP-1:1564,0,1920,1080,1,90").unwrap();
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].scale, 1.44);
        assert_eq!(g[1].transform, Transform::Rot90);
        assert!(parse_layout("").is_err());
        assert!(parse_layout("bad").is_err());
    }

    #[test]
    fn rotation_swaps_dimensions() {
        let src = vec![1, 2, 3, 4, 5, 6]; // 3 wide, 2 tall
        let (_, w, h) = oriented(&src, 3, 2, Transform::Rot90);
        assert_eq!((w, h), (2, 3));
        let (_, w, h) = oriented(&src, 3, 2, Transform::Rot180);
        assert_eq!((w, h), (3, 2));
    }
}
