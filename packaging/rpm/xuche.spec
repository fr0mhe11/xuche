%global debug_package %{nil}
%global __provides_exclude_from ^%{_libdir}/(gtk-[34]\.0|qt6)/.*$
%bcond_without rpm_rust_dep

Name:           xuche
Version:        0.1.0
Release:        1%{?dist}
Summary:        Modular Korean Hangul Input Method for Linux (Wayland, GNOME IBus, X11)
License:        MIT
URL:            https://github.com/fr0mhe11/xuche
Source0:        %{name}-%{version}.tar.gz

%if %{with rpm_rust_dep}
BuildRequires:  cargo
BuildRequires:  rust
%endif
BuildRequires:  cmake >= 3.16
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  make
BuildRequires:  pkgconfig(gtk+-3.0)
BuildRequires:  pkgconfig(gtk4)
BuildRequires:  pkgconfig(Qt6Core)
BuildRequires:  pkgconfig(Qt6Gui)
%if 0%{?suse_version}
BuildRequires:  qt6-gui-private-devel
%else
BuildRequires:  qt6-qtbase-private-devel
%endif

# Strictly init-system agnostic: zero libsystemd/systemd runtime dependencies.
Recommends:     %{name}-gtk3 = %{version}-%{release}
Recommends:     %{name}-gtk4 = %{version}-%{release}
Recommends:     %{name}-qt6 = %{version}-%{release}
Recommends:     %{name}-settings = %{version}-%{release}

%description
xuche is a modular, init-system-agnostic Korean Hangul input method written in
Rust with a thin-client / central-daemon architecture. This core package ships
the daemon, management CLI, Wayland (KWin v1 + wlroots v2), GNOME native IBus
engine, standalone IBus/Flatpak portal, XIM 1.0 frontend, system tray indicator,
and libxuche_client runtime shared library.

%package gtk3
Summary:        GTK3 input method module for xuche
Requires:       %{name} = %{version}-%{release}

%description gtk3
Native GTK3 thin-client IM module (im-xuche.so) connecting directly to
xuche-daemon via libxuche_client.so.0.

%package gtk4
Summary:        GTK4 input method module for xuche
Requires:       %{name} = %{version}-%{release}

%description gtk4
Native GTK4 GIO thin-client IM module (libim-xuche.so) connecting directly to
xuche-daemon via libxuche_client.so.0.

%package qt6
Summary:        Qt6 platform input context plugin for xuche
Requires:       %{name} = %{version}-%{release}

%description qt6
Native Qt6 QPlatformInputContext plugin (libxucheplatforminputcontextplugin.so)
connecting directly to xuche-daemon via libxuche_client.so.0.

%package settings
Summary:        GTK4 + Libadwaita settings GUI for xuche
BuildArch:      noarch
Requires:       %{name} = %{version}-%{release}
Requires:       python3
Requires:       python3-gobject
Requires:       typelib(Adw)

%description settings
Graphical configuration tool (org.xuche.Settings) for xuche Hangul layouts,
toggle keys, mode scope, and daemon lifecycle control.

%package devel
Summary:        Development headers and library symlink for libxuche_client
Requires:       %{name} = %{version}-%{release}

%description devel
C-ABI header (xuche_client.h) and unversioned libxuche_client.so symlink for
building thin-client input method modules against libxuche_client.

%prep
%autosetup

%build
%make_build \
    PREFIX=%{_prefix} \
    LIBDIR=%{_libdir} \
    CARGO_FLAGS="%{?_cargo_flags}%{!?_cargo_flags:--release --locked}" \
    %{?_cargo_target_dir:CARGO_TARGET_DIR="%{_cargo_target_dir}"} \
    XUCHE_SONAME=libxuche_client.so.0 \
    XUCHE_NO_RPATH=1 \
    build

%install
%make_install \
    PREFIX=%{_prefix} \
    LIBDIR=%{_libdir} \
    %{?_cargo_target_dir:CARGO_TARGET_DIR="%{_cargo_target_dir}"}

%post
/sbin/ldconfig
if command -v ibus >/dev/null 2>&1; then
    ibus write-cache --system >/dev/null 2>&1 || :
fi

%postun
/sbin/ldconfig
if command -v ibus >/dev/null 2>&1; then
    ibus write-cache --system >/dev/null 2>&1 || :
fi

%post gtk3
if [ -x %{_bindir}/gtk-query-immodules-3.0-64 ]; then
    %{_bindir}/gtk-query-immodules-3.0-64 --update-cache >/dev/null 2>&1 || :
elif [ -x %{_bindir}/gtk-query-immodules-3.0 ]; then
    %{_bindir}/gtk-query-immodules-3.0 --update-cache >/dev/null 2>&1 || :
fi

%postun gtk3
if [ -x %{_bindir}/gtk-query-immodules-3.0-64 ]; then
    %{_bindir}/gtk-query-immodules-3.0-64 --update-cache >/dev/null 2>&1 || :
elif [ -x %{_bindir}/gtk-query-immodules-3.0 ]; then
    %{_bindir}/gtk-query-immodules-3.0 --update-cache >/dev/null 2>&1 || :
fi

%post gtk4
if [ -d %{_libdir}/gtk-4.0/4.0.0/immodules ]; then
    if [ -x %{_bindir}/gio-querymodules-64 ]; then
        %{_bindir}/gio-querymodules-64 %{_libdir}/gtk-4.0/4.0.0/immodules >/dev/null 2>&1 || :
    elif [ -x %{_bindir}/gio-querymodules ]; then
        %{_bindir}/gio-querymodules %{_libdir}/gtk-4.0/4.0.0/immodules >/dev/null 2>&1 || :
    fi
fi

%postun gtk4
if [ -d %{_libdir}/gtk-4.0/4.0.0/immodules ]; then
    if [ -x %{_bindir}/gio-querymodules-64 ]; then
        %{_bindir}/gio-querymodules-64 %{_libdir}/gtk-4.0/4.0.0/immodules >/dev/null 2>&1 || :
    elif [ -x %{_bindir}/gio-querymodules ]; then
        %{_bindir}/gio-querymodules %{_libdir}/gtk-4.0/4.0.0/immodules >/dev/null 2>&1 || :
    fi
fi

%post settings
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t %{_datadir}/icons/hicolor >/dev/null 2>&1 || :
fi

%postun settings
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t %{_datadir}/icons/hicolor >/dev/null 2>&1 || :
fi

%files
%license LICENSE
%{_bindir}/xuche
%{_bindir}/xuche-daemon
%{_bindir}/xuche-wayland
%{_bindir}/xuche-xim
%{_bindir}/xuche-ibus
%{_bindir}/xuche-ibus-engine
%{_bindir}/xuche-output-cli
%{_bindir}/xuche-tray
%{_libdir}/libxuche_client.so.0
%{_datadir}/ibus/component/xuche.xml
%{_datadir}/applications/xuche-kde.desktop

%files gtk3
%license LICENSE
%{_libdir}/gtk-3.0/3.0.0/immodules/im-xuche.so

%files gtk4
%license LICENSE
%{_libdir}/gtk-4.0/4.0.0/immodules/libim-xuche.so

%files qt6
%license LICENSE
%{_libdir}/qt6/plugins/platforminputcontexts/libxucheplatforminputcontextplugin.so

%files settings
%license LICENSE
%{_bindir}/xuche-settings
%dir %{_datadir}/xuche
%{_datadir}/xuche/xuche_settings/
%{_datadir}/applications/xuche-settings.desktop
%{_datadir}/icons/hicolor/512x512/apps/org.xuche.Settings.png

%files devel
%license LICENSE
%{_libdir}/libxuche_client.so
%{_includedir}/xuche_client.h

%changelog
* Sat Jan 02 2027 xuche contributors <xuche@users.noreply.github.com> - 0.1.0-1
- Initial RPM packaging for core daemon, frontends, GTK3/GTK4/Qt6 IM modules, settings GUI, and C-ABI devel files.
