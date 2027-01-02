# `xuche` Session Routing, Init-Agnostic Philosophy & Packaging Blueprint

This document defines the canonical environment-variable routing policy, init-system-agnostic operational contract, and distribution packaging layout (Nix Flake, Debian/Ubuntu PPA, openSUSE OBS) for `xuche` (`https://github.com/fr0mhe11/xuche`).

---

## 1. Frontend Routing & Environment Variable Policy

`xuche` ships **all** protocol frontends (Wayland `v1`/`v2`, GNOME native IBus Engine, standalone IBus/Flatpak Portal, XIM 1.0, and native GTK3/GTK4/Qt6 C/C++ plugins). Packaging installs every plugin so users always have full choice, while recommended session defaults follow the cleanest protocol path for each display server:

| Session / Environment | Recommended Environment Variables | Active Protocol Path | Notes |
|---|---|---|---|
| **KDE / wlroots Wayland (Default — `fcitx5` style)** | `XMODIFIERS=@im=xuche` *(optional Qt6 fallback: `QT_IM_MODULES="wayland;xuche;ibus"`)* | Native Wayland apps → `xuche-wayland` (`text-input-v3`/`v2`); XWayland / legacy X11 → `xuche-xim`; Flatpak → `xuche-ibus` (`org.freedesktop.portal.IBus`) | Leave `GTK_IM_MODULE` and `QT_IM_MODULE` **unset** by default so Wayland toolkits use compositor-bound `text-input` (required for accurate `input_popup_surface` cursor positioning, Chromium/Electron Wayland IME, and zero Qt6 Wayland warnings). |
| **Wayland Power-User Opt-In (Direct `.so` mode)** | `XMODIFIERS=@im=xuche`<br>`GTK_IM_MODULE=xuche`<br>`QT_IM_MODULE=xuche`<br>`QT_IM_MODULES=xuche` | Host GTK3/4 & Qt6 apps bypass Wayland `text-input` and talk directly to `xuche-daemon` via `libxuche_client.so` → `input.sock` | Supported intentionally for users who prefer direct client-to-daemon socket latency or work around compositor `text-input` quirks. Trade-offs: client `.so` modules cannot place global Wayland popups at arbitrary screen coordinates, Qt6 logs a Wayland warning when `QT_IM_MODULE` is forced, and Wayland-native Chromium/Electron may conflict if `--enable-wayland-ime` is also active. |
| **GNOME Wayland (Default)** | *(None — leave `GTK_IM_MODULE`, `QT_IM_MODULE`, `XMODIFIERS` unset)* | GNOME Shell / Mutter → `ibus-daemon` → `xuche-ibus-engine` (`ibus engine xuche`) | Register `xuche.xml` (`org.freedesktop.IBus.Xuche`). **Never** set `GTK_IM_MODULE=xuche` or `QT_IM_MODULE=xuche` globally on GNOME Wayland—doing so causes split-brain focus/preedit conflicts with GNOME's built-in `ibus-daemon`. Setting `GTK_IM_MODULE=ibus` / `QT_IM_MODULE=ibus` / `QT_IM_MODULES=ibus` is possible and works via GNOME's `ibus-daemon` (avoiding `zwp_text_input_v3` focus-out preedit loss/overwrite on Firefox and Qt6 apps; see [GNOME_WAYLAND_FINDINGS.md](GNOME_WAYLAND_FINDINGS.md#72-upstream-zwp_text_input_v3-focus-out-preedit-behavior-firefox--qt6)), but is **not recommended as the default** (`xuche check` reports `[OK - warn]`). |
| **X11 Sessions (Default — `kime` style)** | `XMODIFIERS=@im=xuche`<br>`GTK_IM_MODULE=xuche`<br>`QT_IM_MODULE=xuche`<br>`QT_IM_MODULES=xuche` | GTK3/4 → `im-xuche.so` / `libim-xuche.so`; Qt6 → `libxucheplatforminputcontextplugin.so`; X11/legacy → `xuche-xim` *(plus optional `xuche-ibus` for Flatpak)* | Wayland `text-input` does not exist on X11; native `.so` plugins give zero-hop direct IPC latency over `input.sock`. |
| **Flatpak Sandboxed Apps (Any non-GNOME DE)** | *(No extra app env needed when `xuche-ibus` is running)* | Flatpak app → `org.freedesktop.portal.IBus` → `xuche-ibus` → `xuche-daemon` | Sandboxed apps cannot load host GTK/Qt `.so` modules; running `xuche-ibus` alongside `xuche-wayland` / `xuche-xim` handles them transparently. |

### User Control Principle
- `xuche` **never** forces a single routing style or silently mutates user environment files (`/etc/environment`, `~/.profile`, `~/.config/environment.d/`).
- Every frontend binary (`xuche-daemon`, `xuche-wayland`, `xuche-xim`, `xuche-ibus`, `xuche-ibus-engine`) remains independently launchable and composable so users can run only the exact protocol bridges they want.
- `xuche check` reflects this policy:
  - On non-GNOME Wayland, unset `GTK_IM_MODULE` / `QT_IM_MODULE` reports `[OK]` (Wayland `text-input` default), `xuche` reports `[OK]` (opt-in direct `.so` mode), and foreign values (`fcitx`, `ibus`, `kime`, etc.) report `[WARN]`.
  - On GNOME Wayland, globally set `GTK_IM_MODULE` / `QT_IM_MODULE` / `QT_IM_MODULES` reports `[OK - warn]` for `ibus` (works via GNOME `ibus-daemon`, but not the recommended default) and `[WARN]` for non-`ibus` values such as `xuche` / `fcitx` (split-brain risk).
  - On X11, all four variables (`XMODIFIERS`, `GTK_IM_MODULE`, `QT_IM_MODULE`, `QT_IM_MODULES`) are validated.

---

## 2. Init-System Agnostic Contract (Non-Negotiable)

`xuche` is strictly **init-system agnostic** by design:

1. **Zero `libsystemd` Dependency (`0%`):**
   - No Rust crate, C/C++ plugin, or helper script may link `libsystemd`, call `sd_notify`, depend on `systemd-logind`, or assume PID 1 is `systemd`.
   - Process lifecycle and supervision rely exclusively on portable POSIX primitives: Unix Domain Sockets (`$XDG_RUNTIME_DIR/xuche/`), PID files, `/proc/<pid>/stat`, and standard signals (`SIGINT`, `SIGTERM`).
2. **Works Under Any Init or Session Manager:**
   - **systemd** (optional user units), **OpenRC**, **runit**, **s6**, **dinit**, **GNU Shepherd (Guix)**, **XDG Autostart** (`~/.config/autostart/`), **KDE Virtual Keyboard** (`xuche-kde.desktop`), **compositor `exec-once`** (Hyprland / Sway / Niri / River), or bare **`~/.xinitrc`**.
   - Single-command portable startup: `xuche start [--frontend wayland,xim,ibus] [--no-tray]` (auto-launches `xuche-tray` fail-soft unless `--no-tray` is passed) and clean shutdown: `xuche stop`.
3. **Packaging Boundary for Service Files:**
   - Distro packages (Flake, PPA, OBS) may ship **optional, disabled-by-default** templates (e.g., XDG autostart `.desktop` or example service files), but core binaries and CLI commands (`xuche start`/`stop`/`restart`/`status`/`reload`/`check`) MUST remain 100% functional without any init daemon integration.
   - Packaging MUST NEVER hard-require `systemd` as a runtime dependency.

---

## 3. Packaging & Installation Path Matrix (Flake / PPA / OBS)

Distributions differ in multi-arch library directories (`LIBDIR`):
- **Debian / Ubuntu (PPA):** `LIBDIR=/usr/lib/<arch>-linux-gnu` (e.g., `/usr/lib/x86_64-linux-gnu`, `/usr/lib/aarch64-linux-gnu`)
- **Fedora / openSUSE (OBS) / Arch:** `LIBDIR=/usr/lib64` (Fedora/openSUSE) or `LIBDIR=/usr/lib` (Arch)
- **Nix Flake:** `LIBDIR=$out/lib` (with NixOS / Home Manager modules composing `GTK_PATH`, `QT_PLUGIN_PATH`, and `IBus` component paths)

### Standard Install Layout

| Component | Artifact | Target Path (`PREFIX=/usr`) | Packaging Notes |
|---|---|---|---|
| Management CLI | `xuche` | `${PREFIX}/bin/xuche` | Main user entrypoint |
| Central Daemon | `xuche-daemon` | `${PREFIX}/bin/xuche-daemon` | Single-threaded Tokio daemon |
| Wayland Frontend | `xuche-wayland` | `${PREFIX}/bin/xuche-wayland` | KWin `v1` + wlroots `v2` |
| XIM Frontend | `xuche-xim` | `${PREFIX}/bin/xuche-xim` | X11 / XWayland XIM 1.0 |
| Standalone IBus Frontend | `xuche-ibus` | `${PREFIX}/bin/xuche-ibus` | Flatpak Portal + non-GNOME IBus |
| GNOME IBus Engine | `xuche-ibus-engine` | `${PREFIX}/bin/xuche-ibus-engine` | Invoked by `ibus-daemon` via `xuche.xml` |
| Output CLI | `xuche-output-cli` | `${PREFIX}/bin/xuche-output-cli` | Event stream watcher |
| System Tray Indicator | `xuche-tray` | `${PREFIX}/bin/xuche-tray` | SNI + DBusMenu (KDE, Waybar, X11, GNOME AppIndicator) |
| Settings GUI | `xuche-settings` + `xuche_settings/` | `${PREFIX}/bin/xuche-settings` + `${PREFIX}/share/xuche/xuche_settings/` *(or Python `site-packages`)* | GTK4 + Libadwaita (`org.xuche.Settings`) |
| C-ABI Shared Library (Runtime) | `libxuche_client.so.0` | `${LIBDIR}/libxuche_client.so.0` | Build with `XUCHE_SONAME=libxuche_client.so.0` (Linux `DT_SONAME`, required by `lintian`/`rpmlint`) |
| C-ABI Dev Symlink & Header | `libxuche_client.so` + `xuche_client.h` | `${LIBDIR}/libxuche_client.so` → `libxuche_client.so.0`<br>`${PREFIX}/include/xuche_client.h` | `-dev` / `-devel` subpackage (unversioned `.so` symlink + C header) |
| GTK3 IM Module | `im-xuche.so` | `${LIBDIR}/gtk-3.0/3.0.0/immodules/im-xuche.so` | Run `gtk-query-immodules-3.0 --update-cache` (or `-64`) in distro postinst/postrm triggers |
| GTK4 IM Module | `libim-xuche.so` | `${LIBDIR}/gtk-4.0/4.0.0/immodules/libim-xuche.so` | Loaded via GIO extension point (`gtk-im-module`) |
| Qt6 IM Plugin | `libxucheplatforminputcontextplugin.so` | `${LIBDIR}/qt6/plugins/platforminputcontexts/libxucheplatforminputcontextplugin.so` | Qt6 `QPlatformInputContextFactoryInterface` (`xuche.json`) |
| GNOME IBus Component | `xuche.xml` | `${PREFIX}/share/ibus/component/xuche.xml` | Generated from `scripts/xuche-ibus-engine.xml` with `${PREFIX}/bin/xuche-ibus-engine --ibus` and `${PREFIX}/bin/xuche-settings` |
| KDE Virtual Keyboard | `xuche-kde.desktop` | `${PREFIX}/share/applications/xuche-kde.desktop` | Generated from `scripts/xuche-kde.desktop` with `Exec=${PREFIX}/bin/xuche-wayland` |
| Settings Desktop Entry | `xuche-settings.desktop` | `${PREFIX}/share/applications/xuche-settings.desktop` | `StartupWMClass=org.xuche.Settings` |

### Distribution Build Hygiene (ELF `SONAME` & No Local `RPATH`)
- **Versioned ELF `SONAME` (`XUCHE_SONAME`):**
  - Rust `cdylib` builds do not embed `DT_SONAME` by default. Packaged builds (DEB/RPM/Flake) MUST pass `XUCHE_SONAME=libxuche_client.so.0` when building `client-sdk-ffi` (handled by `crates/client-sdk-ffi/build.rs`), install the real library as `${LIBDIR}/libxuche_client.so.0` in the runtime package, and ship `${LIBDIR}/libxuche_client.so` (symlink) + `${PREFIX}/include/xuche_client.h` in `-dev`/`-devel`.
  - Local development builds leave `XUCHE_SONAME` unset so `frontends/{gtk,qt}/test-local.sh` continues linking directly against `target/{debug,release}/libxuche_client.so`.
- **No Local `RPATH`:**
  - Local development builds (`frontends/gtk/Makefile` and `frontends/qt/CMakeLists.txt`) embed a local `RPATH` pointing to `target/{debug,release}` so developers can run `test-local.sh` without installing to `/usr`.
  - **Packaged builds (PPA / OBS / RPM / DEB) MUST omit local `RPATH`** (pass `XUCHE_NO_RPATH=1` for GTK and `-DCMAKE_SKIP_BUILD_RPATH=ON -DCMAKE_SKIP_INSTALL_RPATH=ON` for Qt6) so `im-xuche.so`, `libim-xuche.so`, and `libxucheplatforminputcontextplugin.so` resolve `libxuche_client.so.0` cleanly from the system `${LIBDIR}` via standard dynamic linker (`ldconfig`), satisfying Debian Lintian / openSUSE rpmlint policies.
  - Nix Flake builds are the sole exception where Nix's store-path `RUNPATH` (`$out/lib`) is managed automatically by `stdenv` / `patchelf`.
- **Python `xuche-settings` Module Resolution:**
  - `xuche-settings` resolves `xuche_settings/` in strict order: `$XUCHE_DATA_DIR` → sibling dir (local dev) → `<prefix>/share/xuche` (FHS `/usr`, `/usr/local`, and Nix `$out`).
