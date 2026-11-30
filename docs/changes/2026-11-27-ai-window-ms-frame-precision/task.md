# Track S Task: Fix IEEE-754 Frame Conversion Drift in AI Millisecond Windows

## Problem
Configuring `record_duration = 9.0s`, `analysis_duration = 8.85s`, and `analysis_window_offset_ms = 100ms` at `48000 Hz` produces `window_start_seconds = 0.1` and `window_end_seconds = 0.1 + 8.85 = 8.95`. Because binary `f64` represents `0.1 + 8.85` multiplied by `48000.0` as `429599.99999999994`, truncating `(end * rate) as u64` yields `429599` instead of `429600`. Inside `Specimen::new` (`rust-backend/src/develop_ai_analysis.rs`), `(wire_start * rate) as u64 + (wire_duration * rate) as u64 = 4800 + 424800 = 429600 != 429599`, failing with `ANALYSIS_AI_WINDOW`: `"AI 毫秒协议无法精确表示本次分析的起止帧"`.

## Scope (3 Rust Files)
1. `rust-backend/src/develop_analysis_inputs.rs`:
   - Export `pub fn seconds_to_frame(seconds: f64, rate: u32) -> u64` that rounds values within `1e-11 * nearest.abs().max(1.0)` below an exact integer frame boundary up to the integer frame while keeping genuine fractional endpoints truncated downward.
   - Use `seconds_to_frame` in `frame_range`.
2. `rust-backend/src/develop_analysis_result.rs`:
   - Import and use `seconds_to_frame` in `validate_window` and `imported_frame_range`.
3. `rust-backend/src/develop_ai_analysis.rs`:
   - Import and use `seconds_to_frame` in `registered_window`.
   - Use exact `u128` millisecond-to-frame arithmetic in `Specimen::new`.
   - In `verify_saved_ai`, remain backward-compatible with historical saved AI evidence recorded under the previous `f64`-truncated endpoint (`legacy_truncated_window`) for non-imported runs.
4. Add unit/regression tests covering exact millisecond windows (`0.1 + 8.85 @ 48000`, `0.05 + 2.0 @ 48000`, `0.1 + 8.85 @ 44100`), preservation of genuine fractional endpoints (`0.02005..0.22995 @ 1000`), sub-millisecond rejection (`0.00425 @ 48000`), and legacy truncated AI evidence verification.


## Follow-up Fix: Default Historical Playback to Primary Acoustic Channel

### Problem
Multi-channel historical playback (`DevelopPlaybackControls` across test-page history cards, archive review modal toolbar, archive playback modal, and historical dashboard target) previously initialized `回放声道` to `""` (`全部通道`). When `全部通道` is selected, `develop.playback_start` omits `channel_indices`, causing the backend to average all recorded channels together — mixing loud vibration channels into the acoustic audio.

### Behavioral Requirements
1. **Default to Primary Acoustic Channel**:
   - When a historical recording has `channel_count > 1`, `回放声道` (`DevelopPlaybackControls`) must initialize and reset (on `target` change) to the **primary acoustic channel** (`defaultChannelId`), NOT `""` (`全部通道`).
   - Clicking `播放录音` without changing the dropdown sends `channel_indices: [defaultChannelId]`.
   - For `CAPTURED` multi-channel runs, primary acoustic channel is the first channel in `selected_channels` that is not equal to `vibration_view_channel_index` (falling back to `selected_channels[0]` if all or unknown). This skips the vibration channel even when the vibration channel appears first in `selected_channels`.
   - For `IMPORTED` multi-channel runs, when `channel_mapping` (`audio-import-map/v2`) maps channels to `selected_channels`, scan `selected_channels` in order (skipping `vibration_view_channel_index`) and pick the `wav_channel_index` of the first acoustic channel that has an assignment (`mode == "config"`), else the smallest `wav_channel_index` with `mode == "chart"`, else fall back to WAV channel `0` (also emitted as `0` when `channel_count > 1`).
   - Single-channel recordings (`channel_count <= 1`) continue to hide the dropdown and omit `channel_indices` when starting playback.
2. **Preserve Manual Channel Switching**:
   - Keep the dropdown options (`['全部通道', '通道 1', ...]`) unchanged so users can still manually switch to any other channel or explicitly choose `全部通道` (which sets value `""` and omits `channel_indices`).
3. **Backend API (`rust-backend/src/develop_run_history.rs`)**:
   - Emit optional `"vibration_view_channel_index"` (for `CAPTURED` runs) and `"default_playback_channel"` (when audio has `channel_count > 1`) on `runs.history` / `runs.archive` entries.
   - Keep `CompactChannelMapping` accepting ANY JSON object (preserving exact `has_channel_mapping_object` / `judgment_permitted` behavior even when sub-fields are malformed) while rejecting non-objects.
   - Keep `develop_playback_input.rs` behavior unchanged when `channel_indices` is omitted.
4. **Desktop (`desktop/src/developPlayback.tsx`, `DevelopRunHistory.tsx`, `DevelopArchive.tsx`, `developHistoricalDashboard.ts`)**:
   - Export `primaryAcousticChannelId`, `resolveDefaultPlaybackChannel`, and `defaultPlaybackChannelValue` in `desktop/src/developPlayback.tsx`, extend `DevelopPlaybackTarget` with optional `defaultChannelId?: number | null`, and update `DevelopPlaybackControls` to initialize/reset `channelState` to `defaultValue`.
   - Populate `defaultChannelId` in `DevelopRunHistory.tsx::readAudio`, `DevelopArchive.tsx::replayTarget`, and `developHistoricalDashboard.ts::playbackTarget`.
5. **Regression Tests**:
   - Rust tests in `develop_run_history.rs` covering `CAPTURED` `[1, 3]` (`vibration: null` -> `1`), `CAPTURED` `[3, 1]` (`vibration: 3` -> `1`), `CAPTURED` `[0]` (`null`), `IMPORTED` `audio-import-map/v2` (`wav_channel_index: 0 -> vib 3`, `1 -> acoustic 1` -> `1`), and malformed/arbitrary `channel_mapping` `judgment_permitted` checks.
   - Desktop tests in `layout.test.cjs`, `wave1b-ui-stability.test.cjs`, `wave1-armed-ux.test.cjs`, and `develop-capture-review.spec.cjs` verifying primary acoustic default, target change reset, manual switching to other channel and `全部通道`, and unchanged option labels.
