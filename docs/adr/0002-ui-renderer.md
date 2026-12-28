# ADR-0002: UI renderer

**Status:** accepted, 2026-11-28
**Context:** [docs/UI_REVAMP.md](../UI_REVAMP.md) §5. Research suggested Slint's software renderer handles only Western scripts and has no blur or transparency.

## Spike

The same v0.3 UI was built four ways and run against an isolated service. The list held nine paused downloads with names in Chinese, Japanese, Korean, Arabic, Hindi, Greek, Russian, accented Latin and emoji. Measured on Windows 11 at 96 DPI with a 1280×800 window:

| Variant | Private RAM | Working set | Binary |
|---|---|---|---|
| A. `renderer-software` (current) | **9.9 MB** | 29.5 MB | **12.6 MB** |
| A2. software + `software-renderer-systemfonts` | 8.7 MB | 29.2 MB | 12.6 MB |
| B. `renderer-skia-software` (CPU Skia) | 12.7 MB | 38.0 MB | 17.6 MB |
| C. `renderer-skia` (GPU) | 206.7 MB | 166.2 MB | 21.8 MB |

Text rendering, comparing the A and B screenshots:
- **Both render correctly:**
  - Japanese, Korean, Greek, Cyrillic, accented Latin and emoji;
  - Devanagari with correct conjunct shaping;
  - Arabic shaped and laid out right to left.
- **Both fail on one character:** simplified-Chinese "报" (in "年度报告"). A leaves a blank; B shows a missing-glyph box.

The research claim that the software renderer is limited to Western scripts is **out of date for Slint 1.19**.

## Decision

**Keep the software renderer (A).**
- It is the lightest option.
- It renders every script tested except one simplified-Chinese character.
- Skia has the same gap, so switching would not fix it.
- GPU Skia's ~200 MB of private memory fails the footprint budget outright.

**Consequences:**
- **No Mica or backdrop blur.** We use the solid themed background (what Windows itself shows with transparency off).
- **The window frame stays native**, with its colours themed.
- **Follow-up (R1):** fix the simplified-Chinese fallback. Han characters fall back to the Japanese UI font (Yu Gothic or Meiryo), which lacks some simplified forms.
  - Options: register Microsoft YaHei / SimSun as a fallback when available, or bundle a Noto Sans SC subset only if needed.
  - A test list of CJK names becomes part of the visual-regression set (R7).
- The `systemfonts`, `skia-software` and `skia` cargo features stay in `apps/sdm-ui` so this measurement can be repeated on future Slint releases.

## Amendment, 2026-12-05: Skia on the CPU is the default

Users found the text hard to read. Slint 1.19's software renderer rasterizes glyphs without hinting (swash, `Format::Alpha`, no `.hint(true)`) and blends coverage linearly. At 100 % scale, next to Windows' ClearType text, that looks thin and soft. Skia hints the glyphs and applies its contrast and gamma boost to grayscale text, so the same fonts look crisp and dark.

Option B costs about 3 MB more private memory (12.7 MB against 9.9 MB in the spike) and about 5 MB more binary. That is still well inside the footprint budget, so `skia-software` is now a default feature of `apps/sdm-ui`.

The software renderer is still compiled in:
- winit falls back to it if Skia can't create a surface;
- `SLINT_BACKEND=winit-software` forces it, for comparison.

GPU Skia (C) is still rejected.
