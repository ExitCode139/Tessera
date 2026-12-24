# Phase 0 Spike Results — OSC 133 × tmux data path (Task 0, 风险 8)

**Date:** 2026-12-24 (UTC) · **Environment:** WSL2 Ubuntu 26.04.1, tmux 3.6, bash 5.3.9, Linux 6.18.58.1-microsoft-standard-WSL2, Python 3.14.4
**Question:** when a shell inside a tmux pane emits OSC 133 shell-integration markers, do the marker bytes survive tmux's readback channels (capture-pane / pipe-pane / control-mode `%output`)?
**Reproduce:** scripts embedded below; run via
`wsl -d Ubuntu -u root -- bash -c "tr -d '\r' < <script-path> > /tmp/spike.sh && bash /tmp/spike.sh"`

## CONCLUSION: PASS — tmux path viable; TmuxBackend stays on the main route

Risk 8 does **not** force the route review (design doc §8). OSC 133 markers survive the
injection → pane → readback path on both stream channels, losslessly:

| Readback channel | OSC 133 survives? | Form observed |
|---|---|---|
| **control mode `%output`** (TmuxBackend's path) | **YES — lossless, recoverable** | octal-escaped wire form: `\033]133;A\033\134` (see §4) |
| **`pipe-pane`** | **YES — raw, byte-identical** | exact emitted bytes, no transformation (see §3) |
| `capture-pane -p -e -J` | **NO** | markers consumed by tmux's parser; `-e` re-renders only text/background attributes (see §2) |

Test matrix (all combinations exercised): markers `A`, `B`, `C`, `D;0`, `D;3` (≥2 types ✓);
terminators ST (`ESC \`) **and** BEL (`\a`) ✓; exit codes 0 and nonzero ✓; two injection styles:
(a) direct `printf` burst (`direct.sh`), (b) real bash integration (`PROMPT_COMMAND` + `PS1` hooks,
`integration.sh`) ✓; commands run: `direct.sh 0`, `direct.sh 3`, `ls`, `echo` ✓.

## 1. Baseline — markers exactly as emitted (outside tmux)

`bash direct.sh 0 | od -c` (the test signal itself is correct):

```
0000000 033   ]   1   3   3   ;   A 033   \ 033   ]   1   3   3   ;   B
0000020  \a 033   ]   1   3   3   ;   C 033   \ 033   ]   1   3   3   ;
0000040   D   ;   0 033   \   D   I   R   E   C   T   -   M   A   R   K
0000060   E   R   S   -   S   E   N   T       r   c   =   0  \n
```

`xxd` confirms hex `1b 5d 31 33 33 3b 41 1b 5c` = `ESC ] 1 3 3 ; A ESC \`, etc.

## 2. `capture-pane` — FAIL (expected; not a blocker)

After running both `direct.sh` commands and `ls` in the pane (integration loaded), byte scan of
`tmux capture-pane -p -e -J` output: **every pattern count = 0** — no raw `ESC]133`, no octal
wire form, not even the substring `133;` anywhere. The `-e` capture does contain *attribute*
escapes, proving `-e` works and OSC 133 specifically is dropped:

```
^[[1m^[[32mroot@DESKTOP-HFNBDFD:/tmp/osc133-spike# ^[[0mbash /tmp/osc133-spike/direct.sh 0
DIRECT-MARKERS-SENT rc=0
```

tmux's input parser (`input.c: input_osc_133`) *consumes* OSC 133 to set internal grid-line flags
(`GRID_LINE_START_PROMPT`/`START_COMMAND`/`START_OUTPUT`/`END_OUTPUT`) and fires pane events, but
never re-emits the bytes; `capture-pane -e` re-renders from the grid (attributes only).
**Note:** `capture-pane -F` (line-flags display) does **not exist in tmux 3.6** — probe returned
`command capture-pane: unknown flag -F`; it is a master-branch addition. capture-pane is
unsuitable for marker parsing on 3.6; not needed since the stream channels pass.

## 3. `pipe-pane` — PASS (raw bytes, byte-identical)

**Correction to brief:** tmux 3.6 `pipe-pane` flags are `[-IOo]` — there is **no `-e` flag**
(probe: `command pipe-pane: unknown flag -e`). `-O` connects the shell-command's *stdin* to pane
output (the default direction); the argument is a **shell command**, so logging is
`pipe-pane -t <pane> -O 'cat > <file>'`.

Round 2 (`integration.sh` fixed, full `133;` payloads) capture — raw stream around first marker:

```
b'spike2\x1b\\\x1b]133;A\x1b\\\x1b]133;B\x07\x1b]133;C\x1b\\\x1b]133;D;0\x1b\\DIRECT-MARKERS-SENT rc='
```

Byte-scan counts (round 2, 1467-byte capture): `A/ST`=4, `B/BEL`=2, `C/ST`=2, `D;0/ST`=2,
`D;3/ST`=2, any `ESC]133`=14 — every marker type, both terminators, both exit codes, **and the
hook-generated markers** (prompt `D;rc`+`A`, PS1-embedded `B`) all present, raw and untransformed.
Round 1 (direct-printf only) independently confirmed: A/ST=2, B/BEL=2, C/ST=2, D;0=1, D;3=1.

This matches tmux source: `window.c: window_pane_read_callback` writes the pane's **raw pty byte
stream** to the pipe (`bufferevent_write(wp->pipe_event, new_data, new_size)`) — no escaping, no
re-rendering. pipe-pane is the simplest lossless channel (continuous stream; no event splitting).

## 4. Control mode `%output` — PASS (the TmuxBackend path; lossless but octal-escaped)

Driver: `tmux -C attach -t cm` over a FIFO; commands driven with one-line
`send-keys -t cm "bash .../direct.sh 0" Enter` (round 1's split `send-keys`/`Enter` lines caused
`parse error: unknown command: Enter` and no command execution — methodology note, fixed in round 2).

Observed wire lines (excerpt, `cat -v` of the 2996-byte control stream):

```
%output %0 bash /tmp/osc133-spike2/direct.sh 0\015\012\033[?2004l\015
%output %0 \033]3008;start=1634bcf7-...;type=command;cwd=/tmp/osc133-spike2\033\134
%output %0 \033]133;A\033\134\033]133;B\007\033]133;C\033\134
%output %0 \033]133;D;0\033\134DIRECT-MARKERS-SENT rc=0\015\012
%output %0 \033]133;D;0\033\134\033]133;A\033\134
%output %0 \033[?2004h\033[1;32mroot@DESKTOP-HFNBDFD:/tmp/osc133-spike2# \033[0m\033]133;B\033\134\033[K
%output %0 \033]133;D;3\033\134\033]133;A\033\134
%output %0 \033]3008;end=2d53146c-...;exit=failure;status=3\033\134
```

**Encoding** (man page: "`%output` value escapes non-printable characters and backslash as octal
`\xxx`"; source `control.c: control_append_data`: bytes `< 0x20` or `== 0x5c` → `\%03o`):

| byte | wire form | | byte | wire form |
|---|---|---|---|---|
| ESC (0x1b) | `\033` | | CR (0x0d) | `\015` |
| BEL (0x07) | `\007` | | LF (0x0a) | `\012` |
| `\` (0x5c) | `\134` | | printable | literal |

**Round-trip proof** — decoding `\ooo` octal escapes from the stream recovers every raw marker
exactly (counts vs. emissions):

```
after decoding \ooo escapes:  A/ST=5  B/BEL=2  C/ST=2  D;0/ST=3  D;3/ST=2
decoded line example: '%output %0 \x1b]133;A\x1b\\\x1b]133;B\x07\x1b]133;C\x1b\\'
```

(A/ST=5 = 2 direct + 3 hook prompts; D;0=3 = direct0 + hook-after-direct0 + hook-after-echo;
D;3=2 = direct3 + hook-after-direct3. Perfect accounting — the path is lossless.)
Note: ST's backslash travels as `\134`, not `\\`; a decoder needs only the `\ooo` rule.

**Parsing caveats for Task 4 (all observed in evidence above):**
1. **Bursts split across `%output` lines** — one `printf` burst of A+B+C+D arrived as
   `\033]133;A...B` on one line and `C...D` on the next (`control.c` flushes at buffer limits,
   splitting at arbitrary byte offsets). The parser must carry a buffer across `%output` events;
   a single OSC sequence *can* be split mid-sequence.
2. **Typed input echo appears** in the stream (`%output %0 bash .../direct.sh 0\015\012`) — skip
   or tolerate the echo region between markers.
3. **Foreign OSC/CSI noise interleaves** — OSC 3008 telemetry (see §5), `?2004h/l` bracketed
   paste, SGR colors. Scan specifically for `ESC]133;` and ignore everything else.
4. Notifications (`%session-changed`, `%exit`, …) never occur inside `%begin`/`%end` blocks
   (tmux defers them); `%output` lines are self-contained (all control chars escaped, no raw LFs).
5. A control client that falls behind is killed with exit message `too far behind` — consume promptly.

## 5. Incidental findings (affect Task 4 design, not the verdict)

- **systemd OSC 3008 "Hierarchical Context Signalling"** (UAPI.15 spec): Ubuntu 26.04 ships
  `/etc/profile.d/80-systemd-osc-context.sh`, which hooks `PROMPT_COMMAND` (array append) and
  `PS0` to emit per-command telemetry (`start=<uuid>;machineid=…;exit=success|failure;status=N`).
  tmux panes here are **login shells** (probe: `shopt -q login_shell` → on), so it is always
  active. Consequences: (a) the pane stream contains competing OSC sequences the parser must
  ignore; (b) shell-integration injection must coexist with these hooks.
- **bash 5.3 `PROMPT_COMMAND` array semantics** (probe): `PROMPT_COMMAND=(a b); PROMPT_COMMAND=x`
  → `([0]="x" [1]="b")` — a scalar assignment overwrites **index 0 only**. The systemd script
  deliberately leaves an empty slot at index 0 ("Leave an empty spot to handle this gracefully"),
  so a scalar-assigning integration coexists safely (probe after sourcing:
  `([0]="__osc133_prompt" [1]="__systemd_osc_context_precmdline")`). Safest injection for
  Tessera: append (`PROMPT_COMMAND+=(…)`) or use `PS0`/`DEBUG`-trap style hooks.
- **tmux natively parses OSC 133** (`input.c: input_osc_133`, both ST and BEL terminators): sets
  grid-line flags and fires pane events `pane-shell-prompt` (on `;A`), `pane-command-started`
  (on `;C`), `pane-command-finished` (on `;D`, payload includes `command_status` = exit code,
  `command_duration`, `command_line`). These are usable via `set-hook` + `run-shell` as an
  alternative *structured* feed — worth prototyping in Task 4 alongside the byte path; the
  copy-mode commands `next-prompt`/`previous-prompt`/`pipe-p` already rely on it. (The
  `capture-pane -F` flag that exposes the line flags is master-only, absent in 3.6.)
- `allow-passthrough` (DCS `ESC Ptmux;…`) is a separate mechanism, not implicated here.

## 6. Route implication

**PASS → TmuxBackend remains the main path** (design doc §4.3 data path confirmed; §8 route
review not triggered by risk 8). TmuxBackend requirements distilled from the evidence:

1. Read pane output via control mode `%output` (or `pipe-pane` to a file/process for the simplest
   lossless feed); parse `%output %<pane-id> <value>` lines.
2. Unescape octal `\ooo` (bytes < 0x20 and 0x5c) before OSC scanning; carry a buffer across
   `%output` events (mid-sequence splits possible).
3. Scan for `ESC]133;<A|B|C|D>` with ST/BEL terminators; ignore echo, foreign OSCs (3008, 7, …),
   and CSI noise; assemble command blocks from A/B/C/D + exit code.
4. Inject shell integration array-safely (coexist with systemd's OSC 3008 hooks).
5. Optional enhancement for Task 4: tmux pane events (`pane-command-finished` carries the exit
   status natively) via `set-hook` as a cross-check or alternative structured feed.

## 7. Full spike scripts (reproducibility)

### Round 1 — `osc133_spike.sh` (baseline, capture-pane, pipe-pane; control-mode phase had the split-line driver bug)

```bash
#!/bin/bash
# ============================================================================
# OSC 133 x tmux data-path spike — Tessera Phase 0, Task 0 (risk 8)
#
# Question: when a shell inside a tmux pane emits OSC 133 shell-integration
# markers, do the marker bytes survive tmux's readback channels?
#   [2] capture-pane -p -e -J   (screen re-render)
#   [3] pipe-pane -O 'cat >file' (pane output stream -> shell command)
#   [4] control mode %output     (the path TmuxBackend will use)
#
# Markers tested (>=2 types, both terminators, exit codes 0 and 3):
#   ESC ] 133 ; A ST   prompt start        ESC ] 133 ; B BEL  prompt end
#   ESC ] 133 ; C ST   output start        ESC ] 133 ; D;<rc> ST  exit status
# Plus a real bash integration (PROMPT_COMMAND + PS1 hooks).
#
# Run in WSL as root: bash /tmp/spike.sh   (CRLF stripped beforehand)
# ============================================================================
set -u
export LC_ALL=C

W=/tmp/osc133-spike
rm -rf "$W"; mkdir -p "$W"
cd "$W" || exit 1

echo "=============================================================="
echo " OSC 133 x tmux data-path spike ($(date -u +%FT%TZ))"
echo "=============================================================="
echo
echo "=== [0] environment ==="
tmux -V
bash --version | head -1
uname -sr
python3 --version 2>&1

tmux kill-server 2>/dev/null
sleep 0.3

# --- fixtures ---------------------------------------------------------------
cat > direct.sh <<'DIRECT'
#!/bin/bash
# Emits every OSC 133 marker type with both terminators, then exits with $1.
# usage: direct.sh <exitcode>
printf '\033]133;A\033\\'         # A  prompt-start,    ST terminator
printf '\033]133;B\a'             # B  prompt-end,      BEL terminator
printf '\033]133;C\033\\'         # C  output-start,    ST terminator
printf '\033]133;D;%d\033\\' "$1" # D;rc exit-status,   ST terminator
printf 'DIRECT-MARKERS-SENT rc=%s\n' "$1"
exit "$1"
DIRECT

cat > integration.sh <<'INTEG'
# Minimal bash OSC 133 shell integration (ST-terminated markers).
# D;<rc> + A emitted by PROMPT_COMMAND (before prompt is drawn);
# B emitted at end of PS1 (after prompt text, before command line).
# C is covered by direct.sh (plain bash has no clean pre-output hook).
__osc133() { printf '\033]%s\033\\' "$1"; }
__osc133_prompt() {
  local rc=$?
  __osc133 "D;$rc"
  __osc133 "A"
}
PROMPT_COMMAND=__osc133_prompt
PS1='\[\e[1;32m\]\u@\h:\w\$ \[\e[0m\]\[\e]133;B\e\\\]'
INTEG
# NOTE (round-2 correction): the __osc133 call above passes "D;$rc"/"A" but the
# function omits the "133;" prefix, emitting invalid OSC D;0 / OSC A. The B
# marker inside PS1 was correct. Fixed in round 2 (integration.sh below).

# --- byte inspector ----------------------------------------------------------
inspect() {
  python3 - "$1" "$2" <<'PY'
import sys
path, label = sys.argv[1], sys.argv[2]
data = open(path, 'rb').read()
pats = [
    (b'\x1b]133;A\x1b\\',   'RAW  A/ST   ESC ]133;A ESC-backslash'),
    (b'\x1b]133;B\x07',     'RAW  B/BEL  ESC ]133;B BEL'),
    (b'\x1b]133;C\x1b\\',   'RAW  C/ST   ESC ]133;C ESC-backslash'),
    (b'\x1b]133;D;0\x1b\\', 'RAW  D;0/ST ESC ]133;D;0 ESC-backslash'),
    (b'\x1b]133;D;3\x1b\\', 'RAW  D;3/ST ESC ]133;D;3 ESC-backslash'),
    (b'\x1b]133',           'RAW  any ESC ]133 prefix'),
    (b'\\033]133;A\\033\\\\', 'OCT  A/ST   \033]133;A\033\\ (wire form)'),
    (b'\\033]133;B\\007',   'OCT  B/BEL  \033]133;B\007 (wire form)'),
    (b'\\033]133;C\\033\\\\', 'OCT  C/ST   \033]133;C\033\\ (wire form)'),
    (b'\\033]133;D;0\\033\\\\', 'OCT  D;0    \033]133;D;0\033\\ (wire form)'),
    (b'\\033]133;D;3\\033\\\\', 'OCT  D;3    \033]133;D;3\033\\ (wire form)'),
    (b'\\033]133',          'OCT  any \033]133 wire prefix'),
    (b']133;',              'ANY  "]133;" substring (either form)'),
]
print(f'--- inspect: {label} :: {path} ({len(data)} bytes) ---')
for pat, name in pats:
    print(f'  {name:48s} count={data.count(pat)}')
i = data.find(b'133;')
if i >= 0:
    lo = max(0, i - 16)
    print(f'  context around first "133;" @ offset {i}: {data[lo:i+24]!r}')
else:
    print('  no "133;" substring anywhere in file')
PY
}

# ============================================================================
echo
echo "=== [1] baseline: markers exactly as emitted by printf (outside tmux) ==="
echo "--- bash direct.sh 0 | od -c ---"
bash direct.sh 0 | od -c | head -6
echo "--- bash direct.sh 3 | xxd ---"
bash direct.sh 3 | xxd | head -6

# ============================================================================
echo
echo "=== [2] channel: capture-pane ==="
tmux new-session -d -s spike -x 80 -y 24
sleep 0.5
tmux send-keys -t spike 'source /tmp/osc133-spike/integration.sh; clear' Enter
sleep 0.8
tmux send-keys -t spike 'bash /tmp/osc133-spike/direct.sh 0' Enter
sleep 1.0
tmux send-keys -t spike 'bash /tmp/osc133-spike/direct.sh 3' Enter
sleep 1.0
tmux send-keys -t spike 'ls' Enter
sleep 0.8
tmux capture-pane -p -e -J -t spike > cap_e.txt 2>cap_e.err || { echo "capture-pane -e FAILED:"; cat cap_e.err; }
tmux capture-pane -p -J -t spike > cap_plain.txt 2>cap_plain.err || true
tmux capture-pane -p -J -F '#{line_flags}' -t spike > cap_flags.txt 2>cap_flags.err || true
echo "--- screen content as rendered (capture-pane -p -e -J, cat -v) ---"
cat -v cap_e.txt
echo "--- byte inspection: capture-pane -e ---"
inspect cap_e.txt "capture-pane -p -e -J"
echo "--- byte inspection: capture-pane plain ---"
inspect cap_plain.txt "capture-pane -p -J"
if [ -s cap_flags.txt ]; then
  echo "--- capture-pane -F '#{line_flags}' (tmux's own OSC-133 line marks) ---"
  cat cap_flags.txt
else
  echo "--- capture-pane -F failed: ---"; cat cap_flags.err
fi

# ============================================================================
echo
echo "=== [3] channel: pipe-pane ==="
rm -f pipe_raw.log
# NOTE: brief suggested 'pipe-pane -O -e <file>'; tmux 3.6 pipe-pane flags are
# [-IOo] only (no -e; -e is a capture-pane flag). The arg is a SHELL COMMAND
# whose stdin receives pane output, so logging is 'cat > file'.
if tmux pipe-pane -t spike -O -e "$W/pipe_raw.log" 2>pipe_e_flag.err; then
  echo "pipe-pane -O -e ACCEPTED (unexpected on 3.6)"
else
  echo "pipe-pane -O -e rejected: $(cat pipe_e_flag.err)"
  if tmux pipe-pane -t spike -O "cat > $W/pipe_raw.log" 2>pipe.err; then
    echo "pipe started: pipe-pane -t spike -O 'cat > $W/pipe_raw.log'"
  else
    echo "pipe-pane FAILED: $(cat pipe.err)"
  fi
fi
sleep 0.3
tmux send-keys -t spike 'bash /tmp/osc133-spike/direct.sh 0' Enter
sleep 1.0
tmux send-keys -t spike 'bash /tmp/osc133-spike/direct.sh 3' Enter
sleep 1.0
tmux send-keys -t spike 'ls' Enter
sleep 0.8
tmux pipe-pane -t spike   # close pipe (cat gets EOF, flushes)
sleep 1.0
echo "--- pipe-pane capture: od -c (first 40 lines) ---"
od -c pipe_raw.log | head -40
echo "--- pipe-pane byte inspection ---"
inspect pipe_raw.log "pipe-pane -O 'cat > file'"

# ============================================================================
echo
echo "=== [4] channel: control mode (tmux -C) — the TmuxBackend path ==="
tmux new-session -d -s cm -x 80 -y 24
sleep 0.5
tmux send-keys -t cm 'source /tmp/osc133-spike/integration.sh; clear' Enter
sleep 0.8

FIFO="$W/cm.fifo"
rm -f "$FIFO" "$W/cm.raw"
mkfifo "$FIFO"
tmux -C attach -t cm < "$FIFO" > "$W/cm.raw" 2>&1 &
CM_PID=$!
sleep 0.3
exec 3>"$FIFO"
sleep 0.7
# BUG (fixed in round 2): send-keys and Enter were split across two lines;
# control mode parses each line as a command, so "Enter" alone errored and no
# command ever ran. Correct form (one line):
#   printf 'send-keys -t cm "bash /tmp/osc133-spike/direct.sh 0" Enter\n' >&3
printf 'send-keys -t cm "bash /tmp/osc133-spike/direct.sh 0"\n' >&3
printf 'Enter\n' >&3
sleep 1.5
printf 'send-keys -t cm "bash /tmp/osc133-spike/direct.sh 3"\n' >&3
printf 'Enter\n' >&3
sleep 1.5
printf 'send-keys -t cm "echo CM-PROBE-DONE"\n' >&3
printf 'Enter\n' >&3
sleep 1.0
printf 'kill-server\n' >&3
sleep 0.5
exec 3>&-
wait "$CM_PID" 2>/dev/null
echo "--- cm.raw size: $(wc -c < "$W/cm.raw") bytes ---"
echo "--- cm.raw first 60 lines (cat -v) ---"
cat -v "$W/cm.raw" | head -60
echo "--- control-mode byte inspection (raw file) ---"
inspect "$W/cm.raw" "control-mode %output stream"
echo "--- decode octal escapes in %output values (prove round-trip) ---"
python3 - "$W/cm.raw" <<'PY'
import sys, re
data = open(sys.argv[1], 'rb').read().decode('latin-1')
def unescape(m):
    return chr(int(m.group(1), 8))
decoded = re.sub(r'\\([0-7]{3})', unescape, data).replace('\\\\', '\\')
hits = 0
for line in decoded.split('\n'):
    if '133;' in line:
        hits += 1
        if hits <= 12:
            print('  DECODED:', repr(line[:220]))
print(f'  decoded lines containing "133;": {hits}')
PY

# ============================================================================
echo
echo "=== [5] cleanup ==="
tmux kill-server 2>/dev/null
tmux list-sessions 2>&1 | head -2
echo "spike artifacts kept in $W"
echo "=== spike done ==="
```

### Round 2 — `osc133_spike2.sh` (fixed integration + one-line control-mode driver; authoritative control-mode and pipe-pane evidence)

```bash
#!/bin/bash
# ============================================================================
# OSC 133 x tmux spike — ROUND 2 (fixes):
#   [A] integration.sh bug: A/D markers missing "133;" payload prefix
#   [B] control mode: send-keys + Enter must be ONE line (round 1 split them
#       across lines -> "parse error: unknown command: Enter", commands never ran)
#   [C] probe: what does PROMPT_COMMAND/PS0 contain after sourcing integration
#       (systemd 80-systemd-osc-context.sh also hooks them -> OSC 3008 noise)
# ============================================================================
set -u
export LC_ALL=C

W=/tmp/osc133-spike2
rm -rf "$W"; mkdir -p "$W"
cd "$W" || exit 1

echo "=== round 2 ($(date -u +%FT%TZ)) ==="
tmux kill-server 2>/dev/null
sleep 0.3

cat > direct.sh <<'DIRECT'
#!/bin/bash
printf '\033]133;A\033\\'
printf '\033]133;B\a'
printf '\033]133;C\033\\'
printf '\033]133;D;%d\033\\' "$1"
printf 'DIRECT-MARKERS-SENT rc=%s\n' "$1"
exit "$1"
DIRECT

# FIXED integration: full "133;<marker>" payloads, ST-terminated.
cat > integration.sh <<'INTEG'
__osc133() { printf '\033]133;%s\033\\' "$1"; }
__osc133_prompt() {
  local rc=$?
  __osc133 "D;$rc"
  __osc133 "A"
}
PROMPT_COMMAND=__osc133_prompt
PS1='\[\e[1;32m\]\u@\h:\w\$ \[\e[0m\]\[\e]133;B\e\\\]'
INTEG

inspect() {
  python3 - "$1" "$2" <<'PY'
import sys
path, label = sys.argv[1], sys.argv[2]
data = open(path, 'rb').read()
pats = [
    (b'\x1b]133;A\x1b\\',   'RAW  A/ST'),
    (b'\x1b]133;B\x07',     'RAW  B/BEL'),
    (b'\x1b]133;C\x1b\\',   'RAW  C/ST'),
    (b'\x1b]133;D;0\x1b\\', 'RAW  D;0/ST'),
    (b'\x1b]133;D;3\x1b\\', 'RAW  D;3/ST'),
    (b'\x1b]133',           'RAW  any ESC ]133'),
    (b'\\033]133;A\\033\\\\', 'OCT  A/ST   wire'),
    (b'\\033]133;B\\007',   'OCT  B/BEL  wire'),
    (b'\\033]133;C\\033\\\\', 'OCT  C/ST   wire'),
    (b'\\033]133;D;0\\033\\\\', 'OCT  D;0    wire'),
    (b'\\033]133;D;3\\033\\\\', 'OCT  D;3    wire'),
    (b'\\033]133',          'OCT  any wire prefix'),
    (b']133;',              'ANY  "]133;"'),
]
print(f'--- {label}: {path} ({len(data)} bytes) ---')
for pat, name in pats:
    print(f'  {name:20s} count={data.count(pat)}')
PY
}

# ============================================================================
echo
echo "=== [A] control mode retest (the TmuxBackend path) ==="
tmux new-session -d -s cm -x 80 -y 24
sleep 0.5
tmux send-keys -t cm 'source /tmp/osc133-spike2/integration.sh; clear' Enter
sleep 0.8
# probe PROMPT_COMMAND / PS0 contents (systemd OSC 3008 coexistence question)
tmux send-keys -t cm 'declare -p PROMPT_COMMAND PS0 > /tmp/osc133-spike2/pc_probe.txt 2>&1' Enter
sleep 0.8

FIFO="$W/cm.fifo"
rm -f "$FIFO" "$W/cm.raw"
mkfifo "$FIFO"
tmux -C attach -t cm < "$FIFO" > "$W/cm.raw" 2>&1 &
CM_PID=$!
sleep 0.3
exec 3>"$FIFO"
sleep 0.7
printf 'send-keys -t cm "bash /tmp/osc133-spike2/direct.sh 0" Enter\n' >&3
sleep 1.5
printf 'send-keys -t cm "bash /tmp/osc133-spike2/direct.sh 3" Enter\n' >&3
sleep 1.5
printf 'send-keys -t cm "echo CM-PROBE-DONE" Enter\n' >&3
sleep 1.0
printf 'kill-server\n' >&3
sleep 0.5
exec 3>&-
wait "$CM_PID" 2>/dev/null
echo "--- cm.raw size: $(wc -c < "$W/cm.raw") bytes ---"
echo "--- cm.raw (cat -v, all lines up to 80) ---"
cat -v "$W/cm.raw" | head -80
echo "--- control-mode byte inspection ---"
inspect "$W/cm.raw" "control-mode %output"
echo "--- decode octal escapes -> prove round-trip to raw OSC 133 bytes ---"
python3 - "$W/cm.raw" <<'PY'
import sys, re
data = open(sys.argv[1], 'rb').read().decode('latin-1')
def unescape(m):
    return chr(int(m.group(1), 8))
decoded = re.sub(r'\\([0-7]{3})', unescape, data).replace('\\\\', '\\')
raw_pats = {
    'A/ST': b'\x1b]133;A\x1b\\',
    'B/BEL': b'\x1b]133;B\x07',
    'C/ST': b'\x1b]133;C\x1b\\',
    'D;0/ST': b'\x1b]133;D;0\x1b\\',
    'D;3/ST': b'\x1b]133;D;3\x1b\\',
}
db = decoded.encode('latin-1')
print('  after decoding \\ooo escapes:')
for name, pat in raw_pats.items():
    print(f'    {name:8s} count={db.count(pat)}')
shown = 0
for line in decoded.split('\n'):
    if '133;' in line and shown < 10:
        print('    DECODED LINE:', repr(line[:200]))
        shown += 1
PY

# ============================================================================
echo
echo "=== [B] pipe-pane retest with FIXED integration (hook markers too) ==="
tmux new-session -d -s pp -x 80 -y 24
sleep 0.5
tmux send-keys -t pp 'source /tmp/osc133-spike2/integration.sh; clear' Enter
sleep 0.8
tmux pipe-pane -t pp -O "cat > $W/pipe_raw.log"
sleep 0.3
tmux send-keys -t pp 'bash /tmp/osc133-spike2/direct.sh 0' Enter
sleep 1.0
tmux send-keys -t pp 'bash /tmp/osc133-spike2/direct.sh 3' Enter
sleep 1.0
tmux pipe-pane -t pp
sleep 1.0
echo "--- pipe_raw.log: od -c around first marker occurrence ---"
grep -aob $'\033]133' pipe_raw.log | head -3
python3 - "$W/pipe_raw.log" <<'PY'
import sys
data = open(sys.argv[1], 'rb').read()
i = data.find(b'\x1b]133;')
if i >= 0:
    print('  bytes:', data[max(0,i-8):i+60])
PY
inspect pipe_raw.log "pipe-pane (fixed integration)"

# ============================================================================
echo
echo "=== [C] PROMPT_COMMAND / PS0 probe (systemd OSC 3008 coexistence) ==="
tmux new-session -d -s pr -x 80 -y 24
sleep 0.5
tmux send-keys -t pr 'source /tmp/osc133-spike2/integration.sh' Enter
sleep 0.5
tmux send-keys -t pr 'declare -p PROMPT_COMMAND PS0 > /tmp/osc133-spike2/pc_probe.txt 2>&1' Enter
sleep 0.8
tmux capture-pane -p -t pr > /dev/null 2>&1
cat "$W/pc_probe.txt" 2>/dev/null || echo "(probe file not found)"
echo "--- also: raw pane env check for what sourced OSC 3008 ---"
tmux send-keys -t pr 'shopt -q login_shell && echo LOGIN_SHELL || echo NOT_LOGIN_SHELL' Enter
sleep 0.5
tmux capture-pane -p -t pr | grep -E 'LOGIN_SHELL|NOT_LOGIN' | tail -2

tmux kill-server 2>/dev/null
echo "=== round 2 done ==="
```

### Supplementary probes (run ad-hoc, results in §4/§5)

```bash
# pipe-pane -e does not exist on 3.6:
wsl -d Ubuntu -u root -- bash -c "tmux pipe-pane -t x -O -e /tmp/f"   # -> unknown flag -e
# capture-pane -F does not exist on 3.6:  -> unknown flag -F
# source of OSC 3008: /etc/profile.d/80-systemd-osc-context.sh (UAPI.15)
# bash 5.3 array semantics:
wsl -d Ubuntu -u root -- bash --norc -c 'PROMPT_COMMAND=(a b); PROMPT_COMMAND=x; declare -p PROMPT_COMMAND'
# -> declare -a PROMPT_COMMAND=([0]="x" [1]="b")   (scalar assign hits index 0 only)
```

## 8. Evidence archive

Raw outputs kept in WSL at `/tmp/osc133-spike-output.log` (round 1) and
`/tmp/osc133-spike2-output.log` (round 2); artifacts in `/tmp/osc133-spike{,2}/`.
tmux server killed after each round (verified: `no server running on /tmp/tmux-0/default`).