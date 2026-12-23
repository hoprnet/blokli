#!/usr/bin/env bash
# Run the gas soak test against a fresh blokli-anvil container.
#
# Usage: run.sh <prod|raised> [driver arguments...]
#
# Environment variables:
#   BLOCK_TIME_SECS - anvil block time in whole seconds (default: 5)
#
# The result is written to results/<timestamp>-<config>-<block time>s.jsonl. Open report.html to look at it.
set -euo pipefail

cd "$(dirname "$0")"

config="${1:?usage: run.sh <prod|raised> [driver arguments...]}"
shift
if [ ! -f "config/api-${config}.toml" ]; then
	echo "unknown gas config '${config}': no config/api-${config}.toml" >&2
	exit 1
fi

BLOCK_TIME_SECS="${BLOCK_TIME_SECS:-5}"
export GAS_CONFIG="${config}"
export BLOCK_TIME_SECS
export BLOCK_TIME_MS=$((BLOCK_TIME_SECS * 1000))

mkdir -p results
output="results/$(date +%Y%m%d-%H%M%S)-${config}-${BLOCK_TIME_SECS}s.jsonl"

trap 'docker compose down -v >/dev/null 2>&1 || true' EXIT
docker compose up -d

cargo run --release --manifest-path ../../Cargo.toml -p blokli-gas-soak -- \
	--label "${config}" \
	--block-time-ms "${BLOCK_TIME_MS}" \
	--output "${output}" \
	"$@"

echo "wrote tests/gas/${output}"
