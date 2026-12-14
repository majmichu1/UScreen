.PHONY: all build build-helper build-hypr-helper install clean run android adb edid status stop list dist setup-system publish release-metadata

VERSION = 1.2.19

CARGO = cargo
CC = gcc
ADB = adb
BIN_DIR = ${HOME}/.local/bin
DATA_DIR = ${HOME}/.local/share/uscreen

all: build

# Generic -O3 (no -march=native): release binaries must run on any x86-64 CPU
build-helper:
	$(CC) -O3 -o host/evdi/evdi_helper host/evdi/evdi_helper.c -levdi -lpthread -Ihost/evdi
	@echo "✓ EVDI helper: host/evdi/evdi_helper"

# Hyprland headless-output helper: no kernel module, needs wayland-client and
# wlr-protocols (or WLR_SCREENCOPY_XML=/path/to/wlr-screencopy-unstable-v1.xml).
HYPR_PROTO = host/hypr/wlr-screencopy-unstable-v1
FIND_WLR_XML = xml="$(WLR_SCREENCOPY_XML)"; \
	if [ -z "$$xml" ]; then \
		for d in "$$(pkg-config --variable=pkgdatadir wlr-protocols 2>/dev/null || true)" /usr/share/wlr-protocols /usr/local/share/wlr-protocols; do \
			if [ -n "$$d" ] && [ -f "$$d/unstable/wlr-screencopy-unstable-v1.xml" ]; then \
				xml="$$d/unstable/wlr-screencopy-unstable-v1.xml"; \
				break; \
			fi; \
		done; \
	fi

build-hypr-helper:
	@set -e; \
	$(FIND_WLR_XML); \
	if [ -z "$$xml" ] || [ ! -f "$$xml" ]; then \
		echo "Error: wlr-screencopy-unstable-v1.xml not found. Install wlr-protocols or pass WLR_SCREENCOPY_XML=/path/to/wlr-screencopy-unstable-v1.xml." >&2; \
		exit 1; \
	fi; \
	wayland-scanner client-header "$$xml" $(HYPR_PROTO)-client-protocol.h; \
	wayland-scanner private-code "$$xml" $(HYPR_PROTO)-protocol.c
	$(CC) -O3 -Wall -Wextra -o host/hypr/hypr_helper host/hypr/hypr_helper.c $(HYPR_PROTO)-protocol.c -Ihost/hypr $$(pkg-config --cflags --libs wayland-client) -lpthread
	@echo "✓ Hyprland helper: host/hypr/hypr_helper"

build:
	@built=0; \
	if printf 'int main(void){return 0;}\n' | $(CC) -x c - -levdi -o /dev/null 2>/dev/null; then \
		$(MAKE) build-helper || exit 1; \
		built=1; \
	else \
		echo "Skipping evdi_helper (libevdi not installed)"; \
	fi; \
	$(FIND_WLR_XML); \
	if command -v wayland-scanner >/dev/null 2>&1 && pkg-config --exists wayland-client 2>/dev/null && [ -n "$$xml" ] && [ -f "$$xml" ]; then \
		$(MAKE) build-hypr-helper WLR_SCREENCOPY_XML="$$xml" || exit 1; \
		built=1; \
	else \
		echo "Skipping hypr_helper (needs wayland-scanner, wayland-client, and wlr-protocols or WLR_SCREENCOPY_XML)"; \
	fi; \
	if [ "$$built" = "0" ]; then \
		echo "Error: neither libevdi nor wayland-scanner/wayland-client/wlr-protocols is installed; cannot build a capture helper." >&2; \
		exit 1; \
	fi
	$(CARGO) build --release
	@echo "✓ Binaries: $(PWD)/target/release/uscreen and uscreen-gui"

install: build edid
	mkdir -p $(BIN_DIR) $(DATA_DIR)/edid
	# Remove each binary only immediately before copying its replacement
	# (cp into a running binary fails with "text file busy"), so an existing
	# installed helper is preserved when the build skipped it.
	@set -e; \
	for pair in \
		target/release/uscreen:uscreen \
		target/release/uscreen-gui:uscreen-gui \
		host/evdi/evdi_helper:evdi_helper \
		host/hypr/hypr_helper:hypr_helper; do \
		src="$${pair%%:*}"; dst="$(BIN_DIR)/$${pair#*:}"; \
		if [ -x "$$src" ]; then \
			rm -f "$$dst" && cp "$$src" "$$dst"; \
		elif [ -e "$$dst" ]; then \
			echo "Keeping existing $$dst ($$src was not built)"; \
		fi; \
	done
	cp edid/s9ultra.bin $(DATA_DIR)/edid/
	@echo "✓ Installed to $(BIN_DIR)/"
	mkdir -p ${HOME}/.local/share/applications
	cp scripts/uscreen.desktop ${HOME}/.local/share/applications/ 2>/dev/null || true
	mkdir -p ${HOME}/.local/share/icons/hicolor/scalable/apps
	cp packaging/icons/uscreen.svg packaging/icons/uscreen-pen.svg ${HOME}/.local/share/icons/hicolor/scalable/apps/ 2>/dev/null || true
	@echo "✓ Desktop entry and icons installed (UScreen in the app menu)"
	mkdir -p ${HOME}/.config/systemd/user/ 2>/dev/null || true
	cp scripts/uscreen.service ${HOME}/.config/systemd/user/ 2>/dev/null || true
	systemctl --user daemon-reload 2>/dev/null || true
	@echo "✓ systemd user service installed"

# One-time system setup (needs sudo): pre-create an EVDI device at boot so
# the daemon never needs root, and load the required modules.
setup-system:
	echo "options evdi initial_device_count=1" | sudo tee /etc/modprobe.d/uscreen-evdi.conf
	printf "evdi\nuinput\n" | sudo tee /etc/modules-load.d/uscreen.conf
	sudo modprobe evdi || true
	sudo modprobe uinput || true
	@if [ "$$(cat /sys/devices/evdi/count 2>/dev/null || echo 0)" = "0" ]; then \
		echo 1 | sudo tee /sys/devices/evdi/add; \
	fi
	@echo "✓ System setup done (EVDI device available now and at every boot)"

run: build
	sudo modprobe -q evdi || true
	sudo modprobe -q uinput || true
	./target/release/uscreen start

adb:
	$(ADB) reverse tcp:8890 tcp:8890
	$(ADB) reverse tcp:8891 tcp:8891
	@echo "✓ ADB ports: 8890 (video), 8891 (input)"

android:
	cd android && ./gradlew assembleDebug --no-daemon
	@echo "✓ APK: android/app/build/outputs/apk/debug/app-debug.apk"

android-install: android
	$(ADB) install -r android/app/build/outputs/apk/debug/app-debug.apk
	@echo "✓ APK installed on device"

edid:
	mkdir -p edid
	python3 scripts/gen-edid.py 2960 1848 60 edid/s9ultra.bin
	@echo "✓ EDID generated: edid/s9ultra.bin"

list:
	./target/release/uscreen list-displays

status:
	./target/release/uscreen status

stop:
	./target/release/uscreen stop

# Release tarball: prebuilt binaries + installer. Upload to GitHub releases
# together with the release APK (android/app/build/outputs/apk/release/).
# Publish a complete release: builds everything, refuses if any of the five
# files is missing, then creates the GitHub release and uploads them all.
# Usage: GH_TOKEN=... make publish NOTES=path/to/notes.md
publish:
	./scripts/publish-release.sh $(NOTES)

# Write VERSION and the release date into the website, llms.txt, sitemap and
# CITATION.cff. Usage: make release-metadata DATE=2026-09-15 (default: today)
release-metadata:
	./scripts/update-release-metadata.sh $(VERSION) $(or $(DATE),$(shell date +%F))

dist:
	@# Portable binaries (built against Debian 12 glibc) when the build
	@# container exists; otherwise a local build, which only runs on
	@# distributions at least as new as this machine.
	@if distrobox list 2>/dev/null | grep -q ' uscreen-build '; then \
		./scripts/build-release.sh && ./packaging/build-packages.sh; \
	else \
		echo "!! no uscreen-build container: building locally (NOT portable — see scripts/build-release.sh)"; \
		$(MAKE) dist-local; \
	fi

dist-local: build
	rm -rf dist/uscreen-$(VERSION)
	mkdir -p dist/uscreen-$(VERSION)/bin dist/uscreen-$(VERSION)/scripts dist/uscreen-$(VERSION)/packaging
	cp target/release/uscreen target/release/uscreen-gui dist/uscreen-$(VERSION)/bin/
	if [ -x host/evdi/evdi_helper ]; then cp host/evdi/evdi_helper dist/uscreen-$(VERSION)/bin/; fi
	if [ -x host/hypr/hypr_helper ]; then cp host/hypr/hypr_helper dist/uscreen-$(VERSION)/bin/; fi
	cp scripts/install.sh scripts/uscreen.desktop scripts/uscreen.service dist/uscreen-$(VERSION)/scripts/
	cp packaging/uscreen-evdi.conf packaging/uscreen-modules.conf packaging/uscreen.service packaging/60-uscreen-uinput.rules dist/uscreen-$(VERSION)/packaging/
	mkdir -p dist/uscreen-$(VERSION)/packaging/icons && cp packaging/icons/uscreen.svg packaging/icons/uscreen-pen.svg dist/uscreen-$(VERSION)/packaging/icons/
	cp README.md dist/uscreen-$(VERSION)/
	cd android && ./gradlew assembleRelease -q && cp app/build/outputs/apk/release/app-release.apk ../dist/uscreen-$(VERSION)/uscreen.apk 2>/dev/null || true
	tar -C dist -czf dist/uscreen-$(VERSION)-linux-x86_64.tar.gz uscreen-$(VERSION)
	@echo "✓ Release: dist/uscreen-$(VERSION)-linux-x86_64.tar.gz"

clean:
	cd host && $(CARGO) clean
	rm -f host/evdi/evdi_helper host/hypr/hypr_helper $(HYPR_PROTO)-protocol.c $(HYPR_PROTO)-client-protocol.h
	rm -rf dist
	@echo "✓ Cleaned"
