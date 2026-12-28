# Contributing

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    cargo test --test sway -- --ignored   # needs sway, swaybg, grim and foot
    contrib/soak.sh                       # every scene under ASan and UBSan

The end-to-end tests start their own headless Sway and leave your session alone.

## How it fits together

- `src/daemon.rs`: the supervisor. It turns Sway events, power changes and CLI
  commands into the state each monitor should be in.
- `src/render.rs`: one process per monitor, drawing one scene on a layer-shell
  surface. The scenes keep their state in C statics, so each needs a process of
  its own; that also keeps a crash on one monitor.
- `src/sway.rs`, `src/power.rs`, `src/control.rs`, `src/config.rs`: Sway IPC,
  `/sys/class/power_supply`, the CLI socket, and the configuration.
- `csrc/shim.c`: a small C API over the scenes, wrapped by `src/scene.rs`.
- `vendor/asciiwm/`: the scenes, unmodified. Fix scene bugs upstream, then run
  `contrib/update-scenes.sh`.

Contributions are accepted under GPL-3.0-or-later.
