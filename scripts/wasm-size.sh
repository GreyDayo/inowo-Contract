#!/usr/bin/env bash
set -euo pipefail

TARGET="wasm32v1-none"
WASM_PATH="target/${TARGET}/release/inowo_contract.wasm"

cargo build --target "${TARGET}" --release

if [[ ! -f "${WASM_PATH}" ]]; then
  echo "Expected WASM artifact not found at ${WASM_PATH}" >&2
  exit 1
fi

BYTES=$(wc -c < "${WASM_PATH}" | tr -d ' ')
KB=$(awk "BEGIN { printf \"%.2f\", ${BYTES} / 1024 }")

echo "WASM artifact: ${WASM_PATH}"
echo "Size: ${BYTES} bytes (${KB} KB)"
