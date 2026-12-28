// SPDX-License-Identifier: GPL-3.0-or-later
//! The mixer against a real sound server with made-up devices. Needs
//! pulseaudio and pactl, so it only runs when asked:
//!
//!     cargo test --test mixer -- --ignored

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    dir: tempfile::TempDir,
    children: Vec<Child>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for c in self.children.iter_mut().rev() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Server {
    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("XDG_RUNTIME_DIR", self.dir.path())
            .env("HOME", self.dir.path())
            .env_remove("PULSE_SERVER")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    fn mixer(&self) -> String {
        let out = self
            .command(env!("CARGO_BIN_EXE_glyphbg"))
            .arg("mixer")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while !self.mixer().contains(text) {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "no {text:?} in:\n{}",
                self.mixer()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
#[ignore = "needs PulseAudio"]
fn shows_devices_apps_and_levels() {
    let mut s = Server {
        dir: tempfile::tempdir().unwrap(),
        children: Vec::new(),
    };
    let no_server = s
        .command(env!("CARGO_BIN_EXE_glyphbg"))
        .arg("mixer")
        .output()
        .unwrap();
    assert!(!no_server.status.success());

    let server = s
        .command("pulseaudio")
        .args(["-n", "--daemonize=no", "--exit-idle-time=-1"])
        .args(["-L", "module-native-protocol-unix"])
        .args([
            "-L",
            "module-null-sink sink_name=desk sink_properties=device.description=Desk",
        ])
        .args(["-L", "module-null-source source_name=mic description=Webcam"])
        .spawn()
        .expect("pulseaudio");
    s.children.push(server);
    s.wait_for("Desk");
    let app = s
        .command("pacat")
        .args([
            "--client-name=Player",
            "--stream-name=Song",
            "--volume=32768",
            "/dev/zero",
        ])
        .spawn()
        .expect("pacat");
    s.children.push(app);
    s.wait_for("50%  Player: Song");
    assert!(s.mixer().contains("100%  Webcam"));
    assert!(!s.mixer().contains("Monitor of"), "monitors are not microphones");

    assert!(
        s.command("pactl")
            .args(["set-sink-mute", "desk", "1"])
            .status()
            .unwrap()
            .success()
    );
    s.wait_for("mute  Desk");
}
