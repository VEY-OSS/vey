#!/bin/sh
set -e

COMPONENT=vey-iploc
HELPERS="vey-iploc-ctl vey-iploc-get"
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
EBPF_FEATURE=$(sh "${SCRIPT_DIR}/../package/instrumented_ebpf_feature.sh")
FEATURES="jemalloc,${EBPF_FEATURE}"
RUN_SH="${SCRIPT_DIR}/../testcases/vey-iploc/run.sh"
. "${SCRIPT_DIR}/enter.sh"
