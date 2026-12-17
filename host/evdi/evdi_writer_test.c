/* cc -O2 host/evdi/evdi_writer_test.c -pthread -levdi -o /tmp/evdi-writer-test */
#define main helper_main
#define evdi_register_buffer test_register_buffer
#define evdi_unregister_buffer test_unregister_buffer
#include "evdi_helper.c"
#undef main
#include <assert.h>

/* Only the DRM registration is stubbed. The writer, mode callback and FIFO are real. */
void test_register_buffer(evdi_handle handle, struct evdi_buffer buffer) {
    (void)handle; (void)buffer;
}
void test_unregister_buffer(evdi_handle handle, int id) {
    (void)handle; (void)id;
}

int main(void) {
    alarm(10);
    char dir[] = "/tmp/uscreen-writer-XXXXXX";
    assert(mkdtemp(dir));
    char path[128];
    snprintf(path, sizeof(path), "%s/frames", dir);
    assert(mkfifo(path, 0600) == 0);
    int reader = open(path, O_RDONLY | O_NONBLOCK);
    assert(reader >= 0);
    g_fifo_path = path;
    g_capture_fifo_fd = try_open_fifo();
    assert(g_capture_fifo_fd >= 0);
    unlink(path);
    rmdir(dir);
    assert(fcntl(reader, F_SETPIPE_SZ, 4096) >= 0);
    pthread_condattr_t attr;
    pthread_condattr_init(&attr);
    pthread_condattr_setclock(&attr, CLOCK_MONOTONIC);
    pthread_cond_init(&g_frame_ready, &attr);
    pthread_condattr_destroy(&attr);

    struct evdi_mode mode = {.width = 640, .height = 480, .bits_per_pixel = 32, .refresh_rate = 60};
    on_mode_changed(mode, NULL);
    size_t old_size = g_packed_size;
    unsigned char *expected = malloc(old_size);
    assert(expected);
    for (size_t i = 0; i < old_size; i++)
        expected[i] = (unsigned char)(i % 251);
    memcpy(g_latest, expected, old_size);
    pthread_t writer;
    assert(pthread_create(&writer, NULL, writer_thread, NULL) == 0);
    struct pollfd readable = {.fd = reader, .events = POLLIN};
    assert(poll(&readable, 1, 2000) == 1);

    long long start = now_us();
    mode.width = 800;
    on_mode_changed(mode, NULL);
    long long change_us = now_us() - start;
    fprintf(stderr, "Mode change with a stalled encoder: %lld us\n", change_us);
    assert(change_us < 750000);
    /* Stay stalled past the FIFO poll timeout, then verify the entire old frame. */
    usleep(350000);
    for (size_t pos = 0; pos < old_size;) {
        unsigned char bytes[4096];
        size_t left = old_size - pos;
        assert(poll(&readable, 1, 2000) == 1);
        ssize_t n = read(reader, bytes, left < sizeof(bytes) ? left : sizeof(bytes));
        assert(n > 0 && memcmp(bytes, expected + pos, n) == 0);
        pos += n;
    }
    free(expected);
    assert(poll(&readable, 1, 2000) == 1);
    /* Keep the second frame blocked and require the writer to stop. */
    g_running = 0;
    assert(pthread_join(writer, NULL) == 0);
    close(reader);
    close(g_capture_fifo_fd);
    return 0;
}
