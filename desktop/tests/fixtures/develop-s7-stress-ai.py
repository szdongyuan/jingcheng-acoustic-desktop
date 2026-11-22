"""Deterministic resident AI fixture for the two local S7 stress stations."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import sys
import time
import wave


def check(condition, detail):
    if not condition:
        raise ValueError(detail)


def choose_score(seed, sn):
    digest = hashlib.sha256(seed + b"\0" + sn.encode("ascii")).digest()
    return int.from_bytes(digest[:3], "big") / (1 << 24)


def inspect_wav(segment):
    columns = segment["source_channels"]
    channels = list(range(len(columns)))
    check(columns and all(type(index) is int and index >= 0 for index in columns),
          "invalid mock AI physical channels")
    check(segment["channels"] == channels, "invalid mock AI logical channels")
    check(segment["channel_map"] == [
        {"logical_channel": logical, "source_channel": physical}
        for logical, physical in enumerate(columns)
    ], "mock AI channel mapping did not match the saved recording")
    metadata = segment["metadata"]
    start = metadata["window_start_frame"]
    end = metadata["window_end_frame_exclusive"]
    audio = Path(segment["audio_path"])
    check(audio.is_absolute(), "mock AI WAV path must be absolute")
    hash_pcm = hashlib.sha256()
    with wave.open(str(audio), "rb") as wav:
        rate = wav.getframerate()
        frames = wav.getnframes()
        check(wav.getsampwidth() == 2 and wav.getnchannels() == len(columns)
              and rate == segment["sample_rate"], "mock AI WAV format mismatch")
        check(type(start) is int and type(end) is int and 0 <= start < end <= frames,
              "mock AI analysis window is outside the saved recording")
        remaining = frames
        while remaining:
            count = min(remaining, 65536)
            data = wav.readframes(count)
            check(len(data) == count * len(columns) * 2, "mock AI WAV payload is truncated")
            hash_pcm.update(data)
            remaining -= count
    digest = hash_pcm.hexdigest()
    check(digest == metadata["pcm16_sha256"], "mock AI WAV digest mismatch")
    return {
        "channels": channels,
        "source_channels": columns,
        "sample_rate_hz": rate,
        "frames": frames,
        "window_start_frame": start,
        "window_end_frame_exclusive": end,
        "pcm16_sha256": digest,
    }


def write_choice(directory, filename, choice):
    # The final name is visible only once the JSON is complete. Link creation
    # refuses a duplicate instead of replacing another attempt's receipt.
    temporary = directory / f".{filename}.{os.getpid()}.tmp"
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(choice, stream, allow_nan=False, separators=(",", ":"))
        stream.write("\n")
    try:
        os.link(temporary, directory / filename)
    finally:
        temporary.unlink()


def wait_for_release(directory, sn):
    gate = directory / f"release-{sn}"
    deadline = time.monotonic() + 12
    while not gate.is_file():
        check(time.monotonic() < deadline, f"mock AI timed out waiting for release for {sn}")
        time.sleep(0.01)


def analyze(message, seed, delay_ms, control_dir):
    request = message["request"]
    check(message["message_type"] == "analyze" and request["protocol_version"] == 1
          and message["request_id"] == request["request_id"], "invalid mock AI request")
    context = request["context"]
    sn = context["workorder"]["sn"]
    check(isinstance(sn, str) and re.fullmatch(r"PLC-[AB]-[0-9]{2,3}", sn),
          "mock AI requires a coded S7 fixture SN")
    segment, = request["segments"]
    check(segment["role"] == "device_1", "mock AI received an unexpected segment")
    wave_receipt = inspect_wav(segment)
    artifacts_dir = Path(message["artifacts_dir"])
    check(artifacts_dir.is_absolute() and artifacts_dir.is_dir(),
          "mock AI requires an absolute artifacts directory")
    score = choose_score(seed, sn)
    identity = {
        "request_id": request["request_id"],
        "test_run_id": request["test_run_id"],
        "audio_id": segment["segment_id"],
        "toolchain_id": request["toolchain_id"],
    }
    choice = {
        **identity,
        **wave_receipt,
        "config_id": context["config_id"],
        "sn": sn,
        "score": score,
        "ai_label": "OK",
        "pid": os.getpid(),
    }
    write_choice(artifacts_dir, "choice.json", choice)
    if control_dir is not None:
        write_choice(control_dir, f"ai-{sn}.json", choice)
        wait_for_release(control_dir, sn)
    if delay_ms:
        time.sleep(delay_ms / 1000)
    return {
        "message_type": "result",
        "request_id": identity["request_id"],
        "response": {
            **identity,
            "protocol_version": 1,
            "ai_result": {"ai_label": "OK", "score": score, "extra": {"channel_index": 0}},
        },
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", default="jingchen-plc-alternating-v1")
    parser.add_argument("--delay-ms", type=int, default=0)
    parser.add_argument("--control-dir", type=Path)
    args = parser.parse_args()
    check(0 <= args.delay_ms <= 1000, "mock AI delay must be 0 to 1000 ms")
    if args.control_dir is not None:
        check(args.control_dir.is_absolute() and args.control_dir.is_dir(),
              "mock AI control directory must be an existing absolute path")
    seed = args.seed.encode("ascii")
    check(seed and b"\0" not in seed, "invalid mock AI seed")
    for line in sys.stdin:
        reply = analyze(json.loads(line), seed, args.delay_ms, args.control_dir)
        print(json.dumps(reply, allow_nan=False, separators=(",", ":")), flush=True)


if __name__ == "__main__":
    main()
