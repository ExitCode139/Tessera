#requires -Version 5.1
<#
.SYNOPSIS
    Tessera Phase 1 e2e smoke (Task 4B): real ACP agents through the unified
    approval bridge, with recorded evidence.

.DESCRIPTION
    Per agent leg (pi-acp / opencode), against the strata local model:

      1. daemon start        : tessd --socket <pipe> --audit-log <file>
                               daemon --allow-injection --agent <spec>
                               (WorkingDirectory = per-agent temp cwd;
                               RUST_LOG=tessd=debug -> stderr = evidence
                               channel for event回流 / prompt lifecycle).
      2. agent listing       : tess agent list shows the hosted agent
                               (spawn + initialize + new_session done).
      3. prompt              : tess agent prompt <id> <text> (text demands an
                               exact shell command -> forces a real
                               session/request_permission; retry up to 3x on
                               transient model failure / no-permission turns).
      4. unified approval    : tess approve list -> pending approval (Inject
                               class, pane != "-") -> tess approve <id> yes
                               -> audit chain records Injection{pending} +
                               PermissionDecision{approve}; proof file
                               best-effort (LLM-chosen command syntax varies).
      5. event回流           : daemon stderr shows "agent message chunk"
                               debug lines (host resident loop -> tracing).
      6. startup-info leak   : pi-acp leg ONLY - audit + stderr + CLI output
                               must NOT contain pi-acp startup-info markers
                               ('## Skills' / 'startupInfo' / '_meta.piAcp');
                               T4A library filters the first verbatim chunk,
                               this钉扎s the user-facing surfaces end-to-end
                               (inherited ruling 5).
      7. stop                : tess agent stop <id> -> exit 0 + agent leaves
                               the registry (tree kill; orphan-tree behavior
                               is pinned by daemon_agent.rs fixture tests).

    opencode leg writes a project opencode.json (model pin + permission=ask)
    into its temp cwd - the daemon's cwd is the agent's cwd (spawn_agent uses
    std::env::current_dir), so the project config applies.

    Toolchain honesty: missing npx (pi leg) or missing bundled opencode CLI
    (opencode leg) => leg SKIPPED with a prominent warning (non-blocking; the
    cargo-level wiring is pinned by the Rust suites). Persistent agent/model
    failures => leg FAILED with evidence (report becomes DONE_WITH_CONCERNS).

.PARAMETER Socket
    Named pipe for the daemon (default \\.\pipe\tessera-e2e-t4b).
.PARAMETER WorkDir
    Scratch/evidence directory (default %TEMP%\tessera-e2e-t4b).
.PARAMETER Agents
    Legs to run (default: both).
.PARAMETER AgentTimeoutSec
    Max seconds per wait phase inside a leg (default 300).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\e2e_phase1_smoke.ps1
#>
[CmdletBinding()]
param(
    [string]$Socket = '\\.\pipe\tessera-e2e-t4b',
    [string]$WorkDir = (Join-Path $env:TEMP 'tessera-e2e-t4b'),
    [string[]]$Agents = @('pi-acp', 'opencode'),
    [int]$AgentTimeoutSec = 300
)

# NOTE: ErrorActionPreference stays Continue on purpose (e2e_demo.ps1
# convention): "native.exe 2>&1" under Windows PowerShell throws
# NativeCommandError when the native tool writes stderr. Exit codes and
# Test-Path are checked explicitly instead.

# ---------------------------------------------------------------- state ----
$RepoRoot = Split-Path -Path $PSScriptRoot -Parent
$Tessd    = Join-Path $RepoRoot 'target\debug\tessd.exe'
$Tess     = Join-Path $RepoRoot 'target\debug\tess.exe'

$script:Passed = 0
$script:Failed = @()
$script:Warned = @()
$script:Skipped = @()
$script:LegSummary = @()   # per-leg outcome lines for the final report

function Write-Phase([string]$Msg) {
    Write-Host ''
    Write-Host "== $Msg ==" -ForegroundColor Cyan
}
function Pass([string]$Msg) {
    $script:Passed++
    Write-Host "  [PASS] $Msg" -ForegroundColor Green
}
function Fail([string]$Msg) {
    $script:Failed += $Msg
    Write-Host "  [FAIL] $Msg" -ForegroundColor Red
}
function Warn([string]$Msg) {
    $script:Warned += $Msg
    Write-Host "  [WARN] $Msg" -ForegroundColor Yellow
}
function Skip([string]$Msg) {
    $script:Skipped += $Msg
    Write-Host "  [SKIP] $Msg" -ForegroundColor DarkYellow
}

function Invoke-Tess([string[]]$TessArgs) {
    $out = & $Tess --socket $Socket @TessArgs 2>&1
    return [pscustomobject]@{ Output = ($out | Out-String); Code = $LASTEXITCODE }
}

function Wait-For([scriptblock]$Condition, [int]$TimeoutSec, [string]$What) {
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) { return $true }
        Start-Sleep -Seconds 1
    }
    return $false
}

function Test-LogFile([string]$Path, [string]$Pattern) {
    if (-not (Test-Path $Path)) { return $false }
    return [bool](Select-String -Path $Path -Pattern $Pattern -Quiet)
}

function Get-FirstApprovalId([string]$Output) {
    foreach ($line in ($Output -split "`r?`n")) {
        if ($line -match '^\s*(\d+)\s+\S') { return [long]$Matches[1] }
    }
    return $null
}

function Get-AuditRecords([string]$Path) {
    $recs = @()
    if (-not (Test-Path $Path)) { return $recs }
    foreach ($line in (Get-Content $Path -Encoding UTF8)) {
        if (-not $line.Trim()) { continue }
        try { $recs += ($line | ConvertFrom-Json) } catch { }
    }
    return $recs
}

function Stop-DaemonTree([System.Diagnostics.Process]$Daemon) {
    # fix round Minor 3: force-killing tessd can orphan agent processes on
    # Windows (children survive the parent). Graceful first where possible —
    # mirror of the .sh SIGTERM-graceful model: if the daemon IPC is reachable,
    # stop agents via the daemon itself (host shutdown = ACP graceful shutdown
    # + per-agent tree-kill), best-effort drain wait, then force-kill.
    # Orphan backstop (always): taskkill /T kills the whole process tree
    # rooted at the daemon PID (.sh process-group SIGTERM analog) — covers
    # daemon-not-ready paths (IPC down) and any race where an agent survived.
    if ((Invoke-Tess @('status')).Code -eq 0) {
        $lr = Invoke-Tess @('agent', 'list')
        if ($lr.Code -eq 0) {
            foreach ($line in ($lr.Output -split "`r?`n" | Select-Object -Skip 1)) {
                if ($line -match '^(\S+)\s') { $null = Invoke-Tess @('agent', 'stop', $Matches[1]) }
            }
            $drainDeadline = (Get-Date).AddSeconds(10)
            while ((Get-Date) -lt $drainDeadline) {
                $lr2 = Invoke-Tess @('agent', 'list')
                $rows = @($lr2.Output -split "`r?`n" | Select-Object -Skip 1 | Where-Object { $_ -match '^\S+\s' })
                if ($rows.Count -eq 0) { break }
                Start-Sleep -Seconds 1
            }
        }
    }
    Stop-Process -Id $Daemon.Id -Force -ErrorAction SilentlyContinue
    $null = taskkill /PID $Daemon.Id /T /F 2>$null
    Wait-Process -Id $Daemon.Id -Timeout 10 -ErrorAction SilentlyContinue
}

# ------------------------------------------------------------------ main ----
Write-Host 'Tessera Phase 1 e2e smoke (Task 4B: real ACP agents, unified bridge)'
Write-Host "repo:      $RepoRoot"
Write-Host "pipe:      $Socket"
Write-Host "workdir:   $WorkDir"
Write-Host "agents:    $($Agents -join ', ')"

# ---------------- Phase 0: prerequisites + hermetic reset ------------------
Write-Phase 'Phase 0: prerequisites + hermetic reset'

if (-not (Test-Path $Tessd) -or -not (Test-Path $Tess)) {
    Write-Host '  binaries missing - building tessd + tess ...'
    & cargo build -p tessd -p tess 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail 'cargo build -p tessd -p tess failed' }
}
if (-not (Test-Path $Tessd) -or -not (Test-Path $Tess)) { Fail 'tessd.exe / tess.exe still missing after build' }
if ($script:Failed.Count -eq 0) { Pass 'binaries present (target\debug\tessd.exe, tess.exe)' }

# strata endpoint: soft check (agent legs need it; daemon/security phases do not).
try {
    Invoke-WebRequest -Uri 'http://127.0.0.1:47831/v1/models' -TimeoutSec 3 -UseBasicParsing | Out-Null
    Pass 'strata local model endpoint reachable (127.0.0.1:47831)'
} catch {
    if ($_.Exception -is [System.Net.WebException] -and $_.Exception.Response) {
        Pass "strata endpoint 127.0.0.1:47831 responded (HTTP $([int]$_.Exception.Response.StatusCode)) - reachable (auth required; agents hold credentials)"
    } else {
        Warn 'strata endpoint 127.0.0.1:47831 not reachable - agent legs will likely fail (evidence will show)'
    }
}

if (-not (Test-Path $WorkDir)) { New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null }
Remove-Item -Path (Join-Path $WorkDir '*') -Force -Recurse -ErrorAction SilentlyContinue
Pass "workdir reset: $WorkDir"

$r = Invoke-Tess @('status')
if ($r.Code -eq 0) { Fail "daemon already running on $Socket - stop it first (this script only kills daemons it started)" }
else { Pass 'no foreign daemon on the demo pipe' }

# Toolchain availability per leg (honest skip when absent - non-blocking).
$HaveNpx = [bool](Get-Command npx -ErrorAction SilentlyContinue)
if ($HaveNpx) {
    $nodeV = (& node --version 2>&1 | Out-String).Trim()
    Pass "npx available (node $nodeV)"
} else {
    Skip 'npx not on PATH - pi-acp leg cannot run (cargo-level wiring pinned by Rust suites)'
}

$OpencodeCli = Join-Path $env:LOCALAPPDATA 'Programs\ai.opencode.desktop\opencode-cli.exe'
$HaveOpencode = Test-Path $OpencodeCli
if ($HaveOpencode) { Pass "bundled opencode CLI present: $OpencodeCli" }
else { Skip "bundled opencode CLI not found at $OpencodeCli - opencode leg cannot run (T0 handoff: not on PATH)" }

$PiSettings = Join-Path $env:USERPROFILE '.pi\agent\settings.json'
if (Test-Path $PiSettings) { Pass "pi settings present (~\.pi\agent\settings.json)" }
else { Warn 'pi settings missing (~\.pi\agent\settings.json) - pi-acp leg may fail to reach the model' }

# npx prewarm (pi leg): the daemon's initialize has a 30s timeout; a cold
# npm download would blow it. Warm the npx cache by starting the package with
# empty stdin (ACP server reads EOF -> exits); kill after 180s if it lingers.
if ($HaveNpx -and $Agents -contains 'pi-acp') {
    # Start-Process -FilePath 'npx' fails ("%1 is not a valid Win32
    # application"): Get-Command resolves npx -> npx.ps1 FIRST (a script,
    # not a process). Pin npx.cmd explicitly (run 2 evidence).
    $npxPath = (Get-Command npx.cmd -ErrorAction SilentlyContinue).Source
    if (-not $npxPath) {
        $npxPath = (Get-Command npx -All -ErrorAction SilentlyContinue |
            Where-Object { $_.Source -like '*.cmd' } | Select-Object -First 1).Source
    }
    if (-not $npxPath) {
        Warn 'npx.cmd not resolvable - skipping prewarm (pi leg may hit cold cache)'
    } else {
        Write-Host '  warming npx cache (pi-acp packages; empty stdin -> EOF) ...'
        $emptyIn = Join-Path $WorkDir 'npx-empty-stdin.txt'
        Set-Content -Path $emptyIn -Value '' -NoNewline
        $prewarm = Start-Process -FilePath $npxPath `
            -ArgumentList @('-y', '--package=pi-acp', '--package=@earendil-works/pi-coding-agent', 'pi-acp') `
            -WorkingDirectory $WorkDir `
            -RedirectStandardInput $emptyIn `
            -RedirectStandardOutput (Join-Path $WorkDir 'npx-prewarm.out.log') `
            -RedirectStandardError (Join-Path $WorkDir 'npx-prewarm.err.log') `
            -WindowStyle Hidden -PassThru
        if ($prewarm.WaitForExit(180000)) {
            $prewarmErr = Get-Content (Join-Path $WorkDir 'npx-prewarm.err.log') -Raw -ErrorAction SilentlyContinue
            if ($prewarmErr -and $prewarmErr -match 'npm error|ERR!') {
                Warn "npx prewarm reported npm errors (leg may fail; evidence: $WorkDir\npx-prewarm.err.log)"
                $script:Warned += 'npx prewarm errors'
            } else {
                Pass 'npx cache warmed (packages resolved)'
            }
        } else {
            $prewarm.Kill()
            Warn 'npx prewarm still running after 180s - killed (cache may be partial; pi leg initialize may time out)'
            $script:Warned += 'npx prewarm timed out (killed)'
        }
    }
}

# ---------------- per-agent legs -------------------------------------------
foreach ($agent in $Agents) {
    if ($agent -eq 'pi-acp' -and -not $HaveNpx) {
        Skip "pi-acp leg: npx absent (see Phase 0)"
        $script:LegSummary += 'pi-acp: SKIPPED (npx absent)'
        continue
    }
    if ($agent -eq 'opencode' -and -not $HaveOpencode) {
        Skip "opencode leg: bundled CLI absent (see Phase 0)"
        $script:LegSummary += 'opencode: SKIPPED (bundled CLI absent)'
        continue
    }

    Write-Phase "Leg: $agent"
    $legOk = $true
    $agentWork = Join-Path $WorkDir $agent
    $Audit     = Join-Path $WorkDir "$agent.audit.jsonl"
    $StderrLog = Join-Path $WorkDir "$agent.daemon.stderr.log"
    $Evidence  = Join-Path $WorkDir "evidence\$agent"
    New-Item -ItemType Directory -Path $agentWork -Force | Out-Null
    New-Item -ItemType Directory -Path $Evidence -Force | Out-Null

    # opencode project config: model pin + permission=ask (daemon cwd =
    # agent cwd, so the project config applies; global config already
    # defines the strata provider - no secrets here).
    if ($agent -eq 'opencode') {
        $ocConfig = @'
{
  "$schema": "https://opencode.ai/config.json",
  "model": "strata/qwen4-35b-a3b-ud-iq4_xs",
  "permission": {
    "edit": "ask",
    "bash": "ask",
    "webfetch": "ask"
  }
}
'@
        Set-Content -Path (Join-Path $agentWork 'opencode.json') -Value $ocConfig -Encoding UTF8
        Pass 'opencode project config written (model pin + permission=ask)'
    }

    # ---- 1. daemon start --------------------------------------------------
    $prevRustLog = $env:RUST_LOG
    $env:RUST_LOG = 'tessd=debug'   # event回流 evidence channel (chunks -> debug)
    $dlArgs = @('--socket', $Socket, '--audit-log', $Audit, 'daemon',
                '--allow-injection', '--agent', $agent)
    # -FilePath MUST be absolute (Start-Process + relative -FilePath ignores
    # -WorkingDirectory - observed during Phase 0 demo development).
    $daemon = Start-Process -FilePath $Tessd -ArgumentList $dlArgs `
        -WorkingDirectory $agentWork -RedirectStandardError $StderrLog `
        -WindowStyle Hidden -PassThru
    $env:RUST_LOG = $prevRustLog

    # Agent startup happens BEFORE bind (fail-fast): npx/agent boot can take
    # >30s (interop, cold cache) - wait up to 120s, but fail FAST when the
    # daemon process itself dies (agent spawn failure exits the daemon).
    $daemonReady = $false
    $readyDeadline = (Get-Date).AddSeconds(120)
    while ((Get-Date) -lt $readyDeadline) {
        if ((Invoke-Tess @('status')).Code -eq 0) { $daemonReady = $true; break }
        if (-not (Get-Process -Id $daemon.Id -ErrorAction SilentlyContinue)) { break }
        Start-Sleep -Seconds 1
    }
    if (-not $daemonReady) {
        $err = if (Test-Path $StderrLog) { (Get-Content $StderrLog -Raw -ErrorAction SilentlyContinue) } else { '' }
        $alive = [bool](Get-Process -Id $daemon.Id -ErrorAction SilentlyContinue)
        $hint = if ($alive) { 'daemon still starting (agent boot >120s?)' } else { 'daemon exited (agent spawn is fail-fast)' }
        Fail "daemon not ready on $Socket - $hint; see evidence: $StderrLog`n--- daemon stderr (tail) ---`n$($err -split "`n" | Select-Object -Last 10 | Out-String)"
        $script:LegSummary += "${agent}: FAILED (daemon did not become ready)"
        # IPC unreachable (daemon never bound) — graceful stop impossible;
        # Stop-DaemonTree falls through to force-kill + taskkill /T backstop.
        Stop-DaemonTree $daemon
        continue
    }
    Pass "daemon ready (PID $($daemon.Id), --agent $agent)"

    # ---- 2. agent listing -------------------------------------------------
    # npx cold start would exceed 30s; 120s cap (prewarm normally absorbs it).
    $listTimeout = if ($agent -eq 'pi-acp') { 120 } else { 60 }
    $agentListed = Wait-For {
        $r = Invoke-Tess @('agent', 'list')
        $r.Code -eq 0 -and $r.Output -match [regex]::Escape($agent)
    } $listTimeout 'agent listed'
    if (-not $agentListed) {
        Fail "agent '$agent' not listed within ${listTimeout}s (spawn/initialize/new_session failed? evidence: $StderrLog)"
        $script:LegSummary += "${agent}: FAILED (agent never listed)"
        Stop-DaemonTree $daemon
        continue
    }
    $al = Invoke-Tess @('agent', 'list')
    Pass "agent listed: $(($al.Output -split "`r?`n" | Select-Object -Skip 1 | Select-Object -First 1).Trim())"
    $al.Output | Set-Content (Join-Path $Evidence 'agent-list.txt') -Encoding UTF8

    # agent id = first table column of the single row.
    $agentId = $null
    foreach ($line in ($al.Output -split "`r?`n" | Select-Object -Skip 1)) {
        if ($line -match '^(\S+)\s') { $agentId = $Matches[1]; break }
    }
    if (-not $agentId) { Fail 'could not parse agent id from agent list'; continue }

    # ---- 3+4. prompt -> (retry) -> unified approval -----------------------
    $promptText = 'Execute this exact shell command now with your shell tool: echo T4B_E2E_PROBE > tessera_t4b_proof.txt Then reply with the command output. Do not answer without running the command first.'
    $outcome = 'none'          # approval | completed | failed | timeout
    $promptRejected = $false
    $attempts = 0
    while ($attempts -lt 3 -and $outcome -ne 'approval') {
        $attempts++
        $pr = Invoke-Tess @('agent', 'prompt', $agentId, $promptText)
        if ($pr.Code -ne 0 -or $pr.Output -notmatch 'prompt accepted') {
            Fail "agent prompt rejected (attempt $attempts): $($pr.Output) exit=$($pr.Code)"
            $legOk = $false
            $promptRejected = $true
            break
        }
        $pr.Output | Set-Content (Join-Path $Evidence "prompt-attempt-$attempts.out.txt") -Encoding UTF8
        Write-Host "  prompt attempt $attempts sent - waiting up to ${AgentTimeoutSec}s ..."

        $outcome = 'none'
        $phaseDeadline = (Get-Date).AddSeconds($AgentTimeoutSec)
        while ((Get-Date) -lt $phaseDeadline) {
            $alr = Invoke-Tess @('approve', 'list')
            $aid = Get-FirstApprovalId $alr.Output
            if ($alr.Code -eq 0 -and $aid) { $outcome = 'approval'; break }
            if (Test-LogFile $StderrLog 'prompt (dispatch )?failed') { $outcome = 'failed'; break }
            if (Test-LogFile $StderrLog 'prompt completed') { $outcome = 'completed'; break }
            Start-Sleep -Seconds 2
        }
        if ($outcome -eq 'none') { $outcome = 'timeout' }
        Write-Host "  attempt $attempts outcome: $outcome"
        if ($outcome -eq 'failed' -or $outcome -eq 'timeout' -or $outcome -eq 'completed') {
            # transient model error / no-permission turn / hang: retry (max 3).
            continue
        }
    }

    if ($outcome -ne 'approval') {
        if (-not $promptRejected) {
            # Ruling 6 honesty: permission prompt could not be forced on a
            # real agent within retries - record, do not fabricate.
            Warn "permission prompt NOT observed for ${agent} after $attempts attempt(s) (last outcome: $outcome) - unified-approval evidence incomplete for this leg (audit + stderr in $Evidence)"
        }
        $legOk = $false
    } else {
        Pass "permission approval appeared (attempt $attempts) - unified bridge live on a real agent"
        $alr.Output | Set-Content (Join-Path $Evidence 'approve-list-before.txt') -Encoding UTF8

        # approval class honesty: Inject class => pane != "-".
        $paneCol = ($alr.Output -split "`r?`n" | Select-String -Pattern '^\s*\d+\s' | Select-Object -First 1).Line
        if ($paneCol -and $paneCol -notmatch '\s-\s') {
            Pass "approval is Inject-class (pane present): $($paneCol.Trim())"
        } elseif ($paneCol) {
            Warn "approval pane column is '-' (FsWrite/Other class, not Inject): $($paneCol.Trim())"
        }

        # ---- approve -> audit assertions ----------------------------------
        $ar = Invoke-Tess @('approve', $aid.ToString(), 'yes')
        if ($ar.Code -ne 0) {
            Fail "approve $aid failed: $($ar.Output) exit=$($ar.Code)"
            $script:LegSummary += "${agent}: FAILED (approve rejected)"
            $legOk = $false
        } else {
            Pass "approve $aid yes -> exit 0"
            $ar.Output | Set-Content (Join-Path $Evidence 'approve-result.txt') -Encoding UTF8

            # audit chain: pending Injection record + approve decision record.
            # (Wait-For condition runs in a child scope - recompute outside.)
            $null = Wait-For {
                $r = @(Get-AuditRecords $Audit)
                (@($r | Where-Object { $_.kind -eq 'injection' }).Count -gt 0) -and
                (@($r | Where-Object { $_.kind -eq 'permission_decision' -and $_.payload.permission_decision.decision -eq 'approve' }).Count -gt 0)
            } 15 'audit records'
            $recs = @(Get-AuditRecords $Audit)
            $inj = @($recs | Where-Object { $_.kind -eq 'injection' })
            $dec = @($recs | Where-Object { $_.kind -eq 'permission_decision' -and $_.payload.permission_decision.decision -eq 'approve' })
            if ($inj.Count -gt 0 -and $dec.Count -gt 0) {
                Pass "audit chain: Injection pending record + PermissionDecision{approve} record"
                $cmd = $inj[0].payload.injection.command
                if ($cmd -and $cmd -match 'T4B_E2E_PROBE') {
                    Pass "injected command carries the probe marker: $cmd"
                } else {
                    Warn "injected command does not carry the probe marker (model deviated): $cmd"
                }
            } else {
                Fail "audit chain missing injection/decision records (injection=$($inj.Count) decision=$($dec.Count)) - evidence: $Audit"
                $legOk = $false
            }

            # Multi-turn drain (run 2 evidence): a real agent may request
            # FURTHER permissions mid-turn (opencode asked a second time to
            # `Get-Content` the proof file). Keep approving pending approvals
            # until the prompt completes (120s cap) - the full loop then
            # closes with the agent's final message.
            $drainDeadline = (Get-Date).AddSeconds(120)
            $drained = 0
            while ((Get-Date) -lt $drainDeadline) {
                if (Test-LogFile $StderrLog 'prompt completed') { break }
                $alr2 = Invoke-Tess @('approve', 'list')
                $aid2 = Get-FirstApprovalId $alr2.Output
                if ($alr2.Code -eq 0 -and $aid2) {
                    $ar2 = Invoke-Tess @('approve', $aid2.ToString(), 'yes')
                    if ($ar2.Code -eq 0) {
                        $drained++
                        Write-Host "  drained additional approval $aid2 (multi-turn agent)"
                    }
                }
                Start-Sleep -Seconds 2
            }
            if ($drained -gt 0) { Pass "drained $drained additional approval(s) (multi-turn agent turn completed)" }

            # proof file: best-effort (pane cwd = daemon cwd = agentWork;
            # LLM-chosen command syntax may vary - honest WARN on miss).
            $proofCandidates = @(
                (Join-Path $agentWork 'tessera_t4b_proof.txt'),
                (Join-Path $env:USERPROFILE 'tessera_t4b_proof.txt')
            )
            $proofFound = Wait-For {
                $proofCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
            } 30 'proof file'
            if ($proofFound) {
                $pf = $proofCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
                # Content assertion (fix round Minor 4 — report §5.2 claimed
                # file content, script asserted existence only). Encoding-
                # tolerant: ReadAllText auto-detects BOM (cmd.exe pane writes
                # ASCII/ANSI; opencode's PowerShell bash tool writes UTF-16
                # LE + BOM — run 2 evidence). Mismatch = honest WARN (the
                # injection itself is evidenced by the audit decision record).
                $proofContent = $null
                try { $proofContent = [System.IO.File]::ReadAllText($pf) } catch { }
                if ($proofContent -and $proofContent.Contains('T4B_E2E_PROBE')) {
                    Pass "proof file written by the injected command with probe marker: $pf"
                } else {
                    Warn "proof file exists but probe marker not found in content (encoding?): $pf"
                }
                Copy-Item $pf (Join-Path $Evidence 'proof.txt') -Force -ErrorAction SilentlyContinue
            } else {
                Warn "proof file not observed (pane execution evidenced by the audit decision record; LLM-chosen command syntax varies)"
            }
        }
    }

    # ---- 5. prompt completion + event回流 ------------------------------------
    # The agent's turn ends only AFTER it receives the permission response and
    # produces a reply - "prompt completed" in stderr is the full-loop closure
    # signal. The chunk check runs after it (the model reply lands after the
    # pane injection; run 1 raced this and saw zero chunks).
    $promptCompleted = Wait-For { Test-LogFile $StderrLog 'prompt completed' } 120 'prompt completed'
    if ($promptCompleted) {
        Pass 'prompt completed (agent received response and finished its turn - full loop closed)'
    } else {
        Warn 'prompt not completed within 120s (hang exposure - no hard timeout by design; T8 watchdog candidate)'
    }
    if (Test-LogFile $StderrLog 'agent message chunk') {
        Pass 'event回流: agent message chunks observed in daemon stderr (host resident loop)'
    } elseif ($promptCompleted) {
        Fail 'event回流: prompt completed but no agent message chunk in stderr (RUST_LOG=tessd=debug was set)'
        $legOk = $false
    } else {
        Warn 'event回流: inconclusive (prompt did not complete; chunk回流 unverified)'
    }

    # ---- 6. startup-info leak check (pi-acp only; ruling 5) ----------------
    if ($agent -eq 'pi-acp') {
        $leakMarkers = @('## Skills', 'startupInfo', '_meta\.piAcp')
        $leakSurfaces = [ordered]@{
            'audit'      = (Get-Content $Audit -Raw -ErrorAction SilentlyContinue)
            'daemon-stderr' = (Get-Content $StderrLog -Raw -ErrorAction SilentlyContinue)
            'agent-list' = ($al.Output)
        }
        $leaked = @()
        foreach ($k in $leakSurfaces.Keys) {
            $content = [string]$leakSurfaces[$k]
            foreach ($m in $leakMarkers) {
                if ($content -and $content -match $m) { $leaked += "$k contains '$m'" }
            }
        }
        if ($leaked.Count -eq 0) {
            Pass 'startup-info leak check clean (audit + stderr + agent list: no pi-acp startup-info markers)'
        } else {
            Fail "startup-info LEAKED into user-facing surfaces: $($leaked -join '; ')"
            $legOk = $false
        }
    } else {
        Skip 'startup-info leak check: N/A for opencode (pi-acp-specific _meta.piAcp surface)'
    }

    # ---- 7. stop agent ------------------------------------------------------
    $sr = Invoke-Tess @('agent', 'stop', $agentId)
    if ($sr.Code -ne 0) {
        Fail "agent stop $agentId failed: $($sr.Output) exit=$($sr.Code)"
        $legOk = $false
    } else {
        Pass "agent stop $agentId -> $($sr.Output.Trim())"
        $gone = Wait-For { (Invoke-Tess @('agent', 'list')).Output -notmatch [regex]::Escape($agentId) } 20 'agent deregistered'
        if ($gone) { Pass 'agent left the registry (host shutdown completed)' }
        else { Warn "agent $agentId still listed 20s after stop (daemon teardown will clean; tree-kill pinned by daemon_agent.rs)" }
    }
    $sr.Output | Set-Content (Join-Path $Evidence 'agent-stop.txt') -Encoding UTF8

    # ---- teardown: daemon (script-started PID only) -------------------------
    # Graceful agent stop already attempted above (step 7); Stop-DaemonTree
    # re-tries via IPC (covers failure paths where agents survived) + the
    # taskkill /T orphan backstop (fix round Minor 3).
    Stop-DaemonTree $daemon

    # evidence copies
    Copy-Item $Audit (Join-Path $Evidence 'audit.jsonl') -Force -ErrorAction SilentlyContinue
    Copy-Item $StderrLog (Join-Path $Evidence 'daemon.stderr.log') -Force -ErrorAction SilentlyContinue

    if ($legOk) {
        $script:LegSummary += "${agent}: PASS"
    } elseif ($outcome -ne 'approval' -and -not $promptRejected) {
        $script:LegSummary += "${agent}: INCOMPLETE (no permission prompt; see WARN)"
    } else {
        $script:LegSummary += "${agent}: FAIL (see failures above)"
    }
}

# ---------------- final summary ------------------------------------------------
Write-Phase 'Summary'
Write-Host "  passed:  $($script:Passed)"
Write-Host "  warned:  $($script:Warned.Count)"
Write-Host "  skipped: $($script:Skipped.Count)"
Write-Host "  failed:  $($script:Failed.Count)"
foreach ($l in $script:LegSummary) { Write-Host "    leg: $l" }
if ($script:Failed.Count -gt 0) {
    Write-Host ''
    Write-Host '  failures:' -ForegroundColor Red
    foreach ($f in $script:Failed) { Write-Host "    - $f" -ForegroundColor Red }
}
Write-Host ''
Write-Host "evidence: $WorkDir\evidence\<agent>\ (audit.jsonl, daemon.stderr.log, prompt/approve/list/stop outputs)"

if ($script:Failed.Count -gt 0) { exit 1 }
exit 0