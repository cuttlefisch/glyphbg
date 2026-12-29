/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * A small C API over the vendored AsciiWm scenes. The scenes keep their state
 * in file-scope statics, so one process can drive exactly one scene. */
#define _GNU_SOURCE
#include <stdint.h>
#include <time.h>

static int64_t now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000000LL + t.tv_nsec / 1000;
}
static float day_seconds(void) {
    struct timespec t;
    struct tm tm;
    clock_gettime(CLOCK_REALTIME, &t);
    localtime_r(&t.tv_sec, &tm);
    return tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec + t.tv_nsec * 1e-9f;
}

#include "paint.h"

int gb_scene_count(void) { return SCENES; }

const char *gb_scene_name(int i) { return i >= 0 && i < SCENES ? names[i] : NULL; }

/* Select the scene. Call once, before anything else. */
void gb_open(int scene) {
    init_font();
    mode = scene;
}

/* Move the point the scene looks at (0..1 across the output). Returns whether
 * another frame is needed; false means the scene has come to rest. */
bool gb_aim(float x, float y) { return aim(x, y); }

/* Time between frames, in microseconds. Scenes set this on first render. */
int gb_pace(void) { return mode == EYE ? 16667 : pace; }

/* A slot, with what a palette needs to know about it. */
struct gb_tinted {
    struct slot slot; /* first, so the two pointers are the same */
    uint32_t *seen;   /* the cells as the palette last painted them */
};

/* `pixels` is w*h XRGB8888, borrowed until gb_slot_free. */
struct slot *gb_slot_new(uint32_t *pixels, int w, int h) {
    struct gb_tinted *t = calloc(1, sizeof *t);
    if (!t)
        return NULL;
    t->slot.ptr = pixels, t->slot.w = w, t->slot.h = h;
    return &t->slot;
}

void gb_slot_free(struct slot *s) {
    if (s) {
        free(s->cells);
        free(((struct gb_tinted *)s)->seen);
    }
    free(s);
}

/* A palette. The engine gives every cell a colour of six bits a channel;
 * `table` has, for each of those 64*64*64 colours (red highest), the colour
 * 0xRRGGBB a glyph of it is drawn in. `bg` is what shows where nothing is
 * drawn. The table is borrowed until the next call; NULL gives the scenes their
 * own colours back. The eye scene has no cells and keeps its own. */
static const uint32_t *gb_table;
static uint32_t gb_ground;

void gb_palette(const uint32_t *table, uint32_t bg) {
    gb_table = table;
    gb_ground = bg & 0xffffff;
}

/* The engine has just painted, in its own colours, every cell of `s` that
 * changed. Paint those again in the palette's. The engine's rasteriser lives
 * in the vendored headers, which stay as upstream wrote them, so it cannot be
 * told the palette; doing its work twice for the cells that change costs less
 * than converting every pixel after it. */
static void gb_repaint(struct slot *s) {
    struct gb_tinted *t = (struct gb_tinted *)s;
    if (!s->cells)
        return;
    if (!t->seen && !(t->seen = calloc((size_t)GW * GH, 4)))
        exit(1);
    const int base[3] = {gb_ground >> 16 & 255, gb_ground >> 8 & 255, gb_ground & 255};
    for (int j = 0; j < GH; j++)
        for (int i = 0; i < GW; i++) {
            uint32_t k = s->cells[j * GW + i];
            if (k == t->seen[j * GW + i])
                continue;
            t->seen[j * GW + i] = k;
            uint32_t full = gb_table[(k >> 18 & 63) << 12 | (k >> 10 & 63) << 6 | (k >> 2 & 63)];
            const int by[3] = {(int)(full >> 16 & 255) - base[0], (int)(full >> 8 & 255) - base[1],
                               (int)(full & 255) - base[2]};
            int rows = MIN(CH, s->h - j * CH), cols = MIN(CW, s->w - i * CW);
            const unsigned char(*bits)[CW] = font[(k >> 24) - 32];
            for (int y = 0; y < rows; y++) {
                uint32_t *out = s->ptr + (j * CH + y) * s->w + i * CW;
                for (int x = 0; x < cols; x++) {
                    /* The glyph alone, with nothing of the colour around it as
                     * the engine has: where no ink falls, the ground shows
                     * exactly, as it does in a terminal with this theme. */
                    int m = bits[y][x];
                    out[x] = 0xff000000u | (uint32_t)(base[0] + by[0] * m / 256) << 16 |
                             (uint32_t)(base[1] + by[1] * m / 256) << 8 |
                             (uint32_t)(base[2] + by[2] * m / 256);
                }
            }
        }
}

/* Draw a frame. `box` receives the pixels that differ from the last frame drawn
 * into any slot, as x, y, width, height; the size is 0 when nothing changed. */
void gb_render(struct slot *s, int box[4]) {
    bool first = !s->valid;
    render(s);
    s->valid = true;
    if (gb_table && mode != EYE)
        gb_repaint(s);
    if (first || mode == EYE) {
        box[0] = box[1] = 0, box[2] = s->w, box[3] = s->h;
    } else if (dmg[2] < 0) {
        box[0] = box[1] = box[2] = box[3] = 0;
    } else {
        box[0] = dmg[0] * CW, box[1] = dmg[1] * CH;
        box[2] = MIN((dmg[2] + 1) * CW, s->w) - box[0];
        box[3] = MIN((dmg[3] + 1) * CH, s->h) - box[1];
    }
}

int gb_write_png(uint32_t *pixels, int w, int h, const char *path) {
    cairo_surface_t *img = cairo_image_surface_create_for_data((unsigned char *)pixels,
                                                               CAIRO_FORMAT_RGB24, w, h, w * 4);
    int rc = cairo_surface_write_to_png(img, path);
    cairo_surface_destroy(img);
    return rc;
}
