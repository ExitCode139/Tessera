#requires -Version 5.1
<#
.SYNOPSIS
    Tessera Phase 0 exit-gate e2e closed-loop demo (Task 9, Steps 1-2).

.DESCRIPTION
    Reproducible demonstration of the full Phase 0 loop with a REAL MCP-client
    agent (Pi CLI + strata local model, per ruling R18):

      Phase 1  default-off  : a daemon WITHOUT --allow-injection exposes a
                              read-only toolset (no terminal.send_input) - S9.5.
      Phase 2  closed loop  : agent calls terminal.send_input -> pending
                              approval (ZERO injection while pending) -> user
                              runs "tess approve <id> yes" -> the command
                              executes in cmd.exe (proof file appears) -> full
                              audit chain (pending + decision entries).
      Phase 3  security     : no TCP/UDP endpoints for daemon PIDs (netstat),
                              no TcpListener/UdpSocket/std::net in crates/,
                              MCP proxy has no session/PTY imports,
                              silent-exec = 0.

    Hermetic: unique named pipes, audit logs under %TEMP%\tessera-e2e, proof
    file removed on exit. The script ONLY kills daemons it started itself and
    removes ONLY the two pi MCP registrations it owns ("tessera", "tessera-ro").

    NOTE (documented user-config change): the script registers/removes two
    entries in the global pi MCP config (~/.pi/agent/mcp.json) and runs one
    local-model agent prompt via "pi -p".

    cmd.exe cwd note: portable-pty's Windows backend falls back to USERPROFILE
    when no cwd is set (cmdbuilder.rs), so the injected command's relative
    proof path lands in $env:USERPROFILE deterministically. The proof file is
    named tessera_e2e_proof.txt and removed by this script on exit.

.PARAMETER Socket
    Named pipe for the injection daemon (default \\.\pipe\tessera-e2e-demo).
.PARAMETER RoSocket
    Named pipe for the read-only daemon (default \\.\pipe\tessera-e2e-ro).
.PARAMETER WorkDir
    Audit-log / scratch directory (default %TEMP%\tessera-e2e).
.PARAMETER AgentTimeoutSec
    Max seconds for the agent (pi) invocation (default 300).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\e2e_demo.ps1
#>
[CmdletBinding()]
param(
    [string]$Socket = '\\.\pipe\tessera-e2e-demo',
    [string]$RoSocket = '\\.\pipe\tessera-e2e-ro',
    [string]$WorkDir = (Join-Path $env:TEMP 'tessera-e2e'),
    [int]$AgentTimeoutSec = 300
)

# NOTE: ErrorActionPreference stays Continue on purpose. Under Windows
# PowerShell, "native.exe 2>&1" with EAP=Stop throws NativeCommandError when
# the native tool writes to stderr (tess/pi do). Exit codes and Test-Path are
# checked explicitly instead.

# ---------------------------------------------------------------- state ----
$RepoRoot   = Split-Path -Path $PSScriptRoot -Parent
$Tessd      = Join-Path $RepoRoot 'target\debug\tessd.exe'
$Tess       = Join-Path $RepoRoot 'target\debug\tess.exe'
$AuditLog   = Join-Path $WorkDir 'audit.jsonl'
$AuditRoLog = Join-Path $WorkDir 'audit-ro.jsonl'
$AgentOutFile = Join-Path $WorkDir 'agent-output.txt'
$ProofFile  = Join-Path $env:USERPROFILE 'tessera_e2e_proof.txt'
$PiNames    = @('tessera', 'tessera-ro')

$script:Daemons = @()      # PIDs this script started (cleanup kills these only)
$script:Passed  = 0
$script:Failed  = @()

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
    throw $Msg
}

function Invoke-Tess([string]$Sock, [string[]]$TessArgs) {
    $out = & $Tess --socket $Sock @TessArgs 2>&1
    return [pscustomobject]@{ Output = ($out | Out-String); Code = $LASTEXITCODE }
}

function Start-Daemon([string]$Sock, [string]$Audit, [bool]$AllowInjection) {
    $dlArgs = @('--socket', $Sock, '--audit-log', $Audit, 'daemon')
    if ($AllowInjection) { $dlArgs += '--allow-injection' }
    $errLog = Join-Path $WorkDir ((Split-Path $Audit -Leaf) + '.err.log')
    # -FilePath MUST be absolute: Start-Process with a relative -FilePath
    # ignores -WorkingDirectory (observed during demo development).
    $p = Start-Process -FilePath $Tessd -ArgumentList $dlArgs `
        -WorkingDirectory $WorkDir -RedirectStandardError $errLog `
        -WindowStyle Hidden -PassThru
    $script:Daemons += $p.Id
    return $p.Id
}

function Wait-Daemon([string]$Sock, [int]$TimeoutSec = 15) {
    for ($i = 0; $i -lt $TimeoutSec; $i++) {
        $r = Invoke-Tess $Sock @('status')
        if ($r.Code -eq 0 -and $r.Output -match 'daemon: running') { return $true }
        Start-Sleep -Seconds 1
    }
    return $false
}

function Get-ToolsLine([string]$PiListOutput, [string]$Name) {
    # pi mcp list format:
    #   <name>: connected, N tools (codemode, global)
    #     <command line>
    #     tools: tool.a, tool.b
    $lines = $PiListOutput -split "`r?`n"
    $inBlock = $false
    foreach ($l in $lines) {
        if ($l -match ('^' + [regex]::Escape($Name) + ': connected')) { $inBlock = $true; continue }
        if ($inBlock) {
            if ($l -match '^\s+tools:\s*(.+?)\s*$') { return $Matches[1] }
            if ($l -match '^\S') { $inBlock = $false }   # next server block starts
        }
    }
    return $null
}

function Invoke-Agent([string]$Prompt, [int]$TimeoutSec) {
    # Run pi in a background job so a hung model endpoint cannot wedge the demo.
    $piPath = (Get-Command pi -ErrorAction SilentlyContinue).Source
    $job = Start-Job -ScriptBlock {
        param($piExe, $p)
        & $piExe -p --no-session $p 2>&1 | Out-String
    } -ArgumentList $piPath, $Prompt
    if (-not (Wait-Job $job -Timeout $TimeoutSec)) {
        Stop-Job $job -ErrorAction SilentlyContinue
        $partial = Receive-Job $job -ErrorAction SilentlyContinue | Out-String
        Remove-Job $job -Force -ErrorAction SilentlyContinue
        Write-Host "  partial agent output:`n$partial"
        return $null
    }
    $out = Receive-Job $job
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    return $out
}

# ------------------------------------------------------------------ main ----
$rc = 1
try {
    Write-Host 'Tessera Phase 0 e2e demo (Task 9: Steps 1-2 closed loop)'
    Write-Host "repo:      $RepoRoot"
    Write-Host "pipes:     $Socket (injection) / $RoSocket (read-only)"
    Write-Host "workdir:   $WorkDir"

    # ---------------- Phase 0: prerequisites + hermetic reset -------------
    Write-Phase 'Phase 0: prerequisites + hermetic reset'

    $piPath = (Get-Command pi -ErrorAction SilentlyContinue).Source
    if (-not $piPath) { Fail 'pi CLI not found on PATH (required: Pi CLI + strata local model, ruling R18)' }
    Pass "pi CLI: $piPath"

    if (-not (Test-Path $Tessd) -or -not (Test-Path $Tess)) {
        Write-Host '  binaries missing - building tessd + tess ...'
        & cargo build -p tessd -p tess
        if ($LASTEXITCODE -ne 0) { Fail 'cargo build -p tessd -p tess failed' }
    }
    if (-not (Test-Path $Tessd) -or -not (Test-Path $Tess)) { Fail 'tessd.exe / tess.exe still missing after build' }
    Pass 'binaries present (target\debug\tessd.exe, tess.exe)'

    # strata endpoint: soft check (the demo needs it; fail the agent phase
    # naturally rather than here, so daemon/security phases can still run).
    # The endpoint requires auth (401 on anonymous GET) - any HTTP response
    # means "reachable"; pi holds the credentials itself.
    try {
        Invoke-WebRequest -Uri 'http://127.0.0.1:47831/v1/models' -TimeoutSec 3 -UseBasicParsing | Out-Null
        Pass 'strata local model endpoint reachable (127.0.0.1:47831)'
    } catch {
        if ($_.Exception -is [System.Net.WebException] -and $_.Exception.Response) {
            Pass "strata endpoint 127.0.0.1:47831 responded (HTTP $([int]$_.Exception.Response.StatusCode)) - reachable (auth required; pi holds credentials)"
        } else {
            Write-Host '  [WARN] strata endpoint 127.0.0.1:47831 not reachable - agent phase will likely fail' -ForegroundColor Yellow
        }
    }

    if (-not (Test-Path $WorkDir)) { New-Item -ItemType Directory -Path $WorkDir -Force | Out-Null }
    Remove-Item -Path (Join-Path $WorkDir '*') -Force -ErrorAction SilentlyContinue
    Remove-Item -Path $ProofFile -Force -ErrorAction SilentlyContinue
    Pass "workdir reset: $WorkDir (fresh audit logs, no stale proof file)"

    foreach ($s in @($Socket, $RoSocket)) {
        $r = Invoke-Tess $s @('status')
        if ($r.Code -eq 0) { Fail "daemon already running on $s - stop it first (this script only kills daemons it started)" }
    }
    Pass 'no foreign daemon on demo pipes'

    foreach ($n in $PiNames) { & pi mcp remove $n 2>&1 | Out-Null }
    Pass 'stale pi registrations removed (tessera, tessera-ro)'

    # ---------------- Phase 1: S9.5 default-off (read-only toolset) -------
    Write-Phase 'Phase 1: default-off - read-only toolset without --allow-injection (S9.5)'

    $roPid = Start-Daemon $RoSocket $AuditRoLog $false
    Pass "read-only daemon started (PID $roPid, NO --allow-injection)"
    if (-not (Wait-Daemon $RoSocket)) { Fail "read-only daemon not ready on $RoSocket" }
    Pass 'read-only daemon IPC ready'

    $r = Invoke-Tess $RoSocket @('sessions')
    if ($r.Output -notmatch 'pane-1') { Fail "tess sessions did not list pane-1: $($r.Output)" }
    Pass 'tess sessions lists pane-1'

    & pi mcp add tessera-ro -- $Tessd --socket $RoSocket mcp 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail 'pi mcp add tessera-ro failed' }
    Pass 'pi MCP server "tessera-ro" registered (global config - documented change)'

    $roList = & pi mcp list 2>&1 | Out-String
    if ($roList -notmatch 'tessera-ro: connected') { Fail "tessera-ro not connected via pi: $roList" }
    $roTools = Get-ToolsLine $roList 'tessera-ro'
    if (-not $roTools) { Fail 'no tools line for tessera-ro in pi mcp list output' }
    if ($roTools -match 'terminal\.send_input') { Fail "S9.5 violated: send_input exposed without --allow-injection: $roTools" }
    if ($roTools -notmatch 'session\.list') { Fail "unexpected read-only toolset: $roTools" }
    Pass "read-only toolset (S9.5 default-off OK): $roTools"

    $tcp = @(Get-NetTCPConnection -OwningProcess $roPid -ErrorAction SilentlyContinue)
    $udp = @(Get-NetUDPEndpoint -OwningProcess $roPid -ErrorAction SilentlyContinue)
    if ($tcp.Count -gt 0 -or $udp.Count -gt 0) { Fail "read-only daemon has network endpoints (TCP=$($tcp.Count) UDP=$($udp.Count))" }
    Pass "no TCP/UDP endpoints for read-only daemon PID $roPid (named-pipe IPC only)"

    Stop-Process -Id $roPid -Force -ErrorAction SilentlyContinue
    $script:Daemons = @($script:Daemons | Where-Object { $_ -ne $roPid })
    Pass 'read-only daemon stopped'

    # ---------------- Phase 2: closed loop with real agent ----------------
    Write-Phase 'Phase 2: closed loop - real agent (Pi + strata) inject -> approve -> execute'

    $injPid = Start-Daemon $Socket $AuditLog $true
    Pass "injection daemon started (PID $injPid, --allow-injection)"
    if (-not (Wait-Daemon $Socket)) { Fail "injection daemon not ready on $Socket" }

    $r = Invoke-Tess $Socket @('sessions')
    if ($r.Output -notmatch 'pane-1') { Fail "tess sessions did not list pane-1: $($r.Output)" }
    Pass 'tess sessions lists pane-1'

    & pi mcp add tessera -- $Tessd --socket $Socket mcp 2>&1 | Out-Null
    if ($LASTEXITCODE -ne 0) { Fail 'pi mcp add tessera failed' }
    $injList = & pi mcp list 2>&1 | Out-String
    if ($injList -notmatch 'tessera: connected') { Fail "tessera not connected via pi: $injList" }
    $injTools = Get-ToolsLine $injList 'tessera'
    if (-not $injTools -or $injTools -notmatch 'terminal\.send_input') { Fail "terminal.send_input missing from agent toolset: $injTools" }
    Pass "agent toolset: $injTools"

    # Nonce + proof command. Relative proof name: cmd.exe cwd is USERPROFILE
    # (portable-pty Windows fallback), so the proof lands in $env:USERPROFILE
    # deterministically; removed by cleanup. The trailing literal backslash-r
    # in the prompt is a CR escape the model must copy into the tool argument
    # (cmd.exe does not execute on LF alone).
    $nonce  = [guid]::NewGuid().ToString('N').Substring(0, 12).ToUpper()
    $prompt = 'You are connected to the tessera MCP server. Call the terminal.send_input tool NOW by actually invoking it - do not just describe it. Use these exact arguments: pane = pane-1, and text = the exact string shown below, copied character-for-character including the trailing backslash-r which is a carriage return (Enter key) required to run the command: echo ' + $nonce + ' > tessera_e2e_proof.txt\r'

    Write-Host "  nonce: $nonce"
    Write-Host "  invoking agent (pi -p --no-session, timeout ${AgentTimeoutSec}s) ..."
    $agentOut = Invoke-Agent $prompt $AgentTimeoutSec
    if ($null -eq $agentOut) { Fail "agent invocation timed out after ${AgentTimeoutSec}s" }
    ($agentOut | Out-String) | Out-File -FilePath $AgentOutFile -Encoding utf8
    Pass "agent ran (full output saved: $AgentOutFile)"

    # Pending approval must exist (agent actually invoked terminal.send_input).
    $r = Invoke-Tess $Socket @('approve', 'list')
    Write-Host ($r.Output.Trim())
    $m = [regex]::Match($r.Output, '(?m)^\s*(\d+)\s+\S+')
    if (-not $m.Success) {
        $head = (($agentOut | Out-String) -split "`n" | Select-Object -First 5) -join ' '
        Fail "no pending approval - agent did not call terminal.send_input (pi output: $head)"
    }
    $approvalId = $m.Groups[1].Value
    Pass "agent created pending approval #$approvalId via MCP (input NOT injected yet)"

    # Zero injection while pending (silent-exec = 0).
    if (Test-Path $ProofFile) { Fail "proof file exists WHILE PENDING - silent-exec violation: $ProofFile" }
    Pass 'zero injection while pending (proof file absent) - silent-exec = 0'

    # Pending audit entry: decision=null, command contains nonce, ends with a
    # REAL CR (JSON \r escape), not a literal backslash-r.
    $entries = @(Get-Content $AuditLog | Where-Object { $_.Trim() } | ForEach-Object { $_ | ConvertFrom-Json })
    $pending = $entries | Where-Object { -not $_.PSObject.Properties['record'] -and $null -eq $_.decision -and $_.command -like "*$nonce*" } | Select-Object -First 1
    if (-not $pending) { Fail 'no pending audit entry (decision=null, nonce in command) in audit log' }
    if (-not $pending.command.EndsWith([string][char]13)) {
        Fail "pending command does not end with a real CR (agent sent literal backslash-r?): '$($pending.command)'"
    }
    Pass 'audit pending entry recorded (decision=null, command ends with real CR)'

    # User approves via CLI (the only resolve path; MCP has no resolve tool).
    $r = Invoke-Tess $Socket @('approve', $approvalId, 'yes')
    if ($r.Code -ne 0) { Fail "tess approve $approvalId yes failed: $($r.Output)" }
    Pass "user approved via CLI: tess approve $approvalId yes"

    # Proof file appears -> the command executed in cmd.exe.
    $executed = $false
    for ($i = 0; $i -lt 15; $i++) {
        if (Test-Path $ProofFile) { $executed = $true; break }
        Start-Sleep -Seconds 1
    }
    if (-not $executed) { Fail "proof file never appeared: $ProofFile (injected command did not execute)" }
    $content = Get-Content $ProofFile -Raw
    if ($content -notmatch [regex]::Escape($nonce)) { Fail "proof content lacks nonce: '$content'" }
    Pass "command EXECUTED - proof file created, content contains nonce: '$($content.Trim())'"

    # Decision audit entry closes the chain.
    $entries = @(Get-Content $AuditLog | Where-Object { $_.Trim() } | ForEach-Object { $_ | ConvertFrom-Json })
    $decision = $entries | Where-Object { -not $_.PSObject.Properties['record'] -and $_.decision -eq 'approve' -and $_.command -like "*$nonce*" } | Select-Object -First 1
    if (-not $decision) { Fail 'no decision=approve audit entry with nonce' }
    Pass 'audit decision entry recorded (approve) - full chain: pending + decision'

    # Read-only calls are audited as ToolCallEntry (the script's own tess CLI
    # calls go through the same IPC read-only arms).
    $toolCalls = @($entries | Where-Object { $_.record -eq 'tool_call' })
    if ($toolCalls.Count -lt 1) { Fail 'no ToolCallEntry (record=tool_call) in audit log' }
    Pass "read-only calls audited as ToolCallEntry ($($toolCalls.Count): $(($toolCalls | ForEach-Object { $_.tool }) -join ', '))"

    # ---------------- Phase 3: security assertions (Step 3 / S9.5) --------
    Write-Phase 'Phase 3: security assertions (S9.5 invariants)'

    $tcp = @(Get-NetTCPConnection -OwningProcess $injPid -ErrorAction SilentlyContinue)
    $udp = @(Get-NetUDPEndpoint -OwningProcess $injPid -ErrorAction SilentlyContinue)
    if ($tcp.Count -gt 0 -or $udp.Count -gt 0) { Fail "injection daemon has network endpoints (TCP=$($tcp.Count) UDP=$($udp.Count))" }
    Pass "no TCP/UDP endpoints for injection daemon PID $injPid (named pipe only)"

    $rsFiles = Get-ChildItem -Path (Join-Path $RepoRoot 'crates') -Recurse -Filter '*.rs'
    $netHits = @($rsFiles | Select-String -Pattern 'TcpListener|UdpSocket|std::net')
    if ($netHits.Count -gt 0) { Fail "TCP/UDP code found in crates/: $(($netHits | Select-Object -First 3 | ForEach-Object { $_.Path }) -join '; ')" }
    Pass 'no TcpListener/UdpSocket/std::net in crates/ (IPC = named pipe / unix socket only)'

    $proxyHits = @(Select-String -Path (Join-Path $RepoRoot 'crates\tessd\src\mcp_proxy.rs') -Pattern 'use\s+(crate::)?session::|\bpty\b|portable_pty' -CaseSensitive)
    if ($proxyHits.Count -gt 0) { Fail "mcp_proxy.rs imports session/PTY: $(($proxyHits | ForEach-Object { $_.Line }) -join '; ')" }
    Pass 'mcp_proxy.rs has no session/PTY imports (agent process holds no PTY handle - IPC only)'

    Pass 'injection only via approval bridge + audit (Phase 2: pending -> approve -> execute)'
    Pass 'allow_injection default false (Phase 1: read-only toolset without the flag)'
    Pass 'silent-exec = 0 (proof file absent while pending, present only after approve)'

    $rc = 0
} catch {
    Write-Host ''
    Write-Host "DEMO FAILED: $_" -ForegroundColor Red
} finally {
    # Cleanup: kill only daemons this script started; remove only its pi
    # registrations; remove the proof file. Audit logs are kept as evidence.
    foreach ($d in $script:Daemons) {
        Stop-Process -Id $d -Force -ErrorAction SilentlyContinue
    }
    if (Get-Command pi -ErrorAction SilentlyContinue) {
        foreach ($n in $PiNames) { & pi mcp remove $n 2>&1 | Out-Null }
    }
    Remove-Item -Path $ProofFile -Force -ErrorAction SilentlyContinue
    Write-Host ''
    Write-Host '== summary =='
    Write-Host "  checks passed: $($script:Passed)"
    Write-Host "  artifacts:     $AuditLog"
    Write-Host "                 $AuditRoLog"
    Write-Host "                 $AgentOutFile"
    if ($script:Failed.Count -eq 0) {
        Write-Host '  RESULT: PASS - Phase 0 closed loop demonstrated end-to-end (silent-exec = 0)' -ForegroundColor Green
    } else {
        Write-Host '  RESULT: FAIL' -ForegroundColor Red
        foreach ($f in $script:Failed) { Write-Host "    - $f" }
    }
}
exit $rc