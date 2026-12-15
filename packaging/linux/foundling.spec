Name:           foundling
Version:        0.2.0
Release:        1%{?dist}
Summary:        Data recovery app for everyday users (GUI, CLI, and privileged helper)

License:        MIT
URL:            https://amazynk.com/foundling/
Source0:        foundling-%{version}.tar.gz

# Requires the Rust nightly pinned in rust-toolchain.toml (`gen_blocks`, rustc >= 1.101).
BuildRequires:  cargo
BuildRequires:  rustc
BuildRequires:  gcc
BuildRequires:  pkgconfig
BuildRequires:  fontconfig-devel
BuildRequires:  libxkbcommon-devel
BuildRequires:  libxkbcommon-x11-devel
BuildRequires:  wayland-devel
BuildRequires:  libxcb-devel
BuildRequires:  desktop-file-utils
BuildRequires:  appstream
Requires:       polkit
Requires:       util-linux
Requires:       systemd-udev
Recommends:     udisks2
Recommends:     smartmontools

%description
Foundling is a read-only data recovery app for everyday users. It recovers
deleted files and files from formatted, damaged, or encrypted (BitLocker,
LUKS) drives, memory cards, NAS RAID/LVM storage, and disk images, with both
a Slint desktop window and the headless foundling CLI.

%prep
%autosetup -n foundling-%{version}

%build
cargo build --release --locked -p foundling-gui -p foundling-helper -p foundling-cli

%install
DESTDIR=%{buildroot} PREFIX=%{_prefix} LIBEXECDIR=%{_libexecdir}/foundling POLKIT_DIR=%{_datadir}/polkit-1/actions \
    packaging/linux/install.sh
rm -f %{buildroot}%{_datadir}/licenses/foundling/LICENSE
rm -f %{buildroot}%{_datadir}/licenses/foundling/THIRD-PARTY-LICENSES.md

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/com.amazynk.Foundling.desktop
appstreamcli validate --no-net %{buildroot}%{_datadir}/metainfo/com.amazynk.Foundling.metainfo.xml

%files
%license LICENSE THIRD-PARTY-LICENSES.md
%attr(0755,root,root) %{_bindir}/foundling
%{_bindir}/foundling-gui
%dir %attr(0755,root,root) %{_libexecdir}/foundling
%attr(0755,root,root) %{_libexecdir}/foundling/foundling-gui
%attr(0755,root,root) %{_libexecdir}/foundling/foundling-helper
%{_datadir}/applications/com.amazynk.Foundling.desktop
%{_datadir}/metainfo/com.amazynk.Foundling.metainfo.xml
%{_datadir}/polkit-1/actions/com.amazynk.Foundling.helper.policy
%{_datadir}/icons/hicolor/*/apps/com.amazynk.Foundling.*
%{_mandir}/man1/foundling.1*
%{_datadir}/bash-completion/completions/foundling
%{_datadir}/zsh/site-functions/_foundling
%{_datadir}/fish/vendor_completions.d/foundling.fish

%changelog
* Tue Dec 15 2026 Foundling Contributors <help@amazynk.com> - 0.2.0-1
- Add folder selection and guided searches on the running system drive.
- Check recovery destinations and report exports more carefully.

* Thu Dec 10 2026 Foundling Contributors <help@amazynk.com> - 0.1.0-1
- Initial 0.1.0 RPM package specification.
