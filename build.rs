// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo::rerun-if-changed=csrc");
    println!("cargo::rerun-if-changed=vendor/asciiwm");
    let cairo = pkg_config::Config::new()
        .atleast_version("1.12")
        .probe("cairo")
        .expect("cairo development files are required (see README)");
    let mut build = cc::Build::new();
    build
        .file("csrc/shim.c")
        .include("vendor/asciiwm")
        .includes(&cairo.include_paths)
        .flag_if_supported("-fno-math-errno")
        // The scenes are upstream's; their unused helpers are not ours to fix.
        .flag_if_supported("-Wno-unused-function")
        .flag_if_supported("-Wno-unused-variable")
        .flag_if_supported("-Wno-unused-parameter")
        .flag_if_supported("-Wno-sign-compare")
        .flag_if_supported("-Wno-missing-field-initializers");
    // Unoptimised scenes are too slow to judge, even in a debug build.
    if std::env::var("OPT_LEVEL").as_deref() == Ok("0") {
        build.opt_level(2);
    }
    build.compile("glyphbg_scenes");
    println!("cargo::rustc-link-lib=m");
}
