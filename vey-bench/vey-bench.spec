
%undefine _debugsource_packages
%define build_profile release-lto

Name:           vey-bench
Version:        0.9.8
Release:        1%{?dist}
Summary:        Multi-protocol client benchmark

License:        Apache-2.0
URL:            https://github.com/VEY-OSS/vey
Source0:        %{name}-%{version}.tar.xz

BuildRequires:  gcc, gcc-c++, make, pkgconf, cmake
BuildRequires:  openssl-devel

Recommends:     ca-certificates

%description
Benchmarks HTTP/1.1, HTTP/2, HTTP/3, WebSocket, TLS handshakes, DNS, Thrift
RPC, and Cloudflare Keyless.


%prep
%autosetup


%build
VEY_PACKAGE_VERSION="%{version}-%{release}"
export VEY_PACKAGE_VERSION
%{?vey_pgo_profile:export VEY_PGO_PROFILE="%{vey_pgo_profile}"}
SSL_FEATURE=$(sh scripts/package/detect_openssl_feature.sh)
scripts/package/cargo_with_pgo.sh build --frozen --offline --profile %{build_profile} --no-default-features --features $SSL_FEATURE,secure-snmalloc,rustls-ring,quic --package vey-bench


%install
rm -rf $RPM_BUILD_ROOT
install -m 755 -D target/%{build_profile}/vey-bench %{buildroot}%{_bindir}/vey-bench


%files
%{_bindir}/vey-bench
%license LICENSE
%license LICENSE-BUNDLED
%license LICENSE-FOREIGN


%changelog
* Sun Jul 26 2026 VEY-OSS Developers <developers@vey.oss> - 0.9.8-1
- New upstream release
