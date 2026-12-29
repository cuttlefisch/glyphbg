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
fn snapshot_takes_a_palette() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("c.toml");
    std::fs::write(
        &config,
        "[palettes.mine]\nbg = '#101010'\nfg = '#f0f0f0'\nred = '#ff0000'\nyellow = '#ffff00'\n\
         green = '#00ff00'\naqua = '#00ffff'\nblue = '#0000ff'\npurple = '#ff00ff'",
    )
    .unwrap();
    let (config, file) = (config.to_str().unwrap(), dir.path().join("ink.png"));
    let shot = |palette: &str| {
        let size = ["--width", "320", "--height", "240", "--ticks", "2"];
        let mut args = vec!["-c", config, "snapshot", "ink", file.to_str().unwrap()];
        args.extend(size);
        args.extend(["--palette", palette]);
        glyphbg(&args)
    };
    for name in ["gruvbox", "gruvbox-light", "mine", "none"] {
        let out = shot(name);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let out = shot("nope");
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("gruvbox") && said.contains("mine"), "{said}");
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
