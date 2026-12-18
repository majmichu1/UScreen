# Benchmarks

Numbers measured by the project, with the method, so they can be reproduced
or argued with. They are from one machine and one tablet; other hardware will
differ.

## Test configuration

| | |
| --- | --- |
| Date | 2026-08-26 to 2026-08-31 |
| UScreen | 1.0.0 – 1.1.0 |
| Host | Laptop, NVIDIA GeForce RTX 5060 Laptop GPU, Bazzite (Fedora Atomic) with KDE Plasma 6 on Wayland, kernel 7.2 |
| Tablet | Samsung Galaxy Tab S9 Ultra (Snapdragon 8 Gen 2), 2960×1848 @ 90 Hz |
| Link | USB-C cable, adb over USB; Wi-Fi tests on a 5 GHz (tablet) / 6 GHz (host) link to the same router, RSSI −37 / −44 dBm |
| Stream | 2960×1848, 90 fps target, constant-quality VBR (`quality = 12`, `bitrate` cap 60 Mbps), H.264 NVENC unless stated |
| Desktop content | a mostly static desktop with occasional window movement; bitrate on a static desktop settles around 0.5–4 Mbps |

## How latency is measured

The host logs **encode→ack** from encoder output until the Android render
acknowledgement returns over the input socket. The tablet measures arrival to
render using the timestamp from Android’s frame-rendered listener. Android
can deliver callbacks in batches, long after the reported render time. The legacy `decode_us` acknowledgement field still includes that delay,
so existing hosts continue to receive the same measurement. The new host
labels it **tablet arrival→callback**. Subtracting the two percentiles cannot
isolate one-way transport. Capture precedes both intervals.

To investigate a visible pause, enable **Show stats overlay** and tap **Mark a
pause** soon afterwards. Find the same marker ID in `adb logcat -s UScreenVideo:I`
and `journalctl --user -u uscreen`. The tablet summarizes arrivals in the last
eight seconds, sequence gaps, valid render samples and callback delays. A missing
render sample can be a late or absent callback. The host reports recent encoder
output and the age of its last frame when it received the marker. Each side
uses its own monotonic clock and retains up to 1,024 frames. A quiet desktop
can have long frame gaps without a freeze.

An older daemon logs the marker as an unrecognized input message and continues
streaming. The tablet still records its summary locally. An older app continues
sending its existing acknowledgements and offers no marker button.

## Results

### End-to-end, USB

| codec | p50 | p95 | notes |
| --- | --- | --- | --- |
| H.264 (NVENC) | 18–22 ms | 23–31 ms | default |
| HEVC (NVENC) | 15–18 ms | 20–23 ms | tablet has a dedicated low-latency HEVC decoder |
| HEVC Main10 (10-bit) | 16–17 ms | 19–22 ms | no measurable cost over 8-bit |

The original H.264 run reported about 15 ms on the tablet. The 5–7 ms
remainder included the return acknowledgement. The tablet's decoder is ~7–8 ms fixed plus ~1.2 ms
per megapixel, which is why `stream_scale = 2` (a quarter of the pixels)
brought p50 from 22 ms to 16 ms at the cost of softer text.

### Bitrate cap under sustained motion

The figures above come from a mostly static desktop, where the stream stays
far below the `bitrate` cap. With the whole tablet screen changing every
frame, the cap is what the stream runs at, and it shows in the tablet's
decode time. Measured on a second setup:

| | |
| --- | --- |
| Date | 2026-12-15 |
| UScreen | 1.2.20 |
| Host | Laptop, Intel Iris Xe (mutter's primary GPU) + NVIDIA GeForce RTX 3060 Laptop GPU, Ubuntu 26.04 with GNOME 50.1 on Wayland, kernel 7.0 |
| Tablet | Samsung Galaxy Tab S8 (Snapdragon 8 Gen 1), 2560×1600 @ 90 Hz, Android 16 |
| Link | adb over USB 2.0 |
| Stream | 2560×1600, HEVC Main10 (`hevc_nvenc`, `ten_bit = true`) |
| Content | a browser animation filling the tablet at 90 frames/s; six 5-second windows per row |

| `fps` | `quality` | `bitrate` cap | stream | encode→display p50 | p95 | decode+render p50 | p95 | wire |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 90 | 12 | 60000 | 57–59 Mbps | 18.0–18.3 ms | 35–41 ms | 12.5–12.8 ms | 26–35 ms | 5.2–5.7 ms |
| 90 | 18 | 60000 | 56 Mbps | 17.9–18.4 ms | 45–50 ms | 12.6–12.8 ms | 35–39 ms | 5.3–5.7 ms |
| 90 | 18 | 20000 | 19.4–19.6 Mbps | 14.7–15.0 ms | 20.0–20.7 ms | 10.5–10.7 ms | 14.5–15.2 ms | 4.1–4.3 ms |
| 60 | 18 | 20000 | 19.3–19.7 Mbps | 15.9–16.2 ms | 25.7–27.4 ms | 11.4–11.8 ms | 17.7–19.3 ms | 4.2–4.6 ms |

Under motion both `quality = 12` and `quality = 18` reach the cap, so the cap,
not `quality`, decides how large each frame is: about 80 KB at 60 Mbps and
90 fps, about 27 KB at 20 Mbps. The decoder's tail follows that size: its p95
goes from about 15 ms at the 20 Mbps cap to 26–39 ms at the 60 Mbps cap. At
the same cap, 60 fps was worse than 90 fps because each frame is larger (about
40 KB). The capture kept up with the target in every row (89–90 frames/s at
90 fps, 60 at 60 fps).

One tablet only, and a Snapdragon 8 Gen 1 is a generation older than the
reference one. Before raising `bitrate`, watch the `decode+render` p95 in the
daemon log with something moving on the tablet.

### USB vs Wi-Fi (H.264, quiet link)

| | USB | Wi-Fi, no radio lock | Wi-Fi, with lock (1.0.0+) |
| --- | --- | --- | --- |
| p50 (median of 5-second windows) | 22.0 ms | 32.0 ms | 22.8 ms |
| p95 (median of windows) | 25.3 ms | 113.7 ms | 78.6 ms |
| windows with p95 < 60 ms | 7/7 | 14/73 | 10/31 |
| worst single frame | 32 ms | 5775 ms | 2546 ms |

The app's low-latency Wi-Fi lock fixed the median (Android was dozing the
radio between frames). The tail is the wireless medium and the router, and no
signal strength fixes it — these figures are from a link with none of the
usual excuses. Wi-Fi stays a fallback.

### Host CPU

| encoder path | pipeline CPU (helper + encoder) |
| --- | --- |
| ffmpeg child process (default) | ~190 % of a core |
| in-process libavcodec (`--features inproc-encoder`) | ~97 % |

Latency identical either way; the encoder is not on the critical path.

Capture helper while the output is disabled (tablet unplugged, or graphics-
tablet mode): 96 % of a core before 0.4.0 (a poll loop with a deadline in the
past), 1.6 % after.

With ffmpeg 8 the encoder process was found at ~280 % of a core: the BT.709
tags passed as output options made ffmpeg convert every frame through RGB on
the CPU. Tagging the input instead (1.2.0) brings it to ~12 % at 90 fps.

### Frame rate ceiling of the EVDI capture cycle

The cycle is serial by the driver's design: the compositor renders the
virtual output and copies it out of the GPU into the EVDI framebuffer, the
helper copies that into its own buffer, and only then does the compositor
start the next frame. Measured on the reference laptop at 2960×1848 under
continuous motion (the helper prints both halves every 5 s):

| half of the cycle | 1.1.0 | 1.2.0 |
| --- | --- | --- |
| compositor answers a request | 9–11 ms | 9–11 ms |
| helper copies the frame (`evdi_grab_pixels`) | 6.3–6.7 ms | 4.0–5.0 ms (huge pages) |
| frames delivered at a 90 fps target | 52–57 /s | 58–63 /s |

So native resolution tops out around 60 frames/s on this hardware whatever
the target is, and the compositor's copy is the part nothing on our side can
shorten. `stream_scale` does not help here (it scales after the grab); a
smaller virtual mode does. A capture path that takes the frame from the
compositor as a GPU buffer (PipeWire/dmabuf) would remove both copies and is
on the roadmap.

## Limitations

- One host, one tablet model. The tablet's decoder dominates the budget, so
  other tablets will land elsewhere; a Snapdragon 8 Gen 2 is a fast one.
- The historical tables measured up to acknowledgement receipt on the host.
- "Windows with p95 < 60 ms" is a coarse stutter indicator, not a standard.
- No measurement yet of AMD/Intel VAAPI encoders or of libx264.

Reports with other hardware are welcome as
[compatibility issues](https://github.com/majmichu1/UScreen/issues/new?template=compatibility.yml);
the daemon's `Latency encode→ack` log line is all it takes.
