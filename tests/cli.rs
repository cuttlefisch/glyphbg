// SPDX-License-Identifier: GPL-3.0-or-later
use std::process::{Command, Output};

fn glyphbg(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_glyphbg"))
        .args(args)
        .env_remove("SWAYSOCK")
        .output()
        .unwrap()
}

#[test]
fn every_scene_draws_something() {
    let dir = tempfile::tempdir().unwrap();
    let list = glyphbg(&["list"]);
    let names = String::from_utf8(list.stdout).unwrap();
    assert!(names.lines().count() > 50);
    for name in names.lines() {
        let file = dir.path().join(format!("{name}.png"));
        let path = file.to_str().unwrap();
        let out = glyphbg(&[
            "snapshot", name, path, "--width", "640", "--height", "360", "--ticks", "3",
        ]);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // A blank 640x360 PNG compresses to about 1 kB.
        assert!(std::fs::metadata(&file).unwrap().len() > 3000, "{name} is blank");
    }
}

#[test]
fn errors_are_reported() {
    let out = glyphbg(&["status"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("SWAYSOCK"));
    assert!(!glyphbg(&["snapshot", "nope", "/dev/null"]).status.success());
    assert!(
        !glyphbg(&["snapshot", "eye", "/dev/null", "--width", "0"])
            .status
            .success()
    );
}

#[test]
fn check_reads_the_given_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("c.toml");
    let path = file.to_str().unwrap();
    std::fs::write(&file, "scene = 'koi'").unwrap();
    assert!(glyphbg(&["-c", path, "check"]).status.success());
    std::fs::write(&file, "scene = 'nope'").unwrap();
    assert!(!glyphbg(&["-c", path, "check"]).status.success());
    assert!(!glyphbg(&["-c", "/nonexistent", "check"]).status.success());
}
