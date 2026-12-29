<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
# Span mode: one engine scene across every monitor

With `span = true` in the config, glyphbg drives the **real engine** across the
**union of all outputs**: it renders the whole-desktop world once, fed a single
global aim, and lets Sway present each monitor its own view. The creature swims
the entire desktop with the engine's own motion and glyph art — nothing is
re-implemented. The default stays independent per-monitor scenes.

## Rendering model

Scale and rotation are delegated to the compositor, so span is crisp on
fractional-scale panels and correct on rotated outputs.

- **One union canvas at device resolution.** From `swaymsg -t get_outputs`
  logical rects, `Wl×Hl` is their union and `smax = max(output.scale)`. The
  canvas is `W = Wl*smax × H = Hl*smax` device pixels. One `wl_shm` canvas; a
  `scene::Slot` over it; the engine renders the whole world into it (its
  `S = h/1036` gives finer detail at higher resolution — crisper for free).
- **Per output: its own buffer over the shared pixels + a viewport.** Each
  output gets a `wl_buffer` that is a window onto its device sub-rect of the
  canvas: same memory, with the buffer's offset at the sub-rect's corner and the
  canvas's stride. Nothing is copied. A single buffer attached to every surface
  would not do: the protocol leaves `wl_buffer.release` undefined for a buffer
  on several surfaces, and Sway's software renderer sends one release where its
  GPU renderers send one per surface. Each surface sets `wp_viewport`:
  - `set_source` — the output's exact (possibly fractional) device rectangle,
    measured from the corner of its buffer.
  - `set_destination(ow, oh)` — the output's logical size.

  The compositor scales source→dest and applies the output's own `scale` and
  `transform` to the panel. Crisp, rotation-correct, no bespoke scaling or
  rotation code. The canvas size is rounded **up**, so an output at the far edge
  of a fractional-scale layout still lies inside it.
- **Aim** is `[0,1]` over the union: `x = (px-minx)/Wl`, `y = (py-miny)/Hl`,
  from the focused window (daemon) or the mouse over bare wallpaper (read on the
  scene surfaces, which carry the pointer; no separate overlay).
- **Damage.** The engine's damage box is in canvas (device) pixels; per output it
  is intersected with that output's device sub-rect and committed as buffer
  damage. The first frame into each canvas is a full redraw.

There is one device canvas to begin with: each frame every output on show
attaches its buffer of it, and it is drawn into again once those outputs have
released theirs. A compositor that copies a buffer on commit releases it at
once, and one canvas is all that is ever made; Sway's GPU renderers do this. A
compositor that keeps a buffer until it is given another, as Sway's software
renderer does, gets a second canvas the first time the one is still held, and
the two then alternate.

- **Pacing.** A frame is drawn once every output on show has sent the frame
  callback for the last one. Sway sends none to a surface it is not presenting
  (under a fullscreen window, or on a monitor that is switched off), so an
  output that has not answered for a quarter of a second is put to sleep: it is
  sent nothing and no longer waited for. Its callback, when it comes, wakes it,
  and the next frame repaints all of it.

- **Resolution.** `render_scale` (default 1.0 = native `smax`), with an
  optional `battery_render_scale`, is the finest the canvas is drawn: a lower
  value draws the whole canvas coarser and lets each viewport stretch its
  output's part, trading sharpness for CPU. Under that, `detail` works as it
  does for a single monitor. With `"auto"` the same governor weighs the CPU
  time of each frame against the scene's frame time: over 60% of it, the canvas
  is drawn at 1/1.5, 1/2 or 1/3 of that resolution, and after some 600 frames
  with plenty of room it is refined a step again. `"light"` is always 1/2,
  `"full"` never coarser. A canvas under 640x360 is left alone.

  A change of level rebuilds the canvas in place: new buffers of the new size
  and a new source rectangle for each viewport, which the compositor applies
  together at the next commit, then a whole redraw. The scene carries on from
  where it was. On three 4K monitors (`shark`, headless Sway) `"auto"` settled
  at 1/1.5 within two seconds: a 42 MiB canvas for 94, and about 37% of a core
  for about 75.

### Outside span mode

The per-monitor renderer draws in device pixels as well: its buffer is the
monitor's logical size times the scale Sway asks for (`wp_fractional_scale_v1`,
or the output's whole-number scale without it), shown through a `wp_viewport`
at the logical size. `render_scale` and `battery_render_scale` apply there too,
under the `detail` governor.

## Lifecycle

Reuses the daemon's existing machinery. The span renderer has the same
Moving / Still / Nothing states as a per-monitor one, and `wanted()` is fed
`Layout::covers_all` of the span's outputs as `covered` — so fullscreen freezes
the scene only when *every* output is hidden, by one window across them all or
by a fullscreen window on each (a laptop's one screen, usually). A window that
is fullscreen on one output of several leaves the others moving (see Pacing
above).

- **Power / pause / fullscreen.** `on_battery` (freeze/hide/run) and `pause`
  drive run/freeze or stop the renderer, exactly as for per-monitor renderers.
- **Hotplug / resolution / scale / transform change.** Any change to the union
  or an output's placement rebuilds the canvas and every viewport, so the daemon
  restarts the one span renderer; unchanged output sets are left alone.
- **Suspend / resume.** The `memfd` shm survives; on resume the surface
  reconfigure forces a full redraw, and the engine ignores wall-clock (clamped
  `dt`), so motion does not lurch.
- **`swaymsg reload`.** Same `RELOAD_SETTLE` + swaybg coexistence as before.
- **Enable/disable at runtime.** Flipping `span` and running `glyphbg reload`
  switches between per-monitor and span without restarting the daemon.
- **Crashes.** The usual `MAX_CRASHES`/`HEALTHY_AFTER` policy; after giving up,
  `status` shows `span: <scene> (failed)` and your `output * bg` shows through.

## CLI

- `status` shows a single `span:` line instead of one per monitor.
- `set` / `next` / `prev` change the one scene; `--output` is ignored (noted in
  the reply).
- `[output.*]` overrides are ignored (a warning is printed when the config loads).

## Testing

- **L1 — unit tests (`cargo test`).** Pure geometry: union bbox, `smax`, viewport
  source-rect, device-rect, damage intersect, aim normalize, layout parsing, and
  the span `wanted()` wiring.
- **End to end (`cargo test --test sway -- --ignored`).** On headless Sway with
  two monitors: the scene keeps moving on both, moves on beside a covered
  monitor and picks that monitor up again, and takes a fractional scale.
- **L2 — offscreen union render (`glyphbg span-snapshot`).** A hidden debug
  command: simulate a layout (`--layout name:x,y,w,h[,scale[,transform]]` entries,
  `;`-joined) or read live Sway, render N ticks at an aim, and write the full
  union PNG plus each output's viewport crop (source-rect + transform applied in
  software). Zero hardware; confirms spanning, crop alignment, mixed-scale
  sharpness and rotation. Example:

      glyphbg span-snapshot shark /tmp/out \
        --layout "eDP-1:0,0,1564,1043,1.44;DP-1:1564,0,1920,1080,1;ROT:3484,0,1080,1920,1,90"

## Out of scope (for now)

- Tracking the pointer while it is over a window. Like the per-monitor renderer,
  span reads the mouse only over bare wallpaper: a Background-layer surface is
  told the pointer position only while it is over that surface, and Sway's IPC
  exposes no cursor coordinates. Over a window the creature falls back to the
  focused window (`follow_focus`). Seeing the cursor over other apps' windows
  would need either an input-stealing overlay or compositor support Sway lacks.
