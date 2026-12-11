# rpmbuild -bb packaging/msks.spec --define "_sourcedir $PWD" (after `cargo build --profile dist`)
Name:           msks
Version:        0.1.0
Release:        1%{?dist}
Summary:        AI workspaces as cloud-hypervisor microVMs (Rust rewrite of msks)
License:        MIT
URL:            https://github.com/marcpp97/msks_rs
Requires:       openssh-clients, rsync, qemu-img, nftables, iproute, procps-ng, curl, ca-certificates
Recommends:     virtiofsd, zstd
AutoReqProv:    no

%description
A daemon that runs development sandboxes for AI agents as microVMs, with a
network proxy that enforces policy and injects credentials, plus a CLI.
Based on msks by Chris McDonough (MIT).

%install
install -d %{buildroot}%{_bindir}
for b in msks msksd virtiofsd-as; do install -m 0755 %{_sourcedir}/target/${MSKS_PROFILE:-dist}/$b %{buildroot}%{_bindir}/$b; done

install -D -m 0644 %{_sourcedir}/LICENSE %{buildroot}%{_datadir}/licenses/msks/LICENSE

%files
%{_bindir}/msks
%{_bindir}/msksd
%{_bindir}/virtiofsd-as
%{_datadir}/licenses/msks/LICENSE

%post
%{_bindir}/msksd setup --no-packages || echo "msks: run 'sudo msksd setup' to finish" >&2

%preun
if [ "$1" = 0 ]; then %{_bindir}/msksd setup --uninstall || true; fi
