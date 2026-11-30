# Track S Task: Fix VE3668N IEPE 20x ScaleDivisor Bug & Apply Calibration to Live STFT

## Root Cause Summary
1. **VE3668N IEPE 20× Voltage Inflation (`rust-backend/src/dyblue_input.rs`)**:
   - In `IEPE` mode, VE3668N firmware defaults `INPUT voltage{index} AccelSensitivity` to `0.0500000000` (50 mV/g) and sets `ScaleDivisor = 1_000_000 * AccelSensitivity = 50000.000`.
   - `dyblue_input.rs` previously wrote only `InputType = "IEPE"` and `InputRange`, leaving `AccelSensitivity = 0.05`. Reading `Raw * ScaleMultiplier / ScaleDivisor` then yielded 20× the actual Volts (+26.02 dB), inflating WAV amplitude, live monitoring, playback, and AI input by 20× and causing premature ±1.0 full-scale clipping at 1/20th of the configured range (e.g. ~5 mV on the `±0.1 V` range).
   - Verified on live VE3668N hardware: writing `WRITE iio:device0 INPUT voltage0 AccelSensitivity 3\r\n1.0` returns `3` and immediately updates `AccelSensitivity` to `1.0000000000` and `ScaleDivisor` to `1000000.000`.
   - Additionally, `dyblue_input.rs` did not read back `InputRange` after writing it.
2. **Live STFT Missing Calibration Gain (`rust-backend/src/develop_live_preview.rs`)**:
   - `develop_live_preview.rs` applied `v2pa_factor` (`gain_pa_per_unit`) to Live SPL and Live Loudness, but pushed raw uncalibrated normalized PCM into `LiveStft` (units dBFS instead of dB re 1 Pa), whereas offline analysis (`record_analysis.rs`, `overview.rs`) applies `v2pa_factor`, causing a `+20*log10(v2pa_factor)` dB jump on analysis completion.

## Requirements
1. **`rust-backend/src/dyblue_input.rs`**:
   - Per channel in `open_with_budgets`:
     1. Write `INPUT voltage{index} InputType` = `"IEPE"`.
     2. Write `INPUT voltage{index} InputRange` = `canonical_range(range_v).unwrap()`.
     3. Write `INPUT voltage{index} AccelSensitivity` = `"1.0"`.
     4. Read back and verify `INPUT voltage{index} InputRange`: trim & parse finite positive `f64`; fail with `invalid_data` naming expected vs actual range if `(actual - range_v).abs() > (range_v * 1e-3).max(1e-6)`.
     5. Read back and verify `INPUT voltage{index} AccelSensitivity`: trim & parse finite positive `f64`; fail with `invalid_data` naming expected `1.0` vs actual sensitivity if `(actual - 1.0).abs() > 1e-4`.
     6. Read `ScaleMultiplier` and `ScaleDivisor` (trimming whitespace before `parse::<f64>()`).
   - Update unit tests in `dyblue_input.rs`, `rpc_dispatch_tests.rs`, and `develop_capture_rpc.rs` so simulated cards model default `AccelSensitivity = 0.05` and `ScaleDivisor = 1_000_000 * AccelSensitivity`, track written `InputRange` (starting from `"10.0"`) and `AccelSensitivity`, and add regression tests for:
     - Resetting `0.05` -> `1.0` eliminates the 20× scaling / premature `±0.1 V` clipping.
     - Readback mismatch on `InputRange` fails open with `InputFault::DeviceError`.
     - Readback mismatch on `AccelSensitivity` fails open with `InputFault::DeviceError`.
2. **`rust-backend/src/develop_live_preview.rs`**:
   - Add `gain_pa_per_unit: f64` to `StftSetup` and `LiveStft` (defaulting to `1.0` for uncalibrated channels, or `gain` for calibrated channels in `Setup::from_plan`).
   - Multiply samples pushed into `LiveStft::pending` by `lane.stft.gain_pa_per_unit`.
   - Add unit test verifying calibrated `LiveStft` matches calibrated `DspEngine::stft` (+20*log10(v2pa_factor) dB shift) while uncalibrated channels remain at `gain = 1.0`.

3. **Standalone Dyblue Simulator (`tools/dyblue-simulator/dyblue_sim.py` & `test_dyblue_sim.py`)**:
   - Register per-channel `INPUT voltage{k} AccelSensitivity` (default `"1.0"` so configured `--channel-scales` remains at unity) with read/write support (finite positive floats only; reject invalid/`<= 0`/non-finite values with `-EINVAL`) and sensitivity-dependent `ScaleDivisor` reporting (`div * accel_sensitivity`).
   - Add protocol tests in `tools/dyblue-simulator/test_dyblue_sim.py` covering `AccelSensitivity` read/write, invalid value rejection, and sensitivity-dependent `ScaleDivisor` updates, and run `python -m unittest tools/dyblue-simulator/test_dyblue_sim.py`.
4. **Boundary Tolerance Tests (`rust-backend/src/dyblue_input.rs`)**:
   - Cover non-exact readbacks just inside and just outside the tolerances for `InputRange` and `AccelSensitivity`.
