# Third-party components
- libevdi (host/evdi/evdi_lib.h, and libevdi.so.1 shipped next to the helper
  in release packages) is copyright DisplayLink (UK) Ltd. and licensed under
  the GNU Lesser General Public License v2.1 or later. It is used unmodified as
  a separate shared library. Source: https://github.com/DisplayLink/evdi
- The evdi kernel module is not part of this project; it is installed from
  your distribution or built from the same upstream repository.
- wlr-screencopy-unstable-v1 protocol definition
  (host/hypr/wlr-screencopy-unstable-v1.xml) is copyright Simon Ser (2018) and
  Andri Yngvason (2019) and licensed under the MIT License. It is used
  unmodified at build time as a fallback for `wayland-scanner` when the system
  `wlr-protocols` package is not installed.
  Source: https://gitlab.freedesktop.org/wlroots/wlr-protocols
  (path: unstable/wlr-screencopy-unstable-v1.xml)
