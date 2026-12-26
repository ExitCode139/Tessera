# Narrow-Spike Results — G1 Plan A (RenderState binding + Windows render)

> **控制器独立核验（2026-12-26）**：控制器不轻信自报，亲自重跑——
> `cargo run`（headless debug）→ **58/58 PASS，exit 0**（231 fps）；
> `cargo run --release` → **58/58 PASS，exit 0**，**mean 0.504 ms/帧（1984 fps），
> p95 0.627 ms，max 0.706 ms**（与本报告 0.515ms/1943fps 吻合，机器负载微差）。
> `git diff` 空（产品树零改动）；spike crate untracked、独立 `[workspace]`、非 member。
> 窗口变体（`--window`，62/62）为子代理声称，控制器仅核验 headless。
> **§4.2 裁决 GO 成立（控制器确认）**。spike 代码保持 untracked（与 S1 probe 一致，
> 可由本报告 Reproduction 节复现）。

**Date:** 2026-12-26 · **Spike:** `experiments/narrow-spike-render/` (throwaway, untracked, own `[workspace]`)
**Library:** libghostty-vt **1.1.0** prebuilt x86_64-windows-gnu DLL (hand-FFI, not the community `ghostty-vt` crate)
**Toolchain:** rustc/cargo 1.100.1, Windows x86_64. Debug + release runs captured.
**Mode:** headless (`cargo run`) and windowed (`cargo run -- --window`).

## Headline

**58/58 headless checks PASS, 62/62 with window. OVERALL: PASS, exit 0.**
All four targets (A/B/C/D) verified by programmatic assertions — no visual inspection required.
Two harness bugs were found and fixed during the run (see Walls); no library walls were hit.

---

## Per-target verdicts

### Target A — RenderState FFI binding: **PASS**

Evidence (all `[PASS]`):
- Frozen-layout struct sizes match headers: `GhosttyRenderStateCursor`=24 B, `GhosttyColorRgb`=3 B, `GhosttyBuffer`=24 B.
- `ghostty_version()` → 1.1.0; `ghostty_build_info(RENDER_STATE)` → SUCCESS, feature flag **true**.
- Full lifecycle exercised in 6 scenarios: `terminal_new` → `vt_write` → `render_state_new` → `update` → `get`/row-iterator/cell-iterator → `clean` → frees. All result codes SUCCESS.
- Dirty-state machine: after `clean`, `DIRTY`=FALSE(0); re-`update` with no terminal change stays FALSE; dirty-row iterator reports exhausted (no phantom dirty rows).
- Scroll: 40 lines into 24 rows → tail (LINE30–39) visible, head (LINE00/05) scrolled away; exactly 24 rows extracted.
- Cursor: absolute positioning `CSI 10;20H` → 0-based (19,9) ✓; hide/show (`?25l/h`) ✓; DECSCUSR bar/underline → visual_style 0/2 ✓; OSC 12 red → cursor_color RGB(255,0,0) ✓ (the last three were soft checks; all passed anyway).

### Target B — Framebuffer render with pixel/cell assertions: **PASS**

Evidence (all `[PASS]`):
- Cell content: row2 = `"$ GREEN"`, row0 = `"$ echo hello"`, shell-stream rows 0–5 exact (`$ ls`, `total 0`, `drwxr-xr-x 2 a b 0 Dec 26 src`, `dir ok`, `bin`, `$ `); 80 cells per row.
- Colors: SGR 32 → cell fg == `palette[2]` (181,189,104, green-dominant); SGR 1;34 → `palette[4]` (129,162,190, blue-dominant); plain cell fg == `None` (default) — matches header note that bold color handling is not applied.
- Pixels (ab_glyph rasterization into 0x00RRGGBB framebuffer, cell 10×22, Consolas 18 px):
  - Exact-palette-color glyph pixels rasterized in colored cells (8 green px in cell(2,2); 11 blue px in "dir" cell).
  - Glyph not blank: 73–74 non-bg px per text cell.
  - Cursor block: 220 fg px = full 10×22 block over empty cell; cursor center px == fg.
  - Empty cell == background color; frame-wide 1526 non-bg px (text actually drawn).

### Target C — Coexistence (render surface || mock protocol layer): **PASS**

Evidence (all `[PASS]`):
- Producer thread (mock pty/protocol byte source, 64 B chunks, 1 ms cadence) + render thread (update→extract→draw→clean loop) ran concurrently under a single mutex; **400 frames** rendered; 30 s deadlock watchdog never fired.
- 2 terminal state reads served under lock while feeding (simulates ACP/context-engine inspection).
- Post-concurrency consistency: fresh RenderState over the same terminal still sees final screen correctly (LINE39 visible, LINE00 gone, dims 80×24).
- Lock discipline proven at spike depth: terminal writes + state reads serialized; RenderState owned by render thread; `update` under lock, extract/draw outside.

### Target D — Performance: **PASS** (80×24, 292 KB stream, 2 KB chunks, one full frame per chunk)

| metric | debug | release |
|---|---|---|
| frame total mean | 4.213 ms | **0.515 ms** |
| frame p50 / p95 / max | 4.240 / 4.984 / 5.511 ms | 0.515 / **0.645** / 0.714 ms |
| `render_state_update` alone | 0.002 ms | 0.002 ms |
| extract+draw+clean | 4.211 ms | 0.513 ms |
| throughput | 237 fps | **1943 fps** |
| idle frame (dirty-skip) | 0.220 ms, 30/30 skipped | 0.079 ms, 30/30 skipped |

- Glyph cache: **30 rasterizations, 114,966 hits, 30 misses** over the run — caching eliminates re-rasterization almost entirely.
- Targets: ≥30 fps ✓ (release headroom ~65×), p95 ≤ 33.3 ms ✓ (p95 0.645 ms).
- Dirty tracking works: idle frames cost ~1/6 of dirty frames (release) and skip draw entirely.

### Target E (bonus, opt-in `--window`) — winit + softbuffer presentation: **PASS**

- 800×528 window created via winit 0.30; softbuffer `Surface::new` OK; **585 frames presented in ~3 s (~195 fps), 0 present errors**.
- Internal framebuffer format (0x00RRGGBB u32) matches softbuffer's exactly → zero-copy `copy_from_slice` + `present()`.
- E failures would not affect A–D verdicts (reported separately by design); none occurred.

---

## Window stack choice + why

**Chosen: winit 0.30.13 (MIT) + softbuffer 0.4.8 (MIT OR Apache-2.0) + ab_glyph 0.2.33 (MIT OR Apache-2.0).**
- softbuffer license **verified on disk**: LICENSE-MIT + LICENSE-APACHE present → R13-clean.
- winit handles window creation/event loop/portability; softbuffer gives a plain `&mut [u32]` buffer whose format matches our framebuffer, so presentation is a memcpy. The raw Win32+GDI `SetDIBitsToDevice` fallback was **not needed** and not implemented.
- ab_glyph chosen over cosmiq/text-to-bitmap crates for direct outline→coverage control (needed for exact-pixel assertions and baseline placement).

## Dependencies (exact-pinned, R13-checked)

| crate | version | license | role |
|---|---|---|---|
| winit | =0.30.13 | MIT | window + event loop |
| softbuffer | =0.4.8 | MIT OR Apache-2.0 (verified) | zero-copy present |
| ab_glyph | =0.2.33 | MIT OR Apache-2.0 | glyph rasterization |
| libghostty-vt | 1.1.0 prebuilt DLL | (internal; hand-FFI) | VT + RenderState |

All hand-FFI against the 1.1.0 headers (`render.h`, `color.h`, `types.h`); no community wrapper crate used.

---

## Honest gaps — what this spike does NOT prove for Phase 2

1. **Graphemes/shaping:** one codepoint per cell. Combining marks, ZWJ emoji sequences, CJK wide chars (2-cell), and shaping are unverified. The cell iterator returns per-cell GRAPHEMES_UTF8, but wide-cell layout and double-width rendering are untested.
2. **No fallback fonts / no bold-italic synthesis:** missing glyph → blank. Consolas covers Latin only; CJK/Cyrillic/etc. would render blank without a fallback chain. Bold/italic/underline/strikethrough/reverse-video/selection-highlight are extracted-but-not-drawn (fg/bg resolved colors only).
3. **Cursor rendering is block-only:** visual_style (BAR/UNDERLINE/BLOCK_HOLLOW) is correctly extracted but the renderer draws a filled block; style-aware drawing and cursor-over-character behavior untested.
4. **Phase C depth:** mock producer + single mutex. Real tessera protocol-layer (ACP) integration, backpressure, and *concurrent* RenderState usage (two threads updating two RenderStates over one terminal) are unverified — the spike serializes all terminal access.
5. **No resize/DPI:** terminal fixed 80×24; `ghostty_terminal_resize` is bound but never called; HiDPI/DPI-change and window-resize handling untested.
6. **Full-viewport extraction per dirty frame:** the dirty-row iterator exists and was validated, but the spike extracts/draws all 24 rows each dirty frame. Fine at 80×24 (0.5 ms); larger terminals (e.g. 200×60) should use dirty-row-only extraction — unmeasured.
7. **Perf scope:** 80×24 only; scrollback-heavy and large-terminal workloads unmeasured. Debug-build numbers (4.2 ms) show FFI/copy overhead dominates when unoptimized; release is the realistic figure.
8. **ABI pinning:** frozen-layout structs are pinned to 1.1.0 headers; a library upgrade could silently break layouts (no version-gated layout asserts beyond the size checks in Phase A).

## What it PROVES vs. unverified (§4.2 verdict)

**PROVEN:** the RenderState API is bindable from Rust with hand-FFI using the documented frozen layouts; the get/row/cell data-query model works exactly as the 1.1.0 headers describe; a complete extract→rasterize→framebuffer→present pipeline runs at ≥1900 fps (release, 80×24) with a sound dirty-frame scheduling cycle; coexistence with a concurrent byte producer under simple mutex discipline is deadlock-free; softbuffer presents the framebuffer zero-copy.

**UNVERIFIED (Phase 2 work items):** grapheme/wide-char correctness, fallback fonts, style-aware cursor, resize/DPI, dirty-row-only extraction at scale, real protocol-layer integration, concurrent RenderState safety.

**§4.2 verdict: GO.** The unverified region (RenderState binding + render feasibility + performance) is resolved affirmatively with large headroom; the gaps above are feature-completeness items, not architectural risks.

---

## Walls encountered (honesty log)

No library walls. Three harness-level issues found and fixed during the run:
1. winit 0.30 API drift: `Window::default_attributes()` + `EventLoop::create_window` (not `WindowBuilder`), `Event::LoopExiting` (not `LoopDestroyed`), `surface.window()` for redraw requests.
2. Phase C query-trigger threshold (`end % 1024`) never fired because the test stream < 1024 B → 0 state queries; fixed to `% 256`.
3. Phase D fps unit bug (`1000/µs` → "0.2 fps"); fixed to `1e6/µs` → 237 fps (debug) / 1943 fps (release). The 4.2 ms frame time always passed the 33.3 ms p95 target.

## Reproduction

```powershell
cd tessera/experiments/narrow-spike-render
cargo run              # headless: 58/58 PASS, exit 0
cargo run -- --window  # + window smoke: 62/62 PASS
cargo build --release && .\target\release\narrow-spike-render.exe
```
Env overrides: `SPIKE_FONT` (default `C:\Windows\Fonts\consola.ttf`), `GHOSTTY_VT_WIN` (DLL root; default `%TEMP%\opencode\libghostty-probe\ghostty-vt-1.1.0-x86_64-windows-gnu`).