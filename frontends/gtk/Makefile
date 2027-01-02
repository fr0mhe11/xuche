# Standalone Makefile for GTK3 and GTK4 thin-client IM modules.
# Kept outside the Cargo workspace so `cargo test --workspace` never requires GTK headers.

CC ?= cc
PKG_CONFIG ?= pkg-config

REPO_ROOT := $(abspath ../..)
FFI_INCLUDE := $(REPO_ROOT)/crates/client-sdk-ffi/include

ifeq ($(wildcard $(REPO_ROOT)/target/release/libxuche_client.so),)
  XUCHE_LIB_DIR ?= $(REPO_ROOT)/target/debug
else
  XUCHE_LIB_DIR ?= $(REPO_ROOT)/target/release
endif

XUCHE_LIB_ABS := $(abspath $(XUCHE_LIB_DIR))

COMMON_CFLAGS := -std=c99 -O2 -fPIC -Wall -Wextra -Werror -I$(FFI_INCLUDE)
# Distro packages (PPA/OBS) pass XUCHE_NO_RPATH=1 to rely on system LIBDIR / ldconfig.
ifeq ($(XUCHE_NO_RPATH),1)
  RPATH_FLAGS :=
else
  RPATH_FLAGS := -Wl,-rpath,$(XUCHE_LIB_ABS)
endif
COMMON_LDFLAGS := -shared -L$(XUCHE_LIB_ABS) -lxuche_client $(RPATH_FLAGS)

HAVE_GTK3 := $(shell $(PKG_CONFIG) --exists gtk+-3.0 && echo yes || echo no)
HAVE_GTK4 := $(shell $(PKG_CONFIG) --exists gtk4 && echo yes || echo no)

GTK3_TARGET := build/gtk3/im-xuche.so
GTK4_TARGET := build/gtk4/libim-xuche.so

TARGETS :=
ifeq ($(HAVE_GTK3),yes)
  TARGETS += $(GTK3_TARGET)
endif
ifeq ($(HAVE_GTK4),yes)
  TARGETS += $(GTK4_TARGET)
endif

.PHONY: all gtk3 gtk4 clean check-ffi

all: check-ffi $(TARGETS)
ifeq ($(TARGETS),)
	$(error Neither gtk+-3.0 nor gtk4 development packages were found via pkg-config)
endif

check-ffi:
	@if [ ! -f "$(XUCHE_LIB_ABS)/libxuche_client.so" ]; then \
		echo "Error: $(XUCHE_LIB_ABS)/libxuche_client.so not found." >&2; \
		echo "Run: cargo build --release -p client-sdk-ffi (or cargo build -p client-sdk-ffi)" >&2; \
		exit 1; \
	fi

gtk3: check-ffi $(GTK3_TARGET)
gtk4: check-ffi $(GTK4_TARGET)

$(GTK3_TARGET): gtk3.c common.h $(FFI_INCLUDE)/xuche_client.h
	@mkdir -p $(dir $@)
	$(CC) $(COMMON_CFLAGS) $(shell $(PKG_CONFIG) --cflags gtk+-3.0) \
		-o $@ gtk3.c $(COMMON_LDFLAGS) $(shell $(PKG_CONFIG) --libs gtk+-3.0)

$(GTK4_TARGET): gtk4.c common.h $(FFI_INCLUDE)/xuche_client.h
	@mkdir -p $(dir $@)
	$(CC) $(COMMON_CFLAGS) $(shell $(PKG_CONFIG) --cflags gtk4) \
		-o $@ gtk4.c $(COMMON_LDFLAGS) $(shell $(PKG_CONFIG) --libs gtk4)

clean:
	rm -rf build
