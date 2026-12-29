# glyphbg

[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](https://www.gnu.org/licenses/gpl-3.0)

Live ASCII wallpapers for [Sway](https://swaywm.org). The creatures watch the
window you are using, on every monitor, and hold still when you unplug.

![A shark on one monitor and an eye on the other](docs/screenshot.png)

**The art is from [AsciiWm](https://github.com/Euroysx/asciiwm) by Euroysx.**
All 63 scenes are theirs, included unmodified. See [Credits](#credits).

## Features

- One scene per monitor, with hotplug — or, with `span = true`, one scene across
  every monitor so a creature swims the whole desktop ([docs/span-mode.md](docs/span-mode.md))
- Follows the focused window, and the mouse while it is over the wallpaper
- On battery: freeze the picture, or hide it to show your normal wallpaper
- Holds still under fullscreen windows
- Draws any scene in your theme's colours: gruvbox comes with it, or bring your own
- A moving picture for your lock screen, behind swaylock-plugin
- A volume mixer to match, for outputs, apps and microphones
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

## Add it to your Sway config

    glyphbg sway-config > ~/.config/sway/glyphbg.conf

Add this to `~/.config/sway/config`, below the `set $mod` line, then run
`swaymsg reload`:

    include ~/.config/sway/glyphbg.conf

You get the wallpaper at login and two shortcuts, neither of them used by Sway's
default config:

| Keys | Does |
| --- | --- |
| `$mod+Shift+b` | Wallpaper controls: then `n`ext, `p`revious, `r`andom, `space` to pause, `m`ixer |
| `$mod+Shift+m` | Open or close the mixer |

The mixer opens in `foot`; the file has ready lines for Alacritty and kitty, and
optional volume keys. Keep your own `output * bg` line; that image is what shows
with `on_battery = "hide"`.

To only start the wallpaper, use `exec_always ~/.cargo/bin/glyphbg` instead.

## Use

    glyphbg list                    # every scene
    glyphbg set shark               # on all monitors
    glyphbg set koi --output DP-1   # on one
    glyphbg next                    # or prev
    glyphbg toggle                  # pause or resume
    glyphbg status

Scenes set this way last until glyphbg stops. To keep one, copy
[`contrib/config.toml`](contrib/config.toml) to `~/.config/glyphbg/config.toml`
and edit it.

## Palettes

A scene has its own colours. A palette draws it in a theme's instead:

    palette = "gruvbox"             # every scene

    [scenes.ink]                    # or only this one
    palette = "gruvbox"

The background is the palette's background, exactly, wherever no glyph is
drawn, so the wallpaper sits flush with bars and terminals in the same theme.
Each colour of the scene becomes the theme's colour of that name (red for red,
blue for blue, a mix for anything between), greys become its foreground, and
what the scene draws dimly stays close to the background.

`gruvbox` and `gruvbox-light` come with glyphbg. Any other theme is nine
colours in the configuration file:

    [palettes.mine]
    bg = "#1d2021"
    fg = "#ebdbb2"
    red = "#fb4934"
    orange = "#fe8019"              # optional: halfway from red to yellow
    yellow = "#fabd2f"
    green = "#b8bb26"
    aqua = "#8ec07c"
    blue = "#83a598"
    purple = "#d3869b"

`palette = "none"` under a scene gives it back its own colours. To see one
before choosing it:

    glyphbg snapshot ink ink.png --palette gruvbox

The `eye` scene is not drawn in character cells and always keeps its own
colours.

## Mixer

![The mixer in a floating window over the shark](docs/mixer.png)

`glyphbg mixer` works in any terminal, with PipeWire or PulseAudio. It needs
`pactl` (package `libpulse` on Arch, `pulseaudio-utils` elsewhere).

| Keys | Does |
| --- | --- |
| Up, Down or `k`, `j` | Select |
| Left, Right or `h`, `l` | 5% down or up; with Shift, 1% |
| `1` to `9`, `0` | 10% to 90%, 100% |
| `m` or space | Mute |
| `d` or Enter | Make this the default device (marked `*`) |
| `q` or Esc | Close |

Or use the mouse: click or drag a bar, scroll over it, or click the number to
mute. It stops at 100% unless you pass `--max 150`. Piped, it prints the levels
once and exits.

## Lock screen

glyphbg is not a screen locker, but it can be the picture behind one.
[swaylock-plugin](https://github.com/mstoeckl/swaylock-plugin) is a swaylock
that runs a wallpaper program as its background:

```sh
swaylock-plugin --command-each 'glyphbg screensaver'
```

`glyphbg screensaver` draws the configured scene on the monitor it is given, in
the configured palette, detail and `render_scale`; `glyphbg screensaver castle`
draws another. It needs neither the wallpaper running nor Sway.

- Nothing moves a mouse over a locked screen, so the scene watches a point that
  drifts slowly by itself. Scenes that would stop once they had caught up keep
  moving, at `idle_fps` after the first five seconds.
- On battery it holds still, unless `on_battery = "run"`. It looks at the power
  source every five seconds.
- Each monitor gets its own scene: `--command-each` runs one program a monitor,
  and there is no span mode behind a locker.
- The locker does the locking. If the picture cannot be drawn, swaylock-plugin
  shows its plain colour and the screen stays locked.

## Processor use

Drawing uses the CPU. Most scenes stop completely once they have caught up with
what they are watching. These 17 never rest while plugged in: `castle` `shrine`
`titan` `wave` `phoenix` `hourglass` `hollow` `thunder` `clash` `angler` `shark`
`python` `scorpion` `crocodile` `eagle` `manta` `tiger`. Expect them to take
roughly 10 to 40% of one core per 1080p monitor. `detail = "light"` cuts that,
and `detail = "auto"`, the default, does so by itself when a frame takes most of
its time to draw. Both hold in span mode, for the desktop as a whole.

A scaled monitor is drawn in its own pixels, not Sway's logical ones, so the
glyphs stay sharp and it costs what an unscaled monitor of as many pixels does.
`render_scale` (1.0 by default, down to 0.1) draws coarser and cheaper, and
`battery_render_scale` does so on battery only, for `on_battery = "run"`.

Once the focus and the mouse have been still for five seconds, every scene drops
to 12 frames a second, which costs those 17 about half as much. Set `idle_fps`
to change the rate, or to 0 to always draw at full speed.

A frozen or resting scene uses none, and neither does one that is covered:
under a fullscreen window, or on a monitor that is switched off.

## Limits

- Sway gives programs no way to read the mouse position over other windows, so
  there the creatures watch the focused window instead.
- Sway only. The layer choice was tested on Sway 1.9 and 1.11.

## Credits

Every scene, and the technique behind them, comes from
**[AsciiWm](https://github.com/Euroysx/asciiwm)**, Copyright (C) 2026 Euroysx,
licensed GPL-3.0-or-later. AsciiWm is a whole desktop drawn in characters on an
infinite canvas; if you like these, [go and see it](https://euroysx.github.io/asciiwm/).
The exact version is recorded in [`vendor/asciiwm`](vendor/asciiwm/README.md),
beside upstream's notice.

The mixer was inspired by AsciiWm's, but written for this project.

The `gruvbox` palettes are the colours of
[gruvbox](https://github.com/morhetz/gruvbox) by Pavel Pertsev.

glyphbg is a separate project and is not affiliated with AsciiWm. Please report
glyphbg problems here, not there.

## License

GPL-3.0-or-later; see [LICENSE](LICENSE).
