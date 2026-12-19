/* No DRM/X11 connection: only the kernel-facing buffer/grab boundary is fake.
   Conversion, mode handling, triple buffers and the FIFO writer are real. */
#define main evdi_helper_main
#include "evdi_helper.c"
#undef main
#include <assert.h>
#include <sys/resource.h>

static int grabs;
static const struct evdi_rect *damage;
static int damage_count;

void evdi_register_buffer(evdi_handle handle, struct evdi_buffer buffer) {
    (void)handle; (void)buffer;
}

void evdi_unregister_buffer(evdi_handle handle, int id) {
    (void)handle; (void)id;
}

void evdi_grab_pixels(evdi_handle handle, struct evdi_rect *rects, int *n) {
    (void)handle;
    grabs++;
    if (damage) {
        assert(damage_count <= *n);
        memcpy(rects, damage, damage_count * sizeof(*rects));
        *n = damage_count;
        return;
    }
    rects[0] = (struct evdi_rect){0, 0, g_mode_w, g_mode_h};
    *n = 1;  /* reproduce full damage even when the pixels are unchanged */
}

static void grab_damage(const struct evdi_rect *rects, int n) {
    damage = rects;
    damage_count = n;
    grab_now();
    damage = NULL;
}

static void mode(int w, int h, unsigned fmt) {
    on_mode_changed((struct evdi_mode){
        .width = w, .height = h, .refresh_rate = 60,
        .bits_per_pixel = 32, .pixel_format = fmt,
    }, NULL);
}

/* Consume the published frame through the same pointer/mask ownership boundary
   as the writer, without depending on thread scheduling in these checks. */
static void consume(void) {
    assert(g_latest_valid);
    unsigned char *tmp = g_write; g_write = g_latest; g_latest = tmp;
    tmp = g_dirty_write; g_dirty_write = g_dirty_latest; g_dirty_latest = tmp;
    g_latest_valid = 0;
}

static void black_frame(void) {
    memset(g_framebuffer, 0, (size_t)g_fb_size);
    grab_now();
    consume();
}

static void static_damage(void) {
    mode(4, 4, FOURCC('X','R','2','4'));
    black_frame();
    int before = grabs;
    for (int i = 0; i < 120; i++) {
        grab_now();
        assert(!g_latest_valid && "identical full damage must stay idle");
    }
    assert(grabs == before + 120); /* every EVDI grab still gets serviced */
}

static void partial_damage(void) {
    mode(40, 10, FOURCC('X','R','2','4'));
    black_frame();
    const struct evdi_rect rects[] = {{3, 1, 22, 4}, {18, 3, 24, 5}, {39, 9, 40, 10}};
    g_framebuffer[g_mode_stride + 3 * 4 + 3] ^= 255;
    grab_damage(rects, 3);
    assert(!g_latest_valid);
    g_framebuffer[g_mode_stride + 3 * 4 + g_off_r] = 255;
    g_framebuffer[3 * g_mode_stride + 21 * 4 + g_off_r] = 255;
    g_framebuffer[4 * g_mode_stride + 23 * 4 + g_off_r] = 255;
    g_framebuffer[9 * g_mode_stride + 39 * 4 + g_off_r] = 255;
    grab_damage(rects, 3);
    consume();
    assert(g_write[43] == 63 && g_write[141] == 63);
    assert(g_write[183] == 63 && g_write[399] == 63);
    grab_damage(rects, 3);
    assert(!g_latest_valid);

    /* A cursor can land just outside the reported damage. */
    g_framebuffer[g_mode_stride + 22 * 4 + g_off_r] = 255;
    g_framebuffer[4 * g_mode_stride + 3 * 4 + g_off_r] = 255;
    grab_damage(rects, 1);
    assert(!g_latest_valid && "the comparison must stop at x2 and y2");
    int before = grabs;
    recheck_partial_frame();
    consume();
    assert(g_write[62] == 63 && g_write[163] == 63);
    recheck_partial_frame();
    assert(!g_latest_valid && grabs == before);

    /* The next conversion must not hide a change to an older dirty row
       when it updates the reference. Rotate all three buffers. */
    g_framebuffer[9 * g_mode_stride + 39 * 4 + g_off_r] = 0;
    grab_damage(&rects[2], 1);
    consume();
    g_framebuffer[9 * g_mode_stride + 39 * 4 + g_off_r] = 255;
    for (int i = 0; i < 4; i++) {
        g_framebuffer[g_mode_stride + 3 * 4 + g_off_r] ^= 255;
        grab_damage(rects, 1);
        consume();
        assert(g_write[399] == 63);
    }
}

static void damage_fallbacks(void) {
    const struct evdi_rect small = {0, 0, 1, 1};
    mode(8, 8, FOURCC('X','R','2','4'));
    memset(g_framebuffer, 0, g_fb_size);
    grab_damage(&small, 1);
    consume();
    assert(g_write[63] == 16);
    const struct evdi_rect invalid[] = {
        {-1, 0, 1, 1}, {1, 1, 1, 2}, {0, 3, 1, 2}, {0, 0, 9, 1}, {0, 0, 1, 9},
    };
    unsigned char *red = g_framebuffer + 7 * g_mode_stride + 7 * 4 + g_off_r;
    for (size_t i = 0; i < sizeof(invalid) / sizeof(invalid[0]); i++) {
        const struct evdi_rect pair[] = {small, invalid[i]};
        *red ^= 255;
        grab_damage(pair, 2);
        consume();
        assert(g_write[63] == (*red ? 63 : 16));
        grab_damage(pair, 2);
        assert(!g_latest_valid);
    }
    *red ^= 255;
    grab_damage(&small, 0);
    assert(!g_latest_valid);
    grab_damage(&small, 1);
    consume();
    assert(g_write[63] == 16);
    mode(10, 8, FOURCC('X','R','2','4'));
    black_frame();
    struct evdi_rect saturated[64];
    for (int i = 0; i < 64; i++) saturated[i] = small;
    g_framebuffer[7 * g_mode_stride + 9 * 4 + g_off_r] = 255;
    grab_damage(saturated, 64);
    consume();
    assert(g_write[79] == 63);
}

static void padding_and_unused_channel(void) {
    const unsigned formats[] = {
        FOURCC('X','R','2','4'), FOURCC('X','B','2','4'),
        FOURCC('R','X','2','4'), FOURCC('B','X','2','4'),
    };
    for (size_t f = 0; f < sizeof(formats) / sizeof(formats[0]); f++) {
        mode(4, 4, formats[f]);
        black_frame();
        int unused = 6 - g_off_r - g_off_g - g_off_b;
        for (int y = 0; y < g_mode_h; y++) {
            unsigned char *row = g_framebuffer + y * g_mode_stride;
            memset(row + 16, 0xff, (size_t)g_mode_stride - 16);
            for (int x = 0; x < g_mode_w; x++) row[x * 4 + unused] = 0xff;
        }
        grab_now();
        assert(!g_latest_valid && "padding/unused bytes are not visible changes");
        g_framebuffer[g_off_r] = 255;
        grab_now();
        assert(g_latest_valid && "a real pixel must wake capture immediately");
        consume();
        assert(g_write[0] == 63); /* limited-range BT.709 red, independently fixed */
        assert(g_write[1] == 16); /* its black neighbour must remain black */
        g_framebuffer[g_off_g] = 255;
        grab_now(); consume();
        assert(g_write[0] == 219); /* yellow */
        g_framebuffer[g_off_b] = 255;
        grab_now(); consume();
        assert(g_write[0] == 235); /* white */
    }
}

static void comparison_boundaries(void) {
    const int widths[] = {2, 14, 18, 34, 66};
    const unsigned formats[] = {FOURCC('X','R','2','4'), FOURCC('X','B','2','4'),
                                FOURCC('R','X','2','4'), FOURCC('B','X','2','4')};
    for (size_t f = 0; f < sizeof(formats) / sizeof(formats[0]); f++) {
        for (size_t n = 0; n < sizeof(widths) / sizeof(widths[0]); n++) {
            mode(widths[n], 4, formats[f]);
            black_frame();
            int channels[] = {g_off_r, g_off_g, g_off_b};
            int unused = 6 - g_off_r - g_off_g - g_off_b;
            for (int y = 1; y < 4; y += 2) {
                for (int x = 0; x < widths[n]; x++) {
                    for (int c = 0; c < 3; c++) {
                        unsigned char *pixel = g_framebuffer + y * g_mode_stride + x * 4;
                        pixel[channels[c]] = 1;
                        grab_now(); consume(); /* even one RGB bit must be noticed */
                        pixel[unused] ^= 0xff;
                        grab_now();
                        assert(!g_latest_valid);
                        pixel[channels[c]] = 0;
                        grab_now(); consume();
                    }
                }
            }
            if (widths[n] >= 4) {
                unsigned char *row = g_framebuffer + 3 * g_mode_stride;
                row[4 + g_off_r] = row[8 + g_off_r] = 1;
                grab_now(); consume(); /* equal differences must not cancel */
                row[4 + g_off_r] = row[8 + g_off_r] = 0;
                grab_now(); consume();
            }
        }
    }
}

static void buffer_rotation_and_mode(void) {
    mode(4, 4, FOURCC('X','R','2','4'));
    black_frame();
    for (int frame = 0; frame < 12; frame++) {
        int pixel = frame % 16;
        g_framebuffer[(pixel / 4) * g_mode_stride + (pixel % 4) * 4 + g_off_r] = 255;
        grab_now();
        consume();
        for (int i = 0; i < 16; i++)
            assert(g_write[i] == (i <= frame ? 63 : 16));
        grab_now();
        assert(!g_latest_valid);
    }
    mode(4, 4, FOURCC('X','B','2','4')); /* same bytes, different RGB meaning */
    grab_now();
    consume();
    assert(g_write[0] == 32); /* formerly red bytes now describe blue */
    mode(8, 6, FOURCC('X','R','2','4'));
    consume();
    black_frame();
    grab_now();
    assert(!g_latest_valid);
}

static void stale_rows(void) {
    for (int writing = 0; writing <= 1; writing++) {
        mode(16, 6, FOURCC('X','R','2','4'));
        black_frame();
        for (int y = 0; y < 2; y++)
            for (int x = 0; x < 16; x++)
                g_framebuffer[y * g_mode_stride + 4 * x + g_off_r] = 255;
        grab_now();
        consume();

        /* The first band is stale in the fill buffer. Only the last
           band has changed since the writer took the red frame. */
        assert(row_is_dirty(g_dirty_fill, 0));
        unsigned char *frame = g_write;
        if (writing) g_write = NULL;
        g_framebuffer[5 * g_mode_stride + g_off_g] = 255;
        assert(framebuffer_changed(NULL, 0));
        assert(row_is_dirty(g_dirty_fill, 0) == writing);
        assert(row_is_dirty(g_dirty_fill, 2));
        bgra_to_nv12(g_framebuffer, g_fill, g_dirty_fill);
        g_write = frame;
        assert(!memcmp(g_fill, frame, 32));
        assert(!memcmp(g_fill + 96, frame + 96, 16));
        assert(g_fill[5 * 16] == 172);
    }
}

static void scaled_pixels(void) {
    g_scale = 2;
    mode(8, 8, FOURCC('X','R','2','4'));
    consume();
    black_frame();
    g_framebuffer[7 * g_mode_stride + 7 * 4 + g_off_r] = 255;
    const struct evdi_rect last = {7, 7, 8, 8};
    grab_damage(&last, 1);
    consume();
    assert(g_write[15] == 28); /* one red source pixel in a 2x2 black block */
    grab_now();
    assert(!g_latest_valid);
    g_scale = 1;
}

static void lagging_writer(void) {
    mode(8, 10, FOURCC('X','R','2','4'));
    consume();
    black_frame();
    for (int y = 0; y < 10; y++) {
        g_framebuffer[y * g_mode_stride + g_off_r] = 255;
        grab_now();
        grab_now(); /* duplicate must preserve the still-pending latest frame */
    }
    consume();
    for (int y = 0; y < 10; y++)
        for (int x = 0; x < 8; x++)
            assert(g_write[y * 8 + x] == (x == 0 ? 63 : 16));
}

static void vectorized_colour_blocks(void) {
    const unsigned formats[] = {FOURCC('X','R','2','4'), FOURCC('X','B','2','4'),
                                FOURCC('R','X','2','4'), FOURCC('B','X','2','4')};
    const unsigned char luma[] = {63, 172, 32};
    const unsigned char cb[] = {103, 41, 240}, cr[] = {240, 26, 118};
    for (int scale = 1; scale <= 4; scale++) {
        for (size_t f = 0; f < sizeof(formats) / sizeof(formats[0]); f++) {
            g_scale = scale;
            mode(66 * scale, 34 * scale, formats[f]);
            memset(g_framebuffer, 0, (size_t)g_fb_size);
            for (int y = 0; y < g_mode_h; y++) {
                for (int x = 0; x < g_mode_w; x++) {
                    int colour = (x / (2 * scale) + y / (2 * scale)) % 3;
                    int channel = colour == 0 ? g_off_r : colour == 1 ? g_off_g : g_off_b;
                    g_framebuffer[y * g_mode_stride + x * 4 + channel] = 255;
                }
            }
            grab_now(); consume();
            for (int y = 0; y < 34; y++)
                for (int x = 0; x < 66; x++)
                    assert(g_write[y * 66 + x] == luma[(x / 2 + y / 2) % 3]);
            for (int cy = 0; cy < 17; cy++) {
                for (int x = 0; x < 66; x += 2) {
                    int colour = (x / 2 + cy) % 3;
                    assert(g_write[66 * 34 + cy * 66 + x] == cb[colour]);
                    assert(g_write[66 * 34 + cy * 66 + x + 1] == cr[colour]);
                }
            }
            grab_now();
            assert(!g_latest_valid);
        }
    }
    g_scale = 1;
}

/* The native path must match the scalar equations even when adjacent
   pixels have different colours and the last block ends at the row edge. */
static void native_conversion_parity(void) {
    const unsigned formats[] = {FOURCC('X','R','2','4'), FOURCC('X','B','2','4'),
                                FOURCC('R','X','2','4'), FOURCC('B','X','2','4')};
    const int widths[] = {16, 32, 46, 48, 2960};
    uint32_t seed = 73;
    for (size_t f = 0; f < sizeof(formats) / sizeof(formats[0]); f++) {
        for (size_t n = 0; n < sizeof(widths) / sizeof(widths[0]); n++) {
            int w = widths[n];
            mode(w, 34, formats[f]);
            consume();
            for (int i = 0; i < g_fb_size; i++) {
                seed = seed * 1664525u + 1013904223u;
                g_framebuffer[i] = (unsigned char)(seed >> 24);
            }
            memset(g_framebuffer, 255, 16 * 4);
            memset(g_framebuffer + g_mode_stride, 0, 16 * 4);
            unsigned char *expected = malloc(g_packed_size);
            assert(expected && g_reference_frame);
            for (int cy = 0; cy < g_chroma_rows; cy++) {
                unsigned char *row = g_framebuffer + cy * 2 * g_mode_stride;
                unsigned char *y = expected + cy * 2 * w;
                convert_rows(row, row + g_mode_stride, y, y + w,
                             expected + (g_out_h + cy) * w, w,
                             g_off_r, g_off_g, g_off_b, NULL, NULL);
            }
            grab_now();
            consume();
            assert(!memcmp(expected, g_write, g_packed_size));
            for (int y = 0; y < g_mode_h; y++) {
                size_t offset = (size_t)y * g_mode_stride;
                assert(!memcmp(g_reference_frame + offset, g_framebuffer + offset, 4 * w));
            }
            grab_now();
            assert(!g_latest_valid);
            free(expected);
        }
    }
}

static long writer_sleeps;

static void *measured_writer(void *arg) {
    struct rusage before, after;
    assert(getrusage(RUSAGE_THREAD, &before) == 0);
    void *result = writer_thread(arg);
    assert(getrusage(RUSAGE_THREAD, &after) == 0);
    writer_sleeps = after.ru_nvcsw - before.ru_nvcsw;
    return result;
}

static void read_pixels(int fd, unsigned char *dst, size_t size) {
    while (size) {
        struct pollfd pfd = { .fd = fd, .events = POLLIN };
        assert(poll(&pfd, 1, 1500) == 1);
        ssize_t n = read(fd, dst, size);
        assert(n > 0);
        dst += n;
        size -= (size_t)n;
    }
}

static void check_nv12(const unsigned char *frame, int y, int u, int v) {
    int pixels = g_out_w * g_out_h;
    for (int i = 0; i < pixels; i++) assert(frame[i] == y);
    for (int i = pixels; i < g_packed_size; i += 2)
        assert(frame[i] == u && frame[i + 1] == v);
}

static void fifo_backpressure(void) {
    mode(320, 240, FOURCC('X','R','2','4'));
    int fds[2];
    assert(pipe2(fds, O_NONBLOCK | O_CLOEXEC) == 0);
    int capacity = fcntl(fds[1], F_SETPIPE_SZ, 4096);
    assert(capacity > 0 && capacity < g_packed_size);
    unsigned char *received = malloc(g_packed_size);
    assert(received);
    g_capture_fifo_fd = fds[1];
    g_fifo_path = "";
    g_running = 1;
    pthread_t writer;
    assert(pthread_create(&writer, NULL, writer_thread, NULL) == 0);

    /* Pause mid-frame longer than one poll timeout. */
    read_pixels(fds[0], received, 1);
    memset(g_framebuffer, 0, g_fb_size);
    for (int y = 0; y < g_mode_h; y++)
        for (int x = 0; x < g_mode_w; x++)
            g_framebuffer[y * g_mode_stride + x * 4 + g_off_r] = 255;
    grab_now();
    usleep(300000);
    read_pixels(fds[0], received + 1, g_packed_size - 1);
    check_nv12(received, 37, 128, 128);

    /* Leave the red frame's last page in the pipe until the writer
       takes the white frame. Rotate the other buffers before reading. */
    read_pixels(fds[0], received, g_packed_size - 64);
    memset(g_framebuffer, 255, g_fb_size);
    grab_now();
    long long start = now_ms();
    for (;;) {
        pthread_mutex_lock(&g_swap_mutex);
        int taken = !g_latest_valid;
        pthread_mutex_unlock(&g_swap_mutex);
        if (taken) break;
        assert(now_ms() - start < 1500);
        usleep(1000);
    }
    memset(g_framebuffer, 0x80, g_fb_size);
    grab_now();
    memset(g_framebuffer, 0, g_fb_size);
    grab_now();
    read_pixels(fds[0], received + g_packed_size - 64, 64);
    check_nv12(received, 63, 103, 240);
    read_pixels(fds[0], received, g_packed_size);
    check_nv12(received, 235, 128, 128);
    read_pixels(fds[0], received, g_packed_size);
    check_nv12(received, 16, 128, 128);

    /* Change modes while the reader holds a partial frame. */
    memset(g_framebuffer, 255, g_fb_size);
    grab_now();
    read_pixels(fds[0], received, 1);
    assert(received[0] == 235);
    mode(8, 8, FOURCC('X','R','2','4'));
    g_running = 0;
    close(fds[0]);
    pthread_join(writer, NULL);
    if (g_capture_fifo_fd >= 0) close(g_capture_fifo_fd);
    g_capture_fifo_fd = -1;
    free(received);
    puts("PASS: FIFO backpressure, buffer rotation and mode change during a write");
}

static void fifo_keepalive(void) {
    mode(4, 4, FOURCC('X','R','2','4'));
    black_frame();
    int fds[2];
    assert(pipe2(fds, O_NONBLOCK | O_CLOEXEC) == 0);
    g_capture_fifo_fd = fds[1];
    g_last_write_ms = 0;
    g_running = 1;
    grab_now(); /* with no publication, the writer needs the next real change */
    g_framebuffer[g_off_r] = 255;
    grab_now();
    pthread_t writer;
    assert(pthread_create(&writer, NULL, measured_writer, NULL) == 0);
    unsigned char bytes[4096];
    int total = 0;
    for (int i = 0; i < 40; i++) {
        grab_now();
        usleep(16667);
        ssize_t n;
        while ((n = read(fds[0], bytes, sizeof(bytes))) > 0) total += (int)n;
    }
    int frames = total / g_packed_size;
    assert(total % g_packed_size == 0);
    assert(frames >= 2 && "idle must still supply decoder keepalive frames");
    assert(frames <= 8 && "constant false damage must not drive a 60fps stream");

    memset(g_framebuffer, 255, (size_t)g_fb_size);
    long long started = now_ms();
    grab_now();
    int changed = 0;
    while (!changed && now_ms() - started < 300) {
        struct pollfd pfd = {.fd = fds[0], .events = POLLIN};
        if (poll(&pfd, 1, 20) > 0) {
            ssize_t n = read(fds[0], bytes, sizeof(bytes));
            for (ssize_t i = 0; i + g_packed_size <= n; i += g_packed_size)
                if (bytes[i] == 235) changed = 1; /* real white output */
        }
    }
    assert(changed && now_ms() - started < 100);
    printf("FIFO: %d frames during 40 unchanged grabs; real change in %lld ms\n",
           frames, now_ms() - started);

    /* An idle writer must release its buffer claim before a mode switch;
       otherwise the event loop waits a second and abandons the old buffers. */
    usleep(50000);
    long long mode_started = now_ms();
    mode(6, 4, FOURCC('X','R','2','4'));
    long long mode_ms = now_ms() - mode_started;
    fprintf(stderr, "FIFO: mode change after idle took %lld ms\n", mode_ms);
    assert(mode_ms < 500 && "idle writer must not stall mode changes");
    /* Reads may combine old white frames and several new gray frames. */
    int gray_bytes = 0;
    long long gray_started = now_ms();
    while (gray_bytes < 36 && now_ms() - gray_started < 500) {
        struct pollfd new_mode = {.fd = fds[0], .events = POLLIN};
        if (poll(&new_mode, 1, 20) <= 0) continue;
        ssize_t n = read(fds[0], bytes, sizeof(bytes));
        for (ssize_t i = 0; i < n && gray_bytes < 36; i++) {
            if (!gray_bytes && bytes[i] != 37) continue;
            assert(bytes[i] == (gray_bytes < 24 ? 37 : 128)); /* 6x4 gray NV12 */
            gray_bytes++;
        }
    }
    assert(gray_bytes == 36);

    g_running = 0;
    pthread_mutex_lock(&g_swap_mutex);
    pthread_cond_broadcast(&g_frame_ready);
    pthread_mutex_unlock(&g_swap_mutex);
    pthread_join(writer, NULL);
    fprintf(stderr, "FIFO: writer voluntarily slept %ld times\n", writer_sleeps);
    assert(writer_sleeps <= 20 && "idle writer must wait for keepalive, not every frame tick");
    close(fds[0]); close(fds[1]);
    g_capture_fifo_fd = -1;
}

static void no_reference_memory(void) {
    mode(4, 4, FOURCC('X','R','2','4'));
    black_frame();
    free(g_reference_frame);
    g_reference_frame = NULL; /* optional cache unavailable, as after malloc failure */
    grab_now(); consume();
    assert(g_write[0] == 16);
    g_framebuffer[g_off_r] = 255;
    grab_now(); consume();
    assert(g_write[0] == 63);
}

int main(int argc, char **argv) {
    signal(SIGPIPE, SIG_IGN);
    pthread_condattr_t attr;
    pthread_condattr_init(&attr);
    pthread_condattr_setclock(&attr, CLOCK_MONOTONIC);
    pthread_cond_init(&g_frame_ready, &attr);
    pthread_condattr_destroy(&attr);
    if (argc > 1 && (strcmp(argv[1], "pool") == 0 || strcmp(argv[1], "pool2") == 0)) {
        if (strcmp(argv[1], "pool2") == 0) g_conv_thread_limit = 2;
        conv_pool_init();
        assert(g_nthreads <= g_conv_thread_limit);
    }
    if (argc < 2 || strcmp(argv[1], "writer") != 0) {
        static_damage();
        partial_damage();
        damage_fallbacks();
        padding_and_unused_channel();
        comparison_boundaries();
        buffer_rotation_and_mode();
        stale_rows();
        scaled_pixels();
        lagging_writer();
        vectorized_colour_blocks();
        native_conversion_parity();
    }
    fifo_backpressure();
    fifo_keepalive();
    no_reference_memory();
    pthread_mutex_lock(&g_pool_mtx);
    g_pool_shutdown = 1;
    pthread_cond_broadcast(&g_pool_go);
    pthread_mutex_unlock(&g_pool_mtx);
    for (int i = 1; i < g_nthreads; i++) pthread_join(g_pool[i], NULL);
    puts("PASS: false damage stays idle; RGB changes, buffer rotation, modes and scaling remain correct");
    return 0;
}
