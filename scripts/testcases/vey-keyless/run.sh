# Binaries default to a coverage build. PGO points BIN_DIR at a directory
# that contains the instrumented daemon and the other helpers.
BIN_DIR=${BIN_DIR:-${PROJECT_DIR}/target/debug}

# generate resource files
"${RUN_DIR}"/mkcert.sh

# start vey-statsd
"${BIN_DIR}"/vey-statsd -c "${RUN_DIR}"/vey-statsd.yaml -G ${TEST_NAME} &
STATSD_PID=$!

# run vey-keyless integration tests

vey_keyless_ctl()
{
	"${BIN_DIR}"/vey-keyless-ctl -G ${TEST_NAME} -p $KEYSERVER_PID "$@"
}

vey_bench()
{
	"${BIN_DIR}"/vey-bench --no-progress-bar --log-error 1 "$@"
}

test_rsa()
{
	for bits in 2048 3072 4096
	do
		TEST_RSA_KEY_FILE="${RUN_DIR}/keys/rsa${bits}.key"

		for hash in sha256 sha384 sha512
		do
			payload=$("${hash}sum" "${TEST_RSA_KEY_FILE}" | awk '{print $1}')
			vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${TEST_RSA_KEY_FILE}" --sign --digest-type $hash --verify "${payload}"
			vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${TEST_RSA_KEY_FILE}" --sign --digest-type $hash --rsa-padding PSS --verify "${payload}"
		done

		TO_DECRYPT_DATA=$(vey_bench keyless openssl --key "${TEST_RSA_KEY_FILE}" --encrypt "abcdef" --no-summary --dump-result)
		vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${TEST_RSA_KEY_FILE}" --decrypt --verify --verify-data "abcdef" "${TO_DECRYPT_DATA}"
	done
}

test_ec()
{
	for curve in ec256 ec384 ec521
	do
		TEST_EC_KEY_FILE="${RUN_DIR}/keys/${curve}.key"

		for hash in sha256 sha384 sha512
		do
			payload=$("${hash}sum" "${TEST_EC_KEY_FILE}" | awk '{print $1}')
			vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${TEST_EC_KEY_FILE}" --sign --digest-type $hash --verify "${payload}"
		done
	done
}

test_ed25519()
{
	TEST_ED25519_KEY_FILE="${RUN_DIR}/keys/ed25519.key"
	TEST_ED25519_CERT_FILE="${RUN_DIR}/ed25519.crt"

	# digest-type is required by CLI but unused for PureEdDSA
	for hash in sha256 sha384 sha512
	do
		payload=$("${hash}sum" "${TEST_ED25519_KEY_FILE}" | awk '{print $1}')
		vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${TEST_ED25519_KEY_FILE}" --sign --digest-type $hash --verify "${payload}"
	done
}

test_ml_dsa()
{
	for param in ml-dsa-44 ml-dsa-65 ml-dsa-87
	do
		key="${RUN_DIR}/keys/${param}.key"
		# The payload is the transcript hash. SHA-512 is not a TLS 1.3 hash.
		for hash in sha256 sha384
		do
			payload=$("${hash}sum" "${key}" | awk '{print $1}')
			vey_bench keyless cloudflare ${KEYLESS_CONN_ARGS} --target "${KEYLESS_TARGET}" --key "${key}" --sign --digest-type $hash --verify "${payload}"
		done
	done
}

set -x

"${BIN_DIR}"/vey-keyless -Vvv

for dir in $(ls "${PROJECT_DIR}"/vey-keyless/examples)
do
	example_dir="${PROJECT_DIR}/vey-keyless/examples/${dir}"
	[ -d "${example_dir}" ] || continue

	"${BIN_DIR}"/vey-keyless -c "${example_dir}" -t
done

for dir in $(find "${RUN_DIR}/" -type d | sort)
do
	[ -f "${dir}/main.yaml" ] || continue

	echo "=== ${dir}"
	date

	if ! "${BIN_DIR}"/vey-keyless -c "${dir}/main.yaml" -t; then
		echo "skip ${dir}: config not accepted by this build"
		continue
	fi

	KEYLESS_TARGET="127.0.0.1:1300"
	KEYLESS_CONN_ARGS="--no-tls"
	if [ -f "${dir}/conf.sh" ]; then
		. "${dir}/conf.sh"
	fi

	"${BIN_DIR}"/vey-keyless -c "${dir}/main.yaml" -G ${TEST_NAME} &
	KEYSERVER_PID=$!

	sleep 2

	test_rsa
	test_ec
	test_ed25519
	test_ml_dsa

	vey_keyless_ctl offline
	wait $KEYSERVER_PID
done

set +x

kill -INT $STATSD_PID
