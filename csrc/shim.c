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

/* `pixels` is w*h XRGB8888, borrowed until gb_slot_free. */
struct slot *gb_slot_new(uint32_t *pixels, int w, int h) {
    struct slot *s = calloc(1, sizeof *s);
    if (s)
        s->ptr = pixels, s->w = w, s->h = h;
    return s;
}

void gb_slot_free(struct slot *s) {
    if (s)
        free(s->cells);
    free(s);
}

/* Draw a frame. `box` receives the pixels that differ from the last frame drawn
 * into any slot, as x, y, width, height; the size is 0 when nothing changed. */
void gb_render(struct slot *s, int box[4]) {
    bool first = !s->valid;
    render(s);
    s->valid = true;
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
