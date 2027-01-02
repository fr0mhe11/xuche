# Unified build and FHS staging Makefile for xuche (RPM / DEB / Nix / local).
# Keeps Cargo workspace builds decoupled from GTK/Qt C/C++ plugin toolchains
# while enforcing packaged ELF hygiene (DT_SONAME + no local RPATH).

PREFIX ?= /usr
LIBDIR ?= $(PREFIX)/lib
DESTDIR ?=

CARGO ?= cargo
CARGO_FLAGS ?= --release
CARGO_TARGET_DIR ?= $(CURDIR)/target
PROFILE ?= release

XUCHE_SONAME ?= libxuche_client.so.0
XUCHE_NO_RPATH ?= 1

ENABLE_GTK3 ?= 1
ENABLE_GTK4 ?= 1
ENABLE_QT6 ?= 1

QT_BUILD_DIR ?= $(CURDIR)/frontends/qt/build-pkg
TARGET_BIN_DIR := $(CARGO_TARGET_DIR)/$(PROFILE)

RUST_BINS := \
	xuche \
	xuche-daemon \
	xuche-wayland \
	xuche-xim \
	xuche-ibus \
	xuche-ibus-engine \
	xuche-output-cli \
	xuche-tray

.PHONY: all build build-rust build-gtk build-qt install install-core install-gtk3 install-gtk4 install-qt6 install-settings install-devel clean

all: build

build: build-rust build-gtk build-qt

build-rust:
	XUCHE_SONAME="$(XUCHE_SONAME)" \
	CARGO_TARGET_DIR="$(CARGO_TARGET_DIR)" \
	$(CARGO) build $(CARGO_FLAGS) --workspace

build-gtk: build-rust
ifeq ($(ENABLE_GTK3),1)
	$(MAKE) -C frontends/gtk -B \
		XUCHE_LIB_DIR="$(TARGET_BIN_DIR)" \
		XUCHE_NO_RPATH="$(XUCHE_NO_RPATH)" \
		gtk3
endif
ifeq ($(ENABLE_GTK4),1)
	$(MAKE) -C frontends/gtk -B \
		XUCHE_LIB_DIR="$(TARGET_BIN_DIR)" \
		XUCHE_NO_RPATH="$(XUCHE_NO_RPATH)" \
		gtk4
endif

build-qt: build-rust
ifeq ($(ENABLE_QT6),1)
	cmake -S frontends/qt -B "$(QT_BUILD_DIR)" \
		-DCMAKE_BUILD_TYPE=Release \
		-DXUCHE_LIB_DIR="$(TARGET_BIN_DIR)" \
		-DCMAKE_SKIP_BUILD_RPATH=ON \
		-DCMAKE_SKIP_INSTALL_RPATH=ON
	cmake --build "$(QT_BUILD_DIR)" --parallel
endif

install: install-core install-gtk3 install-gtk4 install-qt6 install-settings install-devel

install-core:
	install -d "$(DESTDIR)$(PREFIX)/bin"
	for bin in $(RUST_BINS); do \
		install -m 0755 "$(TARGET_BIN_DIR)/$$bin" "$(DESTDIR)$(PREFIX)/bin/$$bin"; \
	done
	install -d "$(DESTDIR)$(LIBDIR)"
	install -m 0755 "$(TARGET_BIN_DIR)/libxuche_client.so" "$(DESTDIR)$(LIBDIR)/libxuche_client.so.0"
	install -d "$(DESTDIR)$(PREFIX)/share/ibus/component"
	sed -e 's|/usr/local/bin/|$(PREFIX)/bin/|g' \
		scripts/xuche-ibus-engine.xml \
		> "$(DESTDIR)$(PREFIX)/share/ibus/component/xuche.xml"
	chmod 0644 "$(DESTDIR)$(PREFIX)/share/ibus/component/xuche.xml"
	install -d "$(DESTDIR)$(PREFIX)/share/applications"
	sed -e 's|^Exec=.*|Exec=$(PREFIX)/bin/xuche-wayland|' \
		scripts/xuche-kde.desktop \
		> "$(DESTDIR)$(PREFIX)/share/applications/xuche-kde.desktop"
	chmod 0644 "$(DESTDIR)$(PREFIX)/share/applications/xuche-kde.desktop"

install-gtk3:
ifeq ($(ENABLE_GTK3),1)
	install -d "$(DESTDIR)$(LIBDIR)/gtk-3.0/3.0.0/immodules"
	install -m 0755 frontends/gtk/build/gtk3/im-xuche.so \
		"$(DESTDIR)$(LIBDIR)/gtk-3.0/3.0.0/immodules/im-xuche.so"
endif

install-gtk4:
ifeq ($(ENABLE_GTK4),1)
	install -d "$(DESTDIR)$(LIBDIR)/gtk-4.0/4.0.0/immodules"
	install -m 0755 frontends/gtk/build/gtk4/libim-xuche.so \
		"$(DESTDIR)$(LIBDIR)/gtk-4.0/4.0.0/immodules/libim-xuche.so"
endif

install-qt6:
ifeq ($(ENABLE_QT6),1)
	install -d "$(DESTDIR)$(LIBDIR)/qt6/plugins/platforminputcontexts"
	install -m 0755 "$(QT_BUILD_DIR)/platforminputcontexts/libxucheplatforminputcontextplugin.so" \
		"$(DESTDIR)$(LIBDIR)/qt6/plugins/platforminputcontexts/libxucheplatforminputcontextplugin.so"
endif

install-settings:
	install -d "$(DESTDIR)$(PREFIX)/bin"
	install -m 0755 apps/settings/xuche-settings "$(DESTDIR)$(PREFIX)/bin/xuche-settings"
	install -d "$(DESTDIR)$(PREFIX)/share/xuche/xuche_settings"
	install -m 0644 apps/settings/xuche_settings/*.py "$(DESTDIR)$(PREFIX)/share/xuche/xuche_settings/"
	install -d "$(DESTDIR)$(PREFIX)/share/applications"
	sed -e 's|^Exec=.*|Exec=$(PREFIX)/bin/xuche-settings|' \
		scripts/xuche-settings.desktop \
		> "$(DESTDIR)$(PREFIX)/share/applications/xuche-settings.desktop"
	chmod 0644 "$(DESTDIR)$(PREFIX)/share/applications/xuche-settings.desktop"
	install -d "$(DESTDIR)$(PREFIX)/share/icons/hicolor/512x512/apps"
	install -m 0644 icon/org.xuche.Settings.png \
		"$(DESTDIR)$(PREFIX)/share/icons/hicolor/512x512/apps/org.xuche.Settings.png"

install-devel:
	install -d "$(DESTDIR)$(LIBDIR)"
	ln -sfn libxuche_client.so.0 "$(DESTDIR)$(LIBDIR)/libxuche_client.so"
	install -d "$(DESTDIR)$(PREFIX)/include"
	install -m 0644 crates/client-sdk-ffi/include/xuche_client.h \
		"$(DESTDIR)$(PREFIX)/include/xuche_client.h"

clean:
	$(MAKE) -C frontends/gtk clean
	rm -rf "$(QT_BUILD_DIR)"
