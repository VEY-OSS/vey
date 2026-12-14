
%undefine _debugsource_packages
%define build_profile release-lto

Name:           vey-mkcert
Version:        0.2.0
Release:        1%{?dist}
Summary:        TLS and TLCP certificate generator

License:        Apache-2.0
URL:            https://github.com/VEY-OSS/vey
Source0:        %{name}-%{version}.tar.xz

BuildRequires:  gcc, make, pkgconf
BuildRequires:  openssl-devel

%description
Generates root CA, intermediate CA, TLS server, TLS client, TLCP server, and
TLCP client certificates.


%prep
%autosetup


%build
VEY_PACKAGE_VERSION="%{version}-%{release}"
export VEY_PACKAGE_VERSION
%{?vey_pgo_profile:export VEY_PGO_PROFILE="%{vey_pgo_profile}"}
SSL_FEATURE=$(sh scripts/package/detect_openssl_feature.sh)
scripts/package/cargo_with_pgo.sh build --frozen --offline --profile %{build_profile} --no-default-features --features $SSL_FEATURE, --package vey-mkcert


%install
rm -rf $RPM_BUILD_ROOT
install -m 755 -D target/%{build_profile}/vey-mkcert %{buildroot}%{_bindir}/vey-mkcert


%files
%{_bindir}/vey-mkcert
%license LICENSE
%license LICENSE-BUNDLED
%license LICENSE-FOREIGN


%changelog
* Mon Dec 07 2026 VEY-OSS Developers <developers@vey.oss> - 0.2.0-1
- New upstream release
