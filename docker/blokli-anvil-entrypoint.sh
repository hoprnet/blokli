#!/bin/bash
set -euo pipefail

ANVIL_HOST="${ANVIL_HOST:-127.0.0.1}"
ANVIL_PORT="${ANVIL_PORT:-8545}"
ANVIL_BLOCK_TIME="${ANVIL_BLOCK_TIME:-1}"
ANVIL_ACCOUNTS="${ANVIL_ACCOUNTS:-10}"
ANVIL_BALANCE="${ANVIL_BALANCE:-10000}"
ANVIL_RPC_URL="${ANVIL_RPC_URL:-http://127.0.0.1:${ANVIL_PORT}}"
BLOKLI_DEPLOY_CURVY="${BLOKLI_DEPLOY_CURVY:-true}"

DATA_DIR="${BLOKLI_DATA_DIRECTORY:-/data}"
CONFIG_PATH="${BLOKLI_CONFIG_PATH:-/config.toml}"

# Cleanup function for graceful shutdown
ANVIL_PID=""
cleanup() {
	if [ -n "${ANVIL_PID}" ]; then
		kill "${ANVIL_PID}" 2>/dev/null || true
		wait "${ANVIL_PID}" 2>/dev/null || true
	fi
}
trap cleanup EXIT INT TERM

mkdir -p "${DATA_DIR}"

anvil \
	--host "${ANVIL_HOST}" \
	--port "${ANVIL_PORT}" \
	--block-time "${ANVIL_BLOCK_TIME}" \
	--accounts "${ANVIL_ACCOUNTS}" \
	--balance "${ANVIL_BALANCE}" &

ANVIL_PID=$!

anvil_ready=false
for _ in $(seq 1 60); do
	if curl -sf -X POST "${ANVIL_RPC_URL}" \
		-H "content-type: application/json" \
		--data '{"jsonrpc":"2.0","method":"eth_blockNumber","params":[],"id":1}' \
		>/dev/null; then
		anvil_ready=true
		break
	fi
	sleep 0.5
done

if [ "${anvil_ready}" != "true" ]; then
	kill "${ANVIL_PID}" >/dev/null 2>&1 || true
	echo "Anvil did not become ready in time" >&2
	exit 1
fi

CONTRACTS_PATH="${DATA_DIR}/contracts-deploy.toml"
DEPLOYER_ARGS=()
if [ -n "${ANVIL_DEPLOYER_PRIVATE_KEY:-}" ]; then
	DEPLOYER_ARGS+=(--private-key "${ANVIL_DEPLOYER_PRIVATE_KEY}")
fi
if [ -n "${ANVIL_COMMON_DEPLOYER_PRIVATE_KEY:-}" ]; then
	DEPLOYER_ARGS+=(--common-private-key "${ANVIL_COMMON_DEPLOYER_PRIVATE_KEY}")
fi
if [ "${BLOKLI_DEPLOY_CURVY}" = "true" ]; then
	CURVY_JSON_PATH="${CURVY_JSON_PATH:-${DATA_DIR}/curvy_deployed_addresses.json}"
	# The default lives under DATA_DIR (already created above), but an overridden
	# CURVY_JSON_PATH may point somewhere that does not exist yet.
	mkdir -p "$(dirname "${CURVY_JSON_PATH}")"
	DEPLOYER_ARGS+=(--with-curvy --curvy-json-out "${CURVY_JSON_PATH}")
fi

# Deploy contracts with error handling
if ! blokli-contract-deployer \
	--rpc-url "${ANVIL_RPC_URL}" \
	--output "${CONTRACTS_PATH}" \
	${DEPLOYER_ARGS[@]+"${DEPLOYER_ARGS[@]}"}; then
	echo "Contract deployment failed" >&2
	exit 1
fi

cat >"${CONFIG_PATH}" <<EOF
data_directory = "${DATA_DIR}"
network = "anvil-localhost"
rpc_url = "${ANVIL_RPC_URL}"
max_rpc_requests_per_sec = 0
EOF

# Optional override of the expected block time, in whole milliseconds (for example 2500).
if [ -n "${BLOKLI_EXPECTED_BLOCK_TIME_MS:-}" ]; then
	case "${BLOKLI_EXPECTED_BLOCK_TIME_MS}" in
	*[!0-9]* | 0*)
		echo "BLOKLI_EXPECTED_BLOCK_TIME_MS must be a positive integer without leading zeros" >&2
		exit 1
		;;
	esac
	if [ "${BLOKLI_EXPECTED_BLOCK_TIME_MS}" -lt 100 ] || [ "${BLOKLI_EXPECTED_BLOCK_TIME_MS}" -gt 60000 ]; then
		echo "BLOKLI_EXPECTED_BLOCK_TIME_MS must be between 100 and 60000" >&2
		exit 1
	fi
	echo "expected_block_time_ms = ${BLOKLI_EXPECTED_BLOCK_TIME_MS}" >>"${CONFIG_PATH}"
fi

# The deployer output contains root-level settings (such as curvy_aggregator)
# followed by [contracts]. It must be inserted before any other TOML table so
# those settings remain at the document root.
cat "${CONTRACTS_PATH}" >>"${CONFIG_PATH}"
rm -f "${CONTRACTS_PATH}"

cat >>"${CONFIG_PATH}" <<EOF

[database]
type = "sqlite"
index_path = "${DATA_DIR}/bloklid-index.db"
logs_path = "${DATA_DIR}/bloklid-logs.db"
max_connections = 10

[indexer]
fast_sync = false
enable_logs_snapshot = false
enable_curvy_indexing = ${BLOKLI_DEPLOY_CURVY}

[indexer.subscription]
event_bus_capacity = 100
shutdown_signal_capacity = 10

[api]
bind_address = "0.0.0.0:8080"
enabled = true
playground_enabled = true
EOF

# Optional extra keys for the [api] section, for example the gas fee policy.
# The file holds plain `key = value` lines and is inserted before [api.health].
if [ -n "${BLOKLI_API_EXTRA_CONFIG:-}" ]; then
	if [ ! -f "${BLOKLI_API_EXTRA_CONFIG}" ]; then
		echo "BLOKLI_API_EXTRA_CONFIG file not found: ${BLOKLI_API_EXTRA_CONFIG}" >&2
		exit 1
	fi
	cat "${BLOKLI_API_EXTRA_CONFIG}" >>"${CONFIG_PATH}"
fi

cat >>"${CONFIG_PATH}" <<EOF

[api.health]
max_indexer_lag = 10
timeout = "5s"
readiness_check_interval = "5s"
EOF

exec bloklid -c "${CONFIG_PATH}"
