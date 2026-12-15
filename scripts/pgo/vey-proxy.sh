#!/bin/sh
set -e

COMPONENT=vey-proxy
# 0013_dynamic_user loads a Lua user source. Lua is not a default feature.
SCRIPT_DIR=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
EBPF_FEATURE=$(sh "${SCRIPT_DIR}/../package/instrumented_ebpf_feature.sh")
FEATURES="lua54,${EBPF_FEATURE}"
HELPERS="vey-mkcert vey-dcgen vey-iploc vey-statsd vey-proxy-ctl vey-proxy-ftp vey-keyless vey-keyless-ctl"
RUN_SH="${SCRIPT_DIR}/../testcases/vey-proxy/run.sh"
. "${SCRIPT_DIR}/enter.sh"
