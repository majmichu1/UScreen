# UScreen for Linux — Android Tablet as a USB Second Monitor

**UScreen is an open-source SuperDisplay alternative for Linux.** It turns an
Android 8.1+ tablet into a real extended USB display and a pressure-sensitive
graphics tablet, with touch, S Pen pressure, tilt, eraser and stylus-button
support.

UScreen uses a direct ADB-over-USB connection — no Wi-Fi, USB tethering,
dummy HDMI plug or cloud account required. Screen and input data never leave
the cable.

Tested on Bazzite (KDE Plasma, Wayland, NVIDIA) with a Samsung Galaxy Tab S9
Ultra. Packages and installation instructions cover Bazzite, Fedora,
Ubuntu/Debian, Arch Linux and openSUSE.

[**Download the latest release**](https://github.com/majmichu1/UScreen/releases/latest)
· [Install](#quick-install)
· [Compatibility](docs/compatibility.md)
· [Benchmarks](docs/benchmarks.md)
· [FAQ](#faq)
· [Website](https://majmichu1.github.io/UScreen/)

## Why UScreen?

- **A real second monitor, not a mirror.** A virtual display is created
  through the EVDI kernel module; the tablet appears in your display settings
  and you move windows onto it.
- **Pen that works like a tablet.** Pressure, tilt, eraser and button arrive
  in Linux as a graphics-tablet device — Krita, GIMP and Blender see a tablet.
  A one-tap *graphics tablet* mode uses the pen on your own screen with zero
  display latency.
- **Low latency, measured.** About 22 ms median end-to-end over USB with
  H.264, 15–18 ms with HEVC, on the reference hardware — the
  [numbers and the method](docs/benchmarks.md) are published.
- **Plug in and it works.** The daemon starts with your desktop, finds the
  tablet over adb, launches the app on it and sizes the display to its panel.
- **Private by construction.** Loopback-only ports guarded by a per-session
  token, no telemetry, no account. The one exception is the optional sound, off
  by default, which goes over your network unencrypted. See [SECURITY.md](SECURITY.md).
- **Honest about its edges.** Wi-Fi is a fallback and the stutter is
  [quantified](docs/benchmarks.md#usb-vs-wi-fi-h264-quiet-link); KDE gets the
  full automation, other desktops get the display and manual mapping.

## Quick install

**1. Linux side** — pick the file for your distribution from the
[latest release](https://github.com/majmichu1/UScreen/releases/latest):

| file | distribution |
| --- | --- |
| `uscreen_<ver>_amd64.deb` | Debian 12+, Ubuntu 22.04+, Mint, Pop — `sudo apt install ./uscreen_*.deb` |
| `uscreen-<ver>-1.x86_64.rpm` | openSUSE (`zypper install`), Fedora (RPM Fusion first, then `dnf install --allowerasing`) |
| `uscreen-<ver>-PKGBUILD.tar.gz` | Arch and derivatives — `mkdir uscreen && tar xf uscreen-*-PKGBUILD.tar.gz -C uscreen && cd uscreen && makepkg -si` |
| `uscreen-<ver>-linux-x86_64.tar.gz` | Bazzite, Nobara, anything else — extract, `./scripts/install.sh` |

Then `systemctl --user enable --now uscreen` (the tarball installer does this
for you). Full details, including what the installer changes on the system,
in [docs/installation.md](docs/installation.md).

**2. Tablet** — install `uscreen.apk` and enable USB debugging (Settings →
Developer options).

**3. Plug in.** The daemon forwards the ports, launches the app and the
tablet shows up as a monitor. `uscreen doctor` diagnoses anything that is off.

Update both halves together: since 1.1.0 they share a session token.

If UScreen replaced a second monitor for you, a star on the repo and a
[compatibility report](https://github.com/majmichu1/UScreen/issues/new?template=compatibility.yml)
help the next Linux user find it.

## Verified compatibility

| host | tablet | result |
| --- | --- | --- |
| Bazzite, KDE Plasma 6 Wayland, NVIDIA RTX 5060 | Galaxy Tab S9 Ultra, Android 14 | works — reference setup, all benchmarks |
| Arch Linux, KDE Plasma Wayland | — | works — externally verified on a real system twice: the v1.0.2 installer ([report](https://github.com/majmichu1/UScreen/issues/2#issuecomment-5478643599)) and the v1.1.0 PKGBUILD via `makepkg -si`, with menu entry, tray and settings working out of the box ([report](https://github.com/majmichu1/UScreen/issues/3#issuecomment-5494961262)) |
| Fedora 44, KDE Plasma | Galaxy Tab S9 FE | works — "near perfectly", external report ([discussion #7](https://github.com/majmichu1/UScreen/discussions/7)) |
| Ubuntu 26.04, GNOME Wayland, Intel | Galaxy Tab A9+ | works — touch mapped automatically, pen not tried ([report](https://github.com/majmichu1/UScreen/issues/28)) |
| Fedora 45, KDE Plasma, NVIDIA GTX 1080 Ti | Lenovo TB-X306F, Android 10 | works — 1.2.20 `.rpm` ([report](https://github.com/majmichu1/UScreen/issues/78)) |
| Linux Mint 22.3, i3 (X11), AMD | Google Pixel 8a | works — touch only; needed evdi built for the running kernel ([report](https://github.com/majmichu1/UScreen/issues/72)) |
| CachyOS, KDE Plasma Wayland, Intel | Galaxy Tab S7, S Pen | works — higher latency on this setup (~127 ms) ([report](https://github.com/majmichu1/UScreen/issues/68)) |
| Omarchy, Hyprland, Intel | Galaxy Tab S7+, S Pen | works — over USB ([report](https://github.com/majmichu1/UScreen/issues/56)) |
| Ubuntu 26.04.1, NVIDIA | Galaxy Tab S8+ | works — 1.2.22 `.deb` ([report](https://github.com/majmichu1/UScreen/issues/109)) |
| Linux Mint 22.3, Cinnamon (X11), NVIDIA RTX 5050 | Lenovo, Android 13 | works — used for handwritten notes ([report](https://github.com/majmichu1/UScreen/issues/61)) |
| NixOS 26.11, KDE Plasma Wayland, NVIDIA RTX 4090 | Galaxy Tab S12 Ultra, S Pen | works with H.264 — built from source ([report](https://github.com/majmichu1/UScreen/issues/104)) |
| Debian 12 · Fedora 42 · openSUSE Tumbleweed | — | packages install and run (container-tested, no tablet) |

Any Android 8.1+ tablet with a hardware H.264 decoder should work — the
display is generated to match the tablet. More in
[docs/compatibility.md](docs/compatibility.md); reports are welcome.

## Performance

Measured on the reference hardware over USB (2960×1848, 90 fps target,
constant-quality encoding):

| | median | p95 |
| --- | --- | --- |
| H.264, NVENC | 18–22 ms | 23–31 ms |
| HEVC, NVENC | 15–18 ms | 20–23 ms |
| Wi-Fi fallback (H.264) | 22.8 ms | 78.6 ms, worst frames in seconds |

These are host round trips from encoder output to receipt of the tablet’s
render acknowledgement. The historical tablet times include callback delivery. Method, CPU figures and limitations in
[docs/benchmarks.md](docs/benchmarks.md).

## Compared with the alternatives

Checked against official project documentation in August 2026; corrections
welcome.

| | UScreen | [SuperDisplay](https://superdisplay.app/) | [Weylus](https://github.com/H-M-H/Weylus) | [Sunshine](https://github.com/LizardByte/Sunshine) + Moonlight | [spacedesk](https://www.spacedesk.net/) |
| --- | --- | --- | --- | --- | --- |
| Linux host | **yes** | no (Windows, macOS) | yes | yes | no (Windows) |
| Real extended display | **yes** (EVDI) | yes | needs a separate virtual-display setup | needs an existing or dummy display | yes |
| Direct USB, no tethering | **yes** (adb) | yes | via adb port forward | no (network) | no (network) |
| S Pen pressure | **yes** | yes | yes | partial | partial |
| Tilt, eraser, button | **yes** | yes | pressure/tilt via browser API, no eraser | no | no |
| Hardware video encoding | NVENC / VAAPI / x264 | yes | yes (VAAPI/NVENC) | yes | yes |
| Open source | **MIT** | no | AGPL | GPL | no |
| Dummy HDMI plug | **no** | no | sometimes | often | no |

Also current: [MoreSpace](https://morespaceapp.com/) — a Linux host daemon
with an Android app, extended display by default, USB or Wi-Fi, pressure-
sensitive stylus; its documentation does not state tilt or eraser support, the
USB protocol, or a license. [TethrLink](https://github.com/princesavsaviya/TethrLink)
(GPL-3.0) — a real second monitor via GNOME's ScreenCast API, GNOME Wayland
only, over USB tethering, stylus not documented.
[subdisplay](https://github.com/TarikTopalovic/subdisplay) (MIT) — a wrapper
around Sunshine + Moonlight over USB tethering; a dummy plug for a true
extended display, pressure but no tilt.

## Settings

Everything lives in `~/.config/uscreen/config.toml` and is reachable from
`uscreen-gui`, the ⚙ sheet in the tablet app, the tray icon, or CLI flags.
Every key, with its default and range, is in [docs/configuration.md](docs/configuration.md).

The tablet sends bitrate and frame-rate changes when you press **Apply**.
An offline change waits until it can be sent; a change already accepted by
the WebSocket is not replayed on reconnect, so it cannot overwrite newer
settings from the computer.

- **Graphics tablet mode** — flip *Graphics tablet* on the tablet: nothing is
  streamed, the pen drives your own screen, zero display latency. Switch back
  the same way; no restart.
- **Touchpad mode** — in the tablet's ⚙: fingers move the pointer like a laptop
  touchpad instead of touching where they land. Tap to click, tap and drag to
  drag, two fingers to scroll, two-finger tap for right click. The pen is
  unchanged. With *Graphics tablet* on as well, nothing is streamed and the
  screen goes dark: the whole tablet is a touchpad, plus the pen on your own
  screen.
- **Position** — `right` (default), `left`, `above`, `below` your real screens.
- **Pen and mouse** — `pointer_handoff = false` (or the checkbox in the GUI)
  stops the pen from moving the desktop cursor: pen and touch drive the
  tablet's screen, the mouse stays where it was. On by default, which leaves
  an ordinary cursor where the pen was lifted.
- **Orientation** — in the tablet's ⚙ sheet: rotate automatically with the
  tilt sensor, or pin *camera up* / *camera down*.
- **Portrait** — `follow_rotation = true` (or *Turn the tablet's screen with
  the tablet* in the GUI; off by default) turns the tablet's screen on the
  desktop as you turn the tablet, so the desktop stands up in portrait. It
  follows the tablet's own auto-rotate setting: locked rotation stays put.
  GNOME on Wayland only for now.
- **Sound** — `audio = true` (or *Play this computer's sound on the tablet* in
  the GUI, or *Sound on the tablet* in the tray menu; off by default) adds a
  sound output, "Tablet (UScreen)", while a tablet is attached. Pick it in
  your desktop's sound settings like any other output. It is sent with
  PipeWire's Roc module, so it needs PipeWire with that module on the
  computer (`pipewire-roc` on Arch, `pipewire-module-roc` on Fedora), the
  [Roc Droid](https://github.com/roc-streaming/roc-droid) app on the tablet
  set to receive, and the tablet on the same network: sound goes over Wi-Fi
  even when the picture goes over the cable. The daemon asks the tablet for
  its Wi-Fi address each time it attaches, so a new address from the router is
  followed by itself; without a Wi-Fi address there is no sound.
  `uscreen doctor` checks these. **The sound is not encrypted and not covered by
  the session token**: anyone on that network can listen in
  ([details](SECURITY.md#the-exception-sound-on-the-tablet)).
- **Codec** — `h264_nvenc` by default because every device decodes it;
  `hevc_nvenc` is sharper at the same bitrate and was faster on the reference
  tablet. `ten_bit` (HEVC Main10) smooths gradient banding — the desktop is
  8-bit, so it adds precision, not colour; it is not HDR.
  Before saving, the GUI tests whether the selected encoder can encode a frame.
  If it cannot, a warning shows the cause and the saved settings and running
  daemon are left unchanged. The same read-only check is available as
  `uscreen check-encoder -- h264_vaapi`.
- **Stream scale** — `stream_scale = 2` sends a quarter of the pixels for a
  ~6 ms lower decode time at the cost of softer text.
- **VAAPI on a laptop with two GPUs** — the daemon picks the first render node
  that really encodes a frame (NVIDIA's cannot, through VAAPI); to choose
  yourself set `vaapi_device = "/dev/dri/renderD129"`. `uscreen doctor` says
  which node is in use.
- **Black screen in graphics tablet mode** — on by default, in the tablet's ⚙:
  the explanation shows for eight seconds, then the screen goes fully black
  so an OLED panel is not left lit with the same text. Pen and touch still
  work. **Touch input** (same sheet) turns fingers off and leaves the pen.
- **Several tablets** — `max_tablets = "auto"` uses the EVDI devices available
  when the daemon starts. A numeric value from 1 to 4 sets a fixed ceiling.
  A ready ADB device needs the UScreen app installed when app autostart is
  enabled. With autostart off, open the app to claim a screen. Each tablet is
  remembered by its serial in a `[tablets.<serial>]` block with its panel size, so
  the right display is built the moment it is plugged in, and optionally its
  own `fps`, `bitrate`, `quality`, `stream_scale` or `position`.
- **Wi-Fi** — `uscreen wifi` once, with the cable in: it switches the tablet
  over, remembers the address and reconnects to it by itself whenever the
  cable is out. `uscreen wifi --off` undoes it. The daemon prefers the cable
  when both are there, and the stutter is [quantified](docs/benchmarks.md).
- **Updates** — the app, the GUI and the tray tell you when a newer release
  exists; nothing installs itself. `check_updates = false` turns it off.

## FAQ

**Does it need Wi-Fi or USB tethering?** No — a normal data-capable USB cable
with USB debugging enabled on the tablet; USB tethering is not needed. Wi-Fi
is an optional fallback.

**Is it a mirror or an extension?** An extension; a real monitor in your
display settings. Graphics-tablet mode is a separate, non-display mode.

**Does S Pen pressure and tilt work?** Yes, plus eraser and button, as a
proper tablet device.

**Does it work on Bazzite / KDE Wayland?** That is the reference setup.
Hyprland is handled through `hyprctl` since 1.2.7, and GNOME (Wayland) and X11
get pen and touch mapping from 1.2.8 (not yet confirmed on real hardware).
Other desktops get the display and the stream; mapping is manual there.

**Does it need a dummy HDMI plug?** No.

**Which Android versions?** 8.1 and newer.

**Is anything sent to the cloud?** No. Screen and input data never leave the
cable; the only outbound request is an optional version check against GitHub
(`check_updates = false` turns it off). The optional sound, off by default, goes
over your own network to the tablet, unencrypted.

**How do I uninstall it completely?** [SECURITY.md](SECURITY.md#how-to-uninstall-completely)
lists every file.

More in [docs/faq.md](docs/faq.md).

## Documentation

- [Installation](docs/installation.md) · [Troubleshooting](docs/troubleshooting.md)
- [Architecture and protocol](docs/architecture.md) · [Development, building, releasing](docs/development.md)
- [Configuration](docs/configuration.md) · [Benchmarks](docs/benchmarks.md) · [Compatibility](docs/compatibility.md) · [FAQ](docs/faq.md)
- [Security](SECURITY.md) · [Changelog](CHANGELOG.md)

## Releases

Regular releases go out **on Saturday evenings (US Eastern time)**, with
everything fixed that week; the [changelog](CHANGELOG.md) collects it under
*Unreleased* until then. A fix ships straight away only when people cannot use
UScreen without it — a broken install, a black screen on a common setup. If
you need something sooner, `main` is always buildable
([docs/development.md](docs/development.md)).

Update the Linux side and the APK together; they are versioned as one.

## Roadmap

Shipped: extended display over USB, S Pen with pressure/tilt/eraser, graphics-
tablet mode switchable from the tablet, plug-and-play with autostart, tray
icon, any-side placement, several tablets, HEVC and 10-bit, Wi-Fi fallback,
packages for five distribution families, `uscreen doctor`, measured latency.

Next: **AOA transport** — removing the USB-debugging requirement, the last
step between this and simply plugging a cable in. Wireless without adb, with pairing, is
designed but not built: [docs/wireless-design.md](docs/wireless-design.md). Input mapping on
GNOME and X11 ([#4](https://github.com/majmichu1/UScreen/issues/4)) is in as of
1.2.8 but waiting for someone to confirm it on a real desktop; then a
**PipeWire/dmabuf capture path**: the EVDI cycle is serial by design (the
compositor copies the frame out of the GPU, then the helper copies it again,
then the compositor renders the next one), which caps native 2960×1848 at
about 60 frames/s on the reference laptop whatever the target; taking the
frame straight from the compositor as a GPU buffer would remove both copies.

Explored: HDR, currently blocked by EVDI providing only 8-bit framebuffers.
Considered, not scheduled: **iPad**. The Linux side would carry over (the
virtual display, the encoder, the input devices), but the transport would
have to move from adb to usbmuxd and the app would have to be rebuilt in
Swift. Since iOS 17.4 the EU's Digital Markets Act allows distribution
outside the App Store, which removes the review step, but not the rest: the
app still has to be notarised by Apple, which needs a paid developer account
and a Mac to build on, and outside the EU it stays App Store only. It is on
the list; it is not next.

## Contributing

Compatibility reports are the most useful thing right now; see
[CONTRIBUTING.md](CONTRIBUTING.md). Issues tagged `good first issue` are
self-contained. Questions go to
[Discussions](https://github.com/majmichu1/UScreen/discussions).

To check configuration delivery and decoder failure recovery against the real Android classes, connect a
device and run `scripts/check-pending-config.sh DEVICE_SERIAL` with JDK 17
and `ANDROID_HOME` set. This builds a debug APK and runs a separate assertion
process on the device; it does not install or launch the app.

## License

MIT — see [LICENSE](LICENSE). The bundled libevdi client library is LGPL-2.1
from DisplayLink, unmodified — see [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
