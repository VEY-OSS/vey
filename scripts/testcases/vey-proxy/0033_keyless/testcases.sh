#!/bin/sh

# The local store only loads files whose extension is ".key".
KEYS_DIR="${TESTCASE_DIR}/keys"
mkdir -p "${KEYS_DIR}"
cp "${RUN_DIR}/httpbin.local-key.pem" "${KEYS_DIR}/httpbin.local.key"

"${BIN_DIR}"/vey-keyless -c "${TESTCASE_DIR}/keyless.yaml" -G "${TEST_NAME}-keyless" &
KEYLESS_PID=$!

sleep 2

set +e
rc=0
for port in 8443 9443 10443 11443 12443 13443
do
	python3 "${PROJECT_DIR}/vey-proxy/ci/python3+curl/test_httpbin.py" \
		-T "https://httpbin.local:${port}" --no-auth --ca-cert "${TEST_CA_CERT_FILE}" || rc=$?
	python3 "${PROJECT_DIR}/vey-proxy/ci/python3+requests/test_httpbin.py" \
		-T "https://httpbin.local:${port}" --no-auth --ca-cert "${TEST_CA_CERT_FILE}" || rc=$?
done
set -e

"${BIN_DIR}"/vey-keyless-ctl -G "${TEST_NAME}-keyless" -p "$KEYLESS_PID" offline || true
wait "$KEYLESS_PID" || true
rm -rf "${KEYS_DIR}"

[ "$rc" -eq 0 ]
