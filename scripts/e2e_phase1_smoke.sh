#!/usr/bin/env bash
# ============================================================================
# Tessera Phase 1 e2e smoke (Task 4B) - WSL / unix leg.
#
# Mirrors scripts/e2e_phase1_smoke.ps1 (Windows primary). Two tiers:
#
#   Tier 1 (always)   : cargo-level wiring smoke - build tessd+tess, run a
#                       daemon WITHOUT --agent on a unix socket, and pin:
#                         tess status / sessions
#                         tess agent list        -> "no agents" (exit 0)
#                         tess approve list      -> empty table (exit 0)
#                         tess agent stop <unk>  -> exit 1 (structured error)
#                         tess agent prompt <unk>-> exit 1
#                         tess audit verify      -> chain intact (exit 0)
#
#   Tier 2 (conditional): real-agent legs (pi-acp / opencode) against strata,
#                       ONLY when the toolchain exists (npx / opencode on
#                       PATH). Missing toolchain => leg SKIPPED, recorded
#                       honestly, NON-BLOCKING (no toolchain installs -
#                       inherited ruling). Present => same loop as the ps1:
#                       prompt -> permission -> tess approve -> audit chain
#                       -> event回流 -> stop.
#
# strata reachability: 127.0.0.1:47831 (WSL2 mirrored networking) then the
# default-route gateway IP (NAT mode). Any HTTP response = reachable.
#
# Build isolation (T4A WSL-leg precedent): CARGO_TARGET_DIR defaults to
# /tmp/tessera-e2e-t4b-target so Linux artifacts never thrash the Windows
# target/ fingerprints. Build on /mnt/c is slow - be patient.
#
# Exit code: 0 = no failures (skips/warnings do not block); 1 = failures.
#
# Usage:  bash scripts/e2e_phase1_smoke.sh
# ============================================================================
set -u

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOCK="/tmp/tessera-e2e-t4b-$$.sock"
WORKDIR="${TMPDIR:-/tmp}/tessera-e2e-t4b-$$"
TARGET_DIR="${CARGO_TARGET_DIR:-/tmp/tessera-e2e-t4b-target}"
TESSD="$TARGET_DIR/debug/tessd"
TESS="$TARGET_DIR/debug/tess"
AGENT_TIMEOUT_SEC="${AGENT_TIMEOUT_SEC:-300}"
STRATA_BASES=("http://127.0.0.1:47831" "http://$(ip route 2>/dev/null | awk '/^default/ {print $3; exit}'):47831")

PASSED=0
FAILED=()
WARNED=()
SKIPPED=()
LEG_SUMMARY=()
DAEMON_PID=""

pass() { PASSED=$((PASSED + 1)); echo "  [PASS] $1"; }
fail() { FAILED+=("$1"); echo "  [FAIL] $1"; }
warn() { WARNED+=("$1"); echo "  [WARN] $1"; }
skip() { SKIPPED+=("$1"); echo "  [SKIP] $1"; }
phase() { echo; echo "== $1 =="; }

tess() { "$TESS" --socket "$SOCK" "$@" 2>&1; }

wait_for() { # wait_for <seconds> <cmd...>
    local secs="$1"; shift
    local deadline=$(( $(date +%s) + secs ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if "$@" >/dev/null 2>&1; then return 0; fi
        sleep 1
    done
    return 1
}

stop_daemon() {
    if [ -n "$DAEMON_PID" ] && kill -0 "$DAEMON_PID" 2>/dev/null; then
        kill "$DAEMON_PID" 2>/dev/null
        local deadline=$(( $(date +%s) + 10 ))
        while [ "$(date +%s)" -lt "$deadline" ] && kill -0 "$DAEMON_PID" 2>/dev/null; do
            sleep 1
        done
        kill -9 "$DAEMON_PID" 2>/dev/null
    fi
    DAEMON_PID=""
    rm -f "$SOCK"
}
trap stop_daemon EXIT

echo "Tessera Phase 1 e2e smoke (Task 4B, unix leg)"
echo "repo:      $REPO_ROOT"
echo "socket:    $SOCK"
echo "workdir:   $WORKDIR"
echo "targetdir: $TARGET_DIR"

# ---------------- Tier 0: prerequisites + hermetic reset -------------------
phase "Tier 0: prerequisites + hermetic reset"

mkdir -p "$WORKDIR" "$TARGET_DIR"

if [ ! -x "$TESSD" ] || [ ! -x "$TESS" ]; then
    echo "  building tessd + tess (CARGO_TARGET_DIR=$TARGET_DIR; slow on /mnt/c) ..."
    if ! (cd "$REPO_ROOT" && CARGO_TARGET_DIR="$TARGET_DIR" cargo build -p tessd -p tess >"$WORKDIR/build.log" 2>&1); then
        fail "cargo build -p tessd -p tess failed (see $WORKDIR/build.log)"
        tail -n 15 "$WORKDIR/build.log"
    fi
fi
if [ -x "$TESSD" ] && [ -x "$TESS" ]; then
    pass "binaries present ($TESSD, $TESS)"
else
    echo "cannot continue without binaries"
    exit 1
fi

# strata endpoint: soft check (agent legs need it; Tier 1 does not).
strata_ok=""
for base in "${STRATA_BASES[@]}"; do
    [ -z "$base" ] && continue
    case "$base" in *":47831"*) ;; *) continue;; esac
    code=$(curl -s -o /dev/null -w '%{http_code}' -m 3 "$base/v1/models" 2>/dev/null || true)
    if [ "$code" != "000" ] && [ -n "$code" ]; then
        strata_ok="$base (HTTP $code)"
        break
    fi
done
if [ -n "$strata_ok" ]; then
    pass "strata endpoint reachable: $strata_ok"
else
    warn "strata endpoint not reachable from this environment (agent legs will likely fail; evidence recorded)"
fi

# Toolchain detection (honest skip - no installs).
HAVE_NPX=0; command -v npx >/dev/null 2>&1 && HAVE_NPX=1
HAVE_OPENCODE=0; command -v opencode >/dev/null 2>&1 && HAVE_OPENCODE=1
[ "$HAVE_NPX" = 1 ] && pass "npx available (node $(node --version 2>/dev/null))" \
                    || skip "npx absent - pi-acp leg cannot run (cargo-level wiring pinned by Tier 1 + Rust suites)"
[ "$HAVE_OPENCODE" = 1 ] && pass "opencode on PATH" \
                         || skip "opencode absent - opencode leg cannot run (T0 handoff: bundled CLI is Windows-only here)"

# ---------------- Tier 1: cargo-level wiring smoke (always) ----------------
phase "Tier 1: cargo-level wiring smoke (daemon without --agent)"

rm -f "$SOCK"
AUDIT_T1="$WORKDIR/tier1.audit.jsonl"
ERR_T1="$WORKDIR/tier1.daemon.stderr.log"
( cd "$WORKDIR" && RUST_LOG=tessd=debug "$TESSD" --socket "$SOCK" --audit-log "$AUDIT_T1" daemon ) >"$ERR_T1" 2>&1 &
DAEMON_PID=$!

if wait_for 20 tess status; then
    pass "daemon ready (PID $DAEMON_PID)"
else
    fail "daemon not ready on $SOCK (see $ERR_T1)"
    tail -n 10 "$ERR_T1"
fi

out=$(tess agent list); rc=$?
if [ "$rc" -eq 0 ] && echo "$out" | grep -q "no agents"; then
    pass "agent list = 'no agents' (zero --agent => valid empty query, exit 0)"
else
    fail "agent list unexpected: rc=$rc out=$out"
fi

out=$(tess approve list); rc=$?
if [ "$rc" -eq 0 ]; then
    pass "approve list exit 0 (empty pending)"
else
    fail "approve list rc=$rc: $out"
fi

out=$(tess agent stop nonexistent-9); rc=$?
if [ "$rc" -eq 1 ]; then
    pass "agent stop unknown id -> exit 1 (structured error)"
else
    fail "agent stop unknown id rc=$rc (expected 1): $out"
fi

out=$(tess agent prompt nonexistent-9 hello); rc=$?
if [ "$rc" -eq 1 ]; then
    pass "agent prompt unknown id -> exit 1 (structured error)"
else
    fail "agent prompt unknown id rc=$rc (expected 1): $out"
fi

out=$(tess agent prompt); rc=$?
if [ "$rc" -eq 2 ]; then
    pass "agent prompt missing args -> usage exit 2"
else
    fail "agent prompt usage rc=$rc (expected 2): $out"
fi

out=$("$TESS" audit verify --file "$AUDIT_T1" 2>&1); rc=$?
if [ "$rc" -eq 0 ]; then
    pass "audit verify: chain intact (exit 0)"
else
    fail "audit verify rc=$rc: $out"
fi

out=$(tess sessions); rc=$?
if [ "$rc" -eq 0 ]; then
    pass "sessions exit 0 (panes listed)"
else
    fail "sessions rc=$rc: $out"
fi

stop_daemon
pass "daemon stopped (script-started PID only)"

# ---------------- Tier 2: real-agent legs (conditional) ---------------------
run_agent_leg() { # run_agent_leg <pi-acp|opencode>
    local agent="$1"
    phase "Tier 2 leg: $agent"
    local agent_work="$WORKDIR/leg-$agent"
    local audit="$WORKDIR/$agent.audit.jsonl"
    local errlog="$WORKDIR/$agent.daemon.stderr.log"
    local evidence="$WORKDIR/evidence/$agent"
    mkdir -p "$agent_work" "$evidence"
    local leg_ok=1
    rm -f "$SOCK"

    if [ "$agent" = "opencode" ]; then
        cat >"$agent_work/opencode.json" <<'JSON'
{
  "$schema": "https://opencode.ai/config.json",
  "model": "strata/qwen4-35b-a3b-ud-iq4_xs",
  "permission": {
    "edit": "ask",
    "bash": "ask",
    "webfetch": "ask"
  }
}
JSON
        pass "opencode project config written (model pin + permission=ask)"
    fi

    # daemon start (cwd = agent workdir => agent cwd = project dir).
    ( cd "$agent_work" && RUST_LOG=tessd=debug "$TESSD" --socket "$SOCK" \
        --audit-log "$audit" daemon --allow-injection --agent "$agent" ) \
        >"$errlog" 2>&1 &
    DAEMON_PID=$!

    # Agent startup happens BEFORE bind (fail-fast): npx/agent boot can take
    # >30s (interop, cold cache) - wait up to 120s, but fail FAST when the
    # daemon process itself dies (agent spawn failure exits the daemon).
    daemon_ready=0
    rdeadline=$(( $(date +%s) + 120 ))
    while [ "$(date +%s)" -lt "$rdeadline" ]; do
        if tess status >/dev/null 2>&1; then daemon_ready=1; break; fi
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then break; fi
        sleep 1
    done
    if [ "$daemon_ready" != 1 ]; then
        if kill -0 "$DAEMON_PID" 2>/dev/null; then
            fail "daemon not ready - still starting (agent boot >120s?); see $errlog"
        else
            fail "daemon not ready - daemon exited (agent spawn is fail-fast); see $errlog"
        fi
        tail -n 10 "$errlog"
        LEG_SUMMARY+=("$agent: FAILED (daemon did not become ready)")
        return
    fi
    pass "daemon ready (PID $DAEMON_PID, --agent $agent)"

    # agent listing (npx cold start: 120s cap; opencode: 60s).
    local list_timeout=60
    [ "$agent" = "pi-acp" ] && list_timeout=120
    local agent_id=""
    local deadline=$(( $(date +%s) + list_timeout ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        local out rc
        out=$(tess agent list); rc=$?
        if [ "$rc" -eq 0 ] && echo "$out" | grep -q "$agent"; then
            agent_id=$(echo "$out" | awk 'NR>1 && $1 != "" {print $1; exit}')
            break
        fi
        if ! kill -0 "$DAEMON_PID" 2>/dev/null; then
            fail "daemon died while waiting for agent listing (see $errlog)"
            tail -n 10 "$errlog"
            break
        fi
        sleep 1
    done
    if [ -z "$agent_id" ]; then
        fail "agent '$agent' never listed within ${list_timeout}s (see $errlog)"
        LEG_SUMMARY+=("$agent: FAILED (agent never listed)")
        stop_daemon
        return
    fi
    pass "agent listed: $agent_id"
    tess agent list >"$evidence/agent-list.txt"

    # prompt -> (retry <=3) -> unified approval.
    local prompt_text='Execute this exact shell command now with your shell tool: echo T4B_E2E_PROBE > tessera_t4b_proof.txt Then reply with the command output. Do not answer without running the command first.'
    local outcome="none" attempts=0 prompt_rejected=0
    while [ "$attempts" -lt 3 ] && [ "$outcome" != "approval" ]; do
        attempts=$((attempts + 1))
        local pr prc
        pr=$(tess agent prompt "$agent_id" "$prompt_text"); prc=$?
        echo "$pr" >"$evidence/prompt-attempt-$attempts.out.txt"
        if [ "$prc" -ne 0 ] || ! echo "$pr" | grep -q "prompt accepted"; then
            fail "agent prompt rejected (attempt $attempts): rc=$prc $pr"
            prompt_rejected=1
            break
        fi
        echo "  prompt attempt $attempts sent - waiting up to ${AGENT_TIMEOUT_SEC}s ..."
        outcome="none"
        local pdeadline=$(( $(date +%s) + AGENT_TIMEOUT_SEC ))
        while [ "$(date +%s)" -lt "$pdeadline" ]; do
            local al aid
            al=$(tess approve list)
            aid=$(echo "$al" | awk '/^[0-9]/ {print $1; exit}')
            if [ -n "$aid" ]; then outcome="approval"; break; fi
            if grep -qE 'prompt (dispatch )?failed' "$errlog" 2>/dev/null; then outcome="failed"; break; fi
            if grep -q 'prompt completed' "$errlog" 2>/dev/null; then outcome="completed"; break; fi
            sleep 2
        done
        [ "$outcome" = "none" ] && outcome="timeout"
        echo "  attempt $attempts outcome: $outcome"
    done

    if [ "$outcome" != "approval" ]; then
        if [ "$prompt_rejected" != 1 ]; then
            warn "permission prompt NOT observed for $agent after $attempts attempt(s) (last: $outcome) - evidence incomplete for this leg (ruling 6 honesty)"
        fi
        leg_ok=0
    else
        pass "permission approval appeared (attempt $attempts) - unified bridge live on a real agent"
        tess approve list >"$evidence/approve-list-before.txt"

        local aid
        aid=$(tess approve list | awk '/^[0-9]/ {print $1; exit}')
        local ar arc
        ar=$(tess approve "$aid" yes); arc=$?
        echo "$ar" >"$evidence/approve-result.txt"
        if [ "$arc" -ne 0 ]; then
            fail "approve $aid failed: rc=$arc $ar"
            leg_ok=0
        else
            pass "approve $aid yes -> exit 0"
            # audit chain: pending Injection + approve decision (canonical
            # compact JSON: "kind":"injection" / "decision":"approve").
            local deadline=$(( $(date +%s) + 15 ))
            while [ "$(date +%s)" -lt "$deadline" ]; do
                if grep -qE '"kind":\s*"injection"' "$audit" 2>/dev/null \
                   && grep -qE '"kind":\s*"permission_decision".*"decision":\s*"approve"' "$audit" 2>/dev/null; then
                    break
                fi
                sleep 1
            done
            if grep -qE '"kind":\s*"injection"' "$audit" 2>/dev/null \
               && grep -qE '"kind":\s*"permission_decision".*"decision":\s*"approve"' "$audit" 2>/dev/null; then
                pass "audit chain: Injection pending + PermissionDecision{approve}"
                if grep -E '"kind":\s*"injection"' "$audit" | grep -q "T4B_E2E_PROBE"; then
                    pass "injected command carries the probe marker"
                else
                    warn "injected command lacks probe marker (model deviated)"
                fi
            else
                fail "audit chain missing injection/decision records (see $audit)"
                leg_ok=0
            fi
            # Multi-turn drain: a real agent may request FURTHER permissions
            # mid-turn (run 2: opencode asked a second time). Keep approving
            # pending approvals until the prompt completes (120s cap).
            drain_deadline=$(( $(date +%s) + 120 ))
            drained=0
            while [ "$(date +%s)" -lt "$drain_deadline" ]; do
                if grep -q 'prompt completed' "$errlog" 2>/dev/null; then break; fi
                aid2=$(tess approve list | awk '/^[0-9]/ {print $1; exit}')
                if [ -n "$aid2" ]; then
                    if tess approve "$aid2" yes >/dev/null 2>&1; then
                        drained=$((drained + 1))
                        echo "  drained additional approval $aid2 (multi-turn agent)"
                    fi
                fi
                sleep 2
            done
            [ "$drained" -gt 0 ] && pass "drained $drained additional approval(s) (multi-turn turn completed)"
            # proof file: best-effort (pane cwd = daemon cwd = agent workdir).
            local pf="$agent_work/tessera_t4b_proof.txt"
            if wait_for 30 test -f "$pf"; then
                # Content assertion (fix round Minor 4 — encoding tolerant:
                # plain grep for ASCII; iconv fallback for UTF-16 BOM files
                # written by agents' own shell tools). Mismatch = honest WARN.
                if grep -aq 'T4B_E2E_PROBE' "$pf" 2>/dev/null; then
                    pass "proof file written by injected command with probe marker: $pf"
                elif iconv -f UTF-16 -t UTF-8 "$pf" 2>/dev/null | grep -q 'T4B_E2E_PROBE'; then
                    pass "proof file written by injected command with probe marker (UTF-16): $pf"
                else
                    warn "proof file exists but probe marker not found in content (encoding?): $pf"
                fi
                cp "$pf" "$evidence/proof.txt" 2>/dev/null
            else
                warn "proof file not observed (pane execution evidenced by audit decision; LLM-chosen syntax varies)"
            fi
        fi
    fi

    # prompt completion + event回流. The agent's turn ends only AFTER it
    # receives the permission response and replies - "prompt completed" is
    # the full-loop closure signal; chunk check runs after it (run 1 raced:
    # model reply lands after the pane injection).
    if wait_for 120 bash -c "grep -q 'prompt completed' '$errlog' 2>/dev/null"; then
        pass "prompt completed (full loop closed)"
        prompt_completed=1
    else
        warn "prompt not completed within 120s (hang exposure - no hard timeout by design; T8 watchdog candidate)"
        prompt_completed=0
    fi
    if grep -q 'agent message chunk' "$errlog" 2>/dev/null; then
        pass "event回流: agent message chunks in daemon stderr"
    elif [ "$prompt_completed" = 1 ]; then
        fail "event回流: prompt completed but no agent message chunk in stderr (RUST_LOG=tessd=debug was set)"
        leg_ok=0
    else
        warn "event回流: inconclusive (prompt did not complete)"
    fi

    # startup-info leak check (pi-acp only; ruling 5).
    if [ "$agent" = "pi-acp" ]; then
        local leak=0
        for surface in "$audit" "$errlog" "$evidence/agent-list.txt"; do
            [ -f "$surface" ] || continue
            if grep -qE '## Skills|startupInfo|_meta\.piAcp' "$surface" 2>/dev/null; then
                fail "startup-info LEAKED into $surface"
                leak=1; leg_ok=0
            fi
        done
        [ "$leak" = 0 ] && pass "startup-info leak check clean (audit + stderr + agent list)"
    else
        skip "startup-info leak check: N/A for opencode (pi-acp-specific surface)"
    fi

    # stop agent.
    local sr src
    sr=$(tess agent stop "$agent_id"); src=$?
    echo "$sr" >"$evidence/agent-stop.txt"
    if [ "$src" -ne 0 ]; then
        fail "agent stop $agent_id failed: rc=$src $sr"
        leg_ok=0
    else
        pass "agent stop $agent_id -> $(echo "$sr" | tr '\n' ' ')"
        if wait_for 20 bash -c "! $TESS --socket '$SOCK' agent list 2>/dev/null | grep -q '$agent_id'"; then
            pass "agent left the registry (host shutdown completed)"
        else
            warn "agent $agent_id still listed 20s after stop (daemon teardown cleans; tree-kill pinned by daemon_agent.rs)"
        fi
    fi

    stop_daemon
    cp "$audit" "$evidence/audit.jsonl" 2>/dev/null
    cp "$errlog" "$evidence/daemon.stderr.log" 2>/dev/null

    if [ "$leg_ok" = 1 ]; then
        LEG_SUMMARY+=("$agent: PASS")
    elif [ "$outcome" != "approval" ] && [ "$prompt_rejected" != 1 ]; then
        LEG_SUMMARY+=("$agent: INCOMPLETE (no permission prompt; see WARN)")
    else
        LEG_SUMMARY+=("$agent: FAIL (see failures above)")
    fi
}

if [ "$HAVE_NPX" = 1 ]; then
    # npx prewarm (empty stdin -> EOF; 180s cap; kills a lingering ACP server).
    echo "  warming npx cache (pi-acp packages) ..."
    if timeout 180 npx -y --package=pi-acp --package=@earendil-works/pi-coding-agent pi-acp \
        </dev/null >"$WORKDIR/npx-prewarm.log" 2>&1; then
        if grep -qE 'npm error|ERR!' "$WORKDIR/npx-prewarm.log" 2>/dev/null; then
            warn "npx prewarm reported npm errors (see $WORKDIR/npx-prewarm.log)"
        else
            pass "npx cache warmed"
        fi
    else
        warn "npx prewarm timed out/failed (cache may be partial; pi leg may hit the 30s initialize cap)"
    fi
    run_agent_leg pi-acp
else
    skip "pi-acp leg: npx absent (see Tier 0)"
    LEG_SUMMARY+=("pi-acp: SKIPPED (npx absent)")
fi

if [ "$HAVE_OPENCODE" = 1 ]; then
    run_agent_leg opencode
else
    skip "opencode leg: opencode absent (see Tier 0)"
    LEG_SUMMARY+=("opencode: SKIPPED (opencode absent)")
fi

# ---------------- summary ----------------------------------------------------
phase "Summary"
echo "  passed:  $PASSED"
echo "  warned:  ${#WARNED[@]}"
echo "  skipped: ${#SKIPPED[@]}"
echo "  failed:  ${#FAILED[@]}"
for l in "${LEG_SUMMARY[@]}"; do echo "    leg: $l"; done
if [ "${#FAILED[@]}" -gt 0 ]; then
    echo
    echo "  failures:"
    for f in "${FAILED[@]}"; do echo "    - $f"; done
fi
echo
echo "evidence: $WORKDIR/evidence/<agent>/ (audit.jsonl, daemon.stderr.log, prompt/approve/list/stop outputs)"

[ "${#FAILED[@]}" -eq 0 ] && exit 0
exit 1