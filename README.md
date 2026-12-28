# glyphbg

Live ASCII wallpapers for [Sway](https://swaywm.org). The creatures watch the
window you are using, on every monitor, and hold still when you unplug.

![A shark on one monitor and an eye on the other](docs/screenshot.png)

**The art is from [AsciiWm](https://github.com/Euroysx/asciiwm) by Euroysx.**
All 63 scenes are theirs, included unmodified. See [Credits](#credits).

## Features

- One scene per monitor, with hotplug
- Follows the focused window, and the mouse while it is over the wallpaper
- On battery: freeze the picture, or hide it to show your normal wallpaper
- Holds still under fullscreen windows
- Leaves bars, windows and `swaybg` alone, and survives `swaymsg reload`

## Install

You need Sway, a Rust toolchain (1.89 or newer), a C compiler, `pkg-config`, and
the cairo headers. The scenes are drawn for the DejaVu Sans Mono font.

    # Arch
    sudo pacman -S --needed rust base-devel cairo ttf-dejavu
    # Debian, Ubuntu
    sudo apt install build-essential pkg-config libcairo2-dev fonts-dejavu-core
    # Fedora
    sudo dnf install cargo gcc pkgconf cairo-devel dejavu-sans-mono-fonts

    cargo install --locked --path .

That puts `glyphbg` in `~/.cargo/bin`. Try it from a terminal inside Sway:

    glyphbg

Then start it with Sway, in `~/.config/sway/config`:

    exec ~/.cargo/bin/glyphbg

Use `exec`, not `exec_always`: it handles reloads itself. Keep your
`output * bg` line; that image is what shows with `on_battery = "hide"`.

## Use

    glyphbg list                    # every scene
    glyphbg set shark               # on all monitors
    glyphbg set koi --output DP-1   # on one
    glyphbg next                    # or prev
    glyphbg toggle                  # pause or resume
    glyphbg status

For example, in the Sway config:

    bindsym $mod+Shift+b exec ~/.cargo/bin/glyphbg next

Scenes set this way last until glyphbg stops. To keep one, copy
[`contrib/config.toml`](contrib/config.toml) to `~/.config/glyphbg/config.toml`
and edit it.

## Processor use

Drawing uses the CPU. Most scenes stop completely once they have caught up with
what they are watching. These 17 never rest while plugged in: `castle` `shrine`
`titan` `wave` `phoenix` `hourglass` `hollow` `thunder` `clash` `angler` `shark`
`python` `scorpion` `crocodile` `eagle` `manta` `tiger`. Expect them to take
roughly 10 to 40% of one core per 1080p monitor. `detail = "light"` cuts that.

A frozen or resting scene uses none.

## Limits

- Sway gives programs no way to read the mouse position over other windows, so
  there the creatures watch the focused window instead.
- Scenes are drawn at logical resolution, so they look soft on scaled monitors.
- Sway only. The layer choice was tested on Sway 1.9 and 1.11.

## Credits

Every scene, and the technique behind them, comes from
**[AsciiWm](https://github.com/Euroysx/asciiwm)**, Copyright (C) 2026 Euroysx,
licensed GPL-3.0-or-later. AsciiWm is a whole desktop drawn in characters on an
infinite canvas; if you like these, [go and see it](https://euroysx.github.io/asciiwm/).
The exact version is recorded in [`vendor/asciiwm`](vendor/asciiwm/README.md),
beside upstream's notice.

glyphbg is a separate project and is not affiliated with AsciiWm. Please report
glyphbg problems here, not there.

## License

GPL-3.0-or-later; see [LICENSE](LICENSE).
