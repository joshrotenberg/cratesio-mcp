#!/usr/bin/env bash
set -euo pipefail

endpoint="${MCP_ENDPOINT:-https://cratesio-mcp.fly.dev/}"
repl="${MCP_REPL_BIN:-mcp-repl}"
max_attempts="${MCP_VALIDATION_ATTEMPTS:-3}"
retry_delay="${MCP_VALIDATION_RETRY_DELAY_SECS:-5}"
command_timeout="${MCP_VALIDATION_TIMEOUT_SECS-30}"
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

# Zero disables GNU timeout, so reject it (and malformed values) before running
# any probes. Each subprocess has its own deadline, including client shutdown.
if [[ ! "$command_timeout" =~ ^[1-9][0-9]*$ ]]; then
  echo "MCP_VALIDATION_TIMEOUT_SECS must be a positive integer" >&2
  exit 1
fi

if command -v timeout >/dev/null 2>&1; then
  timeout_bin=timeout
elif command -v gtimeout >/dev/null 2>&1; then
  timeout_bin=gtimeout
else
  echo "GNU timeout is required (install coreutils on macOS)" >&2
  exit 1
fi

run_probe() {
  local phase="$1"
  shift
  local status

  # Keep stdout clean for the callers that capture JSON. --kill-after bounds
  # TERM-resistant clients. The job timeout remains a final guard, not the
  # retry mechanism.
  #
  # Do not rely on timeout to reach the command's descendants. Without
  # --foreground it makes itself a process-group leader and is documented to
  # signal that group, but on the GitHub runners it demonstrably signals only
  # the monitored child (#185): a TERM-resistant client's children were left
  # alive, state S and reparented to init, still inside the group timeout was
  # supposed to have signalled. Those strays also hold the stdout pipe that the
  # callers read with $(...), so they can hang validation long after it gave up.
  #
  # Run timeout as a background job instead and sweep its process group once it
  # returns. set -m is what makes that group knowable: bash then puts the job in
  # its own group and sets that group's id to the job's pid before exec, so the
  # group is exactly $! with no lookup. Asking ps instead races timeout's own
  # setpgid and loses, reporting this shell's group, which would either skip the
  # sweep or aim it at ourselves. timeout's setpgid is a no-op afterwards, since
  # the job is already a group leader.
  echo "Validating $phase (timeout ${command_timeout}s)" >&2
  set -m
  "$timeout_bin" --kill-after=5s "${command_timeout}s" "$@" &
  local probe_pid=$!
  set +m
  if wait "$probe_pid"; then
    status=0
  else
    status=$?
  fi
  # SIGKILL because anything still in the group has already outlived timeout's
  # own TERM and its grace period. Negative pid means the group.
  kill -KILL -- "-$probe_pid" 2>/dev/null || true
  if (( status == 0 )); then
    return 0
  fi

  case "$status" in
    124)
      echo "$phase timed out after ${command_timeout}s" >&2
      ;;
    137)
      # timeout itself is killed with its process group after the grace period;
      # a child killed independently (for example by OOM) has the same status.
      echo "$phase timed out or was killed (deadline ${command_timeout}s + 5s cleanup grace; exit $status)" >&2
      ;;
    *)
      echo "$phase failed (exit $status)" >&2
      ;;
  esac
  return "$status"
}

validate_tools() {
  local protocol="$1"
  local tools_json

  if ! tools_json=$(run_probe "tools/list ($protocol)" \
    "$repl" --protocol "$protocol" --http "$endpoint" --json -e tools); then
    echo "mcp-repl failed using the $protocol lifecycle" >&2
    return 1
  fi

  if ! jq -e '
    any(.[];
      .name == "search_crates"
      and .outputSchema.type == "object"
      and (.outputSchema.required | index("crates") != null)
      and (.outputSchema.required | index("meta") != null)
      and .annotations.readOnlyHint == true
      and .annotations.idempotentHint == true
    )
  ' >/dev/null <<<"$tools_json"; then
    echo "search_crates is missing its expected schema or annotations ($protocol)" >&2
    jq . <<<"$tools_json" >&2
    return 1
  fi
}

validate_subscription_concurrency() {
  # Asserts that subscriptions/listen opens an SSE stream, that tools/list
  # completes while it is held open, and that a real search_crates call
  # returns a sane result. It prints which one failed, so this message does
  # not guess. The uptime probe runs this same script directly.
  #
  # This owns the tool-call assertion outright. There used to be a second one
  # here, validate_tool_result, which made the same checks through mcp-repl;
  # it was removed in #197. tower-mcp 0.30 adopted SEP-2243, which makes the
  # Mcp-Name header mandatory on final-protocol tools/call, and the pinned
  # mcp-repl 0.1.7 does not send it: the server answers 400 -32020 and 0.1.7
  # hangs until the probe deadline. Bumping the pin would have kept a third
  # party client on the release gate for assertions this already makes, and
  # makes while a subscription stream is held open.
  if ! run_probe "deployment probe" node "$script_dir/validate-deployment.mjs" "$endpoint"; then
    echo "deployment validation failed; see the error above" >&2
    return 1
  fi
}

for attempt in $(seq 1 "$max_attempts"); do
  echo "MCP release validation attempt $attempt/$max_attempts"

  if validate_tools stable \
    && validate_tools 2026-07-28 \
    && validate_subscription_concurrency; then
    echo "MCP release validation passed"
    exit 0
  fi

  if [[ "$attempt" -lt "$max_attempts" ]]; then
    echo "Retrying in ${retry_delay}s..." >&2
    sleep "$retry_delay"
  fi
done

echo "MCP release validation failed after $max_attempts attempts" >&2
exit 1
