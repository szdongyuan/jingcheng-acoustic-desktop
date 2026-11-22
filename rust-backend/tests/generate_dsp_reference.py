"""Regenerate deterministic numeric contracts from the existing Python DSP.

Run from the repository root: python rust-backend/tests/generate_dsp_reference.py
The checked-in fixture lets Rust tests run without Python/SciPy installed.
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

import numpy as np

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
from app.service.analysis.dsp import (  # noqa: E402
    SplDetector,
    a_weighting,
    apply_mic_calibration,
    c_weighting,
    compute_fft_spectrum,
    compute_octave_bands,
    compute_spl_leq,
    compute_spl_trace,
    compute_stft,
)


def main() -> None:
    rng = np.random.default_rng(20261116)
    cases = []
    for name, size, rate, nfft, weighting in [
        ("short_padded", 11, 44100.0, 32, "Z"),
        ("odd_nfft", 23, 48000.0, 17, "A"),
        ("tail_window", 51, 32000.0, 16, "C"),
        ("exact_window", 32, 44100.0, 32, "Z"),
        ("single_sample", 1, 8000.0, 1, "Z"),
        ("production_fft", 2049, 48000.0, 1024, "C"),
    ]:
        signal = (rng.standard_normal(size) * 0.06 + 0.004).astype(np.float64)
        frequencies, levels = compute_fft_spectrum(signal, rate, nfft, weighting)
        cases.append({"name": name, "signal": signal.tolist(), "sample_rate": rate,
                      "nfft": nfft, "weighting": weighting, "frequencies": frequencies.tolist(),
                      "levels_db": levels.tolist()})

    stft = []
    for name, size, rate, nfft, overlap in [
        ("even", 35, 48000.0, 8, 0.5),
        ("odd", 27, 32000.0, 7, 0.25),
        ("short", 5, 44100.0, 16, 0.5),
        ("one", 1, 44100.0, 8, 0.0),
        ("production_stft", 1300, 44100.0, 512, 0.5),
    ]:
        signal = (rng.standard_normal(size) * 0.08 + 0.003).astype(np.float64)
        times, frequencies, levels = compute_stft(signal, rate, nfft, overlap)
        stft.append({"name": name, "signal": signal.tolist(), "sample_rate": rate,
                     "nfft": nfft, "overlap": overlap, "times": times.tolist(),
                     "frequencies": frequencies.tolist(), "levels_db": levels.tolist()})

    spl = []
    for weighting in ("Z", "A", "C"):
        chunks = [(rng.standard_normal(size) * 0.02 + 0.001).astype(np.float64)
                  for size in (13, 16, 7, 21)]
        detector = SplDetector(48000.0, weighting, 0.125)
        levels = [detector.process(chunk) for chunk in chunks]
        concatenated = np.concatenate(chunks)
        trace_times, trace_levels = compute_spl_trace(
            concatenated, 48000.0, weighting, 0.125, chunk_duration=16 / 48000.0,
        )
        spl.append({"weighting": weighting, "sample_rate": 48000.0, "time_constant": 0.125,
                    "chunks": [chunk.tolist() for chunk in chunks], "levels_db": levels,
                    "leq_db": compute_spl_leq(concatenated, 48000.0, weighting),
                    "trace_times": trace_times, "trace_levels_db": trace_levels})
    frequencies = np.array([0.0, 20.0, 31.5, 100.0, 1000.0, 4000.0, 10000.0, 24000.0])
    octave = []
    for name, size, rate, weighting, silent in [
        ("one_sample", 1, 48000.0, "Z", False),
        ("two_samples", 2, 44100.0, "A", False),
        ("before_pad_boundary", 27, 32000.0, "C", False),
        ("after_pad_boundary", 28, 32000.0, "Z", False),
        ("silence", 256, 48000.0, "A", True),
        ("random_8k", 1024, 8000.0, "Z", False),
        ("random_44k", 2048, 44100.0, "A", False),
        ("random_48k", 4096, 48000.0, "C", False),
        ("random_96k", 2048, 96000.0, "Z", False),
        ("random_192k", 2048, 192000.0, "A", False),
        ("just_below_nyquist", 1024, 2 * 20000 * (2 ** (1 / 6)) * (1 - 1e-8), "Z", False),
        ("just_above_nyquist", 1024, 2 * 20000 * (2 ** (1 / 6)) * (1 + 1e-8), "C", False),
        ("no_valid_bands", 64, 40.0, "Z", False),
    ]:
        signal = np.zeros(size, dtype=np.float64) if silent else (rng.standard_normal(size) * 0.06 + 0.004).astype(np.float64)
        centers, levels = compute_octave_bands(signal, rate, weighting)
        octave.append({"name": name, "signal": signal.tolist(), "sample_rate": rate,
                       "weighting": weighting, "centers": centers.tolist(),
                       "levels_db": [None if np.isneginf(level) else float(level) for level in levels]})

    rate = 48000.0
    times = np.arange(8192, dtype=np.float64) / rate
    tones = (0.3 * np.sin(2 * np.pi * 25 * times)
             + 0.1 * np.sin(2 * np.pi * 1000 * times)
             + 0.02 * np.sin(2 * np.pi * 15000 * times) + 0.05)
    centers, levels = compute_octave_bands(tones, rate, "Z")
    octave.append({"name": "mixed_tones_and_dc", "signal": tones.tolist(), "sample_rate": rate,
                   "weighting": "Z", "centers": centers.tolist(),
                   "levels_db": [None if np.isneginf(level) else float(level) for level in levels]})

    calibration = []
    for sensitivity in (None, 0.0, 0.5, -2.0, 3.125):
        signal = np.array([-1.0, -0.1, 0.0, 0.5, 1.0], dtype=np.float64)
        calibration.append({"signal": signal.tolist(), "sensitivity": sensitivity,
                            "result": apply_mic_calibration(signal, sensitivity).tolist()})
    fixture = {"generator": "app.service.analysis.dsp + NumPy/SciPy", "fft": cases,
               "stft": stft, "spl": spl, "octave": octave, "calibration": calibration,
               "weights": {"frequencies": frequencies.tolist(),
                           "a_db": a_weighting(frequencies).tolist(),
                           "c_db": c_weighting(frequencies).tolist()}}
    path = Path(__file__).with_name("fixtures") / "dsp_reference.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(fixture, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    print(path)


if __name__ == "__main__":
    main()
