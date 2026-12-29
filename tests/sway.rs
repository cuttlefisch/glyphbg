// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end tests against a real, headless Sway with two monitors.
//! They need sway, swaybg, grim and foot, so they only run when asked:
//!
//!     cargo test --test sway -- --ignored

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, EventQueue, delegate_noop};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

const SWAY_CONFIG: &str = "
output HEADLESS-1 resolution 1280x720 position 0 0
output HEADLESS-2 resolution 800x600 position 1280 0
output * bg #203040 solid_color
focus_follows_mouse no
";
/// The colour swaybg paints.
const SWAYBG: [u8; 3] = [0x20, 0x30, 0x40];
/// The same monitors with no wallpaper from Sway, so that a surface on the
/// background layer shows whichever Sway this is.
const BARE_SWAY_CONFIG: &str = "
output HEADLESS-1 resolution 1280x720 position 0 0
output HEADLESS-2 resolution 800x600 position 1280 0
focus_follows_mouse no
";
/// Both monitors, as a grim area.
const DESKTOP: &str = "0,0 2080x720";

struct Session {
    dir: tempfile::TempDir,
    children: Vec<Child>,
    display: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        for c in self.children.iter_mut().rev() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn eventually(what: &str, mut test: impl FnMut() -> bool) {
    let start = Instant::now();
    while !test() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl Session {
    fn start(config: &str) -> Self {
        Self::start_as(config, Path::new(env!("CARGO_BIN_EXE_glyphbg")))
    }

    /// Start the wallpaper from the given copy of the binary.
    fn start_as(config: &str, binary: &Path) -> Self {
        let mut s = Self::boot(config, SWAY_CONFIG);
        eventually("swaybg draws", || {
            s.pixel(10, 10) == SWAYBG && s.pixel(1290, 10) == SWAYBG
        });
        let daemon = s
            .command(binary)
            .arg("-c")
            .arg(s.path("glyphbg.toml"))
            .spawn()
            .unwrap();
        s.children.push(daemon);
        eventually("the wallpaper draws", || {
            s.pixel(10, 10) != SWAYBG && s.pixel(1290, 10) != SWAYBG
        });
        s
    }

    /// A Sway with no wallpaper of its own and no glyphbg running.
    fn bare(config: &str) -> Self {
        Self::boot(config, BARE_SWAY_CONFIG)
    }

    /// Start Sway alone, with the glyphbg configuration written beside it.
    fn boot(config: &str, sway_config: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("power/AC")).unwrap();
        fs::create_dir_all(p.join("power/BAT0")).unwrap();
        fs::write(p.join("power/AC/type"), "Mains").unwrap();
        fs::write(p.join("power/BAT0/type"), "Battery").unwrap();
        fs::write(p.join("power/BAT0/status"), "Full").unwrap();
        fs::write(p.join("sway.conf"), sway_config).unwrap();
        fs::write(p.join("glyphbg.toml"), config).unwrap();
        let mut s = Self {
            dir,
            children: Vec::new(),
            display: String::new(),
        };
        s.plug(true);
        let sway = s
            .command("sway")
            .arg("-c")
            .arg(s.path("sway.conf"))
            .spawn()
            .expect("sway");
        s.children.push(sway);
        eventually("Sway starts", || {
            s.display = fs::read_dir(s.dir.path())
                .unwrap()
                .flatten()
                .map(|e| e.file_name().into_string().unwrap())
                .find(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
                .unwrap_or_default();
            !s.display.is_empty()
                && s.command("swaymsg")
                    .args(["-t", "get_version"])
                    .status()
                    .unwrap()
                    .success()
        });
        // Which monitor has focus at first depends on the Sway version.
        s.sway("focus output HEADLESS-1");
        s
    }

    /// Run `glyphbg screensaver` as a screen locker would: with nothing to
    /// read, and nobody to tell it anything.
    fn screensaver(&mut self) {
        let saver = self
            .command(env!("CARGO_BIN_EXE_glyphbg"))
            .arg("-c")
            .arg(self.path("glyphbg.toml"))
            .arg("screensaver")
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        self.children.push(saver);
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut c = Command::new(program);
        c.env("XDG_RUNTIME_DIR", self.dir.path())
            .env("SWAYSOCK", self.path("sway.sock"))
            .env("GLYPHBG_POWER_DIR", self.path("power"))
            .env("GLYPHBG_POWER_POLL_MS", "100")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "2")
            .env_remove("DISPLAY")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match self.display.is_empty() {
            true => c.env_remove("WAYLAND_DISPLAY"),
            false => c.env("WAYLAND_DISPLAY", &self.display),
        };
        c
    }

    fn sway(&self, command: &str) {
        assert!(
            self.command("swaymsg").arg(command).status().unwrap().success(),
            "{command}"
        );
    }

    fn glyphbg(&self, args: &[&str]) -> String {
        let out = self
            .command(env!("CARGO_BIN_EXE_glyphbg"))
            .args(args)
            .stdout(Stdio::piped())
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    fn shot(&self, area: &str) -> Vec<u8> {
        let out = self
            .command("grim")
            .args(["-g", area, "-t", "ppm", "-"])
            .stdout(Stdio::piped())
            .output()
            .expect("grim");
        out.stdout
    }

    fn pixel(&self, x: i32, y: i32) -> [u8; 3] {
        let shot = self.shot(&format!("{x},{y} 1x1"));
        shot.get(shot.len().saturating_sub(3)..)
            .and_then(|p| p.try_into().ok())
            .unwrap_or_default()
    }

    /// The colour most of an area has.
    fn ground(&self, area: &str) -> [u8; 3] {
        let shot = self.shot(area);
        // A binary PPM: three header lines, then three bytes a pixel.
        let header: usize = shot
            .split_inclusive(|b| *b == b'\n')
            .take(3)
            .map(<[u8]>::len)
            .sum();
        let mut counts = std::collections::HashMap::<[u8; 3], usize>::new();
        let body = &shot[header.min(shot.len())..];
        for i in 0..body.len() / 3 {
            *counts
                .entry([body[3 * i], body[3 * i + 1], body[3 * i + 2]])
                .or_default() += 1;
        }
        counts
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(c, _)| c)
            .unwrap_or_default()
    }

    fn screen(&self) -> Vec<u8> {
        self.shot("0,0 1280x720")
    }

    fn is_moving(&self) -> bool {
        self.moves("0,0 1280x720")
    }

    fn moves(&self, area: &str) -> bool {
        let before = self.shot(area);
        std::thread::sleep(Duration::from_millis(700));
        before != self.shot(area)
    }

    /// Where Sway has put an output, as a grim area: "x,y WxH".
    fn area(&self, output: &str) -> String {
        let out = self
            .command("swaymsg")
            .args(["-t", "get_outputs", "--raw"])
            .stdout(Stdio::piped())
            .output()
            .expect("swaymsg");
        let outputs: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
        let found = outputs
            .as_array()
            .into_iter()
            .flatten()
            .find(|o| o["name"] == output);
        let r = &found.unwrap_or_else(|| panic!("no output {output}"))["rect"];
        format!("{},{} {}x{}", r["x"], r["y"], r["width"], r["height"])
    }

    /// This session's renderers: where each is under /proc, and its command line.
    fn renderer_processes(&self) -> Vec<(PathBuf, String)> {
        let ours = format!("XDG_RUNTIME_DIR={}", self.dir.path().display());
        let mut found = Vec::new();
        for process in fs::read_dir("/proc").unwrap().flatten() {
            let read = |file: &str| fs::read(process.path().join(file)).unwrap_or_default();
            if !read("environ").split(|b| *b == 0).any(|v| v == ours.as_bytes()) {
                continue;
            }
            let line = read("cmdline");
            let args: Vec<_> = line.split(|b| *b == 0).map(String::from_utf8_lossy).collect();
            if matches!(args.get(1).map(AsRef::as_ref), Some("span" | "render")) {
                found.push((process.path(), args.join(" ")));
            }
        }
        found
    }

    /// The command lines of this session's renderers.
    fn renderers(&self) -> Vec<String> {
        let found = self.renderer_processes();
        found.into_iter().map(|(_, line)| line).collect()
    }

    /// The size in bytes of each frame an output's renderer holds, as mapped:
    /// four bytes a pixel, to the next whole page. See `frame`.
    fn frames(&self, output: &str) -> Vec<usize> {
        self.frames_of(&format!("--output {output} "))
    }

    /// Stop the wallpaper and run a span renderer of `castle` in its place, at
    /// full detail, with its orders in the test's hand.
    fn span_by_hand(&mut self) -> std::process::ChildStdin {
        // On the layer the supervisor chose: which one shows above Sway's own
        // wallpaper depends on the Sway version.
        let theirs = self.renderers().pop().expect("a span renderer");
        let mut words = theirs.split(' ').skip_while(|word| *word != "--layer");
        let layer = words.nth(1).expect("its layer").to_owned();
        self.glyphbg(&["quit"]);
        eventually("the wallpaper is gone", || {
            self.renderers().is_empty() && self.pixel(10, 10) == SWAYBG
        });
        let mut renderer = self
            .command(env!("CARGO_BIN_EXE_glyphbg"))
            .args(["span", "--scene", "castle", "--detail", "full"])
            .args(["--layer", &layer])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let orders = renderer.stdin.take().unwrap();
        self.children.push(renderer);
        orders
    }

    /// The span renderer has canvases, and each is of this size.
    fn canvases_are(&self, size: usize) -> bool {
        let made = self.canvases();
        !made.is_empty() && made.iter().all(|c| *c == size)
    }

    /// The same for the span renderer's canvases. See `canvas`.
    fn canvases(&self) -> Vec<usize> {
        self.frames_of(" span ")
    }

    fn frames_of(&self, renderer: &str) -> Vec<usize> {
        let mut sizes = Vec::new();
        for (process, line) in self.renderer_processes() {
            if !line.contains(renderer) {
                continue;
            }
            let maps = fs::read_to_string(process.join("maps")).unwrap_or_default();
            // "7f2c1a000000-7f2c1a384000 rw-s 00000000 00:01 2053 /memfd:glyphbg (deleted)"
            for map in maps.lines().filter(|l| l.contains("/memfd:glyphbg")) {
                let range = map.split(' ').next().and_then(|r| r.split_once('-'));
                let address = |hex: &str| usize::from_str_radix(hex, 16).ok();
                if let Some((Some(from), Some(to))) = range.map(|(a, b)| (address(a), address(b))) {
                    sizes.push(to - from);
                }
            }
        }
        sizes
    }

    fn plug(&self, online: bool) {
        fs::write(self.path("power/AC/online"), if online { "1" } else { "0" }).unwrap();
    }

    fn wait_status(&self, text: &str) {
        eventually(text, || self.glyphbg(&["status"]).contains(text));
    }
}

/// What `Session::frames` reports for a frame of this many pixels.
fn frame(w: usize, h: usize) -> usize {
    (w * h * 4).next_multiple_of(4096)
}

/// What `Session::canvases` reports for a span canvas of this many pixels: it
/// has a row to spare.
fn canvas(w: usize, h: usize) -> usize {
    (w * (h + 1) * 4).next_multiple_of(4096)
}

/// Headless Sway has no mouse, so plug in a virtual one.
struct Mouse {
    queue: EventQueue<Nothing>,
    pointer: ZwlrVirtualPointerV1,
}

struct Nothing;
delegate_noop!(Nothing: ZwlrVirtualPointerManagerV1);
delegate_noop!(Nothing: ZwlrVirtualPointerV1);
impl Dispatch<WlRegistry, GlobalListContents> for Nothing {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
    }
}

impl Mouse {
    fn new(s: &Session) -> Self {
        let socket = std::os::unix::net::UnixStream::connect(s.path(&s.display)).unwrap();
        let connection = Connection::from_socket(socket).unwrap();
        let (globals, queue) = registry_queue_init::<Nothing>(&connection).unwrap();
        let qh = queue.handle();
        let manager: ZwlrVirtualPointerManagerV1 = globals.bind(&qh, 1..=1, ()).unwrap();
        let pointer = manager.create_virtual_pointer(None, &qh, ());
        Self { queue, pointer }
    }

    /// Move to a position in the 2080x720 layout.
    fn go(&mut self, x: u32, y: u32) {
        self.pointer.motion_absolute(0, x, y, 2080, 720);
        self.pointer.frame();
        self.queue.roundtrip(&mut Nothing).unwrap();
    }
}

#[test]
#[ignore = "needs Sway"]
fn freezes_on_battery_and_resumes_on_mains() {
    let s = Session::start("scene = 'castle'"); // never rests by itself
    assert!(s.is_moving());
    s.plug(false);
    s.wait_status("power: battery");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!s.is_moving(), "still moving on battery");
    assert_ne!(s.pixel(10, 10), SWAYBG, "the picture should stay up");
    s.plug(true);
    s.wait_status("power: mains");
    assert!(s.is_moving());
}

#[test]
#[ignore = "needs Sway"]
fn the_screensaver_keeps_a_resting_scene_moving() {
    // Both stop once they have caught up with what they watch, and nothing
    // here gives them an aim, a mouse or anything to read. `eye` also calls a
    // small enough move no move at all; at its full 60 frames a second the
    // drift is that slow nine seconds in, where it first turns back.
    for scene in ["ink", "eye"] {
        let mut s = Session::bare(&format!("scene = '{scene}'\nidle_fps = 0"));
        s.screensaver();
        eventually("the screensaver draws", || s.moves(DESKTOP));
        // Well past the four seconds a scene takes to catch up with a still
        // aim, and past that first turn.
        for checks in 0..18 {
            assert!(s.moves(DESKTOP), "{scene} came to rest after {checks} checks");
        }
    }
}

#[test]
#[ignore = "needs Sway"]
fn the_screensaver_holds_still_on_battery() {
    let mut s = Session::bare("scene = 'ink'");
    let empty = s.shot(DESKTOP);
    s.plug(false);
    s.screensaver();
    eventually("it draws a picture", || s.shot(DESKTOP) != empty);
    eventually("it holds still on battery", || !s.moves(DESKTOP));
    s.plug(true);
    eventually("it moves on mains", || s.moves(DESKTOP));
    s.plug(false);
    eventually("it holds still on battery again", || !s.moves(DESKTOP));
    assert_ne!(s.shot(DESKTOP), empty, "the picture should stay up");
}

#[test]
#[ignore = "needs Sway"]
fn hides_on_battery_when_asked() {
    let s = Session::start("on_battery = 'hide'");
    s.plug(false);
    eventually("the Sway wallpaper shows", || {
        s.pixel(10, 10) == SWAYBG && s.pixel(1290, 10) == SWAYBG
    });
    s.plug(true);
    eventually("the scene is back", || {
        s.pixel(10, 10) != SWAYBG && s.pixel(1290, 10) != SWAYBG
    });
}

#[test]
#[ignore = "needs Sway"]
fn monitors_are_independent_and_hotplug() {
    let s = Session::start("scene = 'eye'\n[output.HEADLESS-2]\nscene = 'koi'");
    let status = s.glyphbg(&["status"]);
    assert!(status.contains("HEADLESS-1: eye (moving)") && status.contains("HEADLESS-2: koi (moving)"));
    s.sway("output HEADLESS-2 disable");
    eventually("the monitor is dropped", || {
        !s.glyphbg(&["status"]).contains("HEADLESS-2")
    });
    s.sway("output HEADLESS-2 enable");
    s.wait_status("HEADLESS-2: koi (moving)");
    s.sway("output HEADLESS-1 resolution 1024x768");
    s.wait_status("HEADLESS-1: eye (moving)");
    eventually("the new size is filled", || s.pixel(1000, 760) != SWAYBG);
}

#[test]
#[ignore = "needs Sway"]
fn survives_a_sway_reload() {
    let s = Session::start("scene = 'eye'");
    s.sway("reload");
    std::thread::sleep(Duration::from_secs(2));
    assert_ne!(s.pixel(10, 10), SWAYBG, "swaybg ended up on top");
}

#[test]
#[ignore = "needs Sway"]
fn looks_at_the_mouse() {
    let s = Session::start("scene = 'eye'");
    eventually("the eye comes to rest", || !s.is_moving());
    for _ in 0..2 {
        // Twice, because mice get unplugged.
        let before = s.screen();
        let mut mouse = Mouse::new(&s);
        std::thread::sleep(Duration::from_millis(300));
        mouse.go(1200, 700);
        eventually("the eye looks at the mouse", || {
            mouse.go(1201, 700);
            s.screen() != before
        });
        eventually("the eye settles on it", || !s.is_moving());
        let at_mouse = s.screen();
        drop(mouse);
        eventually("the eye looks away again", || s.screen() != at_mouse);
    }
}

#[test]
#[ignore = "needs Sway"]
fn every_monitor_looks_at_the_focused_window() {
    let mut s = Session::start("scene = 'eye'");
    let other = "1280,0 800x600";
    eventually("the eyes come to rest", || !s.is_moving());
    let before = s.shot(other);
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("the eye on the other monitor turns", || s.shot(other) != before);
}

#[test]
#[ignore = "needs Sway"]
fn rests_under_fullscreen() {
    let mut s = Session::start("scene = 'eye'");
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("the window goes fullscreen", || {
        s.command("swaymsg")
            .args(["fullscreen", "enable"])
            .status()
            .unwrap()
            .success()
            && s.glyphbg(&["status"]).contains("HEADLESS-1: eye (still)")
    });
    s.wait_status("HEADLESS-2: eye (moving)");
    s.sway("fullscreen disable");
    s.wait_status("HEADLESS-1: eye (moving)");
}

/// The second monitor, as a grim area.
const OTHER: &str = "1280,0 800x600";

#[test]
#[ignore = "needs Sway"]
fn span_moves_on_every_monitor() {
    let s = Session::start("scene = 'castle'\nspan = true"); // never rests by itself
    s.wait_status("span: castle (moving)");
    // Well past the first frames, which once were the only ones.
    std::thread::sleep(Duration::from_secs(1));
    assert!(s.is_moving(), "the first monitor stopped");
    assert!(s.moves(OTHER), "the second monitor stopped");
}

#[test]
#[ignore = "needs Sway"]
fn span_moves_on_beside_a_covered_monitor() {
    let mut s = Session::start("scene = 'castle'\nspan = true");
    eventually("both monitors move", || s.is_moving() && s.moves(OTHER));
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("a fullscreen window covers the first monitor", || {
        s.command("swaymsg")
            .args(["fullscreen", "enable"])
            .status()
            .unwrap()
            .success()
            && !s.is_moving()
    });
    eventually("the second monitor moves on", || s.moves(OTHER));
    s.wait_status("span: castle (moving)");
    s.sway("kill");
    eventually("the first monitor moves again", || s.is_moving());
    assert!(s.moves(OTHER));
}

#[test]
#[ignore = "needs Sway"]
fn span_rests_with_every_monitor_covered() {
    let mut s = Session::start("scene = 'castle'\nspan = true");
    let fullscreen = |s: &Session| {
        s.command("swaymsg")
            .args(["fullscreen", "enable"])
            .status()
            .unwrap()
            .success()
    };
    // A fullscreen window on each monitor, as on a laptop with one screen.
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("a window covers the first monitor", || {
        fullscreen(&s) && !s.is_moving()
    });
    s.wait_status("span: castle (moving)");
    s.sway("focus output HEADLESS-2");
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("a window covers the second monitor", || {
        fullscreen(&s) && s.glyphbg(&["status"]).contains("span: castle (still)")
    });
    // Closed, not just taken out of fullscreen: tiled, it would still hide
    // the monitor, and a hidden surface is rightly not drawn.
    s.sway("kill");
    s.wait_status("span: castle (moving)");
    eventually("the second monitor moves again", || s.moves(OTHER));
}

#[test]
#[ignore = "needs Sway"]
fn span_takes_a_fractional_scale() {
    let s = Session::start("scene = 'castle'\nspan = true");
    // 1024 + 801 logical pixels at 1.25: a canvas that is not a whole number wide.
    s.sway("output HEADLESS-2 resolution 801x600 position 1024 0");
    s.sway("output HEADLESS-1 scale 1.25");
    eventually("the scene settles on the new layout", || {
        s.glyphbg(&["status"]).contains("span: castle (moving)") && s.moves("1024,0 801x600")
    });
    // A renderer that the compositor keeps ending is given up on.
    std::thread::sleep(Duration::from_secs(2));
    s.wait_status("span: castle (moving)");
    assert!(s.moves("1024,0 801x600"));
}

#[test]
#[ignore = "needs Sway"]
fn span_takes_a_render_scale_that_leaves_a_fraction() {
    // 2080 logical pixels at 0.37 are 769.6: the canvas is not a whole number wide.
    let s = Session::start("scene = 'castle'\nspan = true\nrender_scale = 0.37");
    // A renderer that the compositor keeps ending is given up on.
    std::thread::sleep(Duration::from_secs(2));
    s.wait_status("span: castle (moving)");
    assert!(s.is_moving() && s.moves(OTHER));
}

#[test]
#[ignore = "needs Sway"]
fn a_scene_is_drawn_in_its_palette() {
    const GRUVBOX_BG: [u8; 3] = [0x28, 0x28, 0x28];
    let s = Session::start("scene = 'ink'\n[scenes.ink]\npalette = 'gruvbox'");
    assert_eq!(s.ground("0,0 1280x720"), GRUVBOX_BG);
    assert_eq!(s.ground(OTHER), GRUVBOX_BG);
    // The palette is the ink scene's alone: another scene has its own colours.
    s.glyphbg(&["set", "castle"]);
    s.wait_status("HEADLESS-1: castle (moving)");
    eventually("the castle is drawn", || s.ground("0,0 1280x720") != GRUVBOX_BG);
    // And in span mode, for every scene.
    let s = Session::start("scene = 'castle'\nspan = true\npalette = 'gruvbox'");
    assert_eq!(s.ground("0,0 1280x720"), GRUVBOX_BG);
    assert_eq!(s.ground(OTHER), GRUVBOX_BG);
}

#[test]
#[ignore = "needs Sway"]
fn span_follows_a_monitor_going_and_coming() {
    let s = Session::start("scene = 'castle'\nspan = true");
    eventually("both monitors move", || s.is_moving() && s.moves(OTHER));
    s.sway("output HEADLESS-2 disable");
    // The scene is rebuilt for the one monitor that is left; a renderer that
    // cannot be is given up on after a few tries.
    std::thread::sleep(Duration::from_secs(2));
    s.wait_status("span: castle (moving)");
    eventually("the monitor that is left moves", || s.is_moving());
    s.sway("output HEADLESS-2 enable");
    eventually("both monitors move again", || s.is_moving() && s.moves(OTHER));
    s.wait_status("span: castle (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn span_fills_a_monitor_on_its_side() {
    let s = Session::start("scene = 'castle'\nspan = true");
    // 800x600 turned a quarter: 600 wide and 800 tall.
    s.sway("output HEADLESS-2 transform 90");
    const TURNED: &str = "1280,0 600x800";
    assert_eq!(s.area("HEADLESS-2"), TURNED);
    eventually("the turned monitor moves", || s.moves(TURNED) && s.is_moving());
    // To its last corner, which is below where the monitor used to end.
    assert_ne!(s.pixel(1280 + 595, 795), SWAYBG);
    assert_ne!(s.pixel(1280 + 5, 795), SWAYBG);
    s.wait_status("span: castle (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn span_fills_monitors_of_unlike_scale() {
    let s = Session::start("scene = 'castle'\nspan = true");
    // 800x600 at 1.5 is 533 and a third wide: not a whole number of pixels.
    s.sway("output HEADLESS-2 scale 1.5");
    const SCALED: &str = "1280,0 533x400";
    assert_eq!(s.area("HEADLESS-2"), SCALED);
    eventually("both monitors move", || s.moves(SCALED) && s.is_moving());
    assert_ne!(s.pixel(1280 + 530, 397), SWAYBG, "the far corner is not covered");
    std::thread::sleep(Duration::from_secs(2));
    s.wait_status("span: castle (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn span_covers_three_monitors_in_a_row() {
    let s = Session::start("scene = 'castle'\nspan = true");
    s.sway("create_output");
    s.sway("output HEADLESS-3 resolution 800x600 position 2080 0");
    const THIRD: &str = "2080,0 800x600";
    assert_eq!(s.area("HEADLESS-3"), THIRD);
    eventually("all three monitors move", || {
        s.is_moving() && s.moves(OTHER) && s.moves(THIRD)
    });
    s.wait_status("span: castle (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn span_takes_the_detail_setting() {
    // The two monitors are 2080x720 together; "light" draws half of that.
    let s = Session::start("scene = 'castle'\nspan = true\ndetail = 'light'");
    eventually("the canvas is half the desktop each way", || {
        let made = s.canvases();
        !made.is_empty() && made.iter().all(|c| *c == canvas(1040, 360))
    });
    eventually("both monitors move", || s.is_moving() && s.moves(OTHER));
    assert_ne!(s.pixel(1275, 715), SWAYBG);
    assert_ne!(s.pixel(1280 + 795, 595), SWAYBG);
    s.wait_status("span: castle (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn span_changes_its_resolution_while_it_runs() {
    // The governor does this when frames take too long. Here the renderer is
    // run by hand and told to, so that it happens when the test says.
    let mut s = Session::start("scene = 'castle'\nspan = true");
    let mut orders = s.span_by_hand();
    let mut tell = |order: &str| writeln!(orders, "{order}").unwrap();
    let all = |size: usize| s.canvases_are(size);
    let covered = || s.pixel(1275, 715) != SWAYBG && s.pixel(1280 + 795, 595) != SWAYBG;

    eventually("it draws the whole desktop", || {
        all(canvas(2080, 720)) && covered() && s.is_moving() && s.moves(OTHER)
    });
    for (detail, size) in [("light", canvas(1040, 360)), ("full", canvas(2080, 720))] {
        tell(&format!("detail {detail}"));
        eventually(&format!("it draws at {detail} detail, on both monitors"), || {
            all(size) && covered() && s.is_moving() && s.moves(OTHER)
        });
    }
    // Frozen, it still redraws for the new size: the same picture, coarser,
    // which is another picture on the screen. Then it stays still.
    tell("freeze");
    eventually("it stops", || !s.is_moving() && !s.moves(OTHER));
    let (first, other) = (s.shot("0,0 1280x720"), s.shot(OTHER));
    tell("detail light");
    eventually("frozen, it is redrawn smaller on both monitors", || {
        all(canvas(1040, 360)) && covered() && s.shot("0,0 1280x720") != first && s.shot(OTHER) != other
    });
    eventually("and stays still", || !s.is_moving() && !s.moves(OTHER));
    assert_eq!(s.renderers().len(), 1, "the renderer did not survive");
}

#[test]
#[ignore = "needs Sway"]
fn span_changes_its_resolution_beside_a_covered_monitor() {
    // A monitor under a fullscreen window is asleep: it is sent nothing. It
    // has to come back to the canvas as it is by then.
    let mut s = Session::start("scene = 'castle'\nspan = true");
    let mut orders = s.span_by_hand();
    eventually("it draws the whole desktop", || {
        s.canvases_are(canvas(2080, 720)) && s.is_moving() && s.moves(OTHER)
    });
    let foot = s.command("foot").spawn().expect("foot");
    s.children.push(foot);
    eventually("a fullscreen window covers the first monitor", || {
        s.command("swaymsg")
            .args(["fullscreen", "enable"])
            .status()
            .unwrap()
            .success()
            && !s.is_moving()
    });
    writeln!(orders, "detail light").unwrap();
    eventually("the second monitor moves on, drawn smaller", || {
        s.canvases_are(canvas(1040, 360)) && s.moves(OTHER)
    });
    s.sway("kill");
    eventually("the first monitor comes back, moving", || {
        s.is_moving() && s.moves(OTHER) && s.pixel(1275, 715) != SWAYBG
    });
    assert!(s.canvases_are(canvas(1040, 360)));
    assert_eq!(s.renderers().len(), 1, "the renderer did not survive");
}

#[test]
#[ignore = "needs Sway"]
fn span_takes_the_battery_scale_on_battery() {
    let s = Session::start(
        "scene = 'castle'\nspan = true\non_battery = 'run'\nrender_scale = 1.0\nbattery_render_scale = 0.5",
    );
    let scale = |want: &str| {
        let renderers = s.renderers();
        renderers.len() == 1 && renderers[0].contains(&format!("--scale {want} "))
    };
    eventually("the renderer draws at full scale", || scale("1"));
    s.plug(false);
    s.wait_status("power: battery");
    eventually("the renderer is restarted at the battery scale", || scale("0.5"));
    eventually("and goes on moving", || s.is_moving() && s.moves(OTHER));
    s.plug(true);
    s.wait_status("power: mains");
    eventually("back on mains it draws at full scale again", || scale("1"));
    eventually("and goes on moving", || s.is_moving());
}

#[test]
#[ignore = "needs Sway"]
fn a_scaled_monitor_is_drawn_in_its_own_pixels() {
    // Full detail, so that the governor does not choose the sizes.
    let s = Session::start("scene = 'castle'\ndetail = 'full'");
    let on_first = |line: &&String| line.contains("--output HEADLESS-1 ");
    eventually("each monitor has its two frames", || {
        s.frames("HEADLESS-1") == [frame(1280, 720); 2] && s.frames("HEADLESS-2") == [frame(800, 600); 2]
    });
    // A 1600x900 panel at 1.25 is 1280x720 to Sway, which is what the monitor
    // was before: drawn at that size it would be stretched by a quarter, and
    // soft. Only frames of the panel's own size are right.
    s.sway("output HEADLESS-1 resolution 1600x900 scale 1.25");
    assert_eq!(s.area("HEADLESS-1"), "0,0 1280x720");
    eventually("the monitor is drawn in its own pixels", || {
        s.frames("HEADLESS-1") == [frame(1600, 900); 2] && s.is_moving()
    });

    // A renderer that starts on a scaled monitor does the same.
    s.glyphbg(&["set", "shrine", "--output", "HEADLESS-1"]);
    eventually("a new renderer draws in them too", || {
        s.renderers()
            .iter()
            .filter(on_first)
            .all(|line| line.contains("--scene shrine "))
            && s.frames("HEADLESS-1") == [frame(1600, 900); 2]
    });

    // Turned a quarter as well: 720 wide and 1280 tall to Sway.
    s.sway("output HEADLESS-1 transform 90");
    const TURNED: &str = "0,0 720x1280";
    assert_eq!(s.area("HEADLESS-1"), TURNED);
    eventually(
        "turned, it is covered to its last corner in as many pixels",
        || s.pixel(715, 1275) != SWAYBG && s.moves(TURNED) && s.frames("HEADLESS-1") == [frame(900, 1600); 2],
    );
    s.wait_status("HEADLESS-1: shrine (moving)");
}

#[test]
#[ignore = "needs Sway"]
fn a_render_scale_applies_to_each_monitor() {
    let s = Session::start("scene = 'castle'\ndetail = 'full'\nrender_scale = 0.5");
    eventually("each monitor is drawn at half its size", || {
        s.frames("HEADLESS-1") == [frame(640, 360); 2] && s.frames("HEADLESS-2") == [frame(400, 300); 2]
    });
    // And still fills each monitor to its last corner.
    assert_ne!(s.pixel(1275, 715), SWAYBG);
    assert_ne!(s.pixel(1280 + 795, 595), SWAYBG);
    eventually("both monitors move", || s.is_moving() && s.moves(OTHER));
}

#[test]
#[ignore = "needs Sway"]
fn each_monitor_takes_the_battery_scale_on_battery() {
    let s = Session::start("scene = 'castle'\non_battery = 'run'\nbattery_render_scale = 0.5");
    let scale = |want: &str| {
        let renderers = s.renderers();
        renderers.len() == 2 && renderers.iter().all(|r| r.contains(&format!("--scale {want} ")))
    };
    eventually("both renderers draw at full scale", || scale("1"));
    s.plug(false);
    s.wait_status("power: battery");
    eventually("both are restarted at the battery scale", || scale("0.5"));
    eventually("and go on moving", || s.is_moving() && s.moves(OTHER));
    s.plug(true);
    s.wait_status("power: mains");
    eventually("back on mains they draw at full scale again", || scale("1"));
}

#[test]
#[ignore = "needs Sway"]
fn a_frozen_monitor_is_not_restarted_for_the_battery_scale() {
    let s = Session::start("scene = 'castle'\nbattery_render_scale = 0.5");
    eventually("both renderers are up", || s.renderers().len() == 2);
    s.plug(false);
    // By the time the status says so, any new renderer has been started.
    s.wait_status("HEADLESS-1: castle (still)");
    s.wait_status("HEADLESS-2: castle (still)");
    let renderers = s.renderers();
    assert!(
        renderers.iter().all(|r| r.contains("--scale 1 ")),
        "{renderers:?}"
    );
    assert_eq!(renderers.len(), 2, "{renderers:?}");
    s.plug(true);
    s.wait_status("power: mains");
    eventually("both go on from where they stopped", || {
        s.is_moving() && s.moves(OTHER)
    });
    assert!(s.renderers().iter().all(|r| r.contains("--scale 1 ")));
}

#[test]
#[ignore = "needs Sway"]
fn outlives_its_own_upgrade() {
    let home = tempfile::tempdir().unwrap();
    let binary = home.path().join("glyphbg");
    fs::copy(env!("CARGO_BIN_EXE_glyphbg"), &binary).unwrap();
    let s = Session::start_as("scene = 'eye'", &binary);
    // What `cargo install` and a package manager do, with the wallpaper running.
    fs::remove_file(&binary).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_glyphbg"), &binary).unwrap();
    // A new scene needs a new renderer.
    s.glyphbg(&["set", "castle"]);
    s.wait_status("HEADLESS-1: castle (moving)");
    eventually("the new scene draws", || s.is_moving());
}

#[test]
#[ignore = "needs Sway"]
fn commands_change_the_scene_and_quit() {
    let mut s = Session::start("scene = 'eye'");
    s.glyphbg(&["set", "koi", "--output", "HEADLESS-2"]);
    let status = s.glyphbg(&["status"]);
    assert!(status.contains("HEADLESS-1: eye") && status.contains("HEADLESS-2: koi"));
    s.glyphbg(&["next"]);
    s.wait_status("HEADLESS-1: skull");
    s.glyphbg(&["pause"]);
    s.wait_status("(paused)");
    assert_eq!(s.glyphbg(&["quit"]).trim(), "stopping");
    let mut daemon = s.children.pop().unwrap();
    eventually("the daemon exits", || {
        daemon.try_wait().unwrap().is_some_and(|c| c.success())
    });
    eventually("nothing is left on screen", || s.pixel(10, 10) == SWAYBG);
}

#[test]
#[ignore = "needs Sway"]
fn the_ready_made_sway_config_works() {
    let s = Session::start("scene = 'eye'");
    let include = s.path("include.conf");
    fs::write(&include, s.glyphbg(&["sway-config"])).unwrap();
    let validate = |extra: &str| {
        // On top of Sway's own default configuration, where clashes would show.
        let config = s.path("full.conf");
        let stock = fs::read_to_string("/etc/sway/config").unwrap();
        // The stock config may point `output * bg` at a wallpaper file that is
        // not installed on the test machine, which would fail validation for a
        // reason that has nothing to do with the bindings under test. Swap any
        // such line for a solid colour.
        let stock = stock
            .lines()
            .map(|line| {
                let words: Vec<&str> = line.split_whitespace().collect();
                match words.as_slice() {
                    ["output", name, "bg", ..] => format!("output {name} bg #000000 solid_color"),
                    _ => line.to_owned(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            &config,
            format!("{stock}\n{extra}\ninclude {}\n", include.display()),
        )
        .unwrap();
        let out = s
            .command("sway")
            .args(["--debug", "--validate", "--config"])
            .arg(&config)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        said.lines()
            .filter(|l| l.contains("Overwriting binding"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(validate(""), [""; 0], "clashes with the default configuration");
    assert_eq!(
        validate("bindsym $mod+Shift+b exec true").len(),
        1,
        "a clash goes unnoticed"
    );
}
