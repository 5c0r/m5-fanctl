# Local Fedora RPM; the project has not declared a distribution license.
# Build from the vendored source archive made by packaging/build-rpm.sh.
Name:           m5-fanctl
Version:        0.1.0
Release:        4%{?dist}
Summary:        Fan monitoring and profile control for supported Apple M5 systems
License:        LicenseRef-Undeclared
Source0:        %{name}-%{version}.tar.gz

# Cargo release binaries do not include debug information.
%global debug_package %{nil}

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc
BuildRequires:  pkgconf-pkg-config
BuildRequires:  pkgconfig(fontconfig)
BuildRequires:  pkgconfig(freetype2)
BuildRequires:  pkgconfig(wayland-client)
BuildRequires:  pkgconfig(xkbcommon)
BuildRequires:  desktop-file-utils
BuildRequires:  systemd-rpm-macros
Requires:       dbus
Requires:       fontconfig
Requires:       freetype
Requires:       glibc
Requires:       libgcc
Requires:       libxkbcommon
Requires:       systemd
Requires:       polkit
Requires:       hicolor-icon-theme
# These libraries are loaded dynamically by the Wayland and Vulkan backends.
Requires:       libwayland-client
Requires:       libwayland-cursor
Requires:       vulkan-loader

%description
Inspect fan telemetry and manage machine-wide fan profiles on supported
Apple M5 systems. Includes a CLI, a Wayland desktop application and an
on-demand system service that starts disarmed.

%prep
%autosetup -p1

%build
export CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="$PWD/target"
cargo build --locked --release --workspace --features service

%install
install -Dpm0755 target/release/m5-fanctl %{buildroot}%{_bindir}/m5-fanctl
install -Dpm0755 target/release/m5-fanctl-gui %{buildroot}%{_bindir}/m5-fanctl-gui
install -Dpm0755 target/release/m5-fanctld %{buildroot}%{_libexecdir}/m5-fanctld
install -Dpm0644 packaging/m5-fanctl.service %{buildroot}%{_unitdir}/m5-fanctl.service
install -Dpm0644 packaging/io.github.m5fanctl.Controller.service %{buildroot}%{_datadir}/dbus-1/system-services/io.github.m5fanctl.Controller.service
install -Dpm0644 packaging/io.github.m5fanctl.Controller.conf %{buildroot}%{_datadir}/dbus-1/system.d/io.github.m5fanctl.Controller.conf
install -Dpm0644 packaging/io.github.m5fanctl.policy %{buildroot}%{_datadir}/polkit-1/actions/io.github.m5fanctl.policy
install -Dpm0644 packaging/io.github.m5fanctl.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.github.m5fanctl.svg
install -d %{buildroot}%{_datadir}/applications
desktop-file-install --dir=%{buildroot}%{_datadir}/applications packaging/io.github.m5fanctl.desktop
install -Dpm0644 README.md %{buildroot}%{_docdir}/%{name}/README.md

%check
export CARGO_NET_OFFLINE=true
export CARGO_TARGET_DIR="$PWD/target"
cargo test --locked --release --workspace --features service

%preun
# Stop the unit on final removal only; do not preset or restart it on upgrade.
%systemd_preun m5-fanctl.service

%files
%dir %{_docdir}/%{name}
%doc %{_docdir}/%{name}/README.md
%{_bindir}/m5-fanctl
%{_bindir}/m5-fanctl-gui
%{_libexecdir}/m5-fanctld
%{_unitdir}/m5-fanctl.service
%{_datadir}/dbus-1/system-services/io.github.m5fanctl.Controller.service
%{_datadir}/dbus-1/system.d/io.github.m5fanctl.Controller.conf
%{_datadir}/polkit-1/actions/io.github.m5fanctl.policy
%{_datadir}/icons/hicolor/scalable/apps/io.github.m5fanctl.svg
%{_datadir}/applications/io.github.m5fanctl.desktop
# /var/lib/m5-fanctl/profiles.json is daemon-managed and never an RPM payload file.
