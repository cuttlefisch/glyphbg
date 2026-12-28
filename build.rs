// SPDX-License-Identifier: GPL-3.0-or-later
fn main() {
    println!("cargo::rerun-if-changed=csrc");
    println!("cargo::rerun-if-changed=vendor/asciiwm");
    // The link lines are printed below, after the scene archive: see the end.
    let cairo = pkg_config::Config::new()
        .atleast_version("1.12")
        .cargo_metadata(false)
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
    // Libraries are linked in the order they are named here, and GNU ld under
    // `--as-needed` (which rustc passes) drops a shared library that nothing
    // before it on the command line uses. So cairo must come after the archive
    // that calls it. lld does not care about the order, which is why this only
    // fails where rustc links with GNU ld (Fedora's and Debian's own rustc).
    for dir in &cairo.link_paths {
        println!("cargo::rustc-link-search=native={}", dir.display());
    }
    for lib in &cairo.libs {
        println!("cargo::rustc-link-lib={lib}");
    }
    println!("cargo::rustc-link-lib=m");
}
