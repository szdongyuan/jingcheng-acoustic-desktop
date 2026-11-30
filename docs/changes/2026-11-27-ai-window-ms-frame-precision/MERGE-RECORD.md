# Merge Record: `2026-11-27-ai-window-ms-frame-precision`

- **Change Slug**: `2026-11-27-ai-window-ms-frame-precision`
- **Merged Branch**: `pi-orch/ai-window-ms-frame-precision` (`e0d5d4a0b2cff6c67db02aa7a13b99584387a05d`)
- **Base Branch**: `codex/develop-refactor` (`19ce7ca03f6e5f2434a02a9d32569d4e04fe7b6a`)
- **Merge Commit**: `4d83ffee6646276b485bea359fbb4acd14c9cde0`
- **Merged At**: `2026-11-30T11:03:59+08:00`

## Included Commits (5)

1. `e0d5d4a0b2cff6c67db02aa7a13b99584387a05d` — `fix: resolve imported historical playback from frozen mappings`
2. `7105f81735575db3356b2bbeb4cd55779ff3b9e6` — `fix: default historical playback to the primary acoustic channel`
3. `bd32dc1b83e75d61cfcaf1e5933af3d1bbdf6107` — `fix: restrict legacy golden evidence to the corrected window`
4. `482966bc02794037bece5fd443276984c8e53e14` — `fix: preserve legacy AI, import, and golden compatibility across frame fix`
5. `e0a403ab7d3297c8a5aaa2dfb16cbf4ad04f395b` — `fix: avoid f64 truncation drift in AI millisecond analysis windows`

## Stage 6 Verification Summary (Candidate `e0d5d4a0b2cff6c67db02aa7a13b99584387a05d`)
- `cargo test --manifest-path rust-backend/Cargo.toml --features production-audio` (isolated clean run): **1,931 passed, 0 failed, 6 ignored** (hardware/external-Python/loopback-fixture baseline ignores only)
- `npm --prefix desktop test`: **512 passed, 0 failed, 0 skipped**
- `npm --prefix desktop run build`: **passed**
- `npm --prefix desktop run dist`: **passed** (`精诚电机声学检测系统 Setup 0.1.0.exe`, `109,883,366` bytes)

## Undo Command
```powershell
git -C "d:\Work\jingcheng-acoustic-desktop" revert -m 1 4d83ffee6646276b485bea359fbb4acd14c9cde0
```
