# Merge Record: `2026-11-30-dyblue-iepe-scale-and-live-stft`

- **Change Slug**: `2026-11-30-dyblue-iepe-scale-and-live-stft`
- **Merged Branch**: `pi-orch/dyblue-iepe-scale-and-live-stft` (`789d03aff577f8b76b8f890f508c682867595b03`)
- **Base Branch**: `codex/develop-refactor` (`677441e21619967377d738daa2db2604024de889`)
- **Merge Commit**: `f6fbbff520b8835aed7378f089db5ccdc8cec2ac`
- **Merged At**: `2026-11-30T15:13:25+08:00`

## Included Commits (2)

1. `789d03aff577f8b76b8f890f508c682867595b03` — `fix: support IEPE sensitivity in the Dyblue simulator`
2. `2e41e04387bbd529ee8801485589df0ec97c2d7f` — `fix: correct Dyblue IEPE scaling and calibrate live STFT`

## Stage 6 Verification Summary (Candidate `789d03aff577f8b76b8f890f508c682867595b03`)
- `python -m unittest discover -s tools/dyblue-simulator -p "test_*.py"`: **17 passed, 0 failures, 0 errors**
- `cargo test --manifest-path rust-backend/Cargo.toml --features production-audio -- --test-threads=1`: **1,938 passed, 0 failed, 6 ignored** (hardware/external-Python/loopback-fixture baseline ignores only)
- `npm --prefix desktop test`: **512 passed, 0 failed, 0 skipped**
- `npm --prefix desktop run build`: **passed**
- `npm --prefix desktop run dist`: **passed** (`精诚电机声学检测系统 Setup 0.1.0.exe`, `109,887,062` bytes, sidecar SHA-256 `927e596579c5bbfe19ebdc2ad5bb8792f076c456469dbd74cf0d78ab7b603f33`)

## Undo Command
```powershell
git -C "d:\Work\jingcheng-acoustic-desktop" revert -m 1 f6fbbff520b8835aed7378f089db5ccdc8cec2ac
```
