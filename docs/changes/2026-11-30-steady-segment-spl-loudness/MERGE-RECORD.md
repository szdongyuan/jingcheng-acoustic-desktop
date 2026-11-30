# Merge Record: `2026-11-30-steady-segment-spl-loudness`

- **Change Slug**: `2026-11-30-steady-segment-spl-loudness`
- **Merged Branch**: `pi-orch/steady-segment-spl-loudness` (`89c0d9eee043fa8d2c159234e9215f8a866e1902`)
- **Base Branch**: `codex/develop-refactor` (`c867f1619d78456b3eaf991009bb291bf46d4764`)
- **Merge Commit**: `95bd6bb495953d1aca76d37894690f5782e095bd`
- **Merged At**: `2026-11-30T21:56:57+08:00`

## Included Commits (12)

1. `89c0d9e` — `fix: prefer measured per-segment summary rows`
2. `4bba893` — `fix: retain measured summaries and all saved failure reasons`
3. `8f421bc` — `fix: attribute history segmentation failures per channel`
4. `e7a1f5d` — `fix: preserve channel context in steady-segment results`
5. `d7211f5` — `fix: address steady-segment results review findings`
6. `f50dcbf` — `feat: show steady-segment results and chart readouts`
7. `b55332c` — `fix: keep acoustic config validation and repair available`
8. `c564780` — `feat: configure steady segments in channel metrics dialog`
9. `0fb3a2c` — `fix: preserve verified steady-segment NG through review gates`
10. `2cb706b` — `feat: analyze steady segments before acoustic judgment`
11. `b642f1f` — `fix: preserve SPL-only PLC sync after steady config migration`
12. `bc94c2c` — `feat: add steady-segment config, detector, and PLC limits`

## Stage 6 Verification Summary (Candidate `89c0d9eee043fa8d2c159234e9215f8a866e1902`)
- `cargo test --manifest-path rust-backend/Cargo.toml --features production-audio -- --test-threads=1`: **1,977 passed, 0 failed, 7 ignored** (lib 1089, bin 843, `audio_capture` 11, `dsp_reference` 6, `playback_buffer_alloc` 20, doc 8; 7 ignored are hardware/AI-Python/corpus tests)
- `steady_segment::tests::verify_staged_production_corpus -- --ignored --nocapture --test-threads=1` (`121` production recordings from `运行记录导出20260909OK.zip`): **1 passed (121/121 Seg 3/4 detected, onset offsets 0.40–0.60 s, 45 records with ignored 5th+ runs, 62/62 absolute PCM peaks >= 8.1 s excluded)**
- `npm --prefix desktop run typecheck`: **passed (0 errors)**
- `npm --prefix desktop test`: **550 passed, 1 pre-existing failed, 0 skipped** (`steady-segment-config.test.cjs` 15/15, `steady-segment-results-charts.test.cjs` 24/24; 1 pre-existing Windows DPI Electron width check `ai-dataset-eval.test.cjs:651` measured `innerWidth=1002` vs `1000`)
- `npm --prefix desktop run dist`: **passed** (`精诚电机声学检测系统 Setup 0.1.0.exe`, `109,987,189` bytes, installer SHA-256 `1C61BF5F40F1C6E829390622899EC03600324F0CD66C7ADBB81423F975D97CA9`, bundled sidecar SHA-256 `1233EAD5A845A052887D6C5A7745C08885F0441F2F3334F330409A6D61006B1A`)

## Undo Command
```powershell
git -C "d:\Work\jingcheng-acoustic-desktop" revert -m 1 95bd6bb495953d1aca76d37894690f5782e095bd
```
