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
env_test() { # ref command-literal args-literal timeout warmup
  printf "TEST_REPOSITORY='file://%s'\nTEST_REF='%s'\nTEST_COMMAND=(%s)\nTEST_ARGS=(%s)\nTEST_TIMEOUT_SECONDS='%s'\nTEST_WARMUP_SECONDS='%s'\nexport GVPN_CLIENT_INDEX='2'\n" \
    "$repo" "$1" "$2" "$3" "$4" "$5" >> "$VM_ENV_FILE"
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

# 2. a test runs the six phases in order
fresh b; stub_phases; env_test main "'scripts/ok.sh'" "'--persona' 'a b'" 60 15; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 0 ]; check "test: run succeeds" $?
[ "$(cat "$w/calls")" = $'download\ndependencies\ninstall\nsleep 15' ]; check "test: download, dependencies, install, then the warmup of 15s" $?
grep -q "args: --persona a b user=gvpn index=2" "$w/out"; check "test: args, inputs and exported variables reach the script" $?
[ "$(state .phase)" = succeeded ] && [ "$(state .exitCode)" = 0 ]; check "test: state is succeeded with exit code 0" $?
[ -f "$TEST_SRC_DIR/scripts/ok.sh" ]; check "test: the repository was cloned" $?

# 2a. the log of the client is announced before it is forwarded, and the end of the forwarding is announced too
fresh m; stub_phases; env_test main "'scripts/ok.sh'" "" 60 0; run_all >"$w/out" 2>&1; stop_forwarding >>"$w/out" 2>&1
grep -q "The next lines are the log of the Gnosis VPN client" "$w/out"; check "forwarding: the start is announced" $?
grep -q "Stopped reading the log of the Gnosis VPN client" "$w/out"; check "forwarding: the stop is announced" $?
[ "$(grep -n "next lines are the log" "$w/out" | cut -d: -f1)" -lt "$(grep -n "Stopped reading" "$w/out" | cut -d: -f1)" ]; check "forwarding: the start comes before the stop" $?
! pgrep -f "tail -n .* -F $LOG_DIR/gnosisvpn.log" >/dev/null; check "forwarding: no tail is left after the stop" $?

# 2b. a script without a slash is a command of the guest, not a file of the repository
fresh k; stub_phases; env_test main "'echo' 'from'" "'a command'" 60 0; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 0 ] && grep -q "^from a command$" "$w/out"; check "a command without a slash runs from the PATH" $?

# 3. a commit sha is a valid ref
fresh c; stub_phases; env_test "$sha" "'scripts/ok.sh'" "" 60 0; run_all >"$w/out" 2>&1
[ "$(state .phase)" = succeeded ]; check "a commit sha is fetched" $?

# 4. a failing script
fresh d; stub_phases; env_test main "'scripts/fails.sh'" "" 60 0; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 7 ] && [ "$(state .phase)" = failed ] && [ "$(state .exitCode)" = 7 ] && [ "$(state .failedPhase)" = testing ]; check "failing script: code 7 is kept and the phase is failed in testing" $?

# 5. a timeout
fresh e; stub_phases; env_test main "'scripts/ok.sh'" "" 1 0; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 124 ] && [ "$(state .exitCode)" = 124 ]; check "timeout: exit code 124" $?
grep -q "timed out" "$w/out"; check "timeout is reported" $?

# 6. a missing script or unknown ref fails in the checkout and the test does not run
fresh f; stub_phases; env_test main "'scripts/missing.sh'" "" 60 0; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ]; check "missing script fails the checkout" $?
fresh g; stub_phases; env_test nope "'scripts/ok.sh'" "" 60 0; retry() { "$@"; }; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ]; check "unknown ref fails the checkout" $?
unset -f retry
# shellcheck disable=SC1090
source "$script"; set +e

# 6b. a script that is not executable fails the checkout
fresh k; stub_phases; env_test main "'scripts/plain.sh'" "" 60 0; run_all >"$w/out" 2>&1
[ "$(state .failedPhase)" = checking-out ] && grep -q "not executable" "$w/out"; check "a script that is not executable fails the checkout" $?

# 7. a failing install stops the run before the test
fresh h; stub_phases; phase_install() { return 5; }; env_test main "'scripts/ok.sh'" "" 60 0; run_all >"$w/out" 2>&1; code=$?
[ $code -eq 5 ] && [ "$(state .failedPhase)" = installing ] && [ ! -d "$TEST_SRC_DIR" ]; check "failed install: nothing is cloned or run" $?

# 8. missing inputs
fresh i; rm "$VM_ENV_FILE"; run_all >"$w/out" 2>&1; [ "$(state .failedPhase)" = inputs ]; check "missing inputs fail the run" $?

# 9. status and ready
fresh j; [ "$(cmd_status)" = '{"phase":"none","exitCode":null,"failedPhase":null}' ]; check "status before any run" $?
set_state failed 3 installing; cmd_ready >/dev/null 2>&1; [ $? -eq 3 ]; check "ready: 3 after a failed phase" $?
set_state installing; cmd_ready >/dev/null 2>&1; [ $? -eq 1 ]; check "ready: 1 while installing" $?
"$script" bogus >/dev/null 2>&1; [ $? -eq 64 ]; check "unknown command exits 64" $?
exit $fail
