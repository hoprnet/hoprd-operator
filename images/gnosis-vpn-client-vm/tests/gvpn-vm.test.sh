#!/usr/bin/env bash
# Tests gvpn-vm: the orchestration with the download and install phases stubbed, and the checkout, test and status for real.
# `timeout` is stubbed: macOS does not have it. SECONDS=1 simulates an expiry.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/../rootfs/opt/gnosisvpn/gvpn-vm"
tmp="$(mktemp -d)"; trap 'rm -rf "$tmp"' EXIT
fail=0
check() { if [ "$2" = "0" ]; then echo "ok   $1"; else echo "FAIL $1"; fail=1; fi; }

mkdir -p "$tmp/bin"
cat > "$tmp/bin/timeout" <<'S'
#!/usr/bin/env bash
shift; secs="$1"; shift
[ "$secs" = "1" ] && exit 124
exec "$@"
S
chmod +x "$tmp/bin/timeout"
export PATH="$tmp/bin:$PATH"

# A test repository
repo="$tmp/repo"; mkdir -p "$repo/scripts"
git -C "$repo" init -q -b main
printf '#!/usr/bin/env bash\necho "args: $* user=$GNOSISVPN_USER index=${GVPN_CLIENT_INDEX:-none}"\n' > "$repo/scripts/ok.sh"
printf '#!/usr/bin/env bash\nexit 7\n' > "$repo/scripts/fails.sh"
printf '#!/usr/bin/env bash\necho hi\n' > "$repo/scripts/plain.sh"
chmod +x "$repo/scripts/ok.sh" "$repo/scripts/fails.sh"
git -C "$repo" add . && git -C "$repo" -c user.name=t -c user.email=t@t commit -qm one
sha="$(git -C "$repo" rev-parse HEAD)"

# fresh <name>: a clean world; the phases that need a VM are replaced by stubs that record their name
fresh() {
  w="$tmp/$1"; mkdir -p "$w"
  export VM_ENV_FILE="$w/vm.env" STATE_DIR="$w/state" LOG_DIR="$w/log" TEST_SRC_DIR="$w/src" CONSOLE=/dev/null
  mkdir -p "$STATE_DIR"; : > "$w/calls"
  printf "GNOSISVPN_USER='gvpn'\nGNOSISVPN_VERSION='snapshot'\nGNOSISVPN_NETWORK='n'\n" > "$VM_ENV_FILE"
}
env_test() { # ref command-literal args-literal timeout
  printf "TEST_REPOSITORY='file://%s'\nTEST_REF='%s'\nTEST_COMMAND=(%s)\nTEST_ARGS=(%s)\nTEST_TIMEOUT_SECONDS='%s'\nexport GVPN_CLIENT_INDEX='2'\n" \
    "$repo" "$1" "$2" "$3" "$4" >> "$VM_ENV_FILE"
}
# shellcheck disable=SC1090
source "$script"
stub_phases() {
  phase_download() { echo download >> "$w/calls"; }
  phase_dependencies() { echo dependencies >> "$w/calls"; }
  phase_install() { echo install >> "$w/calls"; touch "$STATE_DIR/install.done"; }
  sleep() { echo "sleep $1" >> "$w/calls"; }
}
state() { jq -r "$1" "$STATE_DIR/state.json"; }
set +e

# 1. a client without a test stops at ready
fresh a; stub_phases; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 0 ]; check "no test: run succeeds" $?
[ "$(cat "$w/calls")" = $'download\ninstall' ]; check "no test: only download and install run" $?
[ "$(state .phase)" = ready ]; check "no test: state is ready" $?

# 2. a test runs the five phases in order
fresh b; stub_phases; env_test main "'scripts/ok.sh'" "'--persona' 'a b'" 60; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 0 ]; check "test: run succeeds" $?
[ "$(cat "$w/calls")" = $'download\ndependencies\ninstall' ]; check "test: download, dependencies, install" $?
grep -q "args: --persona a b user=gvpn index=2" "$w/out"; check "test: args, inputs and exported variables reach the script" $?
[ "$(state .phase)" = succeeded ] && [ "$(state .exitCode)" = 0 ]; check "test: state is succeeded with exit code 0" $?
[ -f "$TEST_SRC_DIR/scripts/ok.sh" ]; check "test: the repository was cloned" $?

# 2a. the log of the client is announced before it is forwarded, and the end of the forwarding is announced too
fresh m; stub_phases; env_test main "'scripts/ok.sh'" "" 60; run_all >"$w/out" 2>&1; stop_forwarding >>"$w/out" 2>&1
grep -q "The next lines are the log of the Gnosis VPN client" "$w/out"; check "forwarding: the start is announced" $?
grep -q "Stopped reading the log of the Gnosis VPN client" "$w/out"; check "forwarding: the stop is announced" $?
[ "$(grep -n "next lines are the log" "$w/out" | cut -d: -f1)" -lt "$(grep -n "Stopped reading" "$w/out" | cut -d: -f1)" ]; check "forwarding: the start comes before the stop" $?
! pgrep -f "tail -n .* -F $LOG_DIR/gnosisvpn.log" >/dev/null; check "forwarding: no tail is left after the stop" $?

# 2b. a script without a slash is a command of the guest, not a file of the repository
fresh k; stub_phases; env_test main "'echo' 'from'" "'a command'" 60; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 0 ] && grep -q "^from a command$" "$w/out"; check "a command without a slash runs from the PATH" $?

# 3. a commit sha is a valid ref
fresh c; stub_phases; env_test "$sha" "'scripts/ok.sh'" "" 60; run_all >"$w/out" 2>&1
[ "$(state .phase)" = succeeded ]; check "a commit sha is fetched" $?

# 4. a failing script
fresh d; stub_phases; env_test main "'scripts/fails.sh'" "" 60; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 7 ] && [ "$(state .phase)" = failed ] && [ "$(state .exitCode)" = 7 ] && [ "$(state .failedPhase)" = testing ]; check "failing script: code 7 is kept and the phase is failed in testing" $?

# 5. a timeout
fresh e; stub_phases; env_test main "'scripts/ok.sh'" "" 1; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 124 ] && [ "$(state .exitCode)" = 124 ]; check "timeout: exit code 124" $?
grep -q "timed out" "$w/out"; check "timeout is reported" $?

# 6. a missing script or unknown ref fails in the checkout and the test does not run
fresh f; stub_phases; env_test main "'scripts/missing.sh'" "" 60; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ]; check "missing script fails the checkout" $?
fresh g; stub_phases; env_test nope "'scripts/ok.sh'" "" 60; retry() { "$@"; }; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ]; check "unknown ref fails the checkout" $?
unset -f retry
# shellcheck disable=SC1090
source "$script"; set +e

# 6b. a script that is not executable fails the checkout
fresh k; stub_phases; env_test main "'scripts/plain.sh'" "" 60; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ] && grep -q "not executable" "$w/out"; check "a script that is not executable fails the checkout" $?

# 7. a failing install stops the run before the test
fresh h; stub_phases; phase_install() { return 5; }; env_test main "'scripts/ok.sh'" "" 60; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 5 ] && [ "$(state .failedPhase)" = installing ] && [ ! -d "$TEST_SRC_DIR" ]; check "failed install: nothing is cloned or run" $?

# 8. missing inputs
fresh i; rm "$VM_ENV_FILE"; run_all >"$w/out" 2>&1; [ "$(state .failedPhase)" = inputs ]; check "missing inputs fail the run" $?

# 8b. the metrics of the client are forwarded only when the operator gave a collector, by an enabled service of the user of the client, with the labels
systemctl() { echo "systemctl $*" >> "$SYSTEMCTL_CALLS"; [ "$1" != is-active ] || [ -z "${INACTIVE:-}" ]; }
fresh t; export SYSTEMCTL_CALLS="$w/systemctl" TELEMETRY_BIN="$w/telemetry" TELEMETRY_UNIT_DIR="$w/units"
unit="$TELEMETRY_UNIT_DIR/gnosis_vpn-telemetry.service"
# shellcheck disable=SC2034  # read by start_telemetry
GNOSISVPN_USER=gvpn; : > "$SYSTEMCTL_CALLS"; printf '#!/bin/sh\n' > "$TELEMETRY_BIN"; chmod +x "$TELEMETRY_BIN"
unset GNOSISVPN_TELEMETRY_ENDPOINT GNOSISVPN_TELEMETRY_SERVICE_NAME GNOSISVPN_TELEMETRY_INTERVAL GNOSISVPN_TELEMETRY_LABELS
start_telemetry >"$w/out" 2>&1; [ ! -e "$unit" ] && [ ! -s "$SYSTEMCTL_CALLS" ]; check "no endpoint: no service" $?
# shellcheck disable=SC2034  # read by start_telemetry
GNOSISVPN_TELEMETRY_ENDPOINT=http://c:4318 GNOSISVPN_TELEMETRY_SERVICE_NAME=e2e GNOSISVPN_TELEMETRY_INTERVAL=1m GNOSISVPN_TELEMETRY_LABELS='network=n,service.instance.id=c-0'
start_telemetry >"$w/out" 2>&1; code=$?
[ $code -eq 0 ] && grep -qx "User=gvpn" "$unit" && grep -qx "ExecStart=$TELEMETRY_BIN --endpoint http://c:4318 --service-name e2e --interval 1m --label network=n --label service.instance.id=c-0" "$unit"; check "an endpoint writes the service of the user of the client, with the labels one by one" $?
grep -qx "WantedBy=multi-user.target" "$unit" && grep -qx "systemctl enable --now gnosis_vpn-telemetry.service" "$SYSTEMCTL_CALLS"; check "the service is enabled, so it survives a reboot" $?
grep -qx "StartLimitIntervalSec=0" "$unit" && grep -qx "Restart=on-failure" "$unit"; check "systemd starts it again without a limit" $?
unset GNOSISVPN_TELEMETRY_SERVICE_NAME GNOSISVPN_TELEMETRY_INTERVAL GNOSISVPN_TELEMETRY_LABELS; start_telemetry >"$w/out" 2>&1
grep -qx "ExecStart=$TELEMETRY_BIN --endpoint http://c:4318 --service-name gnosis_vpn --interval 15s" "$unit"; check "the name and the interval have defaults, and no labels is fine" $?
INACTIVE=1 start_telemetry >"$w/out" 2>&1; code=$?; [ $code -ne 0 ] && grep -q "is not running" "$w/out"; check "a service that does not stay up is reported" $?
rm "$TELEMETRY_BIN"; rm "$unit"; start_telemetry >"$w/out" 2>&1; code=$?; [ $code -eq 0 ] && [ ! -e "$unit" ] && grep -q "does not exist" "$w/out"; check "a missing binary is a warning, not a failure" $?

# 8c. the installation starts the forwarder after the client, and a forwarder that fails does not fail it
# shellcheck disable=SC1090
source "$script"   # the real phase_install, the earlier tests replaced it
set +e   # the script turns it on
fresh u; : > "$w/calls"
check_architecture() { :; }; set_permissions() { :; }; require_identity() { :; }; apt_install() { :; }; set_memory_limit() { :; }
systemctl() { :; }; start_client() { echo start_client >> "$w/calls"; }; start_telemetry() { echo start_telemetry >> "$w/calls"; return 1; }
GNOSISVPN_NETWORK=n DEB_PATH="$w/none.deb" phase_install >"$w/out" 2>&1; code=$?
[ $code -eq 0 ] && [ "$(cat "$w/calls")" = $'start_client\nstart_telemetry' ] && [ -f "$STATE_DIR/install.done" ]; check "a forwarder that fails does not fail the installation, and starts after the client" $?
grep -q "WARNING: the metrics of the client are not forwarded" "$w/out"; check "and it is reported" $?

# 9. status and ready
fresh j; [ "$(cmd_status)" = '{"phase":"none","exitCode":null,"failedPhase":null}' ]; check "status before any run" $?
set_state failed 3 installing; cmd_ready >/dev/null 2>&1; [ $? -eq 3 ]; check "ready: 3 after a failed phase" $?
set_state installing; cmd_ready >/dev/null 2>&1; [ $? -eq 1 ]; check "ready: 1 while installing" $?
"$script" bogus >/dev/null 2>&1; [ $? -eq 64 ]; check "unknown command exits 64" $?
exit $fail
