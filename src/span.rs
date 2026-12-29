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
//! is on its way. It also takes "detail auto|full|light", which the supervisor
//! does not send yet: it sets the detail on the canvas there is.
//!
//! When frames take too long the governor has the whole canvas drawn coarser,
//! and each output's viewport stretches its part back to the monitor.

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

use crate::config::{Detail, Layer};
use crate::palette::Palette;
use crate::render::{Governor, cpu_time, frame_gap};
use crate::scene::{Scene, Slot, write_png};
use crate::sway::{Ipc, Output, Rect};

pub struct Options {
    pub scene: String,
    pub layer: Layer,
    pub frozen: bool,
    pub pointer: bool,
    /// Render resolution as a fraction of native device pixels (0.1..=1.0).
    pub scale: f32,
    /// Whether to draw coarser than that when frames take too long.
    pub detail: Detail,
    /// The time between frames once the aim has been still for a while.
    pub idle: Option<Duration>,
    /// Draw in these colours instead of the scene's own.
    pub palette: Option<Palette>,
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

    /// The whole canvas size, in device pixels. Rounded up: rounded to the
    /// nearest, an output at the far edge could reach past it by a fraction of
    /// a pixel, and the compositor ends a client whose viewport does that.
    pub fn canvas(&self) -> (i32, i32) {
        (
            (self.wl * self.smax).ceil() as i32,
            (self.hl * self.smax).ceil() as i32,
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

    /// The exact sub-rectangle again, measured from the corner of `dev`, the
    /// output's own buffer, and kept inside it.
    pub fn source_in(&self, g: &OutputGeom, dev: (i32, i32, i32, i32)) -> (f64, f64, f64, f64) {
        let (sx, sy, sw, sh) = self.source(g);
        let (x, y) = ((sx - f64::from(dev.0)).max(0.0), (sy - f64::from(dev.1)).max(0.0));
        (x, y, sw.min(f64::from(dev.2) - x), sh.min(f64::from(dev.3) - y))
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

/// The union to draw at when a pixel is drawn for `coarse` of the canvas's own:
/// the governor's way of making a frame cheaper. A canvas that is small already
/// is left as it is.
pub fn coarsened(native: Union, coarse: f32) -> Union {
    let (w, h) = native.canvas();
    if w < 640 || h < 360 {
        return native;
    }
    Union {
        smax: native.smax / f64::from(coarse),
        ..native
    }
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

/// How long an output may leave a frame callback unanswered before the others
/// stop waiting for it. Sway sends none to a surface it is not showing: one
/// under a fullscreen window, or on a monitor that is switched off. Longer
/// than a frame on any real monitor, short enough not to be seen as a pause.
const ASLEEP_AFTER: Duration = Duration::from_millis(250);

/// One device-resolution shared-memory canvas the engine renders into.
struct Canvas {
    // Dropped before the mapping it points into; see Drop.
    slot: Option<Slot>,
    pixels: *mut u32,
    bytes: usize,
    /// One buffer per output, each a window onto that output's part of the
    /// pixels. A buffer attached to several surfaces has no defined release.
    buffers: Vec<wl_buffer::WlBuffer>,
    /// The outputs whose buffer the compositor has not released yet.
    held: Vec<bool>,
    /// Has had a full frame since the last rebuild, so its pixels are coherent.
    primed: bool,
}

impl Canvas {
    /// `parts` are the outputs' sub-rectangles of the `w`x`h` canvas.
    fn new(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<State>,
        index: usize,
        (w, h): (i32, i32),
        parts: &[(i32, i32, i32, i32)],
    ) -> Result<Self> {
        // A row to spare: a buffer is `stride * height` bytes from its offset,
        // so one that starts part-way along a row runs past the last one.
        let bytes = w as usize * (h as usize + 1) * 4;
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
        let buffers = parts
            .iter()
            .enumerate()
            .map(|(out, &(x, y, pw, ph))| {
                let offset = (y * w + x) * 4;
                pool.create_buffer(offset, pw, ph, w * 4, wl_shm::Format::Xrgb8888, qh, (index, out))
            })
            .collect();
        pool.destroy();
        // SAFETY: the mapping holds at least w*h pixels and outlives the slot (see Drop).
        let slot = unsafe { Slot::new(pixels, w, h)? };
        Ok(Self {
            slot: Some(slot),
            pixels,
            bytes,
            buffers,
            held: vec![false; parts.len()],
            primed: false,
        })
    }

    /// Nothing the compositor is showing still reads these pixels.
    fn free(&self, outs: &[Out]) -> bool {
        !self
            .held
            .iter()
            .zip(outs)
            .any(|(&held, o)| o.ready() && o.pulse.pins(held))
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        self.slot = None;
        for buffer in &self.buffers {
            buffer.destroy();
        }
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
    pulse: Pulse,
}

impl Out {
    fn ready(&self) -> bool {
        !self.closed && self.size.is_some()
    }

    /// Ready, and the compositor is presenting it.
    fn showing(&self) -> bool {
        self.ready() && !self.pulse.asleep
    }
}

/// The most canvases a renderer keeps: the one on show and one to draw into.
const CANVASES: usize = 2;

/// Whether to make another canvas for the frame that is due: none is free, and
/// there is room for one.
///
/// A compositor that copies a buffer when it is committed gives it straight
/// back, so the one canvas is free again by the next frame and the second,
/// which is the whole desktop in memory again, is never made. Sway's GPU
/// renderers do that. Its software renderer keeps a buffer until it is given
/// another, and so needs the second to draw into.
fn wants_another(free: Option<usize>, canvases: usize) -> bool {
    free.is_none() && canvases < CANVASES
}

/// What one output's frame callbacks say about it.
#[derive(Debug, Default, PartialEq)]
struct Pulse {
    /// When the frame callback that is still outstanding was asked for.
    asked: Option<Instant>,
    /// It stopped answering, so it is hidden: it gets nothing until it answers.
    asleep: bool,
    /// It missed frames, so the next one must repaint all of it.
    stale: bool,
}

impl Pulse {
    /// A frame went out, asking for a callback.
    fn sent(&mut self, at: Instant) {
        self.asked = Some(at);
        self.stale = false;
    }

    /// Whether a buffer this output has not released keeps its canvas from
    /// being drawn into. Not while the output is hidden, nor once it is back
    /// and owed a whole picture: what it shows then is out of date either way,
    /// and a compositor that keeps the buffer until it gets another would
    /// otherwise hold that canvas for good.
    fn pins(&self, held: bool) -> bool {
        held && !self.asleep && !self.stale
    }

    /// The callback came.
    fn answered(&mut self) {
        self.asked = None;
        if self.asleep {
            // It is being shown again, with whatever it had when it left.
            self.asleep = false;
            self.stale = true;
        }
    }
}

/// Whether the next frame may be drawn, given the outputs that are ready: some
/// output is awake, and none of those is still to answer for the last frame.
/// Outputs that have not answered for `ASLEEP_AFTER` are put to sleep first, so
/// a hidden one holds up the others only that long.
fn gate(pulses: &mut [&mut Pulse], now: Instant) -> bool {
    for p in pulses.iter_mut().filter(|p| !p.asleep) {
        if p.asked
            .is_some_and(|t| now.saturating_duration_since(t) >= ASLEEP_AFTER)
        {
            p.asleep = true;
        }
    }
    pulses.iter().any(|p| !p.asleep) && !pulses.iter().any(|p| !p.asleep && p.asked.is_some())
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
    /// When the aim last moved.
    moved: Instant,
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
            self.stir();
        }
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
    /// Draw at this detail from now on, on the canvas there is.
    Detail(Detail),
}

fn parse_order(line: &str) -> Option<Order> {
    let mut words = line.split_ascii_whitespace();
    let order = match words.next()? {
        "run" => Order::Run,
        "freeze" => Order::Freeze,
        "detail" => Order::Detail(<Detail as clap::ValueEnum>::from_str(words.next()?, false).ok()?),
        "aim" => {
            let mut number = || words.next()?.parse::<f32>().ok().filter(|n| n.is_finite());
            Order::Aim(number()?, number()?)
        }
        _ => return None,
    };
    words.next().is_none().then_some(order)
}

/// The canvas size and each output's part of it.
type Plan = ((i32, i32), Vec<(i32, i32, i32, i32)>);

/// Draw at another resolution from the next frame on: a new canvas of the new
/// size, and each output's window and viewport moved to match. None, and
/// nothing changed, if a canvas of that size would not do.
fn rebuild(
    state: &mut State,
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    union: Union,
) -> Result<Option<Plan>> {
    let canvas_size = union.canvas();
    let parts: Vec<_> = state
        .outs
        .iter()
        .map(|o| union.device_rect(&o.geom, canvas_size))
        .collect();
    if check_canvas(canvas_size).is_err() || parts.iter().any(|p| p.2 < 1 || p.3 < 1) {
        return Ok(None);
    }
    // The viewport's new source waits, as the new buffer does, for the next
    // commit: the two always arrive together, so the source is never outside
    // the buffer it is applied to.
    state.canvases.clear();
    state.union = union;
    for (o, &dev) in state.outs.iter_mut().zip(&parts) {
        o.dev = dev;
        if o.size.is_some() {
            let (sx, sy, sw, sh) = union.source_in(&o.geom, dev);
            o.viewport.set_source(sx, sy, sw, sh);
        }
    }
    state.canvases.push(Canvas::new(shm, qh, 0, canvas_size, &parts)?);
    // Every output gets the whole of the new picture.
    state.refresh = true;
    Ok(Some((canvas_size, parts)))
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
    // That is the finest it gets. The governor draws coarser when frames take
    // too long, and back up to this when there is time to spare.
    let native = union;
    let mut governor = Governor::new(options.detail);
    let union = coarsened(native, governor.coarse());
    let mut canvas_size = union.canvas();
    check_canvas(canvas_size)?;

    let mut scene = Scene::open(&options.scene)?;
    scene.set_palette(options.palette.as_ref());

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
        moved: Instant::now(),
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

    // One Background surface per output we can match to a Sway output, each
    // showing this output's slice of the shared canvas.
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
        let dev = union.device_rect(g, canvas_size);
        if dev.2 < 1 || dev.3 < 1 {
            continue;
        }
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
        state.outs.push(Out {
            geom: g.clone(),
            surface,
            viewport,
            dev,
            size: None,
            closed: false,
            pulse: Pulse::default(),
        });
    }
    if state.outs.is_empty() {
        bail!("could not match any Wayland output to a Sway output");
    }

    // One canvas to begin with; a second only for a compositor that needs it.
    let mut parts: Vec<_> = state.outs.iter().map(|o| o.dev).collect();
    state
        .canvases
        .push(Canvas::new(&shm, &qh, 0, canvas_size, &parts)?);

    let stdin = std::io::stdin();
    rustix::io::ioctl_fionbio(&stdin, true)?;
    let mut input = Vec::new();
    let mut frozen = options.frozen;
    let mut drawn = false;
    let mut redraw = false;
    // When the last frame was started.
    let mut last: Option<Instant> = None;
    let mut closed = false;
    // The governor, or an order, wants another resolution.
    let mut relevel = false;

    while !closed {
        queue.dispatch_pending(&mut state)?;
        if !state.outs.is_empty() && state.outs.iter().all(|o| o.closed) {
            break;
        }

        if relevel {
            relevel = false;
            let wanted = coarsened(native, governor.coarse());
            if wanted != state.union
                && let Some((size, windows)) = rebuild(&mut state, &shm, &qh, wanted)?
            {
                (canvas_size, parts) = (size, windows);
            }
        }

        if state.refresh {
            state.refresh = false;
            redraw = true;
            for c in &mut state.canvases {
                c.primed = false;
            }
            state.awake = true;
        }

        // Worked out afresh each time round, so a move ends an idle wait early.
        let gap = frame_gap(scene.pace(), state.moved.elapsed(), options.idle);
        let next = last.map_or_else(Instant::now, |t| t + gap);
        let mut ready: Vec<&mut Pulse> = state
            .outs
            .iter_mut()
            .filter(|o| o.ready())
            .map(|o| &mut o.pulse)
            .collect();
        let open = gate(&mut ready, Instant::now());
        // An output that has just come back shows a picture from before it left.
        let catch_up = state.outs.iter().any(|o| o.showing() && o.pulse.stale);
        let due =
            open && (!drawn || redraw || catch_up || (!frozen && state.awake && Instant::now() >= next));
        let mut free = state.canvases.iter().position(|c| c.free(&state.outs));
        if due && wants_another(free, state.canvases.len()) {
            let index = state.canvases.len();
            state
                .canvases
                .push(Canvas::new(&shm, &qh, index, canvas_size, &parts)?);
            free = Some(index);
        }
        if due && let Some(ci) = free {
            let started = Instant::now();
            let cpu = cpu_time();
            let (x, y) = state.target();
            let awake = scene.aim(x, y);
            state.awake = awake;
            let State { outs, canvases, .. } = &mut state;
            let canvas = &mut canvases[ci];
            let whole = !drawn || redraw || !canvas.primed;
            if awake || whole || catch_up {
                let bounds = scene.render(canvas.slot.as_mut().context("canvas without a slot")?);
                let changed = (bounds.x, bounds.y, bounds.w, bounds.h);
                for (oi, o) in outs.iter_mut().enumerate().filter(|(_, o)| o.showing()) {
                    // In this output's own buffer, which starts at its corner.
                    let region = if whole || o.pulse.stale {
                        Some((0, 0, o.dev.2, o.dev.3))
                    } else if bounds.is_empty() {
                        None
                    } else {
                        intersect(changed, o.dev).map(|(x, y, w, h)| (x - o.dev.0, y - o.dev.1, w, h))
                    };
                    o.surface.attach(Some(&canvas.buffers[oi]), 0, 0);
                    if let Some((dx, dy, dw, dh)) = region {
                        o.surface.damage_buffer(dx, dy, dw, dh);
                    }
                    o.surface.frame(&qh, oi);
                    o.surface.commit();
                    canvas.held[oi] = true;
                    o.pulse.sent(started);
                }
                canvas.primed = true;
                redraw = false;
                last = Some(started);
                // A whole picture costs more than a frame usually does, so it
                // says nothing about what the frames cost.
                if !whole && governor.weigh(cpu_time().saturating_sub(cpu), scene.pace()) {
                    relevel = true;
                }
                if !drawn {
                    drawn = true;
                    state.awake = true;
                    connection.flush()?;
                    let mut out = std::io::stdout();
                    let _ = writeln!(out, "ready").and_then(|()| out.flush());
                }
            }
        }

        // What to wake up for, besides events: an output running out of time to
        // answer, and the next frame.
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        let mut by = |t: Instant| wake = Some(wake.map_or(t, |w| w.min(t)));
        let mut waiting = false;
        for o in state.outs.iter().filter(|o| o.showing()) {
            if let Some(t) = o.pulse.asked {
                waiting = true;
                by(t + ASLEEP_AFTER);
            }
        }
        let showing = state.outs.iter().any(Out::showing);
        let work = !drawn || redraw || (!frozen && state.awake);
        if showing && !waiting && work {
            // Waiting for a buffer is ended by its release event instead.
            match state.canvases.iter().any(|c| c.free(&state.outs)) {
                true => by(last.map_or(now, |t| t + gap)),
                false => by(now + Duration::from_secs(1)),
            }
        }
        let timeout = wake.map(|t| {
            let wait = t.saturating_duration_since(now);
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
                    Some(Order::Detail(detail)) => {
                        governor = Governor::new(detail);
                        relevel = true;
                    }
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
                state.stir();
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
                let (sx, sy, sw, sh) = state.union.source_in(&o.geom, o.dev);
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

impl Dispatch<wl_buffer::WlBuffer, (usize, usize)> for State {
    fn event(
        state: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        &(canvas, out): &(usize, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(c) = state.canvases.get_mut(canvas)
            && c.buffers.get(out) == Some(buffer)
        {
            c.held[out] = false;
        }
    }
}

/// A frame callback, carrying the index of the output that answered.
impl Dispatch<wl_callback::WlCallback, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        &index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(o) = state.outs.get_mut(index) {
            o.pulse.answered();
        }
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
    fn every_output_fits_inside_the_canvas() {
        // 1825 logical pixels at 1.25 are 2281.25 device pixels: rounded to the
        // nearest, the canvas was a quarter pixel short of the second output.
        let g = [
            geom("A", 0.0, 0.0, 1024.0, 576.0, 1.25),
            geom("B", 1024.0, 0.0, 801.0, 600.0, 1.0),
        ];
        let u = Union::of(&g).unwrap();
        let canvas = u.canvas();
        assert_eq!(canvas, (2282, 750));
        for o in &g {
            let (sx, sy, sw, sh) = u.source(o);
            assert!(
                sx + sw <= f64::from(canvas.0) && sy + sh <= f64::from(canvas.1),
                "{}",
                o.name
            );
            // And inside the output's own buffer, measured from its corner.
            let dev = u.device_rect(o, canvas);
            let (x, y, w, h) = u.source_in(o, dev);
            assert!(x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0, "{}", o.name);
            assert!(
                x + w <= f64::from(dev.2) && y + h <= f64::from(dev.3),
                "{}",
                o.name
            );
        }
        assert_eq!(
            u.source_in(&g[1], u.device_rect(&g[1], canvas)),
            (0.0, 0.0, 1001.25, 750.0)
        );
    }

    #[test]
    fn orders_set_the_detail() {
        assert_eq!(parse_order("detail light"), Some(Order::Detail(Detail::Light)));
        assert_eq!(parse_order("detail auto"), Some(Order::Detail(Detail::Auto)));
        assert_eq!(parse_order("detail full"), Some(Order::Detail(Detail::Full)));
        for bad in ["detail", "detail fine", "detail light now", "detail Light"] {
            assert_eq!(parse_order(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_governor_coarsens_the_whole_canvas() {
        let g = [
            geom("A", 0.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("B", 1920.0, 0.0, 2560.0, 1440.0, 1.0),
        ];
        let native = Union::of(&g).unwrap();
        assert_eq!(coarsened(native, 1.0), native);
        assert_eq!(coarsened(native, 2.0).canvas(), (2240, 720));
        assert_eq!(coarsened(native, 3.0).canvas(), (1494, 480));
        // The desktop is the same one: only its resolution changes.
        let light = coarsened(native, 2.0);
        assert_eq!(
            (light.minx, light.miny, light.wl, light.hl),
            (0.0, 0.0, 4480.0, 1440.0)
        );
        assert_eq!(light.aim((2240.0, 720.0)), native.aim((2240.0, 720.0)));
        // A canvas that is small already, by its render scale or its monitor,
        // is not made smaller still.
        let mut small = native;
        small.smax = 0.1;
        assert_eq!(coarsened(small, 3.0), small);
        let little = Union::of(&[geom("C", 0.0, 0.0, 600.0, 400.0, 1.0)]).unwrap();
        assert_eq!(coarsened(little, 2.0), little);
    }

    #[test]
    fn every_level_keeps_each_output_inside_the_canvas() {
        // Three monitors of unlike size and scale, at every level the governor
        // has and a few render scales: what each viewport is given has to fit
        // the output's own buffer, or the compositor ends the renderer.
        let g = [
            geom("A", 0.0, 0.0, 1707.0, 960.0, 1.5),
            geom("B", 1707.0, 0.0, 1920.0, 1080.0, 1.0),
            geom("C", 3627.0, 120.0, 1280.0, 800.0, 1.25),
        ];
        for coarse in crate::render::SCALES {
            for scale in [0.37, 0.5, 0.93, 1.0] {
                let mut native = Union::of(&g).unwrap();
                native.smax *= scale;
                let u = coarsened(native, coarse);
                let canvas = u.canvas();
                check_canvas(canvas).unwrap();
                for o in &g {
                    let at = format!("{} at {coarse} and {scale}", o.name);
                    let dev = u.device_rect(o, canvas);
                    let (x, y, w, h) = u.source_in(o, dev);
                    assert!(dev.2 >= 1 && dev.3 >= 1, "{at}");
                    assert!(x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0, "{at}");
                    assert!(x + w <= f64::from(dev.2) && y + h <= f64::from(dev.3), "{at}");
                    assert!(dev.0 + dev.2 <= canvas.0 && dev.1 + dev.3 <= canvas.1, "{at}");
                }
            }
        }
    }

    #[test]
    fn a_render_scale_keeps_the_output_inside_the_canvas() {
        // 1920 at 0.37 is 710.4 pixels: most render scales leave a fraction.
        let g = [geom("A", 0.0, 0.0, 1920.0, 1200.0, 1.0)];
        for scale in [0.1, 0.33, 0.37, 0.5, 0.75, 0.93, 1.0] {
            let mut u = Union::of(&g).unwrap();
            u.smax *= scale;
            let canvas = u.canvas();
            // The exact rectangle fits, so nothing is cut off or stretched...
            let (sx, sy, sw, sh) = u.source(&g[0]);
            assert!(
                sx + sw <= f64::from(canvas.0) && sy + sh <= f64::from(canvas.1),
                "{scale}"
            );
            // ...and what the viewport is given fits the output's own buffer.
            let dev = u.device_rect(&g[0], canvas);
            let (x, y, w, h) = u.source_in(&g[0], dev);
            assert_eq!((w, h), (sw, sh), "{scale}");
            assert!(x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0, "{scale}");
            assert!(x + w <= f64::from(dev.2) && y + h <= f64::from(dev.3), "{scale}");
            assert!(dev.0 + dev.2 <= canvas.0 && dev.1 + dev.3 <= canvas.1, "{scale}");
        }
    }

    #[test]
    fn a_second_canvas_is_made_only_when_the_first_is_kept() {
        assert!(!wants_another(Some(0), 1), "the compositor gave the canvas back");
        assert!(wants_another(None, 1), "the compositor still holds it");
        assert!(!wants_another(None, CANVASES), "both are held: wait for one");
        assert!(!wants_another(Some(1), CANVASES));
        assert!(wants_another(None, 0));
    }

    #[test]
    fn a_hidden_output_holds_the_others_up_only_briefly() {
        let start = Instant::now();
        let (mut a, mut b) = (Pulse::default(), Pulse::default());
        assert!(!gate(&mut [], start), "nothing to draw for");
        assert!(gate(&mut [&mut a, &mut b], start));

        // A frame goes out to both; only one answers.
        a.sent(start);
        b.sent(start);
        assert!(!gate(&mut [&mut a, &mut b], start));
        a.answered();
        let soon = start + ASLEEP_AFTER - Duration::from_millis(1);
        assert!(!gate(&mut [&mut a, &mut b], soon), "the other may just be slow");
        assert!(gate(&mut [&mut a, &mut b], start + ASLEEP_AFTER));
        assert!(b.asleep && !a.asleep);

        // The sleeper is left alone, and no longer counted.
        a.sent(start + ASLEEP_AFTER);
        a.answered();
        assert!(gate(&mut [&mut a, &mut b], start + ASLEEP_AFTER * 9));

        // Its answer, when it comes, wakes it owing a whole picture.
        b.answered();
        let woken = Pulse {
            asked: None,
            asleep: false,
            stale: true,
        };
        assert_eq!(b, woken);
        b.sent(start + ASLEEP_AFTER * 9);
        assert!(!b.stale);
    }

    #[test]
    fn an_output_that_was_hidden_does_not_keep_its_old_canvas() {
        let start = Instant::now();
        let mut p = Pulse::default();
        assert!(!p.pins(false));
        p.sent(start);
        assert!(p.pins(true), "a buffer on show must not be drawn over");
        gate(&mut [&mut p], start + ASLEEP_AFTER);
        assert!(p.asleep && !p.pins(true), "hidden");
        p.answered();
        assert!(
            !p.pins(true),
            "back, but showing an old picture until the next frame"
        );
        p.sent(start + ASLEEP_AFTER);
        assert!(p.pins(true), "showing the new frame");
    }

    #[test]
    fn with_every_output_hidden_nothing_is_drawn() {
        let start = Instant::now();
        let mut only = Pulse::default();
        only.sent(start);
        assert!(!gate(&mut [&mut only], start + ASLEEP_AFTER));
        assert!(only.asleep);
        only.answered();
        assert!(gate(&mut [&mut only], start + ASLEEP_AFTER));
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
