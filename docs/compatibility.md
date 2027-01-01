# Compatibility

What UScreen has actually been run on. Rows come from the maintainer and from
[compatibility reports](https://github.com/majmichu1/UScreen/issues?q=label%3Acompatibility);
please add yours.

## Host

| distribution | desktop | GPU / encoder | result | source |
| --- | --- | --- | --- | --- |
| Bazzite (Fedora Atomic 42) | KDE Plasma 6, Wayland | NVIDIA RTX 5060 Laptop, `h264_nvenc` / `hevc_nvenc` | works; all measurements in [benchmarks.md](benchmarks.md) | maintainer |
| Arch Linux | KDE Plasma, Wayland | — | works — externally verified on a real system twice. v1.0.2: installed through `install.sh` plus the EVDI initialisation described in the issue; the application connected and ran successfully. v1.1.0: the PKGBUILD via `makepkg -si` with `evdi-dkms` from the AUR, no dependency or path issues; menu entry, tray icon and its Settings entry all work. A bug from that report — input staying on the laptop screen after leaving graphics-tablet mode ([issue #6](https://github.com/majmichu1/UScreen/issues/6)) — is fixed in 1.2.0 | [v1.0.2 report](https://github.com/majmichu1/UScreen/issues/2#issuecomment-5478643599), [v1.1.0 PKGBUILD report](https://github.com/majmichu1/UScreen/issues/3#issuecomment-5494961262) |
| KDE Neon (Plasma 6.7.5) | KDE Plasma, Wayland | AMD, `h264_vaapi` | works — touch, pen tilt (1.2.3) and daemon-at-boot with the virtual monitor appearing only while the tablet is attached (1.2.3), all confirmed by the reporter; evdi had to be installed by hand | [issue #9](https://github.com/majmichu1/UScreen/issues/9#issuecomment-5661447326), [#11](https://github.com/majmichu1/UScreen/issues/11) |
| Q4OS 6 (Debian 13) | KDE Plasma 6.2 | — | works on a mainline 6.14 kernel once the evdi module is built from upstream — Debian's `evdi-dkms` 1.14.8 does not build there; the `.deb` installs cleanly since 1.2.3 | [issue #13](https://github.com/majmichu1/UScreen/issues/13) |
| Q4OS 6 (Debian 13) | KDE Plasma 6.3 | AMD 3020e iGPU, `h264_vaapi` | works on a two-core, 3 GB laptop — about 30 s to the first picture and around 150 ms touch-to-screen; usable, not pleasant | [issue #17](https://github.com/majmichu1/UScreen/issues/17) |
| Arch Linux | KDE Plasma 6.7.5, Wayland | Intel Raptor Lake-P iGPU, `h264_vaapi` | works; on a mixed-scale layout the parked mouse cursor lands left of the pen — `pointer_handoff = false` avoids it | [issue #18](https://github.com/majmichu1/UScreen/issues/18) |
| Fedora 44 | KDE Plasma | — | works — "near perfectly" with a Galaxy Tab S9 FE, used for drawing; the one complaint (app locked to a single landscape direction) is being addressed | [discussion #7](https://github.com/majmichu1/UScreen/discussions/7) |
| Debian 12 | — | — | package installs and binaries run; not exercised with a tablet | maintainer, container |
| Fedora 42 | — | — | rpm installs; evdi must be built from source | maintainer, container |
| openSUSE Tumbleweed | — | — | dependencies resolve; not exercised with a tablet | maintainer, container |
| Arch Linux | KDE Plasma 6.7.5, Wayland | AMD Radeon 880M, `hevc_vaapi` | works | [issue #22](https://github.com/majmichu1/UScreen/issues/22) |
| Nobara 43 (Fedora) | KDE Plasma 6.6.2, Wayland | NVIDIA RTX 3050 Ti Mobile + AMD Vega, `hevc_nvenc` | works | [issue #23](https://github.com/majmichu1/UScreen/issues/23) |
| Linux Mint 22.3 | Cinnamon (X11) | Intel Lunar Lake | touch lands on the tablet's screen; the pen jumps to the computer screen for an instant when it enters and leaves, under investigation | [issue #24](https://github.com/majmichu1/UScreen/issues/24) |
| Arch Linux (kernel 7.2) | KDE Plasma 6.7.5, Wayland | Intel UHD (i5-10210U), `h264_vaapi` | works on a Fire 7 (9th gen); smooth, some latency | [issue #27](https://github.com/majmichu1/UScreen/issues/27) |
| Ubuntu 26.04.1 LTS | GNOME, Wayland | Intel UHD 620, `libx264` | works with a Galaxy Tab A9+ (1.2.7 and 1.2.8, `.deb`); touch is mapped to the tablet automatically, the pen was not tried | [issue #28](https://github.com/majmichu1/UScreen/issues/28) |
| Fedora 44 | Cinnamon | Intel i5-1245U, `libx264` and `h264_vaapi` | works with a Lenovo Tab4 8 Plus (1.2.12, `.rpm`) | [issue #46](https://github.com/majmichu1/UScreen/issues/46) |
| Omarchy Quarto (Arch) | Hyprland | Intel UHD (Comet Lake-U), `h264_vaapi` | works with a Galaxy Tab S7+ (1.2.14, PKGBUILD) over USB; S Pen works; capture to FIFO p50 16.5 ms | [issue #56](https://github.com/majmichu1/UScreen/issues/56) |
| Ultramarine 44 (Fedora 44) | KDE Plasma, Wayland | Intel Iris Xe (Alder Lake), `h264_vaapi` | works with a Galaxy Tab S10 FE (1.2.14, `.rpm`, evdi 1.15.1 built from source) over USB; pen pressure, tilt, hover and button confirmed; encode→display p50 32.9 ms | [issue #59](https://github.com/majmichu1/UScreen/issues/59) |
| Ubuntu 22.04 LTS | not stated | AMD Ryzen 7 PRO, `libx264` | works with a Lenovo Tab M10 Plus (3rd gen) (1.2.15, `.deb`); the reporter set 30 fps for smooth use | [issue #62](https://github.com/majmichu1/UScreen/issues/62) |
| Garuda Linux (KDE Lite) | KDE Plasma | AMD Ryzen 9 5900X, `libx264` | works with an NVIDIA Shield Tablet on LineageOS 15.1 (1.2.15); encode→display p50 89 ms, p95 127 ms | [issue #63](https://github.com/majmichu1/UScreen/issues/63) |
| Q4OS Andromeda | KDE Plasma 6.2 | `h264_vaapi` | works with a Lenovo Idea Tab Plus (Android 16, Tab Pen Plus) on the same laptop as #17 (1.2.15); 1920x1200 at 60 fps gave about 250 ms, 2560x1600 at 90 fps was too slow | [issue #66](https://github.com/majmichu1/UScreen/issues/66) |
| Linux Mint 22.3 | Cinnamon (X11) | NVIDIA RTX 5050, `h264_nvenc` | works with a Lenovo tablet (Android 13) used for handwritten notes (1.2.15, `.deb`); evdi built from source for kernel 7.0 | [issue #61](https://github.com/majmichu1/UScreen/issues/61) |
| openSUSE Tumbleweed | KDE Plasma 6.8.4 | NVIDIA GTX 1060, HEVC NVENC | works with a Galaxy Tab S7+ (Android 13, S Pen) (1.2.22, `.rpm`); the reported latency is about 1 s, not explained yet | [issue #102](https://github.com/majmichu1/UScreen/issues/102) |
| NixOS 26.11 (CachyOS kernel) | KDE Plasma 6.8.4, Wayland | NVIDIA RTX 4090, `h264_nvenc` | works with a Galaxy Tab S12 Ultra (Android 17, S Pen), built from source with a manual setup (1.2.22); encode→ack p50 24 ms. HEVC NVENC fell behind and froze | [issue #104](https://github.com/majmichu1/UScreen/issues/104) |
| Ubuntu 26.04.1 LTS | not stated | NVIDIA, `h264_nvenc` | works with a Galaxy Tab S8+ (1.2.22, `.deb`) | [issue #109](https://github.com/majmichu1/UScreen/issues/109) |
| CachyOS | KDE Plasma 6.8.4, Wayland | Intel Arc B390 (integrated), `h264_vaapi` | works with a Galaxy Tab S11 (Android 17, S Pen) (1.2.20, `.tar.gz`) | [issue #91](https://github.com/majmichu1/UScreen/issues/91) |
| CachyOS | KDE Plasma 6.8.3, Wayland | Intel (Raptor Lake) iGPU, `h264_vaapi` | works with a Galaxy Tab S7 (Android 13, S Pen) (1.2.16); encode→display p50 about 127 ms, p95 about 135 ms; about 10 s to connect after start | [issue #68](https://github.com/majmichu1/UScreen/issues/68) |
| Linux Mint 22.3 | i3 (X11) | AMD Radeon 680M, `h264_vaapi` | works with a Google Pixel 8a (Android 17, touch only) (1.2.19), after building evdi 1.15.1 for kernel 7.0.0; encode→display p50 about 20 ms at 2400x1080 60 fps | [issue #72](https://github.com/majmichu1/UScreen/issues/72) |
| Fedora 45 | Cinnamon 6.8, X11 | Intel i5-1245U (Iris Xe), `libx264`, `h264_vaapi`, `hevc_vaapi` | works with nine Android devices over USB, Wi-Fi and Bluetooth PAN ADB, tested on a locally patched fork based on 1.2.19; stock 1.2.19 host and app together not tried; S Pen pressure, tilt and eraser not verified | [issue #77](https://github.com/majmichu1/UScreen/issues/77) |
| Fedora 45 | KDE Plasma | NVIDIA GTX 1080 Ti, `h264_nvenc` | works with a Lenovo TB-X306F (Android 10) (1.2.20, `.rpm`) | [issue #78](https://github.com/majmichu1/UScreen/issues/78) |

Requirements that follow from the design:

- **Wayland with KDE Plasma** gets the full experience: the daemon places the
  virtual output and maps the pen and touch onto it through KWin's D-Bus
  interfaces, and suppresses the on-screen keyboard.
- **Hyprland** (since 1.2.7): the daemon switches the virtual output on with
  `hyprctl` when Hyprland leaves it off, and pins the pen and touch to it. A
  monitor rule of your own for the output takes precedence. Where the `evdi`
  kernel module cannot load (for example under Secure Boot with kernel
  lockdown), UScreen can instead create a Hyprland headless output
  (`USCREEN-1`, ...) and capture it with `wlr-screencopy` via `hypr_helper` —
  chosen automatically when no EVDI device is present, or explicitly with
  `--backend headless`, `backend = "headless"` in `config.toml`, or
  `USCREEN_BACKEND=headless` (EVDI remains the default and fallback). Written
  against Hyprland's documented `hyprctl` interface — reports welcome in
  [#19](https://github.com/majmichu1/UScreen/issues/19).
- **COSMIC** (from 1.2.8): the daemon switches the virtual output on with
  `cosmic-randr`. Not yet confirmed on real hardware, see
  [#26](https://github.com/majmichu1/UScreen/issues/26). Pen and touch
  mapping is manual there. One report (CachyOS, NVIDIA, 1.2.14,
  [#57](https://github.com/majmichu1/UScreen/issues/57)) has the whole
  compositor freeze as soon as the virtual output is enabled; graphics-tablet
  mode (`pen_only = true`) works.
- **GNOME on Wayland** and **X11 sessions other than Plasma** (Cinnamon, XFCE,
  MATE, GNOME on Xorg; from 1.2.8): the daemon maps pen and touch itself, with
  GNOME's per-device settings and with `xinput map-to-output`, and on X11 it
  switches the output on with `xrandr` (the `xinput` package is needed).
  Neither is confirmed on real hardware yet, reports welcome in
  [#4](https://github.com/majmichu1/UScreen/issues/4).
- **Other desktops** (Sway, COSMIC, other wlroots compositors): the virtual display and the stream
  work wherever EVDI does, but output placement and input mapping are not
  automated — assign the "UScreen Pen"/"UScreen Touch" devices to the UScreen
  output in your desktop's settings. Reports welcome.
- **Mapping the pen by hand**, where the daemon cannot: KDE, System Settings →
  Drawing Tablet → "UScreen Pen" → Output, then Touchscreen for "UScreen
  Touch". GNOME, Settings → Wacom Tablet → Map to Monitor. On X11,
  `xinput map-to-output "UScreen Pen" DVI-I-1` (and the same for
  "UScreen Touch"), with the output name from `xrandr`.
- **NVIDIA** uses NVENC; **AMD/Intel** use VAAPI (`h264_vaapi`); anything can
  fall back to `libx264` on the CPU.
- The evdi kernel module must be available: in the image (Bazzite, Nobara),
  from the repositories (Debian, Ubuntu, openSUSE), from the AUR (Arch) or
  built from source (Fedora).

## Tablet

| device | Android | stylus | result | source |
| --- | --- | --- | --- | --- |
| Samsung Galaxy Tab S9 Ultra | 14 | S Pen: pressure, tilt, eraser, button | works; HEVC Main10 decodes in hardware | maintainer |
| Samsung Galaxy Tab S9 FE | — | S Pen | works for drawing on a Fedora 44 KDE host | [discussion #7](https://github.com/majmichu1/UScreen/discussions/7) |
| Lenovo Tab K11 | 15 | Lenovo Tab Pen Plus | works on KDE Neon; 60–70 frames/s | [issue #11](https://github.com/majmichu1/UScreen/issues/11) |
| Samsung Galaxy Tab A7 (SM-T505) | 12 | — | works; resolution must be forced to 1920x1080, otherwise tablet switches to software decoding (which is very slow) | [issue #22](https://github.com/majmichu1/UScreen/issues/22) |
| Samsung Galaxy Tab S10 FE+ | 16 | S Pen; the side button works since 1.2.8 | works over HEVC on Nobara KDE | [issue #23](https://github.com/majmichu1/UScreen/issues/23) |
| Samsung Galaxy S26 Ultra (phone) | 16 | — | works on Mint Cinnamon | [issue #24](https://github.com/majmichu1/UScreen/issues/24) |
| Amazon Fire 7 (9th gen) | Fire OS 7 (Android 9) | — | works over micro USB at 60 fps / 20 Mbps; MediaTek MT8163 decoder | [issue #27](https://github.com/majmichu1/UScreen/issues/27) |
| Samsung Galaxy Tab A9+ | 16 | — | works on Ubuntu 26.04 GNOME | [issue #28](https://github.com/majmichu1/UScreen/issues/28) |
| Lenovo Tab4 8 Plus (TB-8704F) | 11 | — | works on Fedora 44 Cinnamon | [issue #46](https://github.com/majmichu1/UScreen/issues/46) |
| Lenovo TB-X306F | 10 | — | works on Fedora 45 KDE | [issue #78](https://github.com/majmichu1/UScreen/issues/78) |
| Samsung Galaxy Tab S11 | 17 | S Pen | works on CachyOS KDE Plasma | [issue #91](https://github.com/majmichu1/UScreen/issues/91) |
| Samsung Galaxy Tab S7+ | 13 | S Pen | works on openSUSE Tumbleweed KDE | [issue #102](https://github.com/majmichu1/UScreen/issues/102) |
| Samsung Galaxy Tab S12 Ultra | 17 | S Pen | works on NixOS KDE | [issue #104](https://github.com/majmichu1/UScreen/issues/104) |
| Samsung Galaxy Tab S8+ | — | — | works on Ubuntu 26.04.1 | [issue #109](https://github.com/majmichu1/UScreen/issues/109) |

Any Android 8.1+ device with a hardware H.264 decoder should work — the app
reports its own panel size and the virtual display is generated to match.
HEVC is optional and only worth enabling where `uscreen doctor` reports a
hardware HEVC decoder.

## Not supported

- Windows or macOS hosts (SuperDisplay covers those).
- iPads.
- Android below 8.1.
