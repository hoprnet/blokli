#!/usr/bin/env bash
# Smoke test script for blokli
# Tests that bloklid can start and become healthy with PostgreSQL and RPC
#
# Usage:
#   ./run-smoke-test.sh                           # Test with local Anvil (fast, no external deps)
#   SMOKE_CONFIG=config-smoke-gnosis.toml ./run-smoke-test.sh  # Test with Gnosis Chain RPC (allows high lag)
#   SMOKE_CONFIG=config-smoke-piz-palu-prod.toml ./run-smoke-test.sh  # Test piz-palu-prod on Gnosis Chain with safe_or_depth FCR
#   SMOKE_CONFIG=config-smoke-gnosis-full-sync.toml ./run-smoke-test.sh  # Test with Gnosis Chain RPC (requires full sync within 10 blocks)
#   SMOKE_CONFIG=config-smoke-piz-palu-prod-light-client.toml ./run-smoke-test.sh  # Full sync of piz-palu-prod through a Nethermind light client (hours)
#   SOURCE_IMAGE=myimage:tag ./run-smoke-test.sh  # Pull image, push to local registry
#
# The light-client test has two phases. The light client keeps at most 262,144
# blocks of verified log history, which cannot cover piz-palu-prod's 1.2M-block
# history from block 48,530,952. Phase 1 therefore syncs the history through a
# normal Gnosis RPC. Phase 2 recreates bloklid against the light client and
# soaks the live tail, where the 533 known Safes exercise filter splitting.
#
# Environment variables:
#   SMOKE_CONFIG     - Config file to use (default: config-smoke.toml)
#                      - config-smoke.toml: Local Anvil testing (fast, 30s timeout)
#                      - config-smoke-gnosis.toml: Real Gnosis Chain RPC testing (allows high lag, 30s timeout)
#                      - config-smoke-piz-palu-prod.toml: Piz Palu prod on Gnosis Chain with safe_or_depth FCR (allows high lag, 30s timeout)
#                      - config-smoke-gnosis-full-sync.toml: Real Gnosis Chain RPC testing (requires full sync within 10 blocks, 600s timeout)
#                      - config-smoke-piz-palu-prod-light-client.toml: Piz Palu prod full sync through a Nethermind light client (requires full sync within 2 blocks, 6h timeout)
#   SOURCE_IMAGE     - Image to pull from remote registry (optional, builds from nix if not set)
#   REGISTRY_HOST    - Local registry hostname (default: localhost)
#   REGISTRY_PORT    - Local registry port (default: 5000)
#   LIGHT_CLIENT_SYNC_TIMEOUT - Timeout for the light-client phase in seconds (default: 21600 = 6h)
#   LIGHT_CLIENT_SYNC_POLL_INTERVAL - Poll interval for the light-client phase in seconds (default: 30)
#   LIGHT_CLIENT_BOOTSTRAP_RPC_URL - Normal RPC used for the historical bootstrap (default: https://rpc.gnosischain.com)
#   LIGHT_CLIENT_BOOTSTRAP_RPC_WS_URL - WebSocket URL for the bootstrap RPC (default: wss://rpc.gnosischain.com/wss)
#   LIGHT_CLIENT_BOOTSTRAP_TIMEOUT - Timeout for the historical bootstrap in seconds (default: 14400 = 4h)
#   LIGHT_CLIENT_SOAK_SECONDS - How long to soak the live light-client phase in seconds (default: 3600 = 1h; 0 disables the soak, but phase 2 must still index past phase 1)
#   KEEP_RUNNING     - If set to "1" or "true", keeps services running after tests
#
# Exit codes:
#   0 - All tests passed
#   1 - Tests failed

set -euo pipefail

# Configuration
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
COMPOSE_FILE="${SCRIPT_DIR}/docker-compose.yml"
COMPOSE_LIGHT_CLIENT_FILE="${SCRIPT_DIR}/docker-compose.light-client.yml"
COMPOSE_ARGS=(-f "${COMPOSE_FILE}")

# Registry configuration with defaults
REGISTRY_HOST="${REGISTRY_HOST:-localhost}"
REGISTRY_PORT="${REGISTRY_PORT:-5000}"
LOCAL_REGISTRY="${REGISTRY_HOST}:${REGISTRY_PORT}"
LOCAL_IMAGE="${LOCAL_REGISTRY}/bloklid:smoke-test"

# Bloklid API configuration
BLOKLID_URL="http://localhost:8080"
TIMEOUT_SECONDS="${TIMEOUT_SECONDS:-30}"
POLL_INTERVAL=5

# Retry configuration
HEALTHZ_MAX_RETRIES=5
HEALTHZ_RETRY_INTERVAL=1
READYZ_MAX_RETRIES=5
READYZ_RETRY_INTERVAL=1
REGISTRY_TIMEOUT=30
REGISTRY_POLL_INTERVAL=1
CHAIN_SYNC_TIMEOUT=30      # Default timeout, overridden for full sync test
CHAIN_SYNC_POLL_INTERVAL=2 # Default poll interval, overridden for full sync test
MAX_INDEXER_LAG=2

# Long-running light-client test. Override these to shorten or lengthen the run
# without changing the script.
LIGHT_CLIENT_SYNC_TIMEOUT="${LIGHT_CLIENT_SYNC_TIMEOUT:-21600}" # 6 hours
LIGHT_CLIENT_SYNC_POLL_INTERVAL="${LIGHT_CLIENT_SYNC_POLL_INTERVAL:-30}"
LIGHT_CLIENT_BOOTSTRAP_RPC_URL="${LIGHT_CLIENT_BOOTSTRAP_RPC_URL:-https://rpc.gnosischain.com}"
LIGHT_CLIENT_BOOTSTRAP_RPC_WS_URL="${LIGHT_CLIENT_BOOTSTRAP_RPC_WS_URL:-wss://rpc.gnosischain.com/wss}"
LIGHT_CLIENT_BOOTSTRAP_TIMEOUT="${LIGHT_CLIENT_BOOTSTRAP_TIMEOUT:-14400}" # 4 hours
LIGHT_CLIENT_SOAK_SECONDS="${LIGHT_CLIENT_SOAK_SECONDS:-3600}"            # 1 hour

# Set per config in main().
REQUIRE_FULL_SYNC=false
SKIP_CHECKPOINT_RESUME=false
LIGHT_CLIENT_TWO_PHASE=false

# Logging functions
log_info() {
	echo "[INFO] $1"
}

log_warn() {
	echo "[WARN] $1"
}

log_error() {
	echo "[ERROR] $1"
}

should_keep_running() {
	[ "${KEEP_RUNNING:-}" = "1" ] || [ "${KEEP_RUNNING:-}" = "true" ]
}

# Run docker compose with the files selected for this smoke test. The
# light-client overlay is appended only in that mode.
compose() {
	docker compose "${COMPOSE_ARGS[@]}" "$@"
}

# JSON parsing helper - Extract a single field from JSON response
# Usage: extract_json_field "$response" '.path.to.field' 'default_value'
extract_json_field() {
	local response="$1"
	local jq_path="$2"
	local default="${3:-}"

	if [ -z "$response" ]; then
		echo "$default"
		return
	fi

	local result
	result=$(echo "$response" | jq -r "$jq_path" 2>/dev/null || echo "$default")

	if [ "$result" = "null" ] || [ -z "$result" ]; then
		echo "$default"
	else
		echo "$result"
	fi
}

# Unified retry function with timeout and interval
# Usage: retry_with_timeout <timeout_seconds> <interval_seconds> <description> <validation_command>
# Returns: 0 on success, 1 on timeout/failure
# The validation_command should return 0 on success, non-zero on failure.
# A return code of 2 is fatal and stops the retry loop immediately.
retry_with_timeout() {
	local timeout="$1"
	local interval="$2"
	local description="$3"
	local validation_cmd="$4"

	local elapsed=0
	local attempt=1

	log_info "${description} (timeout: ${timeout}s, interval: ${interval}s)"

	while [ $elapsed -lt "$timeout" ]; do
		log_info "  Attempt ${attempt} (elapsed: ${elapsed}s)"

		if eval "$validation_cmd"; then
			log_info "  ${description} succeeded after ${elapsed}s (${attempt} attempts)"
			return 0
		else
			local status=$?
			if [ "$status" -eq 2 ]; then
				log_error "${description} aborted after ${elapsed}s (${attempt} attempts)"
				return 1
			fi
		fi

		sleep "$interval"
		elapsed=$((elapsed + interval))
		attempt=$((attempt + 1))
	done

	log_error "${description} failed after ${timeout}s (${attempt} attempts)"
	return 1
}

# Retry function with max attempts (count-based instead of time-based)
# Usage: retry_with_attempts <max_retries> <interval_seconds> <description> <validation_command>
# Returns: 0 on success, 1 on max retries exceeded
retry_with_attempts() {
	local max_retries="$1"
	local interval="$2"
	local description="$3"
	local validation_cmd="$4"

	local retry=0

	log_info "${description} (max retries: ${max_retries}, interval: ${interval}s)"

	while [ $retry -lt "$max_retries" ]; do
		log_info "  Attempt $((retry + 1))/${max_retries}"

		if eval "$validation_cmd"; then
			log_info "  ${description} succeeded after $((retry + 1)) attempts"
			return 0
		fi

		retry=$((retry + 1))
		if [ $retry -lt "$max_retries" ]; then
			sleep "$interval"
		fi
	done

	log_error "${description} failed after ${max_retries} attempts"
	return 1
}

# Detect system architecture for nix build
detect_arch() {
	local os
	os=$(uname -s)

	# On macOS (Darwin), always use x86_64 for now
	if [ "$os" = "Darwin" ]; then
		echo "x86_64"
		return
	fi

	local arch
	arch=$(uname -m)
	case "$arch" in
	x86_64)
		echo "x86_64"
		;;
	aarch64 | arm64)
		echo "aarch64"
		;;
	*)
		log_error "Unsupported architecture: ${arch}"
		exit 1
		;;
	esac
}

# Collect blokli container logs for inspection
collect_blokli_logs() {
	local config_name
	config_name=$(basename "${SMOKE_CONFIG:-config-smoke.toml}" .toml)
	local timestamp
	timestamp=$(date +%Y%m%d_%H%M%S)
	local log_file="${SCRIPT_DIR}/blokli-smoke-${config_name}-${timestamp}.log"

	# Collect logs from the blokli container
	if docker logs blokli-smoke-bloklid >"${log_file}" 2>&1; then
		log_info "Blokli logs saved to: ${log_file}"
	else
		log_warn "Failed to collect blokli logs"
	fi
}

# Cleanup function
cleanup() {
	if should_keep_running; then
		log_info "KEEP_RUNNING enabled, leaving Docker Compose stack running"
		return
	fi

	log_info "Collecting blokli container logs..."
	collect_blokli_logs

	log_info "Cleaning up Docker Compose stack..."
	compose down -v --remove-orphans 2>/dev/null || true
}

# Register cleanup on exit
trap cleanup EXIT

# Check prerequisites
check_prerequisites() {
	log_info "Checking prerequisites..."

	if ! command -v docker &>/dev/null; then
		log_error "Docker is not installed"
		exit 1
	fi

	if ! command -v curl &>/dev/null; then
		log_error "curl is not installed"
		exit 1
	fi

	if ! command -v jq &>/dev/null; then
		log_error "jq is not installed"
		exit 1
	fi
}

# Check if registry is healthy
check_registry_health() {
	local status
	status=$(docker inspect --format='{{.State.Health.Status}}' blokli-smoke-registry 2>/dev/null || echo "starting")
	log_info "    Registry status: ${status}"
	[ "$status" = "healthy" ]
}

# Start the local registry
start_registry() {
	log_info "Starting local Docker registry on port ${REGISTRY_PORT}..."

	# Export for docker-compose
	export REGISTRY_PORT

	# Start only the registry service
	compose up -d registry

	# Wait for registry to be healthy (via Docker healthcheck)
	if ! retry_with_timeout "$REGISTRY_TIMEOUT" "$REGISTRY_POLL_INTERVAL" "Waiting for local registry to be ready" "check_registry_health"; then
		log_error "Dumping registry logs:"
		docker logs blokli-smoke-registry
		exit 1
	fi
}

# Build or pull the source image and push to local registry
prepare_image() {
	local source_image

	if [ -n "${SOURCE_IMAGE:-}" ]; then
		# CI mode: pull from remote registry
		log_info "Pulling image from remote registry: ${SOURCE_IMAGE}"
		docker pull "${SOURCE_IMAGE}"
		source_image="${SOURCE_IMAGE}"
	else
		# Local dev mode: build from nix
		log_info "Building Docker image from nix..."

		# Check if nix is available
		if ! command -v nix &>/dev/null; then
			log_error "nix is not installed. Either install nix or set SOURCE_IMAGE environment variable."
			exit 1
		fi

		# Detect architecture
		local arch
		arch=$(detect_arch)
		log_info "Detected architecture: ${arch}"

		# Build the Docker image for the correct architecture
		(cd "${PROJECT_ROOT}" && nix build ".#docker-bloklid-${arch}-linux")

		# Load the image
		docker load <"${PROJECT_ROOT}/result"
		source_image="bloklid:latest"

		log_info "Built and loaded image: ${source_image}"
	fi

	# Tag and push to local registry
	log_info "Pushing image to local registry: ${LOCAL_IMAGE}"
	docker tag "${source_image}" "${LOCAL_IMAGE}"
	docker push "${LOCAL_IMAGE}"

	log_info "Image ready in local registry"
}

# Start the Docker Compose stack (excluding registry which is already running)
start_stack() {
	log_info "Starting Docker Compose stack..."

	# Export environment variables for docker-compose
	export REGISTRY_PORT
	export BLOKLID_IMAGE="${LOCAL_IMAGE}"
	export SMOKE_CONFIG="${SMOKE_CONFIG:-config-smoke.toml}"

	compose up -d

	log_info "Waiting for services to start..."
}

# Check if bloklid is ready (not just alive)
check_bloklid_health() {
	# A stopped or dead container will never become ready again. Return 2 so
	# the retry loop fails immediately instead of waiting for the full timeout.
	local container_state
	container_state=$(docker inspect --format='{{.State.Status}}' blokli-smoke-bloklid 2>/dev/null || echo "unknown")
	local container_status
	container_status=$(docker inspect --format='{{.State.Health.Status}}' blokli-smoke-bloklid 2>/dev/null || echo "unknown")
	log_info "    Container state: ${container_state}, health: ${container_status}"
	if [ "$container_state" = "exited" ] || [ "$container_state" = "dead" ]; then
		log_error "bloklid container is ${container_state}; last log lines:"
		docker logs --tail 40 blokli-smoke-bloklid 2>&1 | while IFS= read -r line; do
			log_error "  ${line}"
		done
		return 2
	fi

	local readyz_response
	if ! readyz_response=$(curl -s --max-time 10 "${BLOKLID_URL}/readyz" 2>&1); then
		log_warn "    readyz request failed: ${readyz_response}"
		return 1
	fi

	# Extract and validate status from readyz response
	local status
	status=$(extract_json_field "$readyz_response" '.status' '')
	log_info "    Readiness status: ${status}"

	local indexed lag
	indexed=$(extract_json_field "$readyz_response" '.checks.indexer.last_indexed_block' 'null')
	lag=$(extract_json_field "$readyz_response" '.checks.indexer.lag' 'null')
	log_info "    last_indexed_block: ${indexed}, lag: ${lag}"

	[ "$status" = "ready" ]
}

# Read the indexer's last indexed block from /readyz. The body is retained on
# HTTP 503 so callers can see progress while the indexer is not ready.
read_readyz_indexed_block() {
	local response indexed
	if ! response=$(curl -s --max-time 10 "${BLOKLID_URL}/readyz" 2>&1); then
		log_error "readyz request failed: ${response}"
		return 1
	fi

	indexed=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '')
	case "$indexed" in
	'' | *[!0-9]*)
		log_error "readyz returned no numeric last_indexed_block: ${response}"
		return 1
		;;
	esac

	printf '%s' "$indexed"
}

# Fetch the light client /status body from the registry container, which
# always runs on the same compose network and ships wget.
# shellcheck disable=SC2329
fetch_light_client_status() {
	docker exec blokli-smoke-registry wget -qO- -T 10 http://light-client:8545/status 2>/dev/null
}

# Check that the light client is running with a fresh authenticated head.
# Called through retry_with_timeout, so shellcheck cannot see the call.
# shellcheck disable=SC2329
check_light_client_ready() {
	local status
	if ! status=$(fetch_light_client_status); then
		log_info "    light client /status is not reachable yet"
		return 1
	fi

	local stage rpc_initialized latest_fresh
	stage=$(extract_json_field "$status" '.startupStage' '')
	rpc_initialized=$(extract_json_field "$status" '.rpcInitialized' 'false')
	latest_fresh=$(extract_json_field "$status" '.latest.fresh' 'false')
	log_info "    light client: stage=${stage}, rpcInitialized=${rpc_initialized}, latest.fresh=${latest_fresh}"

	if [ "$stage" = "failed" ]; then
		log_error "light client startup failed: ${status}"
		return 2
	fi

	[ "$stage" = "running" ] && [ "$rpc_initialized" = "true" ] && [ "$latest_fresh" = "true" ]
}

# Wait for phase 2 to be ready and to index past the phase 1 block. Called
# through retry_with_timeout, so shellcheck cannot see the call.
# shellcheck disable=SC2329
check_phase2_progress() {
	local phase1_block="$1"
	local container_state
	container_state=$(docker inspect --format='{{.State.Status}}' blokli-smoke-bloklid 2>/dev/null || echo "unknown")
	if [ "$container_state" = "exited" ] || [ "$container_state" = "dead" ]; then
		log_error "bloklid container is ${container_state} while waiting for phase 2 progress"
		docker logs --tail 40 blokli-smoke-bloklid 2>&1 || true
		return 2
	fi

	local response status indexed
	if ! response=$(curl -s --max-time 10 "${BLOKLID_URL}/readyz" 2>&1); then
		log_warn "    readyz request failed: ${response}"
		return 1
	fi
	status=$(extract_json_field "$response" '.status' '')
	indexed=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '')
	log_info "    Phase 2 readiness: status=${status}, last_indexed_block=${indexed}, phase1_block=${phase1_block}"
	case "$indexed" in
	'' | *[!0-9]*)
		return 1
		;;
	esac
	[ "$status" = "ready" ] && [ "$indexed" -gt "$phase1_block" ]
}

# Wait for bloklid to become healthy
wait_for_healthy() {
	if ! retry_with_timeout "$CHAIN_SYNC_TIMEOUT" "$CHAIN_SYNC_POLL_INTERVAL" "Waiting for bloklid to become healthy" "check_bloklid_health"; then
		log_error "Dumping bloklid logs:"
		compose logs bloklid
		return 1
	fi

	return 0
}

# Global variable to store healthz response
HEALTHZ_RESPONSE=""

# Check healthz endpoint
check_healthz() {
	HEALTHZ_RESPONSE=$(curl -sf "${BLOKLID_URL}/healthz" 2>/dev/null || echo "")
	local status
	status=$(extract_json_field "$HEALTHZ_RESPONSE" '.status' '')

	log_info "    Status: ${status}"
	[ "$status" = "healthy" ]
}

# Test healthz endpoint
test_healthz() {
	log_info "Testing /healthz endpoint..."

	if ! retry_with_attempts "$HEALTHZ_MAX_RETRIES" "$HEALTHZ_RETRY_INTERVAL" "Checking /healthz endpoint" "check_healthz"; then
		log_error "healthz returned unexpected status"
		log_error "Response: ${HEALTHZ_RESPONSE}"
		return 1
	fi

	local version
	version=$(extract_json_field "$HEALTHZ_RESPONSE" '.version' 'unknown')
	log_info "healthz: status=healthy, version=${version}"

	return 0
}

# Global variables to store readyz response
READYZ_RESPONSE=""
READYZ_HTTP_CODE=""

# Check readyz endpoint
check_readyz() {
	local full_response
	full_response=$(curl -sf -w "\n%{http_code}" "${BLOKLID_URL}/readyz" 2>/dev/null || echo "")

	if [ -n "$full_response" ]; then
		READYZ_HTTP_CODE=$(echo "$full_response" | tail -n1)
		READYZ_RESPONSE=$(echo "$full_response" | sed '$d')
		local status
		status=$(extract_json_field "$READYZ_RESPONSE" '.status' '')

		log_info "    Status: ${status}, HTTP code: ${READYZ_HTTP_CODE}"
		[ -n "$status" ] && [ "$status" != "null" ]
	else
		return 1
	fi
}

# Test readyz endpoint
test_readyz() {
	log_info "Testing /readyz endpoint..."

	if ! retry_with_attempts "$READYZ_MAX_RETRIES" "$READYZ_RETRY_INTERVAL" "Checking /readyz endpoint" "check_readyz"; then
		log_error "readyz returned no valid response"
		log_error "Response: ${READYZ_RESPONSE}"
		return 1
	fi

	# Extract check statuses using helper function
	local status db_status rpc_status indexer_status
	status=$(extract_json_field "$READYZ_RESPONSE" '.status' 'unknown')
	db_status=$(extract_json_field "$READYZ_RESPONSE" '.checks.database.status' 'unknown')
	rpc_status=$(extract_json_field "$READYZ_RESPONSE" '.checks.rpc.status' 'unknown')
	indexer_status=$(extract_json_field "$READYZ_RESPONSE" '.checks.indexer.status' 'unknown')

	log_info "readyz: status=${status}, http_code=${READYZ_HTTP_CODE}"
	log_info "  database: ${db_status}"
	log_info "  rpc: ${rpc_status}"
	log_info "  indexer: ${indexer_status}"

	# Show additional details
	local rpc_block indexer_block indexer_lag
	rpc_block=$(extract_json_field "$READYZ_RESPONSE" '.checks.rpc.block_number' 'null')
	indexer_block=$(extract_json_field "$READYZ_RESPONSE" '.checks.indexer.last_indexed_block' 'null')
	indexer_lag=$(extract_json_field "$READYZ_RESPONSE" '.checks.indexer.lag' 'null')

	log_info "  rpc_block_number: ${rpc_block}"
	log_info "  last_indexed_block: ${indexer_block}, lag: ${indexer_lag}"

	# Check for errors
	local db_error rpc_error indexer_error
	db_error=$(extract_json_field "$READYZ_RESPONSE" '.checks.database.error' '')
	rpc_error=$(extract_json_field "$READYZ_RESPONSE" '.checks.rpc.error' '')
	indexer_error=$(extract_json_field "$READYZ_RESPONSE" '.checks.indexer.error' '')

	if [ -n "$db_error" ]; then
		log_error "Database error: ${db_error}"
	fi
	if [ -n "$rpc_error" ]; then
		log_error "RPC error: ${rpc_error}"
	fi
	if [ -n "$indexer_error" ]; then
		log_warn "Indexer error: ${indexer_error}"
	fi

	# Validate results
	if [ "$db_status" != "healthy" ]; then
		log_error "Database check failed"
		return 1
	fi

	if [ "$rpc_status" != "healthy" ]; then
		log_error "RPC check failed"
		return 1
	fi

	# Full-sync configs require the indexer to be healthy (within the configured lag).
	# Other tests may not be fully synced yet.
	if [ "$REQUIRE_FULL_SYNC" = true ] && [ "$indexer_status" != "healthy" ]; then
		log_error "Indexer check failed for full sync test - must be within ${MAX_INDEXER_LAG} blocks of chain head"
		return 1
	elif [ "$indexer_status" != "healthy" ]; then
		log_warn "Indexer is not fully healthy (this may be expected for fresh start)"
	fi

	return 0
}

# Test GraphQL endpoint
test_graphql() {
	log_info "Testing GraphQL endpoint..."

	local response
	response=$(curl -sf "${BLOKLID_URL}/graphql" \
		-H "Content-Type: application/json" \
		-d '{"query": "{ chainInfo { ... on ChainInfo { network chainId } } }"}')

	local network chain_id
	network=$(extract_json_field "$response" '.data.chainInfo.network' '')
	chain_id=$(extract_json_field "$response" '.data.chainInfo.chainId' '')

	if [ -z "$network" ] || [ -z "$chain_id" ]; then
		log_error "GraphQL query failed"
		log_error "Response: ${response}"
		return 1
	fi

	log_info "GraphQL: network=${network}, chainId=${chain_id}"
	return 0
}

# Check if initial indexing has reached at least 20 blocks
check_initial_indexing() {
	local response
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	local indexed_block
	indexed_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')

	log_info "    Indexed blocks: ${indexed_block}"
	[ "$indexed_block" -ge 20 ]
}

# Check if container has fully stopped
check_container_stopped() {
	local container_status
	container_status=$(docker inspect blokli-smoke-bloklid --format='{{.State.Status}}' 2>/dev/null || echo "unknown")
	log_info "    Container status: ${container_status}"
	[ "$container_status" = "exited" ]
}

# Check if indexer is making forward progress after restart
# Uses global variable: block_after_restart
check_forward_progress() {
	local response
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	local current_block
	current_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')

	log_info "    Current: ${current_block}, Target: > ${block_after_restart}"
	[ "$current_block" -gt "$block_after_restart" ]
}

# Test that bloklid correctly resumes from checkpoint after restart
test_checkpoint_resume() {
	log_info "Testing checkpoint resume after restart..."

	# Phase 1: Wait for initial indexing
	if ! retry_with_timeout 60 1 "Waiting for initial indexing (at least 20 blocks)" "check_initial_indexing"; then
		local response initial_block
		response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
		initial_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')
		log_error "Initial indexing failed to reach 20 blocks within 60 seconds"
		log_error "Only ${initial_block} blocks indexed"
		return 1
	fi

	local response initial_block
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	initial_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')
	log_info "Initial indexing complete: ${initial_block} blocks indexed"

	# Phase 2: Capture pre-restart state
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	local block_before_restart rpc_before_restart
	block_before_restart=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')
	rpc_before_restart=$(extract_json_field "$response" '.checks.rpc.block_number' '0')

	log_info "Preparing restart: last_indexed=${block_before_restart}, rpc_block=${rpc_before_restart}"

	# Phase 3: Graceful shutdown
	log_info "Stopping bloklid container..."
	if ! compose stop bloklid; then
		log_error "Failed to stop bloklid container"
		return 1
	fi

	# Wait for container to fully stop
	docker wait blokli-smoke-bloklid 2>/dev/null || true
	if ! retry_with_timeout 10 1 "Waiting for container to fully stop" "check_container_stopped"; then
		local container_status
		container_status=$(docker inspect blokli-smoke-bloklid --format='{{.State.Status}}' 2>/dev/null || echo "unknown")
		log_error "Container failed to stop cleanly within 10 seconds"
		log_error "Container status: ${container_status} (expected: exited)"
		return 1
	fi

	# Phase 4: Restart bloklid
	log_info "Restarting bloklid container..."
	if ! compose start bloklid; then
		log_error "Failed to start bloklid container"
		return 1
	fi

	# Wait for bloklid to become healthy after restart
	if ! retry_with_timeout "$CHAIN_SYNC_TIMEOUT" "$CHAIN_SYNC_POLL_INTERVAL" \
		"Waiting for bloklid to become healthy after restart" "check_bloklid_health"; then
		log_error "bloklid failed to become healthy after restart"
		return 1
	fi

	# Verify indexer resumed from checkpoint by checking logs
	log_info "Verifying indexer start block from container logs..."
	local indexer_logs
	indexer_logs=$(docker logs blokli-smoke-bloklid 2>&1 | grep -i "resuming\|starting.*block" | tail -5 || echo "")

	if [ -n "$indexer_logs" ]; then
		log_info "Recent indexer log entries:"
		echo "$indexer_logs" | while IFS= read -r line; do
			log_info "  $line"
		done
	fi

	# Check if logs indicate starting from block 1 (which would be bad)
	if echo "$indexer_logs" | grep -qi "start.*block.*1\b"; then
		log_error "WARNING: Logs may indicate indexer started from block 1"
		log_error "This could mean checkpoint was not preserved correctly"
	fi

	# Phase 5: Verify checkpoint resume
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	block_after_restart=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')

	log_info "Checkpoint verification: before=${block_before_restart}, after=${block_after_restart}"

	# Critical check: Verify no checkpoint regression
	if [ "$block_after_restart" -lt "$block_before_restart" ]; then
		log_error "CHECKPOINT REGRESSION DETECTED!"
		log_error "  Before restart: block ${block_before_restart}"
		log_error "  After restart:  block ${block_after_restart}"
		log_error "This indicates bloklid re-indexed from scratch instead of resuming from checkpoint"
		log_error "The checksum persistence fix may not be working correctly"
		return 1
	fi

	log_info "Checkpoint preserved: ${block_before_restart} -> ${block_after_restart}"

	# Phase 6: Verify forward progress
	if ! retry_with_timeout 30 1 "Verifying forward progress after restart" "check_forward_progress"; then
		response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
		local final_block
		final_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')
		log_error "No forward progress detected within 30 seconds"
		log_error "  After restart: block ${block_after_restart}"
		log_error "  After 30s:     block ${final_block}"
		log_error "Indexer appears to be stuck"
		return 1
	fi

	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")
	local final_block
	final_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')

	log_info "Forward progress confirmed: ${block_after_restart} -> ${final_block}"
	log_info "Checkpoint resume test PASSED"
	return 0
}

# Check if blocks have been mined
check_blocks_mined() {
	local response
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")

	local rpc_block
	rpc_block=$(extract_json_field "$response" '.checks.rpc.block_number' '0')

	log_info "    RPC block number: ${rpc_block}"
	[ "$rpc_block" -gt 0 ]
}

# Check if indexer has synced
check_indexer_synced() {
	local response
	response=$(curl -sf "${BLOKLID_URL}/readyz" || echo "{}")

	local indexed_block rpc_block lag
	indexed_block=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' '0')
	rpc_block=$(extract_json_field "$response" '.checks.rpc.block_number' '0')
	lag=$(extract_json_field "$response" '.checks.indexer.lag' '999')

	log_info "    Indexed: ${indexed_block}, RPC: ${rpc_block}, Lag: ${lag}"

	if [ "$indexed_block" -gt 0 ]; then
		# Verify indexer is reasonably close to chain head
		if [ "$lag" -gt "$MAX_INDEXER_LAG" ]; then
			log_warn "Indexer lag is high: ${lag} blocks (threshold: ${MAX_INDEXER_LAG})"
		fi
		return 0
	fi

	return 1
}

# Test that indexer follows the chain
test_indexer_follows_chain() {
	log_info "Testing indexer chain following..."

	# Step 1: Wait for blocks to be mined
	if ! retry_with_timeout "$CHAIN_SYNC_TIMEOUT" "$CHAIN_SYNC_POLL_INTERVAL" "Waiting for blocks to be mined" "check_blocks_mined"; then
		log_error "No blocks mined"
		return 1
	fi

	# Step 2: Wait for indexer to catch up
	if ! retry_with_timeout "$CHAIN_SYNC_TIMEOUT" "$CHAIN_SYNC_POLL_INTERVAL" "Waiting for indexer to catch up" "check_indexer_synced"; then
		log_error "Indexer did not index any blocks"
		return 1
	fi

	log_info "Indexer successfully following chain"
	return 0
}

# Keep the indexer on the light client for a while and verify it stays ready
# and advances. This catches the tip race (-32602 just past the verified head)
# and filter splitting failures, which appear only after the indexer has to
# follow live blocks with all known Safes.
test_light_client_soak() {
	local duration="${LIGHT_CLIENT_SOAK_SECONDS}"
	local interval="${LIGHT_CLIENT_SYNC_POLL_INTERVAL}"

	if [ "$duration" -le 0 ]; then
		log_info "Light-client soak disabled"
		return 0
	fi

	local soak_start_block
	soak_start_block=$(read_readyz_indexed_block) || {
		log_error "Could not read the indexed block before the light-client soak"
		return 1
	}

	log_info "Soaking the light-client phase for ${duration}s (interval: ${interval}s)..."
	log_info "  Soak start block: ${soak_start_block}"
	local elapsed=0
	local consecutive_failures=0
	local initial_restarts
	initial_restarts=$(docker inspect --format='{{.RestartCount}}' blokli-smoke-bloklid 2>/dev/null || echo 0)

	while [ "$elapsed" -lt "$duration" ]; do
		local container_state
		container_state=$(docker inspect --format='{{.State.Status}}' blokli-smoke-bloklid 2>/dev/null || echo "unknown")
		if [ "$container_state" = "exited" ] || [ "$container_state" = "dead" ]; then
			log_error "bloklid container is ${container_state} during the light-client soak"
			docker logs --tail 80 blokli-smoke-bloklid 2>&1 || true
			return 1
		fi

		local response status indexed lag
		if ! response=$(curl -s --max-time 10 "${BLOKLID_URL}/readyz" 2>&1); then
			log_warn "  readyz request failed: ${response}"
			response="{}"
		fi
		status=$(extract_json_field "$response" '.status' 'unreachable')
		indexed=$(extract_json_field "$response" '.checks.indexer.last_indexed_block' 'null')
		lag=$(extract_json_field "$response" '.checks.indexer.lag' 'null')
		log_info "  Soak ${elapsed}s/${duration}s: status=${status}, last_indexed_block=${indexed}, lag=${lag}"

		if [ "$status" != "ready" ]; then
			consecutive_failures=$((consecutive_failures + 1))
			log_warn "  Indexer not ready (${consecutive_failures}/3 consecutive samples)"
			if [ "$consecutive_failures" -ge 3 ]; then
				log_error "bloklid stayed unready for 3 consecutive soak samples"
				docker logs --tail 80 blokli-smoke-bloklid 2>&1 || true
				return 1
			fi
		else
			consecutive_failures=0
		fi

		local restarts
		restarts=$(docker inspect --format='{{.RestartCount}}' blokli-smoke-bloklid 2>/dev/null || echo 0)
		if [ "$restarts" -gt "$initial_restarts" ]; then
			log_error "bloklid restarted during the light-client soak (${initial_restarts} -> ${restarts})"
			docker logs --tail 80 blokli-smoke-bloklid 2>&1 || true
			return 1
		fi

		sleep "$interval"
		elapsed=$((elapsed + interval))
	done

	if [ "$consecutive_failures" -gt 0 ]; then
		log_error "Light-client soak ended with ${consecutive_failures} consecutive unready sample(s)"
		return 1
	fi

	local soak_end_block
	soak_end_block=$(read_readyz_indexed_block) || {
		log_error "Could not read the indexed block after the light-client soak"
		return 1
	}
	if [ "$soak_end_block" -le "$soak_start_block" ]; then
		log_error "last_indexed_block did not advance during the soak (${soak_start_block} -> ${soak_end_block})"
		return 1
	fi

	log_info "Light-client soak passed: ${duration}s, last_indexed_block ${soak_start_block} -> ${soak_end_block}"
	return 0
}

# Main test execution
main() {
	local config_desc
	case "${SMOKE_CONFIG:-config-smoke.toml}" in
	"config-smoke.toml")
		config_desc="Local Anvil testnet (fast, no external dependencies)"
		;;
	"config-smoke-gnosis.toml")
		config_desc="Gnosis Chain RPC (allows high lag for connectivity testing)"
		;;
	"config-smoke-piz-palu-prod.toml")
		config_desc="Piz Palu prod on Gnosis Chain with safe_or_depth FCR (allows high lag for connectivity testing)"
		;;
	"config-smoke-gnosis-full-sync.toml")
		config_desc="Gnosis Chain RPC (requires full sync within 10 blocks)"
		# Use longer timeouts for full sync test
		CHAIN_SYNC_TIMEOUT=600 # 10min
		CHAIN_SYNC_POLL_INTERVAL=5
		REQUIRE_FULL_SYNC=true
		;;
	"config-smoke-piz-palu-prod-light-client.toml")
		config_desc="Piz Palu prod full sync: normal RPC bootstrap, then live light client"
		# The overlay adds the light client and makes bloklid depend on its health.
		COMPOSE_ARGS+=(-f "${COMPOSE_LIGHT_CLIENT_FILE}")
		CHAIN_SYNC_TIMEOUT="$LIGHT_CLIENT_BOOTSTRAP_TIMEOUT"
		CHAIN_SYNC_POLL_INTERVAL="$LIGHT_CLIENT_SYNC_POLL_INTERVAL"
		REQUIRE_FULL_SYNC=true
		# A restart would interrupt the soak; checkpoint resume is covered by the
		# other configs.
		SKIP_CHECKPOINT_RESUME=true
		LIGHT_CLIENT_TWO_PHASE=true
		# Phase 1: build the full index over a normal RPC. The light client
		# cannot serve the 1.2M-block history from block 48,530,952 because it
		# retains at most 262,144 blocks of verified log history.
		export BLOKLID_RPC_URL="$LIGHT_CLIENT_BOOTSTRAP_RPC_URL"
		export BLOKLID_RPC_WS_URL="$LIGHT_CLIENT_BOOTSTRAP_RPC_WS_URL"
		export BLOKLID_MAX_LOGS_FILTER_VALUES=0
		;;
	*)
		config_desc="Custom config: ${SMOKE_CONFIG}"
		;;
	esac

	log_info "Starting blokli smoke tests"
	log_info "================================"
	log_info "Config file: ${SMOKE_CONFIG:-config-smoke.toml}"
	log_info "Test type: ${config_desc}"
	log_info "Local registry: ${LOCAL_REGISTRY}"
	log_info "Local image: ${LOCAL_IMAGE}"
	if [ -n "${SOURCE_IMAGE:-}" ]; then
		log_info "Source image: ${SOURCE_IMAGE}"
	else
		log_info "Source: Building from nix"
	fi
	log_info "================================"

	check_prerequisites
	start_registry
	prepare_image
	start_stack

	if [ "$LIGHT_CLIENT_TWO_PHASE" = true ]; then
		local phase1_block
		log_info "Phase 1/2: historical bootstrap through ${BLOKLID_RPC_URL}"
		if ! wait_for_healthy; then
			log_error "Smoke test FAILED: historical bootstrap did not become healthy"
			exit 1
		fi
		phase1_block=$(read_readyz_indexed_block) || {
			log_error "Smoke test FAILED: could not read the phase 1 indexed block"
			exit 1
		}
		log_info "Phase 1/2 indexed block: ${phase1_block}"

		log_info "Waiting for the light client to be running..."
		if ! retry_with_timeout "$LIGHT_CLIENT_SYNC_TIMEOUT" "$LIGHT_CLIENT_SYNC_POLL_INTERVAL" "Waiting for the light client to be running" "check_light_client_ready"; then
			log_error "Smoke test FAILED: light client did not become ready"
			exit 1
		fi

		log_info "Phase 1/2 complete; restarting bloklid against the light client"
		export BLOKLID_RPC_URL="http://light-client:8545"
		export BLOKLID_RPC_WS_URL="ws://light-client:8545/ws"
		export BLOKLID_MAX_LOGS_FILTER_VALUES=16
		CHAIN_SYNC_TIMEOUT="$LIGHT_CLIENT_SYNC_TIMEOUT"
		CHAIN_SYNC_POLL_INTERVAL="$LIGHT_CLIENT_SYNC_POLL_INTERVAL"
		if ! compose up -d --no-deps --force-recreate bloklid; then
			log_error "Smoke test FAILED: could not recreate bloklid against the light client"
			exit 1
		fi
		if ! wait_for_healthy; then
			log_error "Smoke test FAILED: bloklid did not become healthy through the light client"
			exit 1
		fi

		if ! retry_with_timeout "$CHAIN_SYNC_TIMEOUT" "$CHAIN_SYNC_POLL_INTERVAL" "Waiting for phase 2 to index past phase 1" "check_phase2_progress $phase1_block"; then
			log_error "Smoke test FAILED: phase 2 did not index past phase 1 (${phase1_block})"
			exit 1
		fi
		local phase2_block
		phase2_block=$(read_readyz_indexed_block) || {
			log_error "Smoke test FAILED: could not read the phase 2 indexed block"
			exit 1
		}
		log_info "Phase 2/2: bloklid is healthy through the light client and indexed past phase 1 (${phase1_block} -> ${phase2_block})"
	else
		# Wait for bloklid to become healthy
		if ! wait_for_healthy; then
			log_error "Smoke test FAILED: bloklid did not become healthy"
			exit 1
		fi
	fi

	# Run tests
	local tests_passed=true

	if ! test_healthz; then
		tests_passed=false
	fi

	if ! test_readyz; then
		tests_passed=false
	fi

	if ! test_indexer_follows_chain; then
		tests_passed=false
	fi

	if ! test_graphql; then
		tests_passed=false
	fi

	if [ "$LIGHT_CLIENT_TWO_PHASE" = true ]; then
		if ! test_light_client_soak; then
			tests_passed=false
		fi
	fi

	if [ "$SKIP_CHECKPOINT_RESUME" = true ]; then
		log_info "Skipping checkpoint resume test for ${SMOKE_CONFIG}"
	elif ! test_checkpoint_resume; then
		tests_passed=false
	fi

	# Summary
	log_info "================================"
	if [ "$tests_passed" = true ]; then
		log_info "Smoke test PASSED"
		exit 0
	else
		log_error "Smoke test FAILED"
		exit 1
	fi
}

# Run main
main "$@"
