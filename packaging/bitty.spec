# Release tooling overrides this for historical tags:
#   rpmbuild -bs ... --define "version X.Y.Z"
%{!?version:%global version 0.0.51}
# The payload is a prebuilt release bundle; there is no local compilation.
%global debug_package %{nil}
Name:           bitty
Version:        %{version}
Release:        1%{?dist}
Summary:        Bitty pre-alpha terminal workspace minimal correct terminal
License:        MIT OR Apache-2.0
URL:            https://github.com/bitty-terminal/bitty
# Only x86_64 and aarch64 bundles are published; any other arch has no Source.
ExclusiveArch:  x86_64 aarch64
Source0:        https://cdn.bitty.run/releases/v%{version}/bitty-%{version}-x86_64-unknown-linux-gnu.tar.zst
Source1:        https://cdn.bitty.run/releases/v%{version}/bitty-%{version}-aarch64-unknown-linux-gnu.tar.zst

Provides:       bitty-terminal = %{version}-%{release}
Requires:       fontconfig
Requires:       freetype
Requires:       libgcc
BuildRequires:  ncurses
# %setup -a unpacks .tar.zst sources; rpmbuild shells out to zstd.
BuildRequires:  zstd

%description
A programmable, microkernel terminal emulator built around a small Rust core
and a two-tiered extension architecture.

%prep
%ifarch x86_64
%setup -q -c -T -a 0
%endif
%ifarch aarch64
%setup -q -c -T -a 1
%endif

%build
# Precompiled release bundle; compilation is performed during release CI.

%install
rm -rf %{buildroot}
%ifarch x86_64
cd bitty-%{version}-x86_64-unknown-linux-gnu
%endif
%ifarch aarch64
cd bitty-%{version}-aarch64-unknown-linux-gnu
%endif

install -d %{buildroot}%{_bindir}
install -d %{buildroot}%{_datadir}/applications
install -d %{buildroot}%{_datadir}/metainfo
install -d %{buildroot}%{_datadir}/terminfo
install -d %{buildroot}%{_prefix}/lib/systemd/user
install -d %{buildroot}%{_datadir}/licenses/%{name}
install -d %{buildroot}%{_docdir}/%{name}

install -m 0755 bin/bitty %{buildroot}%{_bindir}/bitty
install -m 0755 bin/bittyd %{buildroot}%{_bindir}/bittyd
install -m 0644 share/systemd/user/bittyd.service %{buildroot}%{_prefix}/lib/systemd/user/bittyd.service
install -m 0644 share/applications/run.bitty.Bitty.desktop %{buildroot}%{_datadir}/applications/run.bitty.Bitty.desktop
install -m 0644 share/metainfo/run.bitty.Bitty.metainfo.xml %{buildroot}%{_datadir}/metainfo/run.bitty.Bitty.metainfo.xml
install -m 0644 LICENSE %{buildroot}%{_datadir}/licenses/%{name}/LICENSE
install -m 0644 README.md %{buildroot}%{_docdir}/%{name}/README.md
install -m 0644 CHANGELOG.md %{buildroot}%{_docdir}/%{name}/CHANGELOG.md

for size in 16 32 64 128 256 512; do
    install -d %{buildroot}%{_datadir}/icons/hicolor/${size}x${size}/apps
    install -m 0644 share/icons/hicolor/${size}x${size}/apps/bitty.png \
        %{buildroot}%{_datadir}/icons/hicolor/${size}x${size}/apps/bitty.png
done
install -d %{buildroot}%{_datadir}/icons/hicolor/scalable/apps
install -m 0644 share/icons/hicolor/scalable/apps/bitty.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/bitty.svg

tic -x -o %{buildroot}%{_datadir}/terminfo terminfo/bitty.ti

%files
%license %{_datadir}/licenses/%{name}/LICENSE
%doc %{_docdir}/%{name}/README.md
%doc %{_docdir}/%{name}/CHANGELOG.md
%{_bindir}/bitty
%{_bindir}/bittyd
%{_prefix}/lib/systemd/user/bittyd.service
%{_datadir}/applications/run.bitty.Bitty.desktop
%{_datadir}/metainfo/run.bitty.Bitty.metainfo.xml
%{_datadir}/icons/hicolor/*/apps/bitty.*
%{_datadir}/terminfo/b/bitty

%changelog
* Thu Dec 31 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.51-1
- Release 0.0.51

* Sat Dec 26 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.50-1
- Release 0.0.50

* Sat Dec 26 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.49-1
- Release 0.0.49

* Mon Nov 23 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.48-1
- Release 0.0.48

* Sat Nov 21 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.47-1
- Release 0.0.47

* Fri Nov 20 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.46-1
- Release 0.0.46

* Wed Nov 18 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.45-1
- Release 0.0.45

* Tue Nov 17 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.44-1
- Release 0.0.44

* Mon Nov 16 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.43-1
- Release 0.0.43

* Sat Nov 14 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.42-1
- Release 0.0.42

* Sat Nov 14 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.41-1
- Release 0.0.41

* Thu Nov 12 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.40-1
- Release 0.0.40

* Tue Nov 10 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.39-1
- Release 0.0.39

* Tue Nov 10 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.38-1
- Release 0.0.38

* Mon Nov 09 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.37-1
- Release 0.0.37

* Sun Nov 08 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.36-1
- Release 0.0.36

* Sat Nov 07 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.35-1
- Release 0.0.35

* Fri Nov 06 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.34-1
- Release 0.0.34

* Fri Nov 06 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.33-1
- Release 0.0.33
* Wed Nov 04 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.32-1
- Release 0.0.32
* Thu Oct 29 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.31-1
- Release 0.0.31
* Tue Oct 28 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.30-1
- Release 0.0.30
* Sat Oct 24 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.28-1
- Release 0.0.28
* Thu Oct 22 2026 Bitty Maintainers <maintainers@bitty-terminal.dev> - 0.0.26-1
- Release 0.0.26
