/*
 * verso-audioout: raw signed 16-bit little-endian PCM on stdin -> the Kindle's
 * mixersink. Verso is a static musl program and can't load the firmware's
 * GStreamer, so this is built against glibc and opens it at run time, with no
 * headers or libraries needed to build (scripts/build-audioout.sh).
 *
 *   verso-audioout RATE CHANNELS
 *
 * It prints "playing" once the pipeline is, exits 0 at the end of its input or
 * on SIGTERM, which closes the mixer stream first, and non-zero if GStreamer
 * fails. AUDIOOUT_SINK replaces the sink (host tests).
 *
 * The sink needs stream-type=Music and sync=true. GStreamer 0.10 only, which
 * is what firmware 5.19.3 has.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
#include <dlfcn.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct {
    uint32_t domain;
    int code;
    char *message;
} GError_;

/* GStreamer 0.10's values. */
enum { NULL_STATE = 1, PLAYING = 4, MESSAGE_EOS = 1, MESSAGE_ERROR = 2 };

static volatile sig_atomic_t stopping;

static void stop(int signal) {
    (void)signal;
    stopping = 1;
}

static void *lib;
#define FN(ret, name, ...)                                              \
    ret (*name)(__VA_ARGS__) = (ret (*)(__VA_ARGS__))dlsym(lib, #name); \
    if (!name) {                                                        \
        fprintf(stderr, "audioout: missing symbol %s\n", #name);        \
        return 3;                                                       \
    }

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: verso-audioout RATE CHANNELS\n");
        return 1;
    }
    int rate = atoi(argv[1]), channels = atoi(argv[2]);
    if (rate <= 0 || channels < 1 || channels > 2) {
        fprintf(stderr, "audioout: bad rate or channels\n");
        return 1;
    }

    struct sigaction action = {0};
    action.sa_handler = stop;
    sigaction(SIGTERM, &action, NULL);
    sigaction(SIGINT, &action, NULL);

    lib = dlopen("libgstreamer-0.10.so.0", RTLD_NOW | RTLD_GLOBAL);
    if (!lib) {
        fprintf(stderr, "audioout: no GStreamer: %s\n", dlerror());
        return 3;
    }
    FN(void, gst_init, int *, char ***)
    FN(void *, gst_parse_launch, const char *, GError_ **)
    FN(int, gst_element_set_state, void *, int)
    FN(int, gst_element_get_state, void *, int *, int *, uint64_t)
    FN(void *, gst_element_get_bus, void *)
    FN(void *, gst_bus_timed_pop_filtered, void *, uint64_t, int)
    FN(void, gst_message_parse_error, void *, GError_ **, char **)
    FN(const void *, gst_message_get_structure, void *)

    gst_init(NULL, NULL);

    const char *sink = getenv("AUDIOOUT_SINK");
    if (!sink || !*sink) sink = "mixersink stream-type=Music sync=true";
    /* A queue of 0.2 s, so little audio sits between the writer and the ear. */
    char description[640];
    snprintf(description, sizeof description,
             "fdsrc fd=0 ! audio/x-raw-int,endianness=1234,signed=true,width=16,depth=16,rate=%d,channels=%d"
             " ! queue max-size-bytes=%d max-size-time=0 max-size-buffers=0 ! %s",
             rate, channels, rate * channels * 2 / 5, sink);

    GError_ *error = NULL;
    void *pipeline = gst_parse_launch(description, &error);
    if (!pipeline || error) {
        fprintf(stderr, "audioout: %s\n", error ? error->message : "no pipeline");
        return 3;
    }
    if (gst_element_set_state(pipeline, PLAYING) == 0) {
        fprintf(stderr, "audioout: couldn't start\n");
        gst_element_set_state(pipeline, NULL_STATE);
        return 3;
    }

    void *bus = gst_element_get_bus(pipeline);
    void *message = NULL;
    int said = 0, result = 0;
    while (!stopping && !message) {
        message = gst_bus_timed_pop_filtered(bus, 50 * 1000000ULL, MESSAGE_ERROR | MESSAGE_EOS);
        int state = 0, pending = 0;
        if (!said && !message) {
            gst_element_get_state(pipeline, &state, &pending, 0);
            if (state == PLAYING) {
                puts("playing");
                fflush(stdout);
                said = 1;
            }
        }
    }
    /* An error carries a structure and the end of the stream doesn't. */
    if (message && gst_message_get_structure(message)) {
        GError_ *failure = NULL;
        char *debug = NULL;
        gst_message_parse_error(message, &failure, &debug);
        fprintf(stderr, "audioout: %s (%s)\n", failure ? failure->message : "?", debug ? debug : "");
        result = 4;
    }
    gst_element_set_state(pipeline, NULL_STATE);
    return result;
}
