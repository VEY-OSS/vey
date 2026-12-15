#!/bin/sh

set -e

SCRIPTS_DIR=$(dirname "$0")
PROJECT_DIR=$(realpath "${SCRIPTS_DIR}/../..")


TEST_NAME="vey-proxy-ci"
. "${SCRIPTS_DIR}/enter.sh"

# build
EBPF_FEATURE=$(sh "${SCRIPTS_DIR}/../package/instrumented_ebpf_feature.sh")
FEATURES="jemalloc,lua54,${EBPF_FEATURE}"
cargo build --features "${FEATURES}" -p vey-proxy -p vey-proxy-ctl -p vey-proxy-ftp -p vey-mkcert -p vey-dcgen -p vey-iploc -p vey-statsd
cargo build -p vey-keyless -p vey-keyless-ctl

all_binaries=$(find target/debug/ -maxdepth 1 -type f -perm /111 | awk '{print "-object "$0}')

# run vey-proxy tests

coverage_test_objects cargo test --features "${FEATURES}" -p vey-proxy -p vey-proxy-ctl -p vey-proxy-ftp

RUN_DIR="${PROJECT_DIR}/scripts/testcases/vey-proxy"
. "${RUN_DIR}/run.sh"

# get all profraw files generated in each test
profraw_files=$(find . -type f -regex ".*/${TEST_NAME}.*\.profraw")

# get indexed profile data file
cargo profdata -- merge -o "${PROF_DATA_FILE}" ${profraw_files}

# report to console

IGNORE_FLAGS="--ignore-filename-regex=.cargo \
    --ignore-filename-regex=rustc \
    --ignore-filename-regex=target/debug/build \
    --ignore-filename-regex=vey-bench \
    --ignore-filename-regex=vey-mkcert \
    --ignore-filename-regex=vey-gateway \
    --ignore-filename-regex=vey-keyless"

echo "==== Coverage for all ===="
cargo cov -- report --use-color --instr-profile="${PROF_DATA_FILE}" ${IGNORE_FLAGS} ${all_binaries} ${all_objects}
cargo cov -- export --format=lcov --instr-profile="${PROF_DATA_FILE}" ${IGNORE_FLAGS} ${all_binaries} ${all_objects} > output.lcov
