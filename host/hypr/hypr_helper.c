/* hypr_helper: UScreen's virtual display on Hyprland without the evdi module.
 *
 * Drop-in for evdi_helper. Same command line, same stdout protocol
 * (EVDI_CONNECTED / MODE_CHANGED / STREAM_SIZE) and the same NV12 frames
 * written to the capture FIFO, so the daemon's encoder and transport are
 * untouched. Instead of a DRM device it:
 *   1. creates a Hyprland headless output (`hyprctl output create headless`),
 *   2. gives it the tablet's mode unless a config rule already did,
 *   3. captures it with wlr-screencopy (shm, damage-driven),
 *   4. converts BGRx/RGBx to BT.709 limited-range NV12 across worker threads,
 *   5. removes the output again on exit.
 * Useful where evdi cannot load, e.g. Secure Boot with lockdown, or no DKMS.
 *
 * The output is named USCREEN-<n>; the daemon addresses it by that name.
 * --card N (N >= 1000) picks n = N - 999, mirroring evdi's per-tablet cards. */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "wlr-screencopy-unstable-v1-client-protocol.h"

#define HEADLESS_CARD_BASE 1000
#define IDLE_KEEPALIVE_MS 200
#define FIFO_STALL_MS 250
#define HYPRCTL_TIMEOUT_MS 2000
#define HYPRCTL_CLEANUP_TIMEOUT_MS 800
#define HYPRCTL_TERM_GRACE_MS 150
#define MAX_THREADS 8

static volatile sig_atomic_t g_running = 1;
static int g_w, g_h, g_refresh = 60, g_fps = 60, g_scale = 1, g_threads = 4;
static int g_out_w, g_out_h;
static size_t g_nv12_size;
static char g_name[64];
static const char *g_position = "auto-right";
static const char *g_fifo_path;
static char g_sig[512];

static void on_signal(int s) { (void)s; g_running = 0; }
static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (long long)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}
static void sleep_ms(int ms) {
    struct timespec t = { ms / 1000, (ms % 1000) * 1000000L };
    nanosleep(&t, NULL);
}

/* ---- hyprctl ---------------------------------------------------------- */

static int socket_live(const char *path) {
    struct sockaddr_un addr;
    if (strlen(path) >= sizeof addr.sun_path) return 0;
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) return 0;
    memset(&addr, 0, sizeof addr);
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, strlen(path) + 1);
    int ok = connect(fd, (struct sockaddr *)&addr, sizeof addr) == 0;
    close(fd);
    return ok;
}

/* A systemd user service may not inherit HYPRLAND_INSTANCE_SIGNATURE; take
   the newest instance whose socket accepts connections, as the daemon does. */
static void resolve_instance(void) {
    const char *env = getenv("HYPRLAND_INSTANCE_SIGNATURE");
    const char *rt = getenv("XDG_RUNTIME_DIR");
    char p[1024];
    if (env && *env && rt) {
        int n = snprintf(p, sizeof p, "%s/hypr/%s/.socket.sock", rt, env);
        if (n > 0 && (size_t)n < sizeof p && socket_live(p)) {
            snprintf(g_sig, sizeof g_sig, "%s", env);
            return;
        }
    }
    if (!rt) return;
    int dn = snprintf(p, sizeof p, "%s/hypr", rt);
    if (dn <= 0 || (size_t)dn >= sizeof p) return;
    DIR *d = opendir(p);
    if (!d) return;
    time_t best = 0;
    struct dirent *e;
    while ((e = readdir(d))) {
        if (e->d_name[0] == '.') continue;
        char s[1024];
        struct stat st;
        int sn = snprintf(s, sizeof s, "%s/hypr/%s/.socket.sock", rt, e->d_name);
        if (sn <= 0 || (size_t)sn >= sizeof s) continue;
        if (stat(s, &st) == 0 && st.st_mtime >= best && socket_live(s)) {
            best = st.st_mtime;
            snprintf(g_sig, sizeof g_sig, "%s", e->d_name);
        }
    }
    closedir(d);
    if (g_sig[0]) setenv("HYPRLAND_INSTANCE_SIGNATURE", g_sig, 1);
}

static void resolve_wayland_display(void) {
    const char *env = getenv("WAYLAND_DISPLAY");
    if (env && *env) return;
    const char *rt = getenv("XDG_RUNTIME_DIR");
    if (rt && *rt) {
        const char *cands[] = { "wayland-1", "wayland-0" };
        for (size_t i = 0; i < sizeof cands / sizeof cands[0]; i++) {
            char p[1024];
            int n = snprintf(p, sizeof p, "%s/%s", rt, cands[i]);
            if (n > 0 && (size_t)n < sizeof p && socket_live(p)) {
                setenv("WAYLAND_DISPLAY", cands[i], 1);
                return;
            }
        }
    }
    setenv("WAYLAND_DISPLAY", "wayland-1", 1);
}

static void terminate_child(pid_t pid, int *st) {
    pid_t r = waitpid(pid, st, WNOHANG);
    if (r == pid || (r < 0 && errno == ECHILD)) return;
    kill(-pid, SIGTERM);
    kill(pid, SIGTERM);
    long long grace_end = now_ms() + HYPRCTL_TERM_GRACE_MS;
    while (now_ms() < grace_end) {
        r = waitpid(pid, st, WNOHANG);
        if (r == pid || (r < 0 && errno == ECHILD)) return;
        sleep_ms(10);
    }
    kill(-pid, SIGKILL);
    kill(pid, SIGKILL);
    long long kill_end = now_ms() + HYPRCTL_TERM_GRACE_MS;
    while (now_ms() < kill_end) {
        r = waitpid(pid, st, WNOHANG);
        if (r == pid || (r < 0 && errno == ECHILD)) return;
        sleep_ms(10);
    }
    waitpid(pid, st, WNOHANG);
}

/* Run hyprctl with argv, capture stdout (truncated to cap) with a hard
   deadline and optional SIGTERM cancellation. No shell; O_CLOEXEC pipes so
   children do not inherit helper FDs. */
static int hyprctl_timed(char *out, size_t cap, int timeout_ms, int allow_cancel,
                         const char *a0, const char *a1, const char *a2, const char *a3) {
    if (out && cap) out[0] = 0;
    if (allow_cancel && !g_running) return -1;
    int pfd[2];
    if (pipe2(pfd, O_CLOEXEC) != 0) return -1;
    int rfl = fcntl(pfd[0], F_GETFL);
    if (rfl < 0 || fcntl(pfd[0], F_SETFL, rfl | O_NONBLOCK) < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return -1;
    }
    pid_t pid = fork();
    if (pid < 0) {
        close(pfd[0]);
        close(pfd[1]);
        return -1;
    }
    if (pid == 0) {
        setpgid(0, 0);
        if (pfd[1] == 1) {
            fcntl(1, F_SETFD, 0);
        } else {
            dup2(pfd[1], 1);
            close(pfd[1]);
        }
        close(pfd[0]);
        int dn = open("/dev/null", O_WRONLY | O_CLOEXEC);
        if (dn >= 0) {
            if (dn == 2) {
                fcntl(2, F_SETFD, 0);
            } else {
                dup2(dn, 2);
                close(dn);
            }
        }
        execlp("hyprctl", "hyprctl", a0, a1, a2, a3, (char *)NULL);
        _exit(127);
    }
    close(pfd[1]);

    long long deadline = now_ms() + timeout_ms;
    size_t n = 0;
    char sink[4096];
    int eof = 0, aborted = 0;
    while (!eof) {
        if ((allow_cancel && !g_running) || now_ms() >= deadline) {
            aborted = 1;
            break;
        }
        ssize_t r = read(pfd[0], (out && n + 1 < cap) ? out + n : sink,
                         (out && n + 1 < cap) ? cap - n - 1 : sizeof sink);
        if (r > 0) {
            if (out && n + 1 < cap) n += (size_t)r;
            continue;
        }
        if (r == 0) {
            eof = 1;
            break;
        }
        if (errno == EINTR) continue;
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            long long rem = deadline - now_ms();
            if (rem <= 0) {
                aborted = 1;
                break;
            }
            int slice = rem > 50 ? 50 : (int)rem;
            struct pollfd pf = { pfd[0], POLLIN, 0 };
            int pr = poll(&pf, 1, slice);
            if (pr < 0 && errno != EINTR) {
                aborted = 1;
                break;
            }
            continue;
        }
        aborted = 1;
        break;
    }
    close(pfd[0]);
    if (out && cap) out[n] = 0;

    int st = 0;
    if (!aborted) {
        for (;;) {
            pid_t wr = waitpid(pid, &st, WNOHANG);
            if (wr == pid) return WIFEXITED(st) ? WEXITSTATUS(st) : -1;
            if (wr < 0) {
                if (errno == EINTR) continue;
                return -1;
            }
            if ((allow_cancel && !g_running) || now_ms() >= deadline) {
                aborted = 1;
                break;
            }
            sleep_ms(10);
        }
    }
    terminate_child(pid, &st);
    return -1;
}

static int hyprctl(char *out, size_t cap, const char *a0, const char *a1, const char *a2, const char *a3) {
    return hyprctl_timed(out, cap, HYPRCTL_TIMEOUT_MS, 1, a0, a1, a2, a3);
}

/* Current size of our output from `hyprctl -j monitors all`; 0 if absent.
   A small scan rather than a JSON parser: find the name, read width/height
   within that monitor's entry. */
static int output_size(int *w, int *h) {
    static char buf[1 << 17];
    if (hyprctl(buf, sizeof buf, "-j", "monitors", "all", NULL) != 0) return 0;
    char key[96];
    snprintf(key, sizeof key, "\"name\": \"%s\"", g_name);
    char *p = strstr(buf, key);
    if (!p) {
        snprintf(key, sizeof key, "\"name\":\"%s\"", g_name);
        p = strstr(buf, key);
    }
    if (!p) return 0;
    char *next = strstr(p + strlen(key), "\"name\"");
    char *pw = strstr(p, "\"width\":");
    char *ph = strstr(p, "\"height\":");
    if (!pw || !ph) return 0;
    if (next && (pw > next || ph > next)) return 0;
    *w = atoi(pw + 8);
    *h = atoi(ph + 9);
    return 1;
}

static int scale_for(int w, int h) { return (w % 2 == 0 && h % 2 == 0 && w / 2 >= 1280) ? 2 : 1; }

/* Give the output the tablet's mode. A monitor rule of the user's for this
   name wins: it is applied at creation, so this only runs when the output
   came up at another size (Hyprland's headless default is 1920x1080). The
   rule is runtime-only, so a config reload can undo it; the capture loop
   notices the size change and calls this again. */
static void apply_mode(void) {
    char lua[512];
    snprintf(lua, sizeof lua,
             "hl.monitor({ output = \"%s\", mode = \"%dx%d@%d\", position = \"%s\", scale = %d })",
             g_name, g_w, g_h, g_refresh, g_position, scale_for(g_w, g_h));
    char out[256] = "";
    hyprctl(out, sizeof out, "eval", lua, NULL, NULL);
    if (!strstr(out, "ok")) {
        /* Hyprland before the Lua config: the classic keyword. */
        char rule[256];
        snprintf(rule, sizeof rule, "%s,%dx%d@%d,%s,%d",
                 g_name, g_w, g_h, g_refresh, g_position, scale_for(g_w, g_h));
        hyprctl(NULL, 0, "keyword", "monitor", rule, NULL);
    }
    fprintf(stderr, "[hypr-helper] applied mode %dx%d@%d (%s) to %s\n",
            g_w, g_h, g_refresh, g_position, g_name);
}

static void ensure_output(void) {
    int w, h;
    if (!output_size(&w, &h)) {
        hyprctl(NULL, 0, "output", "create", "headless", g_name);
        for (int i = 0; i < 40 && g_running && !output_size(&w, &h); i++) sleep_ms(50);
        fprintf(stderr, "[hypr-helper] created headless output %s\n", g_name);
    }
    for (int i = 0; i < 6 && g_running; i++) { /* let a config rule land first */
        if (output_size(&w, &h) && w == g_w && h == g_h) return;
        sleep_ms(50);
    }
    if (g_running) apply_mode();
}

static void remove_output(void) {
    /* Runs after SIGTERM sets g_running = 0, so disable cancellation here
       but keep a short deadline well within the daemon's shutdown grace. */
    hyprctl_timed(NULL, 0, HYPRCTL_CLEANUP_TIMEOUT_MS, 0, "output", "remove", g_name, NULL);
    fprintf(stderr, "[hypr-helper] removed headless output %s\n", g_name);
}

/* Fallback for custom EDID files whose names do not contain `-WxH@R`:
   read the preferred mode from the first detailed timing descriptor. */
static int mode_from_edid_file(const char *path, int *w, int *h, int *refresh) {
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    uint8_t edid[128];
    size_t n = 0;
    while (n < sizeof edid) {
        ssize_t r = read(fd, edid + n, sizeof edid - n);
        if (r > 0) n += (size_t)r;
        else if (r < 0 && errno == EINTR) continue;
        else break;
    }
    close(fd);
    if (n < 72) return 0;
    static const uint8_t hdr[8] = { 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00 };
    if (memcmp(edid, hdr, sizeof hdr) != 0) return 0;
    int pclk_10khz = edid[54] | ((int)edid[55] << 8);
    int h_act = edid[56] | (((int)edid[58] >> 4) << 8);
    int h_blk = edid[57] | (((int)edid[58] & 0x0F) << 8);
    int v_act = edid[59] | (((int)edid[61] >> 4) << 8);
    int v_blk = edid[60] | (((int)edid[61] & 0x0F) << 8);
    if (h_act < 64 || v_act < 64) return 0;
    *w = h_act;
    *h = v_act;
    long total = (long)(h_act + h_blk) * (long)(v_act + v_blk);
    if (pclk_10khz > 0 && total > 0) {
        long r = ((long)pclk_10khz * 10000L + total / 2) / total;
        if (r >= 10 && r <= 240) *refresh = (int)r;
    }
    return 1;
}

/* ---- NV12 conversion ---------------------------------------------------- */

typedef struct {
    const uint8_t *src;
    int stride, rb, gb, bb, yinv;
    uint8_t *dst;
    int r0, r1;
} job_t;

static inline uint8_t clamp_u8(int v) {
    return (uint8_t)(v < 0 ? 0 : (v > 255 ? 255 : v));
}

static inline void px(const job_t *j, int x, int y, int *r, int *g, int *b) {
    /* Mean of the scale x scale source block for output pixel (x, y). */
    int s = g_scale, R = 0, G = 0, B = 0;
    for (int dy = 0; dy < s; dy++) {
        int sy = y * s + dy;
        if (j->yinv) sy = g_h - 1 - sy;
        const uint8_t *row = j->src + (size_t)sy * j->stride + (size_t)x * s * 4;
        for (int dx = 0; dx < s; dx++) {
            R += row[dx * 4 + j->rb];
            G += row[dx * 4 + j->gb];
            B += row[dx * 4 + j->bb];
        }
    }
    int n = s * s;
    *r = R / n;
    *g = G / n;
    *b = B / n;
}

static void convert_rows(const job_t *j) {
    uint8_t *Y = j->dst, *UV = j->dst + (size_t)g_out_w * g_out_h;
    for (int cy = j->r0; cy < j->r1; cy++) {
        int y0 = cy * 2;
        uint8_t *y0p = Y + (size_t)y0 * g_out_w;
        uint8_t *y1p = y0p + g_out_w;
        uint8_t *uvp = UV + (size_t)cy * g_out_w;
        if (g_scale == 1) {
            int s0 = j->yinv ? g_h - 1 - y0 : y0;
            int s1 = j->yinv ? g_h - 2 - y0 : y0 + 1;
            const uint8_t *a = j->src + (size_t)s0 * j->stride;
            const uint8_t *b = j->src + (size_t)s1 * j->stride;
            const int rb = j->rb, gb = j->gb, bb = j->bb;
            for (int x = 0; x < g_out_w; x += 2) {
                const uint8_t *p0 = a + (size_t)x * 4, *p1 = p0 + 4;
                const uint8_t *p2 = b + (size_t)x * 4, *p3 = p2 + 4;
                y0p[x]     = (uint8_t)(((47 * p0[rb] + 157 * p0[gb] + 16 * p0[bb] + 128) >> 8) + 16);
                y0p[x + 1] = (uint8_t)(((47 * p1[rb] + 157 * p1[gb] + 16 * p1[bb] + 128) >> 8) + 16);
                y1p[x]     = (uint8_t)(((47 * p2[rb] + 157 * p2[gb] + 16 * p2[bb] + 128) >> 8) + 16);
                y1p[x + 1] = (uint8_t)(((47 * p3[rb] + 157 * p3[gb] + 16 * p3[bb] + 128) >> 8) + 16);
                int R = (p0[rb] + p1[rb] + p2[rb] + p3[rb] + 2) >> 2;
                int G = (p0[gb] + p1[gb] + p2[gb] + p3[gb] + 2) >> 2;
                int B = (p0[bb] + p1[bb] + p2[bb] + p3[bb] + 2) >> 2;
                /* Coefficients sum to 0 (-25 - 87 + 112 = 0; 112 - 102 - 10 = 0),
                   keeping pure greys neutral at 128, matching evdi_helper. */
                uvp[x]     = clamp_u8(((-25 * R - 87 * G + 112 * B + 128) >> 8) + 128);
                uvp[x + 1] = clamp_u8(((112 * R - 102 * G - 10 * B + 128) >> 8) + 128);
            }
        } else {
            for (int x = 0; x < g_out_w; x += 2) {
                int r[4], g[4], b[4];
                px(j, x, y0, &r[0], &g[0], &b[0]);
                px(j, x + 1, y0, &r[1], &g[1], &b[1]);
                px(j, x, y0 + 1, &r[2], &g[2], &b[2]);
                px(j, x + 1, y0 + 1, &r[3], &g[3], &b[3]);
                uint8_t *ys[4] = { y0p + x, y0p + x + 1, y1p + x, y1p + x + 1 };
                for (int k = 0; k < 4; k++) {
                    *ys[k] = (uint8_t)(((47 * r[k] + 157 * g[k] + 16 * b[k] + 128) >> 8) + 16);
                }
                int R = (r[0] + r[1] + r[2] + r[3] + 2) >> 2;
                int G = (g[0] + g[1] + g[2] + g[3] + 2) >> 2;
                int B = (b[0] + b[1] + b[2] + b[3] + 2) >> 2;
                uvp[x]     = clamp_u8(((-25 * R - 87 * G + 112 * B + 128) >> 8) + 128);
                uvp[x + 1] = clamp_u8(((112 * R - 102 * G - 10 * B + 128) >> 8) + 128);
            }
        }
    }
}

static void *conv_thread(void *a) {
    convert_rows((job_t *)a);
    return NULL;
}

static void to_nv12(const uint8_t *src, int stride, int rb, int gb, int bb, int yinv, uint8_t *dst) {
    pthread_t t[MAX_THREADS];
    job_t j[MAX_THREADS];
    int created[MAX_THREADS] = { 0 };
    int rows = g_out_h / 2, n = g_threads;
    for (int i = 0; i < n; i++) {
        j[i] = (job_t){ src, stride, rb, gb, bb, yinv, dst, rows * i / n, rows * (i + 1) / n };
        if (i) {
            if (pthread_create(&t[i], NULL, conv_thread, &j[i]) == 0) {
                created[i] = 1;
            } else {
                convert_rows(&j[i]);
            }
        }
    }
    convert_rows(&j[0]);
    for (int i = 1; i < n; i++) {
        if (created[i]) pthread_join(t[i], NULL);
    }
}

/* ---- FIFO writer: latest frame, rate-capped, keepalive while idle ------- */

static pthread_mutex_t g_mx = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t g_cv;
static uint8_t *g_fill, *g_latest, *g_write;
static int g_latest_valid, g_have_any;
static _Atomic unsigned long g_frames_in, g_frames_out;

static void publish(void) {
    pthread_mutex_lock(&g_mx);
    uint8_t *t = g_latest;
    g_latest = g_fill;
    g_fill = t;
    g_latest_valid = 1;
    g_have_any = 1;
    pthread_cond_signal(&g_cv);
    pthread_mutex_unlock(&g_mx);
    atomic_fetch_add_explicit(&g_frames_in, 1, memory_order_relaxed);
}

static int open_fifo(void) {
    /* Keep O_NONBLOCK so a multi-megabyte frame write cannot block forever in
       the kernel on a stalled reader and stall SIGTERM shutdown; O_CLOEXEC so
       hyprctl child processes never inherit the capture FIFO. */
    int fd = open(g_fifo_path, O_WRONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return -1;
    for (int sz = 1 << 20; sz >= 1 << 16; sz >>= 1) {
        if (fcntl(fd, F_SETPIPE_SZ, sz) >= 0) break;
    }
    fprintf(stderr, "[hypr-helper] capture FIFO opened\n");
    return fd;
}

static void *writer(void *arg) {
    (void)arg;
    const long long period_ns = 1000000000LL / g_fps;
    struct timespec next;
    clock_gettime(CLOCK_MONOTONIC, &next);
    long long last_write = 0;
    int fd = -1;
    while (g_running) {
        if (fd < 0 && (fd = open_fifo()) < 0) {
            sleep_ms(50);
            continue;
        }
        pthread_mutex_lock(&g_mx);
        while (g_running && !g_latest_valid) {
            long long wait = g_have_any ? IDLE_KEEPALIVE_MS - (now_ms() - last_write) : 50;
            if (g_have_any && wait <= 0) break;
            struct timespec u;
            clock_gettime(CLOCK_MONOTONIC, &u);
            long long ns = u.tv_nsec + wait * 1000000LL;
            u.tv_sec += ns / 1000000000LL;
            u.tv_nsec = ns % 1000000000LL;
            if (pthread_cond_timedwait(&g_cv, &g_mx, &u) == ETIMEDOUT) break;
        }
        if (!g_have_any || !g_running) {
            pthread_mutex_unlock(&g_mx);
            continue;
        }
        if (g_latest_valid) {
            uint8_t *t = g_write;
            g_write = g_latest;
            g_latest = t;
            g_latest_valid = 0;
        }
        pthread_mutex_unlock(&g_mx);

        while (g_running) {
            struct timespec now;
            clock_gettime(CLOCK_MONOTONIC, &now);
            long long ahead = (next.tv_sec - now.tv_sec) * 1000000000LL + (next.tv_nsec - now.tv_nsec);
            if (ahead <= 0) {
                if (-ahead > 4 * period_ns) next = now;
                break;
            }
            long long slice = ahead > 50000000LL ? 50000000LL : ahead;
            struct timespec g = { slice / 1000000000LL, slice % 1000000000LL };
            nanosleep(&g, NULL);
        }
        if (!g_running) break;
        long long nn = next.tv_nsec + period_ns;
        next.tv_sec += nn / 1000000000LL;
        next.tv_nsec = nn % 1000000000LL;

        last_write = now_ms();
        const uint8_t *p = g_write;
        size_t left = g_nv12_size;
        long long progress_ms = now_ms();
        while (left && g_running) {
            ssize_t n = write(fd, p, left);
            if (n > 0) {
                p += n;
                left -= (size_t)n;
                progress_ms = now_ms();
                continue;
            }
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                long long elapsed = now_ms() - progress_ms;
                if (elapsed >= FIFO_STALL_MS) {
                    fprintf(stderr, "[hypr-helper] encoder not reading, closing FIFO\n");
                    close(fd);
                    fd = -1;
                    break;
                }
                int slice = (int)(FIFO_STALL_MS - elapsed);
                if (slice > 50) slice = 50;
                struct pollfd w = { fd, POLLOUT, 0 };
                int pr = poll(&w, 1, slice);
                if (pr < 0) {
                    if (errno == EINTR) continue;
                    close(fd);
                    fd = -1;
                    break;
                }
                if (pr > 0 && (w.revents & (POLLERR | POLLHUP | POLLNVAL))) {
                    fprintf(stderr, "[hypr-helper] encoder not reading, closing FIFO\n");
                    close(fd);
                    fd = -1;
                    break;
                }
                continue;
            }
            fprintf(stderr, "[hypr-helper] FIFO write failed, closing FIFO\n");
            close(fd);
            fd = -1;
            break;
        }
        if (!left) atomic_fetch_add_explicit(&g_frames_out, 1, memory_order_relaxed);
    }
    if (fd >= 0) close(fd);
    return NULL;
}

/* ---- Wayland / wlr-screencopy ------------------------------------------ */

static struct wl_shm *g_shm;
static struct zwlr_screencopy_manager_v1 *g_mgr;
static uint32_t g_mgr_ver;
static struct wl_output *g_output;
static uint32_t g_output_global;
static int g_output_gone;

typedef struct {
    struct wl_output *o;
    uint32_t id;
} cand_t;
static cand_t g_cands[16];
static int g_ncands;

static void out_geometry(void *d, struct wl_output *o, int32_t x, int32_t y,
                         int32_t pw, int32_t ph, int32_t sp, const char *mk,
                         const char *md, int32_t t) {
    (void)d; (void)o; (void)x; (void)y; (void)pw; (void)ph;
    (void)sp; (void)mk; (void)md; (void)t;
}
static void out_mode(void *d, struct wl_output *o, uint32_t f, int32_t w, int32_t h, int32_t r) {
    (void)d; (void)o; (void)f; (void)w; (void)h; (void)r;
}
static void out_done(void *d, struct wl_output *o) { (void)d; (void)o; }
static void out_scale(void *d, struct wl_output *o, int32_t f) { (void)d; (void)o; (void)f; }
static void out_name(void *d, struct wl_output *o, const char *name) {
    uint32_t id = (uint32_t)(uintptr_t)d;
    if (strcmp(name, g_name) == 0) {
        g_output = o;
        g_output_global = id;
    }
}
static void out_desc(void *d, struct wl_output *o, const char *s) { (void)d; (void)o; (void)s; }
static const struct wl_output_listener out_l = {
    out_geometry, out_mode, out_done, out_scale, out_name, out_desc
};

static void reg_global(void *d, struct wl_registry *r, uint32_t id, const char *iface, uint32_t ver) {
    (void)d;
    if (!strcmp(iface, wl_shm_interface.name)) {
        g_shm = wl_registry_bind(r, id, &wl_shm_interface, 1);
    } else if (!strcmp(iface, zwlr_screencopy_manager_v1_interface.name)) {
        g_mgr_ver = ver < 3 ? ver : 3;
        g_mgr = wl_registry_bind(r, id, &zwlr_screencopy_manager_v1_interface, g_mgr_ver);
    } else if (!strcmp(iface, wl_output_interface.name) && ver >= 4 && !g_output) {
        struct wl_output *o = wl_registry_bind(r, id, &wl_output_interface, 4);
        wl_output_add_listener(o, &out_l, (void *)(uintptr_t)id);
        if (g_ncands < 16) g_cands[g_ncands++] = (cand_t){ o, id };
    }
}
static void reg_remove(void *d, struct wl_registry *r, uint32_t id) {
    (void)d; (void)r;
    if (g_output && id == g_output_global) g_output_gone = 1;
}
static const struct wl_registry_listener reg_l = { reg_global, reg_remove };

/* One capture in flight at a time. */
struct cap {
    struct wl_buffer *buf;
    void *data;
    size_t size;
    uint32_t fmt;
    int w, h, stride;
    int yinv;
    int state; /* 0 pending, 1 ready, -1 failed */
};
static struct cap g_cap;
static int g_chosen;      /* a format was taken for the frame in flight */
static int g_nodamage;    /* benchmark: copy every frame, damaged or not */

static void start_frame_copy(struct zwlr_screencopy_frame_v1 *f) {
    if (!g_cap.buf) {
        g_cap.state = -1;
        return;
    }
    /* With damage: Hyprland answers only once something on the output changed,
       so a still desktop costs nothing; the writer's keepalive covers it. */
    if (g_nodamage || g_mgr_ver < 2) zwlr_screencopy_frame_v1_copy(f, g_cap.buf);
    else zwlr_screencopy_frame_v1_copy_with_damage(f, g_cap.buf);
}

static void f_buffer(void *d, struct zwlr_screencopy_frame_v1 *f,
                     uint32_t fmt, uint32_t w, uint32_t h, uint32_t stride) {
    (void)d;
    if (g_chosen) return;
    if (fmt != WL_SHM_FORMAT_XRGB8888 && fmt != WL_SHM_FORMAT_ARGB8888 &&
        fmt != WL_SHM_FORMAT_XBGR8888 && fmt != WL_SHM_FORMAT_ABGR8888) {
        return;
    }
    if (w == 0 || h == 0 || stride < w * 4 || (uint64_t)stride * h > (uint64_t)INT32_MAX) {
        return;
    }
    if (g_cap.buf && (g_cap.w != (int)w || g_cap.h != (int)h || g_cap.stride != (int)stride || g_cap.fmt != fmt)) {
        wl_buffer_destroy(g_cap.buf);
        munmap(g_cap.data, g_cap.size);
        g_cap.buf = NULL;
        g_cap.data = NULL;
        g_cap.size = 0;
    }
    if (!g_cap.buf) {
        size_t size = (size_t)stride * h;
        int fd = memfd_create("uscreen-capture", MFD_CLOEXEC);
        if (fd < 0 || ftruncate(fd, (off_t)size) < 0) {
            if (fd >= 0) close(fd);
            return;
        }
        void *data = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        if (data == MAP_FAILED) {
            close(fd);
            return;
        }
        struct wl_shm_pool *pool = wl_shm_create_pool(g_shm, fd, (int32_t)size);
        g_cap.buf = wl_shm_pool_create_buffer(pool, 0, (int32_t)w, (int32_t)h, (int32_t)stride, fmt);
        wl_shm_pool_destroy(pool);
        close(fd);
        if (!g_cap.buf) {
            munmap(data, size);
            return;
        }
        g_cap.data = data;
        g_cap.size = size;
        g_cap.w = (int)w;
        g_cap.h = (int)h;
        g_cap.stride = (int)stride;
        g_cap.fmt = fmt;
    }
    g_chosen = 1;
    if (g_mgr_ver < 3) start_frame_copy(f);
}
static void f_flags(void *d, struct zwlr_screencopy_frame_v1 *f, uint32_t flags) {
    (void)d; (void)f;
    g_cap.yinv = (flags & ZWLR_SCREENCOPY_FRAME_V1_FLAGS_Y_INVERT) != 0;
}
static void f_ready(void *d, struct zwlr_screencopy_frame_v1 *f, uint32_t a, uint32_t b, uint32_t c) {
    (void)d; (void)f; (void)a; (void)b; (void)c;
    g_cap.state = 1;
}
static void f_failed(void *d, struct zwlr_screencopy_frame_v1 *f) {
    (void)d; (void)f;
    g_cap.state = -1;
}
static void f_damage(void *d, struct zwlr_screencopy_frame_v1 *f,
                     uint32_t x, uint32_t y, uint32_t w, uint32_t h) {
    (void)d; (void)f; (void)x; (void)y; (void)w; (void)h;
}
static void f_linux_dmabuf(void *d, struct zwlr_screencopy_frame_v1 *f,
                           uint32_t a, uint32_t b, uint32_t c) {
    (void)d; (void)f; (void)a; (void)b; (void)c;
}
static void f_buffer_done(void *d, struct zwlr_screencopy_frame_v1 *f) {
    (void)d;
    start_frame_copy(f);
}
static const struct zwlr_screencopy_frame_v1_listener frame_l = {
    f_buffer, f_flags, f_ready, f_failed, f_damage, f_linux_dmabuf, f_buffer_done
};

static const char *parse_position(const char *s) {
    if (!strcmp(s, "left")) return "auto-left";
    if (!strcmp(s, "above") || !strcmp(s, "top")) return "auto-up";
    if (!strcmp(s, "below") || !strcmp(s, "bottom")) return "auto-down";
    return "auto-right";
}

/* ---- main --------------------------------------------------------------- */

int main(int argc, char **argv) {
    const char *edid = NULL;
    int card = -1;
    for (int i = 1; i < argc; i++) {
        if (!strcmp(argv[i], "--edid") && i + 1 < argc) edid = argv[++i];
        else if (!strcmp(argv[i], "--capture-fifo") && i + 1 < argc) g_fifo_path = argv[++i];
        else if (!strcmp(argv[i], "--fps") && i + 1 < argc) {
            g_fps = atoi(argv[++i]);
            if (g_fps < 1 || g_fps > 240) g_fps = 60;
        } else if (!strcmp(argv[i], "--scale") && i + 1 < argc) {
            g_scale = atoi(argv[++i]);
            if (g_scale < 1) g_scale = 1;
            if (g_scale > 4) g_scale = 4;
        } else if (!strcmp(argv[i], "--card") && i + 1 < argc) card = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--conversion-threads") && i + 1 < argc) g_threads = atoi(argv[++i]);
        else if (!strcmp(argv[i], "--size") && i + 1 < argc) sscanf(argv[++i], "%dx%d@%d", &g_w, &g_h, &g_refresh);
        else if (!strcmp(argv[i], "--position") && i + 1 < argc) g_position = parse_position(argv[++i]);
    }
    if (g_threads < 1) g_threads = 1;
    if (g_threads > MAX_THREADS) g_threads = MAX_THREADS;
    /* The daemon names its EDID files <...>-WxH@R-<...>.bin; fall back to
       parsing DTD 1 in the EDID binary for custom --edid filenames. */
    if (!g_w && edid) {
        const char *b = strrchr(edid, '/');
        b = b ? b + 1 : edid;
        for (const char *p = b; *p; p++) {
            if (*p == '-' && sscanf(p + 1, "%dx%d@%d", &g_w, &g_h, &g_refresh) == 3) break;
        }
        if (!g_w) mode_from_edid_file(edid, &g_w, &g_h, &g_refresh);
    }
    if (g_w < 64 || g_h < 64 || !g_fifo_path) {
        fprintf(stderr, "usage: hypr_helper --edid <file> | --size WxH@R --capture-fifo PATH [--fps N] [--scale N] [--card N] [--position right|left|above|below]\n");
        return 2;
    }
    g_w &= ~1;
    g_h &= ~1;
    int slot_card = card >= HEADLESS_CARD_BASE ? card : HEADLESS_CARD_BASE;
    snprintf(g_name, sizeof g_name, "USCREEN-%d", slot_card - HEADLESS_CARD_BASE + 1);
    g_out_w = (g_w / g_scale) & ~1;
    g_out_h = (g_h / g_scale) & ~1;
    if (g_out_w < 2) g_out_w = 2;
    if (g_out_h < 2) g_out_h = 2;
    g_nv12_size = (size_t)g_out_w * (size_t)g_out_h * 3 / 2;

    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_signal;
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);

    pthread_condattr_t ca;
    pthread_condattr_init(&ca);
    pthread_condattr_setclock(&ca, CLOCK_MONOTONIC);
    pthread_cond_init(&g_cv, &ca);
    pthread_condattr_destroy(&ca);

    g_nodamage = getenv("USCREEN_HYPR_NODAMAGE") != NULL;
    resolve_instance();
    if (!g_sig[0]) {
        fprintf(stderr, "[hypr-helper] no running Hyprland found\n");
        return 1;
    }
    resolve_wayland_display();
    ensure_output();
    if (!g_running) {
        remove_output();
        return 0;
    }

    struct wl_display *dpy = wl_display_connect(NULL);
    if (!dpy) {
        fprintf(stderr, "[hypr-helper] cannot connect to Wayland\n");
        remove_output();
        return 1;
    }
    struct wl_registry *reg = wl_display_get_registry(dpy);
    wl_registry_add_listener(reg, &reg_l, NULL);
    for (int i = 0; i < 40 && g_running && !g_output; i++) {
        if (wl_display_roundtrip(dpy) < 0) break;
        if (!g_output) sleep_ms(50);
    }
    if (!g_shm || !g_mgr || !g_output) {
        fprintf(stderr, "[hypr-helper] missing %s\n",
                !g_mgr ? "wlr-screencopy" : !g_shm ? "wl_shm" : "headless wl_output");
        for (int i = 0; i < g_ncands; i++) wl_output_release(g_cands[i].o);
        if (g_mgr) zwlr_screencopy_manager_v1_destroy(g_mgr);
        if (g_shm) wl_shm_destroy(g_shm);
        wl_registry_destroy(reg);
        wl_display_disconnect(dpy);
        remove_output();
        return 1;
    }
    for (int i = 0; i < g_ncands; i++) {
        if (g_cands[i].o != g_output) wl_output_release(g_cands[i].o);
    }

    g_fill = calloc(1, g_nv12_size);
    g_latest = calloc(1, g_nv12_size);
    g_write = calloc(1, g_nv12_size);
    if (!g_fill || !g_latest || !g_write) {
        fprintf(stderr, "[hypr-helper] failed to allocate NV12 buffers\n");
        free(g_fill);
        free(g_latest);
        free(g_write);
        wl_output_release(g_output);
        zwlr_screencopy_manager_v1_destroy(g_mgr);
        wl_shm_destroy(g_shm);
        wl_registry_destroy(reg);
        wl_display_disconnect(dpy);
        remove_output();
        return 1;
    }
    /* Black is Y=16, UV=128 in limited range; start there, not at zero (green). */
    uint8_t *bufs[3] = { g_fill, g_latest, g_write };
    size_t y_bytes = (size_t)g_out_w * (size_t)g_out_h;
    for (int k = 0; k < 3; k++) {
        memset(bufs[k], 16, y_bytes);
        memset(bufs[k] + y_bytes, 128, y_bytes / 2);
    }

    printf("EVDI_CONNECTED card%d\n", slot_card);
    printf("MODE_CHANGED %d %d %d\n", g_w, g_h, g_refresh);
    printf("STREAM_SIZE %d %d\n", g_out_w, g_out_h);
    fflush(stdout);
    fprintf(stderr, "[hypr-helper] streaming %s %dx%d@%d -> %dx%d NV12, %d fps cap, %d threads\n",
            g_name, g_w, g_h, g_refresh, g_out_w, g_out_h, g_fps, g_threads);

    pthread_t wt;
    if (pthread_create(&wt, NULL, writer, NULL) != 0) {
        fprintf(stderr, "[hypr-helper] failed to start writer thread\n");
        free(g_fill);
        free(g_latest);
        free(g_write);
        wl_output_release(g_output);
        zwlr_screencopy_manager_v1_destroy(g_mgr);
        wl_shm_destroy(g_shm);
        wl_registry_destroy(reg);
        wl_display_disconnect(dpy);
        remove_output();
        return 1;
    }

    long long last_fix = 0, last_stat = now_ms();
    int rc = 0;
    while (g_running && !g_output_gone) {
        g_cap.state = 0;
        g_chosen = 0;
        struct zwlr_screencopy_frame_v1 *fr = zwlr_screencopy_manager_v1_capture_output(g_mgr, 1, g_output);
        zwlr_screencopy_frame_v1_add_listener(fr, &frame_l, NULL);
        wl_display_flush(dpy);
        while (g_running && !g_output_gone && g_cap.state == 0) {
            int dispatched_err = 0;
            while (wl_display_prepare_read(dpy) != 0) {
                if (wl_display_dispatch_pending(dpy) < 0) {
                    dispatched_err = 1;
                    break;
                }
            }
            if (dispatched_err) {
                fprintf(stderr, "[hypr-helper] Wayland connection lost\n");
                g_running = 0;
                rc = 1;
                break;
            }
            if (!g_running || g_output_gone || g_cap.state != 0) {
                wl_display_cancel_read(dpy);
                break;
            }
            if (wl_display_flush(dpy) < 0 && errno != EAGAIN) {
                wl_display_cancel_read(dpy);
                fprintf(stderr, "[hypr-helper] Wayland flush failed\n");
                g_running = 0;
                rc = 1;
                break;
            }
            struct pollfd p = { wl_display_get_fd(dpy), POLLIN, 0 };
            if (poll(&p, 1, 250) > 0) {
                wl_display_read_events(dpy);
                wl_display_dispatch_pending(dpy);
            } else {
                wl_display_cancel_read(dpy);
            }
            if (wl_display_get_error(dpy)) {
                fprintf(stderr, "[hypr-helper] Wayland connection lost\n");
                g_running = 0;
                rc = 1;
            }
        }
        zwlr_screencopy_frame_v1_destroy(fr);
        if (g_cap.state == 1) {
            if (g_cap.w == g_w && g_cap.h == g_h) {
                int rb = 2, gb = 1, bb = 0;   /* XRGB8888 in memory: B G R X */
                if (g_cap.fmt == WL_SHM_FORMAT_XBGR8888 || g_cap.fmt == WL_SHM_FORMAT_ABGR8888) {
                    rb = 0;
                    bb = 2;
                }
                to_nv12(g_cap.data, g_cap.stride, rb, gb, bb, g_cap.yinv, g_fill);
                publish();
            } else if (now_ms() - last_fix > 1500) {
                /* A config reload dropped our mode rule: put it back. */
                fprintf(stderr, "[hypr-helper] %s is %dx%d, want %dx%d\n", g_name, g_cap.w, g_cap.h, g_w, g_h);
                apply_mode();
                last_fix = now_ms();
            } else {
                sleep_ms(20);
            }
        } else if (g_cap.state == -1) {
            sleep_ms(20);
        }
        if (now_ms() - last_stat > 30000) {
            unsigned long fin = atomic_exchange_explicit(&g_frames_in, 0, memory_order_relaxed);
            unsigned long fout = atomic_exchange_explicit(&g_frames_out, 0, memory_order_relaxed);
            fprintf(stderr, "[hypr-helper] %lu frames captured, %lu written in the last 30s\n", fin, fout);
            last_stat = now_ms();
        }
    }
    if (g_output_gone) {
        fprintf(stderr, "[hypr-helper] %s went away\n", g_name);
        rc = 1;
    }
    g_running = 0;
    pthread_mutex_lock(&g_mx);
    pthread_cond_broadcast(&g_cv);
    pthread_mutex_unlock(&g_mx);
    pthread_join(wt, NULL);
    if (g_cap.buf) {
        wl_buffer_destroy(g_cap.buf);
        munmap(g_cap.data, g_cap.size);
    }
    wl_output_release(g_output);
    zwlr_screencopy_manager_v1_destroy(g_mgr);
    wl_shm_destroy(g_shm);
    wl_registry_destroy(reg);
    wl_display_disconnect(dpy);
    free(g_fill);
    free(g_latest);
    free(g_write);
    remove_output();
    return rc;
}
