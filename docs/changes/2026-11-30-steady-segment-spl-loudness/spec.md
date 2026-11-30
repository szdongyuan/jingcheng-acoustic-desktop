# Steady-Segment SPL & Loudness Specification (`2026-11-30-steady-segment-spl-loudness`)

- **Change Slug**: `steady-segment-spl-loudness`
- **Track**: Track M (Standard Multi-Layer Feature)
- **Approved UI Prototype**: [mockup.html](./mockup.html)
- **Baseline Repo SHA**: `c867f1619d78456b3eaf991009bb291bf46d4764` (`codex/develop-refactor`)

---

## 1. Overview & Goals / Non-Goals

### Objective
Modify acoustic-channel SPL (声压级) and Loudness (响度) computation, limit judgment, PLC peak/limit reporting, historical reporting, and UI configuration/results/charts so that 4-segment motor recordings automatically detect Segments 3 & 4 inside the configured analysis window, pick each segment's most stable sub-window starting within `0.4–0.6 s` after segment onset with configurable duration (default `1.2 s`), compute average and peak/min SPL and Loudness strictly from those steady sub-windows (supporting three configurable aggregation modes, default `max_of_segments`), render full-window curves with shaded steady-segment highlights, and judge segmentation failure directly as `NG`.

### In Scope
- Acoustic channel (`ChannelRole::Sound` + `calibrated == true`) SPL (`spl_leq_db`, `spl_min_db`, `spl_max_db`) and Loudness (`max`, `average`, `max_sone`, `average_sone`) calculation across:
  - Live-recorded post-capture analysis and re-analysis (`record_analysis`, `develop_capture_plan`, `develop_analysis_result`);
  - Long-window streaming analysis (`record_analysis::long_window`);
  - Offline WAV import (`record_analysis::imported`, `develop_import_audio`, `develop_import_rpc`);
  - Historical archive metric calculation (`record_analysis::archive_metrics`).
- Per-channel steady-segment configuration in `jingchen.db` (`channel_config_table`), defaulting `enabled = true` for all existing and new configurations, plus per-segment independent limits (`segment3_limits`, `segment4_limits`) when `aggregation_mode == "separate_segments"`.
- Three aggregation/judgment modes (`max_of_segments`, `combined_average`, `separate_segments`), direct `NG` verdict on segmentation failure, stricter-bound PLC limit synchronization (`plc_limit_values`), and steady-segment PLC peak reporting (`develop_plc_result`, `record_analysis_rpc`).
- Frontend UI changes defined in [mockup.html](./mockup.html): `ChannelMetricsDialog`, `DevelopRunHistory`, `AnalysisDashboard`, `developHistoricalDashboard`, and `AnalysisCharts`.

### Out of Scope / Explicitly Unchanged
- FFT, 1/3 Octave, STFT spectrogram, STFT score, AI inference windows, and Vibration channel (`ChannelRole::Vibration`) metrics.
- Live monitoring instantaneous preview readouts during recording (`live_spl`, `loudness::live`, `develop_live_preview`).
- Rewriting already-persisted `.json.zlib` artifacts in `run_v2.db` / `data/run_results/`.
- `检测记录.xlsx` 10-column Excel schema and `export_manifest.json` / per-record `manifest.json` formats.
- All UI regions marked `EXISTING · UNCHANGED` in [mockup.html](./mockup.html).

---

## 2. Functional Requirements

### `REQ-001` Per-Channel Steady-Segment Configuration & Defaults
- **Requirement**: Each channel configuration in `jingchen.db` MUST support a `steady_segment_config` object containing:
  - `enabled: bool` (default `true`);
  - `duration_sec: f64` (default `1.2`, valid finite `[0.2, 10.0]`);
  - `start_offset_min_sec: f64` (default `0.4`, valid finite `[0.0, 5.0]`);
  - `start_offset_max_sec: f64` (default `0.6`, valid finite `[0.0, 5.0]`, MUST satisfy `start_offset_min_sec <= start_offset_max_sec`);
  - `aggregation_mode: "max_of_segments" | "combined_average" | "separate_segments"` (default `"max_of_segments"`);
  - `segment3_limits` & `segment4_limits`: each MUST carry independent 8-bound limit objects (`spl_lower/upper`, `spl_average_lower/upper`, `loudness_lower/upper`, `loudness_average_lower/upper`, each `{ enabled: bool, limit: f64 }`, defaulting to `enabled: false` with standard defaults SPL `40.0`/`85.0` dB and Loudness `0.0`/`60.0`); when both lower and upper bounds of a metric pair are enabled, `lower < upper` MUST hold, and loudness limits MUST be non-negative and convertible to finite sones under the channel's `loudness_unit`.
- **Scope Rule**: Steady-segment detection and judgment MUST apply ONLY to `ChannelRole::Sound` channels with `calibrated == true`. `ChannelRole::Vibration` and uncalibrated channels MUST NOT run steady-segment detection or emit `SteadySegment` NG checks.
- **Backward Compatibility & 3-State Snapshot Provenance (`SteadySegmentMode`)**:
  - Runtime resolution MUST distinguish three explicit states:
    1. **`LegacyAbsent`**: Pre-feature frozen snapshots (`run_v2.db` `config_snapshot_json`, historical native `capture_manifest`, or legacy `audio_data_table.config_content` read by `archive_metrics` / `historical_report`) whose channel config lacks a `"steady_segment_config"` field MUST resolve to legacy full-window calculation, emit NO steady-segment badge, and MUST NOT query live DB settings.
    2. **`ExplicitlyDisabled(SteadySegmentConfig)`**: Config carries `"steady_segment_config"` with `enabled: false` -> computes full-window SPL & Loudness, emits NO `SteadySegment` check, and persists typed `status: "disabled"` metadata so result/history UIs show `全分析窗口 · 已关闭平稳段开关`. Toggling `enabled: false` MUST preserve previously saved `duration_sec`, offset bounds, `aggregation_mode`, `segment3_limits`, and `segment4_limits` intact.
    3. **`Enabled(SteadySegmentConfig)`**: Active config carries `"steady_segment_config"` with `enabled: true` -> runs 4-segment steady-window computation and direct `NG` on failure.
  - **Active Live-Config Entry Points & Strict Validation**: Every active live-config capture, import, or metrics projection boundary MUST materialize resolved `"steady_segment_config"` (defaulting ONLY when the SQLite column `steady_segment_config_json` is absent or SQL `NULL` -> `default_enabled_config()` with `enabled: true`) for **every** selected non-vibration channel — including selected channels that have no stored `channel_config_table` row yet. A present non-NULL stored cell containing JSON `null` (`"null"`), malformed text, wrong JSON type, unknown nested keys, or invalid bounds MUST be strictly rejected at RPC patch (`INVALID_ARGUMENT`), `plc_limit_values`, and active capture/import freeze boundaries (never defaulted via permissive legacy JSON helpers), while `config.channel_metrics_status` read projection exposes corrupt stored cells as repairable `null` without crashing or silent overwrite. These entry points are: `config_channel_metrics.rs`, `develop_capture_plan.rs`, `develop_import_audio.rs`, `develop_import_rpc.rs`, `import_audio_rpc.rs` (`get_consistent_config_with`), and legacy capture manifest freeze (`config_read.rs`).
  - **Cross-Field Unit Revalidation**: Updating ONLY `loudness_unit` on a channel MUST revalidate any enabled loudness bounds stored inside `segment3_limits` and `segment4_limits` under the new unit before committing.
- **Scenario**:
  - *Given* an existing `jingchen.db` configuration row (or a selected channel with no row) that predates `steady_segment_config_json`, *when* the user opens `ChannelMetricsDialog` or triggers a new capture/import run, *then* the materialized config carries `steady_segment_config` with `enabled: true, duration_sec: 1.2, start_offset_min_sec: 0.4, start_offset_max_sec: 0.6, aggregation_mode: "max_of_segments"`, while `config.update_channel_metrics` atomically migrates and persists edits across multi-row configs.
  - *Given* an operator toggles `启用 4 段平稳段计算` off and saves, *when* a subsequent recording is analyzed, *then* `steady_segment.status == "disabled"` triggers full-window SPL & Loudness while preserving stored offsets and segment limits.

### `REQ-002` Automatic 4-Segment Detection & Steady Sub-Window Selection
- **Requirement**: When `steady_segment_config.enabled == true` on a calibrated `ChannelRole::Sound` channel, the detector SHALL locate Segments 3 & 4 inside the configured analysis window `[window.start, window.end)` deterministically:
  1. Compute 10 ms hop (`hop = round(sr * 0.010).max(1)`) Hann-windowed FFT frames (`nfft = next_power_of_two(round(sr * 0.040)).clamp(256, 4096)`). If total analysis-window frames are fewer than `nfft` or produce fewer than 5 frames, fail with `InsufficientContrast`.
  2. For each frame `k`, compute:
     - Mid-band energy `mid_db[k] = 10 * log10(max(sum(|X[f]|^2 for f in [f_lo, f_hi]), 1e-20))`, where `[f_lo, f_hi] = [min(1000.0, nyquist * 0.2), min(12000.0, nyquist * 0.9)]`;
     - A-weighted level `a_db[k] = 10 * log10(max(sum(|X[f]|^2 * W_A(f)^2), 1e-20))`.
  3. Smooth `mid_db` with a 5-frame (50 ms) centered moving average `s[k]` (clamping edges cleanly via valid window bounds).
  4. Compute `ref_db = percentile(s, 70)` and `floor_db = percentile(s, 5)`. If `ref_db - floor_db < 6.0`, fail with `InsufficientContrast` (`"未检测到明显的段间停顿（信号能量对比不足）"`).
  5. Let `thr = max(floor_db + 4.0, ref_db - 8.0)` and `active[k] = s[k] > thr`. Close strictly interior inactive gaps shorter than 5 frames (`< 50 ms`). Extract contiguous active runs of length `>= 50` frames (`>= 0.50 s`).
  6. Require `segments.len() >= 4`. If `segments.len() < 4`, fail with `InsufficientSegments` (`"仅检测到 {n} 段连续音频，需要至少 4 段"`). Otherwise select `segments[2]` as Segment 3 and `segments[3]` as Segment 4 (ignoring any trailing 5th+ mechanical burst).
  7. For each of Segment 3 and Segment 4 (`[a, b)` in 10 ms frames), compute `win_frames = round(duration_sec / 0.010)`, `off_min = round(start_offset_min_sec / 0.010)`, `off_max = round(start_offset_max_sec / 0.010)`, `lo = a + off_min`, `hi = min(a + off_max, b.saturating_sub(win_frames))`. If `b - a < win_frames` or `hi < lo`, fail with `SegmentTooShort` (`"第 {3|4} 段在起始偏移后剩余长度不足 {duration_sec:.2} s"`).
  8. Smooth `a_db` with a 5-frame moving average `a_sm`, evaluate `score(st) = std(a_sm[st..st+win_frames]) + 0.5 * (max(a_sm[st..st+win_frames]) - median(a_sm[st..st+win_frames]))` over `st in lo..=hi`, and choose the earliest `st` minimizing `score(st)`.
  9. Convert selected `[st, st + win_frames)` to sample frame indices inside the analysis window (`start_frame_rel = st * hop`, `end_frame_rel = ((st + win_frames) * hop).min(window_frames)`) and absolute seconds from audio start.
- **Consistency**: Standard in-memory (`record_analysis`), streaming long-window (`long_window`), offline import (`imported`), and archive (`archive_metrics`) MUST produce identical segment selections from the same audio stream without unbounded memory allocation on long windows.
- **Scenario**:
  - *Given* the 121 production recordings from `运行记录导出20260909OK.zip` (`CH1`/`CH2`, 48 kHz, 8.85 s, including files with 5th tail bursts after `8.1 s`), *when* analyzed with default settings (`1.2 s`, `0.4–0.6 s`), *then* all 121 recordings identify Segments 3 & 4 cleanly within `0.40–0.60 s` of segment onset and completely exclude the trailing mechanical spike.

### `REQ-003` Steady-Segment SPL & Loudness Computation with Full-Window Curves
- **Requirement**: When steady-segment detection succeeds:
  - Full-window `spl_trace` (50 ms blocks across `[window.start, window.end)`) and full-window `loudness` time curve (150 Hz strided display trace across `[window.start, window.end)`) MUST still be computed and returned for plotting.
  - Per-segment SPL average (`leq3`, `leq4`): MUST compute exact channel-configured weighting (`A` / `C` / `Z`) Leq strictly on Segment 3 and Segment 4 steady sample slices (`s3_samples`, `s4_samples`).
  - Per-segment SPL extrema (`min3/max3`, `min4/max4`): MUST take extrema over all full-resolution 50 ms `SplBlocks` whose block end time falls within `[seg3.start_sec, seg3.end_sec]` and `[seg4.start_sec, seg4.end_sec]` (if zero blocks fall inside due to short duration < 50 ms, fall back cleanly or report error if unsupported).
  - Per-segment Loudness (`min3/max3/avg3`, `min4/max4/avg4` in sones): MUST accumulate from all full-resolution 150 Hz Zwicker observations inside `[seg3.abs_frame_start, seg3.abs_frame_end)` and `[seg4.abs_frame_start, seg4.abs_frame_end)` after causal filterbank warm-up from frame `0`.
- **Scenario**:
  - *Given* a calibrated `CH2` recording containing an 80–102 dB tail shock at `8.35–8.80 s` outside Segments 3 & 4 (`3.95–5.15 s` & `6.20–7.40 s`), *when* analyzed, *then* `spl_trace` and `loudness.values` still plot `0.10–8.80 s` (showing the tail shock visually), while `spl_leq_db`, `spl_max_db`, `loudness.average`, and `loudness.max` exclude the tail shock and reflect only Segments 3 & 4.

### `REQ-004` Three Configurable Aggregation & Judgment Modes
- **Requirement**: Once Segment 3 and Segment 4 steady metrics are computed, aggregation and automatic limit judgment MUST execute according to `steady_segment_config.aggregation_mode`:
  - **`max_of_segments` (default)**:
    - Headline scalars: `spl_leq_db = max(leq3, leq4)`, `spl_max_db = max(max3, max4)`, `spl_min_db = min(min3, min4)`, `loudness.average_sone = max(avg3, avg4)`, `loudness.max_sone = max(max3, max4)`.
    - Judgment: `JudgmentMetric::Spl` checks `min(min3, min4)` against lower limit and `max(max3, max4)` against upper limit; `JudgmentMetric::SplAverage` checks `min(leq3, leq4)` against lower limit and `max(leq3, leq4)` against upper limit; `JudgmentMetric::Loudness` checks `min(loudness_min3, loudness_min4)` / `max(loudness_max3, loudness_max4)`; `JudgmentMetric::LoudnessAverage` checks `min(avg3, avg4)` / `max(avg3, avg4)`.
  - **`combined_average`**:
    - Headline scalars: `spl_leq_db = 10 * log10((N3 * 10^(leq3 / 10) + N4 * 10^(leq4 / 10)) / (N3 + N4))` (true energy average), `spl_max_db = max(max3, max4)`, `spl_min_db = min(min3, min4)`, `loudness.average_sone = (sum3 + sum4) / (count3 + count4)`, `loudness.max_sone = max(max3, max4)`.
    - Judgment checks those combined scalars against the channel's single limit set.
  - **`separate_segments`**:
    - Headline scalars (`spl_max_db`, `spl_leq_db`, `loudness.max_sone`, `loudness.average_sone`, `spl_min_db`) hold `max(seg3, seg4)` (and `min` for `spl_min_db`) for PLC/archive compatibility, while `steady_segment` carries per-segment values (`seg3`, `seg4`) and per-segment pass/fail results.
    - Judgment evaluates Segment 3 against `segment3_limits` and Segment 4 against `segment4_limits`, emitting independent `JudgmentCheck` entries for each enabled metric using `JudgmentMetric::{SplSegment3, SplSegment4, SplAverageSegment3, SplAverageSegment4, LoudnessSegment3, LoudnessSegment4, LoudnessAverageSegment3, LoudnessAverageSegment4}`. Either segment failing an enabled bound causes overall `JudgmentStatus::Ng` (`FAIL`).
- **Scenario**:
  - *Given* `aggregation_mode == "separate_segments"` where Segment 3 passes `<= 63.5 dB` (`62.60 dB`) and Segment 4 exceeds `62.5 dB` (`63.40 dB`), *when* judgment completes, *then* Segment 3 checks report `Ok`, Segment 4 checks report `Ng` with exact breach details, overall status is `Ng` (`FAIL`), and headline `spl_max_db` is `63.40`.

### `REQ-005` Segmentation Failure Contract (Direct `NG`, Zero Silent Fallback)
- **Requirement**: When `steady_segment_config.enabled == true` on a calibrated `ChannelRole::Sound` channel and detection fails (`InsufficientContrast`, `InsufficientSegments`, or `SegmentTooShort`):
  - The analyzer MUST NOT fall back to full-window SPL or Loudness scalars.
  - Channel analysis MUST set `spl_leq_db = None`, `spl_min_db = None`, `spl_max_db = None`, and set `LoudnessTrace` scalar summaries (`max`, `average`, `max_sone`, `average_sone`) to `None`, while STILL retaining full-window `spl_trace` and `loudness.{times_sec, values}` curves and populating `steady_segment` failure metadata (`status: "failed"`, `reason`, `detected_segment_count`).
  - Judgment MUST emit `JudgmentCheck { source_channel: Some(ch), metric: JudgmentMetric::SteadySegment, status: CheckStatus::Ng, detail: Some(<Chinese reason>) }` so overall `RecordJudgment.status == JudgmentStatus::Ng` (`judgment = "FAIL"`) EVEN IF zero SPL or Loudness numeric limits are enabled on that channel.
  - **Verdict Candidate & Verification Gate**: `judgment::has_supported_limit_candidate` (used by `record_analysis.rs` committed-source verification) MUST return `true` when any selected non-vibration channel has `steady_segment_config.enabled == true`, keeping exclusive WAV digest verification (`verified: Some(...)`) intact so `verified_status()` authorizes saving `JudgmentStatus::Ng` in release builds even when AI is off and zero numeric/spectral limits are configured. When segmentation *succeeds* with zero numeric/spectral limits and no AI configured, no `SteadySegment` check is emitted and `RecordJudgment.status` remains `NotConfigured` (never saving a spurious `PASS`).
  - **Precedence with AI, Golden & Other Unavailable Checks**: When AI is required and still pending (`JudgmentMetric::Ai` is `Unavailable`), `RecordJudgment.status` stays `Unavailable` until AI finishes (`apply_required_ai` / `develop_analysis_result` AI projection) without altering AI analysis windows; once AI is resolved (or not required), ALL verdict publication gates — develop capture (`develop_analysis_rpc`), develop import (`develop_analysis_rpc` & `develop_analysis_result`), and legacy capture after AI resolves (`record_analysis_rpc`) — MUST permit verified `SteadySegment` `CheckStatus::Ng` to persist `RecordJudgment.status == JudgmentStatus::Ng` / `"FAIL"` (`"NG"`) even if non-AI golden or acoustic checks (such as missing/unverified golden references) are missing or `CheckStatus::Unavailable`, while `Ok` / `"PASS"` STILL strictly requires zero `Unavailable` or unverified checks and golden enforcement remains unchanged whenever segmentation does not fail.
  - Any enabled SPL/Loudness scalar limit checks on that failed channel MUST be marked `CheckStatus::Ng` with `"4段平稳段分段失败"` so `develop_analysis_result` summary rows clearly show `不通过` and never emit `Unavailable` that masks `FAIL`.
- **Scenario**:
  - *Given* an audio recording containing a continuous 3.0 s tone (only 1 segment) on a channel with `steady_segment_config.enabled == true` and ALL SPL/Loudness limit checkboxes unchecked and AI disabled, *when* analyzed through the committed verification path, *then* `spl_leq_db` and `loudness.average` are `null`, full-window plot arrays remain non-empty, `verified_status()` is `Some(JudgmentStatus::Ng)`, `checks` includes `SteadySegment` (`Ng`), and persisted `judgment` is `"FAIL"`.
  - *Given* segmentation fails on the same recording alongside an `Unavailable` non-AI golden FFT check (with AI off), *when* finalized, *then* the verdict is `Ng` / `"FAIL"` (never weakening `PASS`).

### `REQ-006` PLC Peak Reporting & Limit Synchronization
- **Requirement**:
  - **PLC Result Reporting (`develop_plc_result.rs`, `develop_plc_output_plan.rs`, `plc_profile.rs`, `record_analysis_rpc.rs`)**: BOTH develop (`develop_plc_result`/`develop_plc_output_plan`) and legacy (`record_analysis_rpc`/`plc_profile`) PLC paths MUST read scalar `channel.spl_max_db` (NOT full-window `spl_trace.levels_db`) and `channel.loudness_max_sone` (steady-segment peaks when enabled, `max(seg3, seg4)` in `separate_segments` mode), reducing each register independently across contributing calibrated sound channels:
    - If `>= 1` contributing channel has a finite measured scalar -> `AcousticPeak::Measured(max)`.
    - Else if `>= 1` contributing calibrated sound channel exists AND every contributing channel's absence for that register is strictly `SegmentationFailed` -> `AcousticPeak::SegmentationFailed` -> write sentinel **`-1.0_f32`** (matching existing `StftScore::Disabled => -1.0` and disabled-limit `-1.0`) to that mapped `Field::Spl` / `Field::Loudness` REAL register, completing normally as **`NG`** (`Result = false`, `Finish = true`, `Testing = false`, `error_code = "0"` in legacy `plc_profile.rs`) without triggering equipment error `ErrorCode = 2` or leaving stale previous-motor values.
    - Else (zero contributing channels OR any channel missing that register for a non-segmentation cause) -> `AcousticPeak::Unavailable` -> preserve existing missing-metric equipment errors unchanged.
  - **PLC Limit Synchronization (`plc_limit_values.rs`)**: Select `steady_segment_config_json` and read `loudness_unit` whenever `loudness_upper_enabled`, `loudness_lower_enabled`, OR `steady_segment_config_json` is present (so segment-only `phon` bounds convert cleanly to `sone`). Sync the single limit set for `max_of_segments`, `combined_average`, or `enabled == false`. When `steady_segment_config.enabled == true` and `aggregation_mode == "separate_segments"`, compute the stricter effective bound across `segment3_limits` and `segment4_limits` for each PLC register (`spl_upper`, `spl_lower`, `loudness_upper`, `loudness_lower`):
    - For upper limits: if both enabled -> `min(u3, u4)`; if only one enabled -> that value; if neither enabled -> `-1.0`.
    - For lower limits: if both enabled -> `max(l3, l4)`; if only one enabled -> that value; if neither enabled -> `-1.0`.
- **Scenario**:
  - *Given* `separate_segments` mode with `segment3_limits.loudness_upper = 45.0` (`phon`) and `segment4_limits.loudness_upper = 43.0` (`phon`), *when* `plc.sync_limits` executes, *then* `res_loudness_limit_up_offset` receives `2^((43.0 - 40.0) / 10)` in `sone`.
  - *Given* a single-channel run fails 4-segment detection while both `Field::Spl` and `Field::Loudness` PLC registers are mapped, *when* completion writes are generated in both develop and legacy PLC paths, *then* both registers write `-1.0_f32` and the station finishes with normal `NG` (`error_code = "0"`).

### `REQ-007` Historical Archive Reports (`archive_metrics.rs`)
- **Requirement**: `measure_decoded_archive` MUST respect each acoustic channel's normalized `SteadySegmentMode` (resolving pre-feature frozen snapshots lacking `steady_segment_config` as `LegacyAbsent` without querying live DB settings) when computing `ArchiveMetric::{SplPeak, SplAverage, LoudnessPeak, LoudnessAverage}` (returning `max(seg3, seg4)` in `separate_segments` mode). When segmentation fails under `Enabled`, suppress ONLY those 4 acoustic scalars, record an `ArchiveMetricIssue` with the failure message, and STILL compute/emit independent `ArchiveMetric::StftScore`.
- **Scenario**:
  - *Given* an archived run with `SteadySegmentMode::Enabled` whose audio fails segmentation while `stft_score_enabled` is true, *when* `measure_decoded_archive` runs, *then* SPL/Loudness observations are omitted, an `ArchiveMetricIssue` is recorded, and `ArchiveMetric::StftScore` is still emitted cleanly.

### `REQ-008` Channel Metrics Configuration UI (`ChannelMetricsDialog`)
- **Requirement**: `ChannelMetricsDialog` & `channelMetricsData.ts` MUST match View ① of [mockup.html](./mockup.html):
  - Render new fieldset `4 段平稳段计算（声压级 & 响度）` containing toggle `启用 4 段平稳段计算（自动识别第 3、4 段）`, hint copy, `平稳段时长（秒）`, `起始偏移下限（秒）`, `起始偏移上限（秒）`, and `第 3、4 段汇总与判定方式` selector (`max_of_segments`, `combined_average`, `separate_segments`).
  - Disable numeric/select steady inputs when toggle is unchecked, and dynamically display mode-specific scope captions above the SPL/Loudness limits (`全分析窗口（已关闭平稳段开关）` / `取第 3、4 段平稳段较大值` / `第 3、4 段平稳段合并平均` / `第 X 段独立上下限`).
  - When toggle is checked and `separate_segments` is selected, render `第 3 段独立限值 | 第 4 段独立限值` tabs with enabled-rule count pills and `"复制第 3 段限值到第 4 段"` helper button, switching the 2×2 SPL/Leq/Loudness/Average-Loudness inputs cleanly per segment.
  - Enforce real-time field-level validation (`duration_sec` in `[0.2, 10.0]`, offsets in `[0.0, 5.0]`, `start_offset_min_sec <= start_offset_max_sec`, `lower < upper` on enabled limit pairs, finite non-negative loudness bounds) displaying inline error banners, applying `.invalid` styling to invalid inputs, disabling `保存`, and clearing errors on valid edit.
  - Preserve loading/saving states and backend error + `"重新读取声学参数"` retry recovery.

### `REQ-009` Results & History Card UI (`DevelopRunHistory` & `AnalysisDashboard`)
- **Requirement**: `DevelopRunHistory.tsx` and `AnalysisDashboard.tsx` MUST match View ② of [mockup.html](./mockup.html):
  - Distinguish explicitly disabled runs (`全分析窗口 · 已关闭平稳段开关`) from pre-feature frozen runs (which omit steady-segment badges) using typed metadata.
  - Render steady-segment scope badge (`第 3/4 段较大值 · 1.20 s`, `第 3/4 段合并平均 · 2.40 s`, `第 3/4 段分别判定`, `全分析窗口 · 已关闭平稳段开关`, or `4 段分段失败 · 直接判 NG`) and selected Segment 3/4 timestamps when available.
  - In `separate_segments` mode, display per-segment Segment 3 & Segment 4 measurements and pass/fail indicators inside the history card and analysis summary, plus note `PLC 上报峰值取两段较大值` when applicable, and label per-segment items cleanly in `限值判定明细`.
  - When segmentation fails, render explicit red alert copy naming the reason, `--` for SPL/Loudness averages/peaks, and `不通过` / `NG` status.

### `REQ-010` Highlighted Full-Window SPL & Loudness Charts
- **Requirement**: `AnalysisLines`, `AnalysisDashboard`, and `developHistoricalDashboard` MUST match View ③ of [mockup.html](./mockup.html):
  - Render full-window SPL (`dB SPL`) and Loudness (`sone`/`phon`) line charts with optional translucent shaded vertical highlight bands (`segments[0]` Segment 3 blue tint, `segments[1]` Segment 4 green tint or red tint when Segment 4 fails `NG`), dashed vertical boundaries, top segment pills (`第3段 1.20s` / `第4段 1.20s`), and legend entries.
  - In `separate_segments` mode, configured Segment 3 and Segment 4 threshold lines MUST be drawn in **both passing and failing** runs over their respective bands, and included in the SPL/Loudness default Y axis extent so passing thresholds above or below the trace are never clipped off-chart.
  - Add opt-in interactive pointer hover readout on `AnalysisCanvas`/`AnalysisLines` for SPL and Loudness charts: moving the pointer across the plot outside active drag/pan gestures displays a vertical crosshair, highlighted sample dot, and tooltip showing exact time, value + unit, and region label (`第 3 段平稳段（计入统计）` / `第 4 段平稳段（计入统计）` / `非统计区（启停/间隔/末尾冲击）` / `全窗口统计区`), clearing cleanly on pointer leave without interfering with pan, box-zoom, context menu, or CSV export.
  - On segmentation failure, render zero shaded bands and display an explicit red segmentation-failure alert banner above/within the chart area.

---

## 3. Frontend Mockup Contract

- **Prototype Reference**: [mockup.html](./mockup.html) *(Production requirements cover ONLY product UI controls, messages, and states; `PROTOTYPE-ONLY` toolbar controls such as `Before`/`After`, `Highlight Changes`, Change Manifest drawer, and scenario switcher buttons are strictly excluded from production code.)*

### Product State Mapping Table

| Product UI State | Trigger | Visible Copy / UX Behavior | Recovery / Next Action | Test Assertion Target |
|---|---|---|---|---|
| **Config: Normal (`max_of_segments` / `combined_average`)** | Open `ChannelMetricsDialog` with `enabled: true` and single-set mode | `启用 4 段平稳段计算` checked; duration `1.2`, offsets `0.4`–`0.6`; 2×2 SPL/Leq/Loudness limits shown with mode scope caption | Edit any field enables `保存` | `desktop/tests/steady-segment-config.test.cjs`: renders defaults, mode scope caption, patches `steady_segment_config`, enables save |
| **Config: Normal (`separate_segments`)** | Select `第 3、4 段分别判定（独立上下限）` while enabled | Displays `第 3 段独立限值 | 第 4 段独立限值` tabs with enabled-count pills & `"复制第 3 段限值到第 4 段"` and segment scope caption | Switch tabs or copy Seg 3 limits to Seg 4, click `保存` | `desktop/tests/steady-segment-config.test.cjs`: tab switching, count pills, copy helper, independent patches saved |
| **Config: Steady Disabled (Full Window)** | Uncheck `启用 4 段平稳段计算` | Steady duration/offset/mode controls become disabled; scope caption updates to `全分析窗口（已关闭平稳段开关）`; stored limits/offsets preserved | Re-check toggle or save `enabled: false` | `desktop/tests/steady-segment-config.test.cjs`: disabled inputs, preserved fields & patch `{ enabled: false }` |
| **Config: Inline Validation Error** | Enter `duration < 0.2` or `> 10.0`, `offset_min > offset_max`, `offset < 0` or `> 5.0`, or `lower >= upper` | Inline warning/error message shown; invalid input highlighted with `.invalid`; `保存` disabled | Correct input value -> error clears & `保存` re-enables | `desktop/tests/steady-segment-config.test.cjs`: `.invalid` class, validation copy & live recovery |
| **Config: Loading / Saving** | Initial `config.channel_metrics_status` or `config.update_channel_metrics` in flight | Status `"正在读取声学参数…"` or `"正在保存…"`, all inputs & `保存` disabled | Wait for IPC completion | `desktop/tests/steady-segment-config.test.cjs`: double-submit blocked while pending |
| **Config: Backend Read/Save Error** | IPC error / `STALE_CONFIG` / `COMMIT_UNCERTAIN` | Red `error-banner` + `"重新读取声学参数"` / `"核对已保存设置"` button | Click retry button to re-fetch fresh revision | `desktop/tests/steady-segment-config.test.cjs`: error banner + retry triggers fresh read |
| **Results/History: `max_of_segments` / `combined_average` / `disabled`** | Run completes with `enabled: true` or explicit `enabled: false` (vs pre-feature `legacy`) | History card & summary show steady-segment scope pill (`第 3/4 段较大值` / `合并平均` / `已关闭平稳段开关`), Seg 3/4 timestamps, steady scalars; pre-feature frozen runs omit steady badge | Click card to view highlighted charts | `desktop/tests/steady-segment-results-charts.test.cjs`: typed disabled vs legacy badge & timestamps |
| **Results/History: `separate_segments` (Seg 4 NG)** | Seg 4 breaches independent bound | Card shows red `NG` border, Seg 3 (`通过`) vs Seg 4 (`不通过`) values, per-segment check details, PLC `-1.0` / peak note | Manual review or inspect charts | `desktop/tests/steady-segment-results-charts.test.cjs`: dual-segment card & check details |
| **Results/History: Segmentation Failure (Direct `NG`)** | Recording < 4 segments or insufficient steady length | Red `NG` conclusion, explicit segmentation failure reason, `--` for SPL/Loudness scalars, `SteadySegment` `不通过` check | Review curve in chart or re-test sample | `desktop/tests/steady-segment-results-charts.test.cjs` + Rust tests |
| **Charts: Highlighted Steady Bands & Hover Readout** | View SPL/Loudness charts in `AnalysisDashboard` or `HistoricalAnalysisDashboard` | Full-window line plotted with shaded Seg 3 & Seg 4 bands, dashed borders, top labels, per-segment limit lines; pointer hover displays time, value & region | Hover/zoom/pan/export CSV via existing canvas controls | `desktop/tests/steady-segment-results-charts.test.cjs`: bands, limit lines, hover tooltip & pointer leave |
| **Charts: Segmentation Failure Alert** | Render charts for failed steady-segment run | Full-window trace still visible with 0 shaded bands and explicit red segmentation-failure notice | Inspect trace to diagnose missing pauses | `desktop/tests/steady-segment-results-charts.test.cjs`: 0 bands + failure alert banner |

### Verbatim Change Manifest (from `mockup.html`)
- **`NEW` 声学参数弹窗 · 4 段平稳段参数组** (`ChannelMetricsDialog`): 新增启用开关（默认开）、平稳时长（默认 `1.2 s`）、起始偏移下限/上限（默认 `0.4–0.6 s`）、汇总模式选择（默认“取第 3、4 段较大值”）。
- **`MODIFIED` 声学参数弹窗 · SPL/响度限值区** (`ChannelMetricsDialog`): 选为“第 3、4 段分别判定”时切换为“第 3 段限值 | 第 4 段限值”独立页签，支持一键复制第 3 段限值到第 4 段。
- **`MODIFIED` 运行结果卡与分析详情摘要** (`DevelopRunHistory`, `AnalysisDashboard`): 平均/峰值与 PLC 上报峰值改用平稳段结果并标注区间来源；“分别判定”时拆行显示第 3、4 段实测与 OK/NG；分段失败直接判 NG 并写明原因。
- **`MODIFIED` 声压级 / 响度全窗口曲线图** (`AnalysisCharts`, `AnalysisDashboard`, `developHistoricalDashboard`): 保留完整时间轴，用半透明色带与起止标注高亮第 3、4 段实际截取的平稳段；“分别判定”时按段显示各自限值线，悬停提示标注所属区段。
- **`REMOVED`**: None.

### Unchanged / Do-Not-Touch UI Boundaries (from `mockup.html`)
- **顶部导航栏与权限壳**（`legacy-topbar`）及测试/历史/归档整体多栏布局。
- **声学参数弹窗其余区域**：物理通道下拉、撤销本通道修改、STFT 参数与评分、FFT / 倍频程限值、底部取消/保存按钮栏。
- **运行历史卡其余行**：SN/型号/扭矩标题、音频回放通道切换、频谱得分、AI 分析、人工复判按钮组。
- **其他分析面板与导出**：STFT 声谱图、FFT、1/3 倍频程、振动面板、实时预览瞬时读数、`检测记录.xlsx` 10 列格式。

---

## 4. Architecture & Module Boundaries

- **`rust-backend/src/steady_segment.rs` (NEW)**:
  - Owns `SteadySegmentConfig`, `AggregationMode`, `SegmentLimits`, `MetricBound`, `SteadySegmentDetection`, `DetectedWindow` (`segment_index`, `start_sec`, `end_sec`, `offset_from_onset_sec`, `start_frame_in_window`, `end_frame_in_window`), `SteadySegmentError`, config parsing/validation/defaults, deterministic 4-segment FFT detector, sliding 10 ms `mid_db`/`a_db` extractor (usable both in-memory and chunked-streaming for long windows), and aggregation math.
- **Config & Persistence Boundary**:
  - `legacy_channel.rs`: preserves existing `normalize_channel` compatibility with `tests/fixtures/legacy_channel_reference.json`; forwards `steady_segment_config_json` / `steady_segment_config` when present without changing legacy fixtures lacking it.
  - `config_channel_metrics.rs`: projects normalized `settings.steady_segment_config` (applying `enabled: true` default for configs without a stored override), validates patches on `steady_segment_config`, lazily adds `steady_segment_config_json TEXT` to `channel_config_table` inside its `Immediate` transaction when missing (separating the SQL column name `steady_segment_config_json` from the RPC setting key `steady_segment_config` and tolerating expected absent-to-`NULL` additions on sibling channel rows), writes serialized JSON, and preserves optimistic-concurrency `revision` hashing & post-write verification.
  - `develop_capture_plan.rs`, `develop_import_audio.rs`, `develop_import_rpc.rs`, `import_audio_rpc.rs`, `config_read.rs`: ensure runtime frozen `config_snapshot_json` channels created after this feature include resolved `steady_segment_config` for all selected non-vibration channels (including those without a stored channel row), while preserving pre-feature frozen snapshots lacking `steady_segment_config` as `LegacyAbsent`.
- **DSP & Judgment Boundary**:
  - `record_analysis.rs`, `record_analysis/long_window.rs`, `record_analysis/loudness_input.rs`, `record_analysis/imported.rs`, `record_analysis/judgment.rs`, `record_analysis/archive_metrics.rs`: execute detection-first scheduling per calibrated `Sound` channel when `SteadySegmentMode::Enabled`, followed by steady-slice Leq, full-window `SplBlocks` (capturing segment extrema), and one causal loudness scan from frame `0`; emit `ChannelAnalysis.steady_segment` & `JudgmentCheck` entries; enforce direct `NG` on failure; project steady-segment payloads into `develop_analysis_result.rs`, `develop_run_history.rs`, `develop_plc_result.rs`, `develop_plc_output_plan.rs`, `plc_profile.rs`, `record_analysis_rpc.rs`, and `plc_limit_values.rs`.
- **Frontend Boundary**:
  - `desktop/src/channelMetricsData.ts`, `ChannelMetricsDialog.tsx`, `analysisResult.ts`, `AnalysisCharts.tsx`, `AnalysisDashboard.tsx`, `developHistoricalDashboard.ts`, `DevelopRunHistory.tsx`.

---

## 5. Data Models, Storage & API Interfaces

### SQLite Storage (`jingchen.db`)
- **Column**: `channel_config_table.steady_segment_config_json TEXT NULL` (added lazily inside `config_channel_metrics::update` via `ALTER TABLE main.channel_config_table ADD COLUMN steady_segment_config_json TEXT` before writing; omitted from `database::REQUIRED_COLUMNS` so existing DBs open read-only without mandatory up-front migration).
- **JSON Schema (`steady_segment_config`)**:
  ```json
  {
    "enabled": true,
    "duration_sec": 1.2,
    "start_offset_min_sec": 0.4,
    "start_offset_max_sec": 0.6,
    "aggregation_mode": "max_of_segments",
    "segment3_limits": {
      "spl_lower_enabled": false, "spl_lower_limit": 40.0,
      "spl_upper_enabled": false, "spl_upper_limit": 85.0,
      "spl_average_lower_enabled": false, "spl_average_lower_limit": 40.0,
      "spl_average_upper_enabled": false, "spl_average_upper_limit": 85.0,
      "loudness_lower_enabled": false, "loudness_lower_limit": 0.0,
      "loudness_upper_enabled": false, "loudness_upper_limit": 60.0,
      "loudness_average_lower_enabled": false, "loudness_average_lower_limit": 0.0,
      "loudness_average_upper_enabled": false, "loudness_average_upper_limit": 60.0
    },
    "segment4_limits": { "...": "same 8 bound keys as segment3_limits" }
  }
  ```

### Analysis & Judgment Models (`record_analysis`, `develop_analysis_result`, `develop_run_history`)
- **`JudgmentMetric` new serialized variants (`snake_case`)**:
  `steady_segment`, `spl_segment3`, `spl_segment4`, `spl_average_segment3`, `spl_average_segment4`, `loudness_segment3`, `loudness_segment4`, `loudness_average_segment3`, `loudness_average_segment4`.
- **`LoudnessTrace` update**: `max`, `average`, `max_sone`, `average_sone` become `Option<f64>` (populated `Some(...)` normally; `None` when steady-segment segmentation fails so curves still render while scalars remain unavailable).
- **`ChannelAnalysis.steady_segment` (`Option<ChannelSteadySegmentAnalysis>`)**:
  - `enabled: bool`, `aggregation_mode: String`, `duration_sec: f64`, `start_offset_min_sec: f64`, `start_offset_max_sec: f64`
  - `status: "ok" | "failed" | "disabled"` (present `Some(...)` for both `Enabled` (`"ok"`/`"failed"`) and `ExplicitlyDisabled` (`"disabled"`); `None` ONLY for `LegacyAbsent` pre-feature snapshots so UI unambiguously distinguishes `disabled` from pre-feature legacy artifacts)
  - `failure_reason: Option<String>`, `detected_segment_count: Option<usize>`
  - `segment3: Option<SegmentMeasurement>` & `segment4: Option<SegmentMeasurement>`:
    `{ start_sec: f64, end_sec: f64, offset_from_onset_sec: f64, spl_min_db: Option<f64>, spl_max_db: Option<f64>, spl_leq_db: Option<f64>, spl_lower_limit?: f64, spl_upper_limit?: f64, loudness_min: Option<f64>, loudness_max: Option<f64>, loudness_average: Option<f64>, loudness_min_sone: Option<f64>, loudness_max_sone: Option<f64>, loudness_average_sone: Option<f64>, loudness_lower_limit?: f64, loudness_upper_limit?: f64, loudness_unit: String, spl_pass: Option<bool>, spl_average_pass: Option<bool>, loudness_pass: Option<bool>, loudness_average_pass: Option<bool> }` (`*_lower_limit` / `*_upper_limit` serialized only when `separate_segments` is enabled so `test.analysis_status` / import status carry the same frozen per-segment chart bounds as Develop `chart_payload`)
- **Develop Result Artifact (`.json.zlib`)**:
  - `channel_results[].steady_segment`: mirrors `ChannelSteadySegmentAnalysis` with resolved pass/fail booleans (and `status: "disabled"` when explicitly disabled).
  - `chart_payload[ch].spl.steady_segment` & `chart_payload[ch].loudness.steady_segment`: `{ status, failure_reason, aggregation_mode, segments: [{ segment_index: 3 | 4, start_sec, end_sec, status: "ok" | "ng", upper_limit?, lower_limit? }] }`.
  - `summary_payload.steady_segment`: compact summary of the primary acoustic channel's steady-segment status/mode/seg3/seg4 metrics & pass/fail (including `"disabled"` state when turned off), forwarded cleanly inside `develop_run_history::HistoryCardSummary` without exceeding the existing 6-row `rows` cap.

---

## 6. Error Handling, Persistence Atomicity & Trust Boundaries

1. **RPC / Form Validation Boundary (`config.update_channel_metrics`)**:
   - Reject `null`, non-object settings, unknown keys (including unknown nested keys inside `steady_segment_config` or `segment3_limits`/`segment4_limits`), non-finite numbers, `duration_sec` outside `[0.2, 10.0]`, offsets outside `[0.0, 5.0]`, `start_offset_min_sec > start_offset_max_sec`, unknown `aggregation_mode`, or `lower >= upper` / negative/overflow loudness limits with `INVALID_ARGUMENT` before mutating storage.
2. **SQLite Atomicity (`config_channel_metrics::update`)**:
   - Execute optimistic revision check, lazy `ALTER TABLE` (if `steady_segment_config_json` column absent), row `UPDATE`/`INSERT`, and post-write integrity verification inside a single `TransactionBehavior::Immediate` transaction; any failure rolls back completely.
   - If an existing DB row has malformed `steady_segment_config_json`, JSON `null` (`"null"`), or invalid bounds, `config.channel_metrics_status` MUST NOT crash or silently overwrite it: expose a repairable `null` state while allowing explicit saving to overwrite cleanly and preserving revision integrity.
3. **Runtime Snapshot Isolation**:
   - At capture/import freeze and PLC limit sync time, parse/resolve `steady_segment_config` strictly: ONLY an absent column or SQL `NULL` resolves deterministically to the enabled defaults (`REQ-001`), whereas any present non-NULL stored cell containing JSON `null` (`"null"`), malformed text, wrong JSON type, unknown nested keys, or invalid bounds MUST fail cleanly without crashing the sidecar or silently enabling defaults.
4. **Long-Window Bounded Memory**:
   - Streaming long-window detection (`long_window.rs` & `archive_metrics.rs`) MUST accumulate 10 ms frame summaries (`Vec<FrameStats>`) rather than holding redundant raw buffers beyond the existing analysis budget.

---

## 7. Verification & Black-Box Acceptance Plan

1. **Automated Unit & Integration Tests (Rust)**:
   - `steady_segment.rs`: detector accuracy across synthetic 4-segment signals, trailing 5th burst rejection, frequency/sample-rate clamping, offset/duration validation, contrast/segment/length failure modes, energy-average vs max vs separate aggregation math.
   - `config_channel_metrics.rs` & `legacy_channel.rs`: schema migration (`ALTER TABLE`), round-trip persistence, validation rejections, stale revision check, backward compatibility with `tests/fixtures/legacy_channel_reference.json`.
   - `plc_limit_values.rs` & `develop_plc_result.rs`: stricter-bound limit sync in `separate_segments`, steady peaks reported to PLC, `None` peaks when segmentation fails.
   - `record_analysis` (`mod`, `long_window`, `loudness_input`, `judgment`, `imported`, `archive_metrics`) & `develop_analysis_result` / `develop_run_history`: full end-to-end tests covering all 3 modes + direct `NG` on segmentation failure (with 0 limits enabled) + disabled fallback + real 4-segment waveform resembling `运行记录导出20260909OK.zip`. Existing legacy synthetic short-sine tests updated cleanly to specify `"steady_segment_config": { "enabled": false }` where testing unsegmented full-window math.
2. **Automated Frontend Tests (Node `node --test` + `jsdom` + Vite SSR)**:
   - Registered in `desktop/package.json`'s `"test"` script and executed via `npm --prefix desktop test`:
   - `desktop/tests/steady-segment-config.test.cjs`: View ① states (`ChannelMetricsDialog` & `channelMetricsData` defaults, separate tabs + count badges + copy helper, disabled inputs preserving stored limits/offsets, mode scope captions, `.invalid` validation + recovery, loading, error + retry).
   - `desktop/tests/steady-segment-results-charts.test.cjs`: Views ② & ③ (`analysisResult`, `developHistoricalDashboard`, `AnalysisCharts`/`AnalysisLines` hover readout & highlight bands, `AnalysisDashboard`, `DevelopRunHistory` scope pills, Seg 3/4 breakdown, explicit `disabled` vs pre-feature legacy display, and segmentation-fail direct `NG` display).
3. **Stage 6 Production Corpus & User Black-Box Verification**:
   - Automated Stage 6 check running the compiled Rust `steady_segment` detector against the user-supplied 121-record archive (`N:\精成采集数据\运行记录导出20260909OK.zip`, staged locally in scratch `C:\Users\DY\.gemini\antigravity\brain\7d00ec17-fb82-470f-a39b-0283a9496936\scratch\20260909OK\extracted\records`, without committing binary WAV blobs into Git) to verify **121/121** Seg 3/4 detection within `0.40–0.60 s` onset offset and exclusion of `CH2` trailing mechanical spikes.
   - Black-box verification by user on desktop installer: confirm `~29 dB` trailing-spike inflation on `CH2` disappears, Seg 3 & Seg 4 steady highlights & hover readout work cleanly on SPL/Loudness charts, mode switching & separate limits work, and an unsegmented WAV triggers immediate `NG` with clear reason and `-1.0` PLC peak sentinel.
