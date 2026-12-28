/* SPDX-License-Identifier: GPL-3.0-or-later
 *
 * Runs every scene at awkward sizes with a restless target, one process each.
 * Built with sanitizers by contrib/soak.sh; not part of the program. */
#include "shim.c"
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

static const int sizes[][2] = {{1920, 1080}, {1080, 1920}, {641, 361}, {3440, 1440}, {37, 29}};

static int run(int scene, int frames) {
    gb_open(scene);
    for (unsigned k = 0; k < sizeof sizes / sizeof *sizes; k++) {
        int w = sizes[k][0], h = sizes[k][1], box[4];
        uint32_t *pixels = calloc((size_t)w * h, 4);
        struct slot *s = pixels ? gb_slot_new(pixels, w, h) : NULL;
        if (!s)
            return 2;
        for (int f = 0; f < frames; f++) {
            /* Sweeps, jumps, and points far outside the output. */
            float a = f * .37f;
            gb_aim(.5f + (f % 11 == 0 ? 4.f : .6f) * sinf(a), .5f + .6f * cosf(a * 1.3f));
            gb_render(s, box);
            if (box[2] < 0 || box[3] < 0 || box[0] < 0 || box[1] < 0 || box[0] + box[2] > w ||
                box[1] + box[3] > h) {
                fprintf(stderr, "bad bounds %d %d %d %d\n", box[0], box[1], box[2], box[3]);
                return 3;
            }
        }
        gb_slot_free(s);
        free(pixels);
    }
    return 0;
}

int main(int argc, char **argv) {
    int frames = argc > 1 ? atoi(argv[1]) : 24, failed = 0;
    for (int i = 0; i < gb_scene_count(); i++) {
        fflush(NULL);
        pid_t pid = fork();
        if (pid == 0) {
            int rc = run(i, frames);
            fflush(NULL);
            _exit(rc);
        }
        int status = 0;
        if (pid < 0 || waitpid(pid, &status, 0) < 0 || status) {
            fprintf(stderr, "FAILED: %s (status %#x)\n", gb_scene_name(i), status);
            failed++;
        }
    }
    printf("%d scenes, %d failed\n", gb_scene_count(), failed);
    return failed != 0;
}
