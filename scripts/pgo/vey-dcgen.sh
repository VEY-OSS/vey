#!/bin/sh
set -e

COMPONENT=vey-dcgen
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
FEATURES=$(sh "${SCRIPT_DIR}/../package/instrumented_ebpf_feature.sh")
HELPERS="vey-mkcert vey-proxy-ctl vey-proxy-ftp vey-iploc vey-statsd"
FEATURED_HELPERS="vey-proxy"
HELPER_FEATURES="lua54"
RUN_SH="${SCRIPT_DIR}/../testcases/vey-proxy/run.sh"
. "${SCRIPT_DIR}/enter.sh"
