# Security

## What UScreen does on your machine

- The daemon listens on **loopback only** (127.0.0.1): video on port 8890,
  input on 8891, plus two ports per additional tablet slot. The tablet reaches
  these ports through `adb reverse`. Nothing is exposed on the network, with
  one exception that is off by default: [the sound](#the-exception-sound-on-the-tablet).
- Every daemon run generates a **random 256-bit session token**. It is handed
  to the app over adb (on stdin, never on a command line) and a client that
  does not present it first receives no video and cannot inject input. This
  protects against other local processes and other apps on the tablet.
- The capture FIFO and the token live in `$XDG_RUNTIME_DIR/uscreen/`, a
  per-user directory with mode 0700; both files are 0600.
- **Screen and input data never leave the cable.** They go only between your
  computer and your tablet over USB (or your own network, if you chose Wi-Fi).
  There is no account, no telemetry and no cloud.
- Apart from that sound, the only outbound connection is an optional **update check**: one HTTPS
  request to `api.github.com` (daemon: once a day; app and GUI: when opened)
  that reads the latest release tag. It is off with `check_updates = false`.
  Nothing is ever downloaded or installed automatically.

## The exception: sound on the tablet

With `audio = true` (off by default) and a tablet attached, there is a sound
output "Tablet (UScreen)". What you play into it goes over the network, also
when the picture goes over the cable, and none of the protections above apply:

- It is **not encrypted**. Anyone who can read the traffic on that network can
  listen in, calls included.
- It **does not use the session token**. It is plain RTP over UDP to ports
  10001-10003 on the tablet, and the Roc Droid app there plays whatever reaches
  those ports, from anyone.
- PipeWire's Roc module keeps one UDP socket with a random port open on the
  computer, on all interfaces, while the output exists.

It is sent only to the address the tablet has on Wi-Fi (`wlan0`), asked over
adb each time the tablet attaches; never to its mobile data or VPN address or
to `wifi_address`. Without a `wlan0` address there is no sound, and the log, the
tray menu and `uscreen doctor` say so. The computer cannot check that the
device at that address is still the tablet, so both have to be on the same
network. Use it only on a network you trust.

## What the installer and packages change on the system

All of it is needed to create a virtual display and inject input as an
unprivileged user; nothing else is touched.

| change | why |
| --- | --- |
| `/etc/modprobe.d/uscreen-evdi.conf` — `options evdi initial_device_count=2` | two EVDI virtual-display devices exist from boot; creating them later needs root |
| `/etc/modules-load.d/uscreen.conf` — `evdi`, `uinput` | load both modules at boot |
| `/usr/lib/udev/rules.d/60-uscreen-uinput.rules` (or `/etc/udev/rules.d/`) | opens `/dev/uinput` to the logged-in seat user via `uaccess`, the same mechanism the desktop uses for keyboards |
| a systemd **user** unit `uscreen.service` | optional autostart with your session; never a system service, never root |

The daemon itself never runs as root and needs no capabilities.

## How to uninstall completely

```bash
systemctl --user disable --now uscreen 2>/dev/null
# package installs:
sudo apt remove uscreen      # or: sudo dnf remove uscreen / sudo zypper rm uscreen / sudo pacman -R uscreen
# script installs:
rm -f ~/.local/bin/uscreen ~/.local/bin/uscreen-gui ~/.local/bin/evdi_helper ~/.local/bin/libevdi.so.1*
rm -f ~/.config/systemd/user/uscreen.service ~/.local/share/applications/uscreen.desktop
# system changes (both kinds of install):
sudo rm -f /etc/modprobe.d/uscreen-evdi.conf /etc/modules-load.d/uscreen.conf /etc/udev/rules.d/60-uscreen-uinput.rules
# your settings and logs:
rm -rf ~/.config/uscreen ~/.local/share/uscreen
```

On the tablet, uninstall the app like any other.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Use GitHub's private
reporting: **Security → Report a vulnerability** on the repository page, or
email the address on the maintainer's GitHub profile. You will get an answer
within a few days; fixes ship as a new release with a note in the changelog.

## Release integrity

Every release includes `SHA256SUMS` for all files. The Android APK is signed
with one key across all releases (SHA-256 of the certificate:
`ee813fed1a89f1b9105af6afb27542b1b945bb2c1882d2a05ec2a9ab5fa8a759`), so an
update that does not install over the previous version was not built by this
project.
