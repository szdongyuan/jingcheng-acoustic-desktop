#!/usr/bin/env python3
"""Standalone VE3668N TCP simulator (Python standard library only).

Use --port 0 --ready-file PATH to get an isolated endpoint. Per-channel CLI
values can be specified once (broadcast) or as a list of --channels entries.
"""

import argparse
import errno
import json
import math
import os
from pathlib import Path
import signal
import socket
import socketserver
import struct
import tempfile
import threading
import time


DEVICE = b"iio:device0"
RANGES = {float(value): value for value in ("10", "5", "2.5", "1", "0.5", "0.1", "0.02")}
MAX_WORD = (1 << 23) - 1
MIN_WORD = -(1 << 23)
DIN1 = 0x0200
DEFAULT_ATTRIBUTES = {
    b"DeviceMode": "Master",
    b"TransferMode": "Online",
    b"TriggerMode": "Default",
    b"SamplingSize": "4294967295",
    b"SamplingFrequency": "51200",
}


def decimal(value):
    if not value.isdigit():
        raise ValueError("expected unsigned decimal")
    return int(value)


def cli_options():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=30431, help="TCP port (0 for an ephemeral port)")
    parser.add_argument("--ready-file", type=Path, help="publish listening endpoint as JSON")
    parser.add_argument("--machine-id", default="VE3668N-SIM-001")
    parser.add_argument("--model", default="VE3668N")
    parser.add_argument("--channels", type=int, choices=range(1, 9), default=1)
    parser.add_argument("--channel-ranges", default="10.0", help="Vpeak per channel")
    parser.add_argument("--channel-scales", default="1.42045455:1000000.0", help="multiplier:divisor per channel")
    parser.add_argument("--channel-rms-v", default="0.05", help="target sine RMS volts per channel")
    parser.add_argument("--signal-freq-hz", type=float, default=1000.0)
    parser.add_argument("--fault-mode", default="none",
                        help="none, rate_mismatch, drop_after_frames:N, stall_after_frames:N, bad_packet, unavailable, clip")
    args = parser.parse_args()

    def per_channel(raw, parse):
        parts = raw.split(",")
        if len(parts) not in (1, args.channels):
            raise ValueError("expected one value or one per channel")
        return [parse(part) for part in (parts * args.channels if len(parts) == 1 else parts)]

    def nonnegative(raw):
        value = float(raw)
        if not math.isfinite(value) or value < 0:
            raise ValueError("expected a finite, non-negative number")
        return value

    def scale(raw):
        mult, div = map(nonnegative, raw.replace("/", ":").split(":"))
        if div == 0 or not 0 < mult / div < math.inf:
            raise ValueError("channel scale must be finite and positive")
        return mult, div

    def canonical_range(raw):
        return RANGES[float(raw)]

    try:
        args.channel_ranges = per_channel(args.channel_ranges, canonical_range)
        args.channel_scales = per_channel(args.channel_scales, scale)
        args.channel_rms_v = per_channel(args.channel_rms_v, nonnegative)
        args.fault_mode, sep, limit = args.fault_mode.partition(":")
        if args.fault_mode in ("drop_after_frames", "stall_after_frames") and sep:
            args.frame_limit = decimal(limit.encode("ascii"))
        elif not sep and args.fault_mode in ("none", "rate_mismatch", "bad_packet", "unavailable", "clip"):
            args.frame_limit = None
        else:
            raise ValueError("invalid --fault-mode (frame counts must be non-negative integers)")
        if not 0 <= args.port <= 65535 or not 0 < args.signal_freq_hz < math.inf:
            raise ValueError("expected port 0..65535 and a positive, finite signal frequency")
        for label, value, limit in [("--machine-id", args.machine_id, 128), ("--model", args.model, 64)]:
            if not value.strip() or len(value) > limit or not all(" " <= c <= "~" for c in value):
                raise ValueError(f"{label} must be printable ASCII (1..{limit} characters)")
    except KeyError:
        parser.error("--channel-ranges must use VE3668N ranges: " + ", ".join(RANGES.values()))
    except ValueError as error:
        parser.error(str(error))
    return args


class Card:
    """Device attributes are shared by discovery, control and data clients."""

    def __init__(self, options):
        self.options = options
        self.lock = threading.Lock()
        self.rate_written = False
        self.attributes = {(key,): value for key, value in DEFAULT_ATTRIBUTES.items()}
        self.attributes.update({
            (b"MachineId",): options.machine_id,
            (b"Model",): options.model,
            (b"DeviceStatus",): "Unavailable" if options.fault_mode == "unavailable" else "Available",
        })
        for k, ((mult, div), voltage_range) in enumerate(zip(options.channel_scales, options.channel_ranges)):
            for key, value in [(b"InputType", "IEPE"), (b"InputRange", voltage_range),
                               (b"AccelSensitivity", "1.0"),
                               (b"ScaleMultiplier", str(mult)), (b"ScaleDivisor", str(div))]:
                self.attributes[self.channel_key(k, key)] = value

    @staticmethod
    def channel_key(index, key):
        return b"INPUT", f"voltage{index}".encode("ascii"), key

    def read(self, key):
        with self.lock:
            value = self.attributes.get(key)
            if key == (b"SamplingFrequency",) and self.rate_written and self.options.fault_mode == "rate_mismatch":
                return str(int(value) - 1 if value == "102400" else int(value) + 1)
            return value

    def write(self, key, data):
        with self.lock:
            if key not in self.attributes:
                return -errno.ENOENT
            try:
                value = data.decode("ascii")
                if key == (b"SamplingFrequency",):
                    rate = decimal(data)
                    if not 4000 <= rate <= 102400:
                        return -errno.EINVAL
                    value = str(rate)
                    self.rate_written = True
                elif key == (b"SamplingSize",):
                    if not 1 <= decimal(data) <= 4294967295:
                        return -errno.EINVAL
                elif key in ((b"DeviceMode",), (b"TransferMode",), (b"TriggerMode",)):
                    if value != DEFAULT_ATTRIBUTES[key[0]]:
                        return -errno.EINVAL
                elif key[-1] == b"InputType":
                    if value != "IEPE":
                        return -errno.EINVAL
                elif key[-1] == b"InputRange":
                    value = RANGES[float(value)]
                elif key[-1] == b"AccelSensitivity":
                    sensitivity = float(value)
                    if not 0.0 < sensitivity < math.inf:
                        return -errno.EINVAL
                    k = int(key[1][len(b"voltage"):])
                    _, divisor = self.options.channel_scales[k]
                    self.attributes[self.channel_key(k, b"ScaleDivisor")] = str(divisor * sensitivity)
                    value = str(sensitivity)
                else:
                    return -errno.EACCES
            except (KeyError, ValueError):
                return -errno.EINVAL
            self.attributes[key] = value
            return len(data)

    def open(self, mask):
        with self.lock:
            for channels in range(1, self.options.channels + 1):
                if mask == f"{DIN1 | ((1 << channels) - 1):08x}".encode("ascii"):
                    ranges = [float(self.attributes[self.channel_key(k, b"InputRange")]) for k in range(channels)]
                    clip = self.options.fault_mode == "clip"
                    volts_per_count = []
                    for k, (mult, div) in enumerate(self.options.channel_scales[:channels]):
                        # Sensitivity changes the reported scale, not the physical ADC.
                        # The clip fault targets the rails the client decodes.
                        if clip:
                            div = float(self.attributes[self.channel_key(k, b"ScaleDivisor")])
                            if not 0.0 < div < math.inf:
                                return -errno.ERANGE, None
                        lsb = mult / div
                        if clip and (not 0.0 < lsb < math.inf or MAX_WORD * lsb < ranges[k]):
                            return -errno.ERANGE, None
                        volts_per_count.append(lsb)
                    rate = int(self.attributes[(b"SamplingFrequency",)])
                    return 0, Capture(self.options, mask, rate, ranges, volts_per_count)
            return -errno.EINVAL, None


class Capture:
    def __init__(self, options, mask, rate, ranges, volts_per_count):
        self.options = options
        self.mask = mask
        self.rate = rate
        self.words = struct.Struct("<" + "I" * (len(ranges) + 1))
        self.signal = list(zip(ranges, options.channel_rms_v, volts_per_count))
        self.step = math.tau * (options.signal_freq_hz % rate) / rate
        self.sent = 0
        self.due = time.monotonic()

    def samples(self, frames):
        packet = bytearray(frames * self.words.size)
        clip = self.options.fault_mode == "clip"
        for index in range(frames):
            frame = self.sent + index
            sine = math.sin(frame * self.step) if not clip else 0.0
            words = []
            for volts, rms, lsb in self.signal:
                if clip:
                    # Round outward to ensure the ADC quantization doesn't put
                    # nominal full-scale samples just below the clip threshold.
                    raw = round(min(MAX_WORD, volts / lsb))
                    if raw < MAX_WORD and raw * lsb < volts:
                        raw += 1
                    if frame % 2:
                        raw = -raw
                else:
                    voltage = max(-volts, min(volts, rms * (math.sqrt(2) * sine)))
                    raw = round(max(MIN_WORD, min(MAX_WORD, voltage / lsb)))
                words.append(raw & 0xFFFFFF)
            self.words.pack_into(packet, index * self.words.size, *words, 0)  # DIN1 idle
        return packet

    def read(self, requested):
        if requested <= 0 or requested % self.words.size:
            return f"{-errno.EINVAL}\n".encode("ascii"), False
        count = min(2048, requested // self.words.size)
        limit = self.options.frame_limit
        drop = self.options.fault_mode == "drop_after_frames"
        if limit is not None:
            count = min(count, limit - self.sent)
        if not count:
            return (b"", True) if drop else (b"0\n", False)
        payload = self.samples(count)
        # Monotonic pacing compensates for processing and round trip time,
        # without sending a burst of stale frames after an idle client pause.
        self.due = max(self.due + count / self.rate, time.monotonic())
        time.sleep(max(0.0, self.due - time.monotonic()))
        self.sent += count
        mask = b"00000000" if self.options.fault_mode == "bad_packet" else self.mask
        return f"{len(payload)}\n".encode("ascii") + mask + b"\n" + payload, drop and self.sent == limit


class Session(socketserver.StreamRequestHandler):
    disable_nagle_algorithm = True

    def reply_int(self, value):
        self.wfile.write(f"{value}\n".encode("ascii"))

    def handle(self):
        card = self.server.card
        capture = None
        try:
            while True:
                line = self.rfile.readline(257)
                if not line or len(line) > 256 or not line.endswith(b"\r\n"):
                    return
                parts = line[:-2].split()
                if not parts:
                    self.reply_int(-errno.EINVAL)
                    continue
                command, *args = parts
                if not args or args.pop(0) != DEVICE:
                    self.reply_int(-errno.ENODEV)
                elif command == b"READ":
                    value = card.read(tuple(args))
                    if value is None:
                        self.reply_int(-errno.ENOENT)
                    else:
                        value = value.encode("ascii")
                        self.wfile.write(f"{len(value)}\n".encode("ascii") + value + b"\n")
                elif command == b"WRITE" and len(args) >= 2:
                    try:
                        length = decimal(args.pop())
                        if length > 128:
                            raise ValueError("attribute too long")
                    except ValueError:
                        self.reply_int(-errno.EINVAL)
                        return  # cannot recover framing without a valid byte count
                    data = self.rfile.read(length)
                    if len(data) != length:
                        return
                    self.reply_int(card.write(tuple(args), data))
                elif command == b"OPEN2" and len(args) == 3 and args[0] == b"1" and args[2] == b"CYCLIC":
                    if capture is not None:
                        self.reply_int(-errno.EBUSY)
                    else:
                        status, capture = card.open(args[1].lower())
                        self.reply_int(status)
                elif command == b"READBUF2" and capture is not None and len(args) == 1 and args[0].isdigit():
                    packet, dropped = capture.read(decimal(args[0]))
                    if packet:
                        self.wfile.write(packet)
                    if dropped:
                        print(f"dropped data connection after {capture.sent} frames", flush=True)
                        return  # unexpected EOF, with no CLOSE acknowledgement
                elif command == b"CLOSE" and not args:
                    self.reply_int(0)
                    return
                else:
                    self.reply_int(-errno.EINVAL)
        except ConnectionError:
            pass  # clients may abandon a probe or capture at any point


def publish_ready(path, ready):
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=path.parent, delete=False)
    temporary = Path(temp.name)
    try:
        with temp:
            json.dump(ready, temp)
            temp.write("\n")
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def main():
    options = cli_options()

    class Server(socketserver.ThreadingTCPServer):
        address_family = socket.AF_INET6 if ":" in options.host else socket.AF_INET
        daemon_threads = True

    def stop(_signal, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    try:
        with Server((options.host, options.port), Session) as server:
            server.card = Card(options)
            ready = dict(host=options.host, port=server.server_address[1], machine_id=options.machine_id,
                         model=options.model, channels=options.channels)
            if options.ready_file:
                publish_ready(options.ready_file, ready)
            print(json.dumps(ready), flush=True)
            server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
