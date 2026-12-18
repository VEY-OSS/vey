#!/bin/sh

# Site TLS:
#   tenant ports: no local private key, tenant keyless, server use_keyless off
#   local ports: local private key, server use_keyless on
#   external ports: no local private key, server use_keyless on
#
# tenants.yaml and the site yaml files are separate documents so
# reload-user-group / reload-site-group re-read that file only.

TENANT_PORTS="16043 16143 16243"
LOCAL_PORTS="16343 16443 16543"
EXTERNAL_PORTS="16643 16743 16843"

KEYS_DIR="${TESTCASE_DIR}/keys"
KEYLESS_PID=

cleanup() {
	if [ -n "$KEYLESS_PID" ]
	then
		"${BIN_DIR}"/vey-keyless-ctl -G "${TEST_NAME}-keyless" -p "$KEYLESS_PID" offline || true
		wait "$KEYLESS_PID" || true
		KEYLESS_PID=
	fi
	rm -rf "${KEYS_DIR}"
	if [ -f "${TESTCASE_DIR}/tenants.yaml.orig" ]
	then
		mv "${TESTCASE_DIR}/tenants.yaml.orig" "${TESTCASE_DIR}/tenants.yaml"
	fi
	if [ -f "${TESTCASE_DIR}/site_tenant.yaml.orig" ]
	then
		mv "${TESTCASE_DIR}/site_tenant.yaml.orig" "${TESTCASE_DIR}/site_tenant.yaml"
	fi
	if [ -f "${TESTCASE_DIR}/site_local.yaml.orig" ]
	then
		mv "${TESTCASE_DIR}/site_local.yaml.orig" "${TESTCASE_DIR}/site_local.yaml"
	fi
	if [ -f "${TESTCASE_DIR}/site_external.yaml.orig" ]
	then
		mv "${TESTCASE_DIR}/site_external.yaml.orig" "${TESTCASE_DIR}/site_external.yaml"
	fi
}

trap cleanup EXIT

cp "${TESTCASE_DIR}/tenants.yaml" "${TESTCASE_DIR}/tenants.yaml.orig"
cp "${TESTCASE_DIR}/site_tenant.yaml" "${TESTCASE_DIR}/site_tenant.yaml.orig"
cp "${TESTCASE_DIR}/site_local.yaml" "${TESTCASE_DIR}/site_local.yaml.orig"
cp "${TESTCASE_DIR}/site_external.yaml" "${TESTCASE_DIR}/site_external.yaml.orig"

mkdir -p "${KEYS_DIR}"
cp "${RUN_DIR}/httpbin.local-key.pem" "${KEYS_DIR}/httpbin.local.key"

start_keyless() {
	"${BIN_DIR}"/vey-keyless -c "${TESTCASE_DIR}/keyless.yaml" -G "${TEST_NAME}-keyless" &
	KEYLESS_PID=$!
	sleep 2
}

stop_keyless() {
	"${BIN_DIR}"/vey-keyless-ctl -G "${TEST_NAME}-keyless" -p "$KEYLESS_PID" offline || true
	wait "$KEYLESS_PID" || true
	KEYLESS_PID=
}

https() {
	set +e
	curl -sf --http1.1 --max-time 15 \
		--resolve "httpbin.local:${1}:127.0.0.1" \
		--cacert "${TEST_CA_CERT_FILE}" \
		"https://httpbin.local:${1}/get" >/dev/null
	code=$?
	set -e
	return "$code"
}

expect_ok() {
	https "$1" || {
		echo "expected https://httpbin.local:${1}/get to succeed"
		exit 1
	}
}

expect_fail() {
	if https "$1"
	then
		echo "expected https://httpbin.local:${1}/get to fail"
		exit 1
	fi
}

expect_ports() {
	result=$1
	shift
	for port in "$@"
	do
		if [ "$result" = ok ]
		then
			expect_ok "$port"
		else
			expect_fail "$port"
		fi
	done
}

write_tenant_keyless() {
	cat > "${TESTCASE_DIR}/tenants.yaml" << EOF
name: tenants
static_users:
  - name: t1
    keyless: ${1}
EOF
}

write_tenant_site_with_key() {
	cat > "${TESTCASE_DIR}/site_tenant.yaml" << EOF
name: tenant
tenant_user_group: tenants
static_sites:
  - id: httpbin
    exact_match: httpbin.local
    owner: t1
    upstream: 127.0.0.1:80
    tls_inner_protocol: http
    tls_server:
      cert_pairs:
        certificate: ../httpbin.local.pem
        private-key: ../httpbin.local-key.pem
EOF
}

write_tenant_site_external() {
	cat > "${TESTCASE_DIR}/site_tenant.yaml" << EOF
name: tenant
tenant_user_group: tenants
static_sites:
  - id: httpbin
    exact_match: httpbin.local
    owner: t1
    use_tenant_keyless: true
    upstream: 127.0.0.1:80
    tls_inner_protocol: http
    tls_server:
      cert_pairs:
        certificate: ../httpbin.local.pem
        external_private_key: true
EOF
}

write_plain_site_with_key() {
	cat > "${TESTCASE_DIR}/${1}" << EOF
name: ${2}
static_sites:
  - id: httpbin
    exact_match: httpbin.local
    upstream: 127.0.0.1:80
    tls_inner_protocol: http
    tls_server:
      cert_pairs:
        certificate: ../httpbin.local.pem
        private-key: ../httpbin.local-key.pem
EOF
}

write_plain_site_external() {
	cat > "${TESTCASE_DIR}/${1}" << EOF
name: ${2}
static_sites:
  - id: httpbin
    exact_match: httpbin.local
    upstream: 127.0.0.1:80
    tls_inner_protocol: http
    tls_server:
      cert_pairs:
        certificate: ../httpbin.local.pem
        external_private_key: true
EOF
}

start_keyless

# no private key + tenant keyless; private key + server keyless; no private key + server keyless
expect_ports ok $TENANT_PORTS
expect_ports ok $LOCAL_PORTS
expect_ports ok $EXTERNAL_PORTS

# reload only the tenant user group: point its keyless client at a closed port
write_tenant_keyless "127.0.0.1:1"
vey_proxy_ctl reload-user-group tenants
expect_ports fail $TENANT_PORTS
expect_ports ok $LOCAL_PORTS
expect_ports ok $EXTERNAL_PORTS

write_tenant_keyless "127.0.0.1:2407"
vey_proxy_ctl reload-user-group tenants
expect_ports ok $TENANT_PORTS

# reload only the tenant site: install a local key and leave tenant keyless
write_tenant_site_with_key
vey_proxy_ctl reload-site-group tenant
write_tenant_keyless "127.0.0.1:1"
vey_proxy_ctl reload-user-group tenants
expect_ports ok $TENANT_PORTS
expect_ports ok $EXTERNAL_PORTS

# back to no local key: the closed tenant keyless is used again
write_tenant_site_external
vey_proxy_ctl reload-site-group tenant
expect_ports fail $TENANT_PORTS

write_tenant_keyless "127.0.0.1:2407"
vey_proxy_ctl reload-user-group tenants
expect_ports ok $TENANT_PORTS

# reload the server-keyless site onto a local private key, then stop keyless
write_plain_site_with_key site_external.yaml external
vey_proxy_ctl reload-site-group external
stop_keyless
expect_ports ok $EXTERNAL_PORTS
expect_ports ok $LOCAL_PORTS
expect_ports fail $TENANT_PORTS

start_keyless
write_plain_site_external site_external.yaml external
vey_proxy_ctl reload-site-group external
stop_keyless
expect_ports fail $EXTERNAL_PORTS
expect_ports ok $LOCAL_PORTS

start_keyless
expect_ports ok $EXTERNAL_PORTS

# reload the local-key site onto keyless with no private key
write_plain_site_external site_local.yaml local
vey_proxy_ctl reload-site-group local
stop_keyless
expect_ports fail $LOCAL_PORTS

start_keyless
expect_ports ok $LOCAL_PORTS
write_plain_site_with_key site_local.yaml local
vey_proxy_ctl reload-site-group local
stop_keyless
expect_ports ok $LOCAL_PORTS

start_keyless
expect_ports ok $TENANT_PORTS
expect_ports ok $LOCAL_PORTS
expect_ports ok $EXTERNAL_PORTS

cleanup
trap - EXIT
