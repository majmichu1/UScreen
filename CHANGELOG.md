# Changelog

Full notes for each version are on the
[releases page](https://github.com/majmichu1/UScreen/releases).

## Unreleased

- Hyprland headless backend (`hypr_helper`): creates a Hyprland headless output (`USCREEN-1`, ...) via `hyprctl` and captures it with `wlr-screencopy`, so UScreen can run on Hyprland without the `evdi` kernel module (for example under Secure Boot with kernel lockdown). Selected automatically when running under Hyprland with no EVDI device available and `hypr_helper` installed, or explicitly via `--backend headless`, `backend = "headless"` in `config.toml`, or `USCREEN_BACKEND=headless`; EVDI remains the default and fallback. `hyprctl keyword` calls also fall back to `hyprctl eval` Lua rules on Hyprland 0.55+ Lua configs, and `uscreen-gui` suppresses the EVDI setup banner and button when the Hyprland headless backend is active.

- Android tablet detection now resolves the foreground user via `am get-current-user` and probes `pm path --user <id> com.uscreen` (and `pm list packages --user <id>` in `uscreen doctor`), falling back to the unqualified probe if unavailable, so an app installed only for a secondary Android user is recognised without breaking Android 8.1/9.

- `hevc_nvenc` with 10-bit on: the GPU now does the 8-to-10-bit conversion instead of the CPU, which lowers ffmpeg's CPU use and latency ([#106](https://github.com/majmichu1/UScreen/pull/106) by marufmoinuddin).

- The settings window no longer freezes (and is no longer reported as not responding) while it is on a hidden workspace, or while it starts, stops or restarts the daemon, changes autostart or waits for the setup password ([#108](https://github.com/majmichu1/UScreen/pull/108) by Erdemina).

## 1.2.22 — 2026-12-20

- `uscreen doctor` now compares the version of the app on the tablet with the host and warns when they differ. An old host with a newer app does not understand its messages, which showed up as a laggy pen.

## 1.2.21 — 2026-12-19

- New `follow_rotation` setting (off by default, GNOME on Wayland only): the tablet's screen turns with the tablet when its auto-rotate is on ([#93](https://github.com/majmichu1/UScreen/pull/93) by ferhatte10).

- The tray icon no longer opens another settings window on every click while one is already open ([#86](https://github.com/majmichu1/UScreen/issues/86)).

- "Enable virtual display" in the settings window now shows why it failed, right under the button, and no longer ignores a failing `modprobe evdi` (for example Secure Boot refusing the module) ([#92](https://github.com/majmichu1/UScreen/issues/92), reported by karsterr).

- Troubleshooting note for tablets that only connect in a different USB mode ([#87](https://github.com/majmichu1/UScreen/issues/87)).

- The pen stays in range when the tip lifts, so a quick tap on a panel or dock no longer leaves a drag hanging for about two seconds. Leaving range is reported after a short grace period and when the hover ends ([#79](https://github.com/majmichu1/UScreen/pull/79) by luckycold).

- Reconnecting a known tablet now keeps the configured width and height when automatic resolution is off. Its saved native size is available again when automatic resolution is turned back on ([#89](https://github.com/majmichu1/UScreen/pull/89) by ahmed100553).

- Keep EVDI mode changes responsive when the encoder stops reading. The FIFO writer finishes a partial frame and releases the old buffer without holding up the mode change ([#88](https://github.com/majmichu1/UScreen/pull/88) by ahmed100553).

- The stats overlay can mark a pause in both the tablet and daemon logs. Tablet frame times now use Android’s reported render timestamp so that a delayed callback can be identified separately. The daemon log line "encode→display" is now "encode→ack" ([#90](https://github.com/majmichu1/UScreen/pull/90) by ahmed100553).

## 1.2.20 — 2026-12-13

- New "Avoid display cutout" switch in the app's settings. It keeps the picture out of the notch or camera hole and reports the smaller area to the host, so the virtual monitor is sized to fit. Off by default; with it off nothing changes. This release needs the new app on the tablet ([#75](https://github.com/majmichu1/UScreen/pull/75) by italovisconti, for [#70](https://github.com/majmichu1/UScreen/issues/70)).

- An interrupted ADB package check preserves an already assigned tablet display. UScreen only treats the app as missing when Android reports a completed package check with no installed path.
  ([#73](https://github.com/majmichu1/UScreen/pull/73) by H234598).

- New `hevc_vaapi` encoder for AMD and Intel, 8-bit and 10-bit, also in the settings window. `uscreen doctor` no longer suggests `hevc_nvenc` on a machine without NVIDIA. Some GPUs encode HEVC far slower than H.264; if it lags, go back to `h264_vaapi` ([#74](https://github.com/majmichu1/UScreen/pull/74) by italovisconti).

- X11: the pen now maps to the tablet's screen with `xf86-input-libinput`, which creates its pen and eraser devices only when the pen first comes close. Before this, mapping failed with `BadMatch` and the pen drove the whole desktop ([#71](https://github.com/majmichu1/UScreen/pull/71) by italovisconti).

## 1.2.19 — 2026-12-05

- With autostart on, restarting the daemon from the settings window (or `uscreen stop` followed by `uscreen start`) usually left nothing running: the service's `ExecStop` ran after the old daemon had exited and stopped the new one. The service no longer has an `ExecStop` ([#69](https://github.com/majmichu1/UScreen/issues/69)).

## 1.2.18 — 2026-12-05

- Enabling autostart (or starting the service) while a daemon started by hand or by the settings window was still running left `uscreen.service` restarting forever with "daemon already running". The service now stops that daemon first and takes over ([#69](https://github.com/majmichu1/UScreen/issues/69), reported by achrllrogia45).

- `uscreen stop` waits until the daemon has actually exited, and only signals real UScreen daemons: a PID file left over from before a reboot could name an unrelated process, which `stop` then terminated and `start` refused to run beside.

- The settings window uses the `uscreen` installed beside it, so an old copy left in `~/.local/bin` no longer shadows a packaged update ([#69](https://github.com/majmichu1/UScreen/issues/69)).

## 1.2.17 — 2026-12-02

- The EVDI helper no longer skips `card0`. With two virtual displays where one is `card0` (for example `card0` and `card2`, and the compositor only opens `card0`) it bound the other one, so the tablet showed as connected but no display appeared in KDE. It now takes the lowest EVDI card ([#69](https://github.com/majmichu1/UScreen/issues/69), reported by achrllrogia45).

- An app that stays alive on the tablet but never authenticates is no longer launched again every 5 seconds; the wait between launches now keeps growing until the app has stayed up for as long as the current wait ([#67](https://github.com/majmichu1/UScreen/issues/67) log, #69).

## 1.2.16 — 2026-12-01

- Tablet slots follow what is attached: `max_tablets` can be `"auto"` (the default for a new config; it uses the EVDI displays that exist) or a number as before, which stays a ceiling. A tablet takes a slot only when the UScreen app is installed on it (or visible, with app auto-launch off), USB and Wi-Fi still count once, and stale `adb reverse` pairs left by a restart are cleaned up. The setting moved next to the app auto-launch option in the settings window
  ([#64](https://github.com/majmichu1/UScreen/pull/64) by H234598).

## 1.2.15 — 2026-11-14

- If the adb server is killed or restarted while the tablet stays plugged in (an IDE closing it, `adb kill-server`), the port forwards are put back within about ten seconds instead of leaving the tablet on "Waiting for host" until the cable is replugged ([#60](https://github.com/majmichu1/UScreen/issues/60), reported by dijimmi).

- Touchpad mode has a speed setting, 25% to 300% with 100% as before, in the tablet's settings once touchpad mode is on ([#40](https://github.com/majmichu1/UScreen/issues/40), suggested by M3LAR).

- One tablet reachable over both USB and Wi-Fi is now one tablet. With `max_tablets` above 1 the second adb entry used to get a pipeline of its own: two helpers on one tablet and a black screen ([#31](https://github.com/majmichu1/UScreen/issues/31)). New `adb_transport` setting (`auto`, `usb`, `wifi`, also in the settings window) to use only one of the two.

- The generated EDID stored the physical size of the screen in the wrong bytes
  of its detailed timing, so a 314 x 195 mm tablet decoded as 3130 x 784 mm in
  anything that reads that block instead of the basic one. Fixed, and the EDID
  cache name changed so existing installs get the new bytes. KWin now reports
  314 x 195 mm here, and the scale and position of the tablet's screen stayed
  as they were
  ([#51](https://github.com/majmichu1/UScreen/pull/51) by H234598).
- With more than one tablet, the extra tablets' `adb reverse` mapped the host
  port to the same number on the tablet, but the app always connects to 8890
  and 8891 there, so the extra tablets could not reach their session. The
  tablet side is now fixed at 8890/8891 and only the host port changes. The
  same goes for a custom `video_port` / `input_port`
  ([#52](https://github.com/majmichu1/UScreen/pull/52) by H234598).
- App: a fatal error in the decoder's output thread used to end rendering while
  the receiver kept waiting on its connection, so the picture froze with the
  socket still open. The receiver is now woken, moves to the next decoder
  fallback tier and rebuilds the decoder. An old render thread can no longer
  close a newer connection. Checked on the tablet with the new
  `DecoderFailureCheck` (run by `scripts/check-pending-config.sh`) and a normal
  stream with a daemon restart in between
  ([#53](https://github.com/majmichu1/UScreen/pull/53) by H234598).
- Capture helper: the writer sleeps until the idle keepalive instead of waking on
  every frame tick, the copy of the screen kept for the unchanged-frame check is
  done while converting rather than in a second pass, and a refused 1 MB pipe
  size falls back to smaller ones. New `--conversion-threads 1-8`; the host
  passes 2 for sessions at native scale, up to 2560x1600 and 60 fps. On this
  machine (20 cores) 2 threads and the default were equal in a mocked-grab
  benchmark, so it should not cost latency. Tested on the tablet: idle, real
  redraws and no EVDI kernel warnings
  ([#55](https://github.com/majmichu1/UScreen/pull/55) by H234598).
- Linux Mint Cinnamon (X11): the pen and touch devices of each tablet are mapped
  with Cinnamon's own per-device setting as well as XInput, because Muffin
  could overwrite a plain XInput transform. Two tablets with identical screens
  now get distinct EDID serials per session slot, the X11 output is matched by
  connector as well as EDID, and mapping follows RandR changes through one
  subscription instead of waiting for the next event. Only active on X11 and
  Cinnamon. I could not try it on Cinnamon: on KDE Wayland nothing changes
  (checked on the tablet: mapping, picture and screen size as before)
  ([#54](https://github.com/majmichu1/UScreen/pull/54) by H234598).

## 1.2.14 — 2026-11-06

Out on a Friday instead of the usual Saturday, because I am away this weekend.
Computer and app both changed (touchpad mode), so update the app too.

- The capture helper compares the screen with the last frame it sent before
  converting anything. KWin reports the whole output as damaged even when
  nothing on the tablet's screen changed (activity on a physical monitor is
  enough), and every such update used to be converted, encoded and sent. Now
  only rows whose colour really changed are converted, and an identical frame
  is not published at all; the idle keepalive still runs. The comparison costs
  about 2 ms per grab at 2960x1848 when the whole screen changes, and saves
  5 ms or more per grab otherwise (measured on a mocked grab, one conversion
  thread; with the thread pool it adds about 1 ms when everything changes).
  New `host/evdi/evdi_idle_test.c` covers it
  ([#49](https://github.com/majmichu1/UScreen/pull/49) by H234598).
- The capture helper no longer grabs pixels or re-requests an update while the
  screen is still. On an idle desktop that produced a stream of EVDI kernel
  warnings ("Update ready not sent, but pixels are grabbed", "Update was already
  requested", [#41](https://github.com/majmichu1/UScreen/issues/41)): 344 a
  minute here, none after. Frames after a still period arrive as before.
- Touchpad mode ([#40](https://github.com/majmichu1/UScreen/issues/40)): a switch
  in the tablet's settings makes fingers move the computer's pointer like a
  laptop touchpad. Tap clicks, tap and drag drags, two fingers scroll, a
  two-finger tap right-clicks, three fingers middle-click. The pen is not
  affected. The computer gets a plain mouse device ("UScreen Touchpad"), made
  the first time it is used.
- The video port no longer asks for a keyframe before the client has shown the
  session token. Any local process can open that port, and until now it could
  make the encoder send a keyframe, and so a burst of bitrate to the real
  tablet, as often as it liked. It could not see anything: the connection was
  dropped after three seconds, as before.
- `uscreen doctor` points out that an NVIDIA GPU is also in the machine when
  the encoder is VAAPI. Measured on a laptop with an Intel iGPU and an NVIDIA
  GPU drawing the desktop: with VAAPI, steady motion at full size made frames
  queue up in front of the encoder after 20-30 seconds, while NVENC did not.
  The hint says to try `h264_nvenc` or `stream_scale = 2`
  ([#41](https://github.com/majmichu1/UScreen/issues/41)).

## 1.2.13 — 2026-11-04

- Less delay on the tablet, most of all when little on the screen is moving.
  Each frame used to wait for two later frames before it left the computer,
  and for a third with VAAPI (Intel and AMD). Frames only exist when the
  screen changes, so on a quiet desktop one small change could take about
  600 ms to appear. Frames now leave as soon as they are encoded
  ([#44](https://github.com/majmichu1/UScreen/issues/44), from
  [#45](https://github.com/majmichu1/UScreen/pull/45) by KMilhan).
- The tablet app no longer sends an old Apply again when it reconnects. It
  kept the last settings in memory and put them back on every connect, which
  undid a newer `fps` or bitrate set on the computer
  ([#37](https://github.com/majmichu1/UScreen/issues/37), found by dijimmi,
  fixed in [#48](https://github.com/majmichu1/UScreen/pull/48) by H234598).
  This one is in the app, so update the app too.
- The settings window checks that the chosen encoder really works before it
  saves, and says so instead of reporting success for one that will not start
  ([#47](https://github.com/majmichu1/UScreen/pull/47) by H234598). The same
  check is available as `uscreen check-encoder -- h264_nvenc`.
- `uscreen doctor` no longer says every KWin 6.8.2 crashes: patched 6.8.2
  packages exist (Arch's `6.8.2-2`), and the warning now says so.
- Docs: how to build the Arch package from the PKGBUILD archive
  ([#42](https://github.com/majmichu1/UScreen/issues/42)), and why the
  resolution goes back to the tablet's own (`auto_resolution`).

## 1.2.12 — 2026-10-31

- On GNOME, Cinnamon, COSMIC, Hyprland and plain X11 sessions the daemon no
  longer looks for KWin or touches the on-screen keyboard setting, and no
  longer logs "Cannot reach KWin over D-Bus" at start, which read like a
  fault and was not one ([#41](https://github.com/majmichu1/UScreen/issues/41)).
  Plasma behaves as before.
- `uscreen doctor` warns when KDE's compositor is version 6.8.2, which crashes
  the whole desktop when a virtual display is shown
  ([KDE bug 527984](https://bugs.kde.org/show_bug.cgi?id=527984); fixed on the
  Plasma 6.8 branch on 29 October 2026, first seen on 6.8.2, 6.8.1 is fine),
  and [docs/faq.md](docs/faq.md) says what to do about it. Reports of a
  compositor that crashes the moment the tablet connects, such as
  [#37](https://github.com/majmichu1/UScreen/issues/37), match it.

## 1.2.11 — 2026-10-24

- The tablet app no longer overwrites `fps` and `bitrate` in `config.toml` every
  time it connects. Once you had pressed Apply in the app's ⚙, the app
  remembered "the user chose these" and re-sent its own copy on every
  connect, and the daemon wrote it into the config — undoing a value set in
  the file or the GUI ([#37](https://github.com/majmichu1/UScreen/issues/37)).
  Now the daemon tells the app its current fps and bitrate when it connects,
  and again whenever they change on the computer; the settings sheet shows
  those, and the app sends settings only when you press Apply. Needs the
  computer side and the app updated together: a new daemon with an old app
  still gets overwritten, and a new app with an old daemon keeps its own
  numbers. The daemon half was tested against a simulated app (greeting,
  Apply, no echo loop); the app half was compiled but not run on a tablet.

## 1.2.10 — 2026-10-18

- Pen: a touching pen never reports zero pressure. A very light tap can come
  from the tablet as exactly 0 (a Xiaomi Focus Pen Pro does), which says
  "touching" with the button and "not touching" with the pressure, and libinput
  then drops the tap. The pressure while the pen is down is now at least 1,
  hover and lift still send 0. This alone is not always enough — libinput's
  tip-down threshold is higher — so [docs/faq.md](docs/faq.md) has the
  libinput quirk that completed the fix for the reporter, to be added by hand
  for now ([#34](https://github.com/majmichu1/UScreen/issues/34)). The
  automatic install of that quirk is planned, after it has been checked
  against a live device.
- Graphics-tablet mode no longer leaves the same text on an OLED screen for
  hours. The explanation is shown for eight seconds and the screen then goes
  fully black — pen and touch keep working — with a new switch, *Black screen
  in graphics tablet mode*, in the app's ⚙ to turn that off
  ([#32](https://github.com/majmichu1/UScreen/discussions/32)).
- The capture helper's downscaling path (`stream_scale` 2 to 4) is 1.3 to 1.8
  times faster, with byte-for-byte the same output (checked against the old
  code on random frames of several sizes and every pixel layout). It was the
  expensive way to lighten the load on a slow machine: per pixel about four
  times the cost of converting at full size.
- VAAPI on a laptop with two GPUs: the daemon picks the first render node that
  really encodes a frame instead of always using `renderD128`, which is
  whichever driver loaded first — NVIDIA's when it won, and NVIDIA's VAAPI
  cannot encode, so Intel or AMD next to it went unused and the encoder fell
  back to the CPU. `vaapi_device` in the config chooses a node by hand, and
  `uscreen doctor` shows the one in use.

## 1.2.9 — 2026-10-10

- App: a still screen no longer makes the picture flash forever. After every
  reconnect the host sends the codec config and then waits for the next
  keyframe, which on a motionless desktop is twelve seconds away (a keyframe
  every 60 frames, and an idle screen sends five frames a second). The
  decoder watchdog counted its silence from the moment the decoder was
  created, so when the fourth frame finally arrived it looked as if the
  decoder had shown nothing for four seconds, restarted it, closed the socket,
  and the cycle began again. It now counts from the first frame the decoder was
  given ([#26](https://github.com/majmichu1/UScreen/issues/26)). Not seen on
  hardware yet; the reporter's logcat shows exactly this pattern.
- App: new *Touch input* switch in the settings sheet. Off sends only the pen
  and no fingers at all, for drawing with a resting hand; it applies at once
  and is remembered ([#30](https://github.com/majmichu1/UScreen/discussions/30)).
- Graphics-tablet mode on Plasma 6 picks the primary screen properly. Plasma 6
  replaced the `primary` flag with a `priority` (1 is primary), the daemon only
  looked for the flag, found none and took the first enabled output in the
  list — on a multi-monitor desktop not necessarily the screen in front of you.
- X11: the virtual output is recognised by its EDID instead of its name. Xorg
  does not call an EVDI output `DVI-I-1` as the kernel does but `DVI-I-1-1`,
  so the X11 support added in 1.2.8 would not have found it at all; matching
  on the EDID we wrote also stops a real monitor that happens to be called
  `DVI-I-1` from being mistaken for ours.
- App: *Rotate automatically* works on tablets whose natural orientation is
  landscape (many Lenovo, Fire and Wacom tablets). The sensor reports angles
  from the panel's natural upright, and the app assumed that was portrait, so
  on those tablets holding them normally asked for nothing and turning one to
  portrait flipped the picture upside down. Phones and portrait-natural
  tablets behave exactly as before.
- Pen: lifting the pen now sends its last position before the tool leaves
  proximity. The lift was one event frame that dropped the position and took
  the tool out at once, and libinput ignores axes in a frame that ends
  proximity, so every stroke stopped one sample short. The lift is now two
  frames, tip up and then proximity out, like the touch-down already was.
- Wireless debugging found by name (Android 11's `adb-…._adb-tls-connect._tcp`
  serials, which have no colon) is recognised as Wi-Fi instead of USB, in the
  daemon and in `uscreen doctor`.
- App: the app's data is no longer included in Android backups; it holds the
  session token the daemon hands the tablet.

## 1.2.8 — 2026-10-03

- App: the S Pen side button works while the pen hovers. Android reports it
  as a separate press event only sometimes, and never to the touch listener
  when the pen is in the air — which is when it is pressed to pan or
  right-click — so the button did nothing for anyone who pressed it before
  touching down. The app now reads the button from every pen event
  ([#23](https://github.com/majmichu1/UScreen/issues/23),
  [#25](https://github.com/majmichu1/UScreen/issues/25)).
- Pen and touch are mapped onto the tablet's screen on GNOME (Wayland) and on
  X11 sessions other than Plasma, which used to be manual everywhere but KDE
  and Hyprland ([#4](https://github.com/majmichu1/UScreen/issues/4)). On
  GNOME the daemon writes the per-device `output` setting that Settings →
  Wacom Tablet → Map to Monitor writes, with the monitor's identity taken from
  mutter itself; on X11 it runs `xinput map-to-output` and `xrandr` (the
  `xinput` package is needed). Neither is confirmed on real hardware yet — the
  log shows each step and `uscreen doctor` says which path is in use. Also,
  the daemon no longer spends three seconds waiting for `kscreen-doctor` on
  desktops that do not have it.
- Fix: red and blue swapped on the tablet (a blue desktop arriving orange).
  The capture helper read every framebuffer as B,G,R,x, but the compositor
  chooses the pixel format and can hand the virtual screen over as
  ABGR8888, which is R,G,B,x — seen in a COSMIC log, and a Rocky Linux user
  whose picture was fine until a reboot
  ([#29](https://github.com/majmichu1/UScreen/issues/29)). The helper now
  takes the channel order from the format libevdi reports, for all four
  32-bit RGB layouts, and logs when it is not the usual one. Checked against
  all four layouts with pure red, green and blue; not yet confirmed by the
  reporter, whose log line would settle it.
- COSMIC: if the virtual output is off, the daemon switches it on with
  `cosmic-randr` (it used to look for `kscreen-doctor` and wait three seconds
  for nothing). In [#26](https://github.com/majmichu1/UScreen/issues/26) the
  output turned out to be on already, so that report's flashing picture is a
  different problem and is still open. Pen and touch mapping stays manual on
  COSMIC. Not confirmed on a real COSMIC session; the log shows every
  `cosmic-randr` answer.
- App: the S Pen button is also recognised when a Samsung build reports it as
  a secondary mouse button rather than the stylus button.
- `uscreen doctor` flags Android's Night Light and Xiaomi's Reading mode, not
  only Samsung's blue light filter. They warm the picture too, and a schedule
  makes it look right in the afternoon and wrong in the evening.
- App: the settings sheet scrolls. On a short landscape screen, like a Fire 7's
  600 px, everything below the first few settings was out of reach
  ([#27](https://github.com/majmichu1/UScreen/issues/27)).
- `uscreen doctor` no longer reports a FAIL for KWin on desktops that are not
  Plasma; it says the mapping is manual there
  ([#26](https://github.com/majmichu1/UScreen/issues/26)).

## 1.2.7 — 2026-09-26

- App: a decoder that refuses its configuration steps down the same ladder as
  one that stalls (without the low-latency hints, then Android's software
  decoder) instead of being asked for the same thing every half second. The
  video connection only opens once a decoder exists, so that loop left the
  app on "Waiting for the host" while the host showed everything working —
  a Tab S10 FE+ at 90 fps, where the hints ask the decoder for an operating
  rate of 180 ([#10](https://github.com/majmichu1/UScreen/issues/10)). Each
  refused decoder is also released now; they used to pile up until the chip
  had none left.
- Arch: the PKGBUILD shipped with every release since 1.1.0 still said
  `pkgver=1.1.0`, so `makepkg` built the 1.1.0 source and failed at
  `package()`. The version is now set when the release is built, like the
  deb and rpm versions, and the release check refuses a stale one. The 1.2.6
  release file has been replaced with a corrected one
  ([#21](https://github.com/majmichu1/UScreen/issues/21)).
- Hyprland: the daemon switches the virtual output on itself. Hyprland listed
  it with the tablet's mode and left it at 0x0, so nothing was rendered and
  the tablet stayed black; the automation only knew `kscreen-doctor`. It now
  uses `hyprctl` — only when Hyprland left the output off, so a monitor rule
  of your own still wins — at whole-number scale, placed on the configured
  side, and pins the pen and touch devices to it
  ([#19](https://github.com/majmichu1/UScreen/issues/19)). Not yet confirmed
  on real hardware.
- Several tablets: starting one tablet's capture killed every other tablet's
  capture helper — it cleared stray helpers by process name, and all of them
  have the same name. It now only clears a stray writing its own FIFO. The
  doctor stopped flagging one helper per tablet as a fault
  ([#5](https://github.com/majmichu1/UScreen/issues/5)).
- The encoder check at start tries the configured encoder twice, three
  seconds apart, before replacing it — at login a hybrid laptop's discrete GPU
  can still be waking up, and the replacement is saved to the config. When it
  does replace it, the log and `uscreen doctor` now say what ffmpeg reported
  instead of only that it failed.
- Several tablets: a slot with no EVDI device of its own is now refused with a
  message saying what to set, instead of starting a session whose helper hunts
  for any free card — with several starting at once that could put two helpers
  on one card. Extra tablets also get their remembered panel applied and
  written back under their own serial, which until now only the first one did
  ([#5](https://github.com/majmichu1/UScreen/issues/5)).
- Each tablet is remembered by its serial. The panel it reported is written to
  a `[tablets.<serial>]` block in the config and used the next time that tablet
  is plugged in, so the display is built for it straight away instead of coming
  up as the previous tablet and being torn down and rebuilt a second later —
  one helper start instead of two here, and on a slow laptop that was most of
  the half-minute before the first picture
  ([#17](https://github.com/majmichu1/UScreen/issues/17)). The block also takes
  `fps`, `bitrate`, `quality`, `stream_scale` and `position` for a tablet that
  should differ from the global settings.
- App: palm rejection really works now. The tablet does not report a resting
  hand as `TOOL_TYPE_PALM` at all — it arrives as an ordinary finger, which is
  why the desktop scrolled and opened windows by itself while drawing. Fingers
  are now ignored while the pen is in play (half a second after its last
  movement), and anything a finger left pressed is lifted when the pen takes
  over, which is how graphics tablets have always behaved.
- The mouse cursor parked where the pen was lifted lands in the right place on
  multi-monitor desktops. The pen is a tablet tool, which KWin keeps inside the
  output it is assigned to; a plain absolute pointer is not, and KWin spreads it
  across the whole desktop whatever the assignment says, so the cursor appeared
  further left and lower the larger the rest of the desktop was. The daemon now
  converts the position itself ([#18](https://github.com/majmichu1/UScreen/issues/18)).

## 1.2.6 — 2026-09-19

- New setting `pointer_handoff` (GUI: *Leave the mouse cursor where the pen
  was lifted*). On, as before, the pen parks the desktop cursor where it was
  lifted; off, no "UScreen Pointer" device is created at all, so the pen and
  touch drive only the tablet's screen and the mouse stays where it was —
  no more dragging the cursor back from the tablet to carry on working
  ([#18](https://github.com/majmichu1/UScreen/issues/18)). The misplaced
  cursor on mixed-scale layouts reported there is not fixed yet; turning the
  handoff off avoids it.
- The daemon checks that the configured encoder can actually encode a frame
  before using it, and switches to the first one that can (NVENC, then VAAPI,
  then libx264), saving the choice. A fresh config said `h264_nvenc`, and on
  a machine without NVIDIA that meant ffmpeg dying on every start while the
  tablet showed a spinner forever
  ([#15](https://github.com/majmichu1/UScreen/issues/15)). `uscreen doctor`
  checks the same way instead of trusting `ffmpeg -encoders`, which lists
  what ffmpeg was built with rather than what works.
- GUI: the config path no longer draws on top of the status message
  ([#16](https://github.com/majmichu1/UScreen/issues/16)).

## 1.2.5 — 2026-09-17

- App: palm rejection works now. Android's hidden `TOOL_TYPE_PALM` is 5; the
  app compared against 6, so a resting palm was forwarded as a finger and
  scrolled or clicked things — since the feature was added. A finger that
  Android reclassifies as a palm mid-gesture is also lifted on the host
  rather than left pressed.
- Daemon: a second daemon started as plain `uscreen` (no subcommand) was not
  recognised as one and could run alongside the first, both fighting for the
  capture device.
- Helper: the BT.709 chroma coefficients summed to −1, so pure greys and
  white carried a one-step blue cast (Cb 127 instead of 128).
- Daemon: the generated EDID is written to a temporary name and renamed
  into place, so a crash mid-write can no longer leave a truncated file that
  every later start would use.
- App: the frame-arrival ring index wraps instead of overflowing after 2³¹
  frames (about 14 months of continuous use).

## 1.2.4 — 2026-09-17

- App: when the decoder keeps stalling it now steps down a ladder instead of
  restarting the same way forever — the hardware decoder, then the hardware
  decoder without low-latency hints, then Android's software decoder, two
  stalls per step. One rendered frame no longer counts as recovery, since a
  decoder that only ever produces keyframes shows exactly one frame per
  restart, which is what a Galaxy Tab S10 FE+ on Android 16 does with the
  1.2.3 watchdog: 1 fps, the picture blinking on and off
  ([#10](https://github.com/majmichu1/UScreen/issues/10)). The decoder's name
  and output format are logged, so the next `logcat` names the component.
- App: frame timestamps handed to the decoder advance by 10 ms per frame
  rather than 1 µs. The host's sequence number still rides in them for the
  latency loop; the difference is that a decoder which paces or drops frames
  by timestamp now sees plausible ones.
- GUI: the settings window scrolls. It was clipped at the window's height with
  no scrollbar and a dead wheel, so on a small or portrait screen the lower
  settings were unreachable ([#14](https://github.com/majmichu1/UScreen/issues/14)).
- Fix: saving settings from the GUI erased the address remembered by
  `uscreen wifi`, since the GUI rewrites the whole config file and did not
  know the field yet.

## 1.2.3 — 2026-09-15

- Fix: the virtual monitor no longer exists while no tablet is attached. The
  EVDI helper used to run from daemon start, so the desktop saw a connected
  (if disabled) monitor at every boot — and a KDE layout saved as "only the
  UScreen screen" came up with the real screens black and no tablet in sight.
  The helper now starts when a tablet becomes a screen and stops when it stops
  being one, so the monitor appears and disappears like a cable
  ([#12](https://github.com/majmichu1/UScreen/issues/12)).
- App: a decoder that keeps accepting frames but never shows any is now
  restarted after 1.5 s, and after a second stall restarted without the
  low-latency hints. A Galaxy Tab S10 FE+ on Android 16 rendered one frame and
  then nothing while the host kept sending; the old check only noticed a
  decoder that stopped *taking* frames
  ([#10](https://github.com/majmichu1/UScreen/issues/10)).
- Packaging: the `.deb` recommends `evdi-dkms` instead of depending on it, so
  a module that fails to build for an unusual kernel no longer leaves
  `uscreen` unconfigured with its udev rule and modprobe file missing;
  `docs/installation.md` explains building the upstream module on kernels
  newer than the distribution's `evdi-dkms` supports, and the helper's hint
  when no EVDI device appears no longer refers to a Makefile target that
  package installs do not have
  ([#13](https://github.com/majmichu1/UScreen/issues/13)).
- Fix: with two Android devices attached the daemon took whichever one adb
  listed first on every check, so any reshuffle of that list looked like a
  different tablet being plugged in — the port forwards moved, the stream on
  the real tablet froze on its last frame and the app went black when it
  reconnected. The daemon now stays with the device it is driving for as long
  as it is attached, and when it has to choose it prefers the one that has
  the UScreen app installed ([#10](https://github.com/majmichu1/UScreen/issues/10)).

## 1.2.2 — 2026-09-14

- Fix: the pen's tilt axes were the wrong way round — a pen leaning right
  reported as leaning towards the user and vice versa. Android measures the
  stylus direction clockwise from the top of the screen, and that was
  decomposed into x and y the other way round
  ([#11](https://github.com/majmichu1/UScreen/issues/11)).
- `uscreen doctor` tells two Android devices apart from one device reachable
  two ways, and names them with their model. The daemon drives the first and
  launches the app there, so a second device sitting next to it shows nothing
  — which is worth saying rather than reporting "reachable 2 ways".

## 1.2.1 — 2026-09-13

- `uscreen wifi` sets the tablet up for wireless use in one step — it switches
  its adb to the network, remembers the address and the daemon reconnects to
  it by itself whenever the cable is out, so the adb dance is not something to
  repeat by hand ([#8](https://github.com/majmichu1/UScreen/issues/8)).
  `uscreen wifi --off` forgets it. The video and input ports stay on loopback.
- Fix: on Debian- and Ubuntu-based Plasma systems the daemon never mapped the
  tablet's touch and pen onto the virtual display, so they drove the wrong
  screen — plain `qdbus` is Qt5's and is often not installed there, only
  `qdbus-qt6`. KWin is now reached through systemd's `busctl`, which every
  target distribution has, with the whole qdbus family as a fallback
  ([#9](https://github.com/majmichu1/UScreen/issues/9),
  [#10](https://github.com/majmichu1/UScreen/issues/10)). The same call path
  carries on-screen-keyboard suppression, which was silently off there too.
- `uscreen doctor` reports whether KWin can be reached at all, instead of
  leaving the Desktop section empty when it cannot.
- The settings window now identifies itself to the desktop as `uscreen`, the
  same name as its menu entry, so the KDE task bar shows the UScreen icon for
  it instead of a generic monitor.

## 1.2.0 — 2026-09-12

- Performance: ffmpeg was converting every frame through RGB on the CPU
  because the BT.709 tags were given as output options, which ffmpeg 7+
  reads as a request to convert. Tagging the input instead drops the
  encoder process from about four cores to under half a core at 60 fps and
  removes a needless colour round-trip.
- Capture: the helper asks the compositor for the next frame as soon as the
  previous one is copied out instead of waiting for the next period tick,
  and keeps the framebuffer on huge pages, which cuts the copy from about
  6.5 ms to 4.5 ms at 2960×1848. Under motion that is 58–63 frames/s where
  it was 52–57 (at a 90 fps target), and a 30 fps target no longer lands
  at 24. The 5-second stats line now also shows how long the compositor
  took to answer and how long the copy took, which is how this was found.
- Icons: the app, the menu entry, the settings window and the tray now share
  one UScreen icon (amber tablet and stylus on charcoal) instead of the stock
  Android tile and a generic display glyph; the tray shows a dimmed variant
  in graphics-tablet mode.
- `uscreen doctor` warns when Samsung's Motion smoothness is on Standard,
  which holds the panel at 60 Hz whatever the app asks for.
- App: *Rotate automatically* in the ⚙ sheet follows the tilt sensor between
  the two landscape directions, so the tablet can be held camera-down for
  drawing (requested in
  [discussion #7](https://github.com/majmichu1/UScreen/discussions/7)); with
  it off, *Camera up* / *Camera down* pin the direction. The app reads the
  sensor itself because the system's own sensor mode never flipped the
  reference tablet.
- Fix: after leaving graphics-tablet mode the pen and touch could stay mapped
  to the laptop screen. The daemon now waits for the virtual display to be
  enabled before mapping the input devices and verifies the mapping instead of
  assuming it ([#6](https://github.com/majmichu1/UScreen/issues/6)).

## 1.1.0 — 2026-08-31

- Security: session token between app and daemon; capture FIFO moved out of
  `/tmp` into the per-user runtime directory.
- Packages: `.deb`, `.rpm`, PKGBUILD archive and `SHA256SUMS` in every release;
  binaries built against Debian 12 glibc so they run on any current
  distribution.
- Several tablets at once (`max_tablets`), each as its own screen.
- Update checks in the app, the GUI and the tray (report only).
- udev rule for `/dev/uinput`, so input works outside Bazzite.
- Fixes: PID-file race between daemon restarts, `uscreen stop` matching
  unrelated processes, GUI tablet detection with two adb devices, PATH-free
  menu and tray launching, atomic config writes with change logging.
- Minimum Android is 8.1 (it always was, in practice).

## 1.0.2 — 2026-08-30

- openSUSE support; userspace and kernel-module installs split so one failing
  package does not take the rest down; PATH check.

## 1.0.1 — 2026-08-30

- Fixes for issue #2: correct package names on Arch (AUR), Debian and Fedora;
  the daemon explains a missing EVDI device instead of retrying forever.

## 1.0.0 — 2026-08-26

- Wi-Fi as a fallback transport with a low-latency Wi-Fi lock, system tray
  icon, virtual screen on any side of the desktop, HEVC and 10-bit encoding.

## 0.4.0 — 2026-08-26

- Graphics-tablet mode switchable from the tablet; capture helper no longer
  spins a core when the output is disabled.

## 0.3.0 — 2026-08-25

- `uscreen doctor`, end-to-end latency measurement, input mapped to the
  virtual display (issue #1), optional in-process encoder.
