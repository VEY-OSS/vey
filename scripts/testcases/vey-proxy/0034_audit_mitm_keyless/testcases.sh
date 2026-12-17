#!/bin/sh

# The local store only loads files whose extension is ".key".
KEYS_DIR="${TESTCASE_DIR}/keys"
mkdir -p "${KEYS_DIR}"
cp "${RUN_DIR}/httpbin.local-key.pem" "${KEYS_DIR}/httpbin.local.key"

"${BIN_DIR}"/vey-keyless -c "${TESTCASE_DIR}/keyless.yaml" -G "${TEST_NAME}-keyless" &
KEYLESS_PID=$!

sleep 2

set +e
python3 "${TESTCASE_DIR}/mitm.py" "${TEST_CA_CERT_FILE}" httpbin.local 15443
rc=$?
set -e

"${BIN_DIR}"/vey-keyless-ctl -G "${TEST_NAME}-keyless" -p "$KEYLESS_PID" offline || true
wait "$KEYLESS_PID" || true
rm -rf "${KEYS_DIR}"

[ "$rc" -eq 0 ]
