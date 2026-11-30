"""Black-box tests for the standalone simulator CLI and its TCP wire protocol."""

import errno
import json
import math
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import contextmanager


SIMULATOR = Path(__file__).with_name("dyblue_sim.py")
DEVICE = "iio:device0"
DEFAULT_SCALE = 1.42045455 / 1_000_000


def adc_voltage(word, scale=DEFAULT_SCALE):
    raw = word & 0xFFFFFF
    if raw & 0x800000:
        raw -= 0x1000000
    return raw * scale


class Wire:
    def __init__(self, sock, reader):
        self.sock = sock
        self.reader = reader

    def command(self, command):
        self.sock.sendall((command + "\r\n").encode("ascii"))
        return self.reader.readline()

    def read(self, attribute):
        length = int(self.command(f"READ {DEVICE} {attribute}"))
        if length < 0:
            return length
        value = self.reader.read(length)
        if self.reader.read(1) != b"\n":
            raise AssertionError("attribute payload must end with LF")
        return value.decode("ascii")

    def write(self, attribute, value):
        self.sock.sendall(f"WRITE {DEVICE} {attribute} {len(value)}\r\n".encode("ascii"))
        # Deliberately split the payload and do not send a trailing newline.
        self.sock.sendall(value[:1])
        self.sock.sendall(value[1:])
        return int(self.reader.readline())

    def open(self, mask):
        return self.command(f"OPEN2 {DEVICE} 1 {mask} CYCLIC")

    def block(self, requested, mask, channels):
        length = int(self.command(f"READBUF2 {DEVICE} {requested}"))
        if length == 0:
            return []
        if not 0 < length <= requested or self.reader.readline() != mask + b"\n":
            raise AssertionError("invalid READBUF2 length or mask")
        payload = self.reader.read(length)
        if len(payload) != length:
            raise AssertionError("truncated READBUF2 payload")
        return list(struct.iter_unpack("<" + "I" * (channels + 1), payload))


class SimulatorTests(unittest.TestCase):
    def start(self, *args):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        directory = Path(temporary.name)
        ready_file = directory / "sim.ready.json"
        process = subprocess.Popen(
            [sys.executable, str(SIMULATOR), "--port", "0", "--ready-file", str(ready_file), *args],
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )

        def stop():
            if process.poll() is None:
                process.terminate()
            try:
                process.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate(timeout=3)

        self.addCleanup(stop)
        deadline = time.monotonic() + 5
        while not ready_file.exists():
            if process.poll() is not None:
                self.fail(process.stderr.read().decode(errors="replace"))
            if time.monotonic() >= deadline:
                self.fail("simulator did not publish readiness")
            time.sleep(0.01)
        ready = json.loads(ready_file.read_text(encoding="utf-8"))
        self.assertEqual(list(directory.iterdir()), [ready_file])
        return ready

    @contextmanager
    def connect(self, ready):
        with socket.create_connection((ready["host"], ready["port"]), timeout=2) as sock:
            with sock.makefile("rb") as reader:
                yield Wire(sock, reader)

    def test_empty_command_returns_an_error_without_losing_framing(self):
        ready = self.start()
        with self.connect(ready) as wire:
            self.assertLess(int(wire.command("")), 0)
            self.assertEqual(wire.read("MachineId"), "VE3668N-SIM-001")

    def test_ephemeral_ready_file_and_control_handshake(self):
        ready = self.start()
        self.assertGreater(ready["port"], 0)
        self.assertEqual(ready, dict(host="127.0.0.1", port=ready["port"],
                                     machine_id="VE3668N-SIM-001", model="VE3668N", channels=1))
        self.assertNotEqual(ready["port"], 30431)
        with self.connect(ready) as control, self.connect(ready) as probe:
            self.assertEqual(control.read("MachineId"), ready["machine_id"])
            self.assertEqual(control.read("Model"), ready["model"])
            self.assertEqual(control.read("DeviceStatus"), "Available")
            for attr, value in [("DeviceMode", "Master"), ("TransferMode", "Online"),
                                ("TriggerMode", "Default"), ("SamplingSize", "4294967295"),
                                ("SamplingFrequency", "51200"), ("INPUT voltage0 InputType", "IEPE"),
                                ("INPUT voltage0 InputRange", "2.5"),
                                ("INPUT voltage0 AccelSensitivity", "1.0")]:
                with self.subTest(attr=attr):
                    self.assertEqual(control.write(attr, value.encode()), len(value))
                    self.assertEqual(probe.read(attr), value)
            self.assertLess(control.write("INPUT voltage0 InputRange", b"3.7"), 0)
            self.assertLess(control.write("SamplingFrequency", b"102401"), 0)
            self.assertLess(control.write("MachineId", b"immutable"), 0)
            self.assertEqual(probe.read("INPUT voltage0 InputRange"), "2.5")
            self.assertEqual(probe.read("SamplingFrequency"), "51200")
            self.assertLess(probe.read("INPUT voltage1 InputRange"), 0)

    def test_accel_sensitivity_updates_only_its_channels_scale_divisor(self):
        ready = self.start("--channels", "2", "--channel-scales", "2:800000,3:1200000")
        sensitivity = "INPUT voltage0 AccelSensitivity"
        divisor = "INPUT voltage0 ScaleDivisor"
        with self.connect(ready) as control, self.connect(ready) as probe:
            for k, configured_divisor in enumerate([800_000.0, 1_200_000.0]):
                self.assertEqual(probe.read(f"INPUT voltage{k} AccelSensitivity"), "1.0")
                self.assertEqual(probe.read(f"INPUT voltage{k} ScaleDivisor"), str(configured_divisor))
            self.assertEqual(control.write(sensitivity, b"0.0500"), 6)
            self.assertEqual(probe.read(sensitivity), "0.05")
            self.assertEqual(probe.read(divisor), str(800_000.0 * 0.05))
            self.assertEqual(probe.read("INPUT voltage0 ScaleMultiplier"), "2.0")
            self.assertEqual(probe.read("INPUT voltage1 AccelSensitivity"), "1.0")
            self.assertEqual(probe.read("INPUT voltage1 ScaleDivisor"), "1200000.0")
            self.assertEqual(control.write(sensitivity, b"1.0"), 3)
            self.assertEqual(probe.read(sensitivity), "1.0")
            self.assertEqual(probe.read(divisor), "800000.0")

    def test_accel_sensitivity_rejects_invalid_values_without_changing_scale(self):
        ready = self.start()
        sensitivity = "INPUT voltage0 AccelSensitivity"
        with self.connect(ready) as wire:
            self.assertEqual(wire.write(sensitivity, b"0.5"), 3)
            for invalid in [b"", b"bad", b"\xff", b"0", b"-0.0", b"-1", b"nan", b"inf", b"-inf", b"1e999"]:
                with self.subTest(invalid=invalid):
                    self.assertEqual(wire.write(sensitivity, invalid), -errno.EINVAL)
                    self.assertEqual(wire.read(sensitivity), "0.5")
                    self.assertEqual(wire.read("INPUT voltage0 ScaleDivisor"), "500000.0")

    def test_signed_adc_scaling_rms_and_multichannel_lifecycle(self):
        ready = self.start("--channels", "2", "--channel-ranges", "2.5,0.5",
                           "--channel-scales", "1.42045455:1000000.0,2/1000000",
                           "--channel-rms-v", "0.05,0.10", "--signal-freq-hz", "500",
                           "--machine-id", "SIM-2", "--model", "VP3668N")
        self.assertEqual((ready["machine_id"], ready["model"], ready["channels"]), ("SIM-2", "VP3668N", 2))
        with self.connect(ready) as control, self.connect(ready) as data:
            self.assertEqual(control.read("MachineId"), "SIM-2")
            self.assertEqual(control.read("Model"), "VP3668N")
            self.assertEqual(control.write("SamplingFrequency", b"4000"), 4)
            scales = []
            for k, voltage_range in enumerate(["2.5", "0.5"]):
                prefix = f"INPUT voltage{k} "
                self.assertEqual(control.read(prefix + "InputRange"), voltage_range)
                scales.append(float(control.read(prefix + "ScaleMultiplier")) /
                              float(control.read(prefix + "ScaleDivisor")))
            self.assertEqual(scales, [DEFAULT_SCALE, 2e-6])
            self.assertAlmostEqual(adc_voltage(0xEC006357, scales[0]), 0.0361235797, places=10)
            self.assertAlmostEqual(adc_voltage(0xECFF9CA9, scales[0]), -0.0361235797, places=10)
            self.assertLess(int(data.command(f"READBUF2 {DEVICE} 12")), 0)
            for invalid_mask in ["203", "00000003", "00000205", "00000207"]:
                self.assertLess(int(data.open(invalid_mask)), 0)
            # The server starts its pacing clock during OPEN2, before the reply.
            start = time.monotonic()
            self.assertEqual(data.open("00000203"), b"0\n")
            self.assertLess(int(data.command(f"READBUF2 {DEVICE} 13")), 0)
            # Split a sine period across replies to catch an accidental phase reset.
            frames = data.block(255 * 12, b"00000203", 2) + data.block(257 * 12, b"00000203", 2)
            self.assertGreaterEqual(time.monotonic() - start, 0.105)  # 512/4000 s
            self.assertEqual(len(frames), 512)
            self.assertTrue(all(din1 == 0 for _, _, din1 in frames))
            for k, target in enumerate([0.05, 0.10]):
                volts = [adc_voltage(frame[k], scales[k]) for frame in frames]
                self.assertAlmostEqual(math.sqrt(sum(v*v for v in volts) / len(volts)), target, places=6)
                for index in (2, 6, 255, 257):
                    expected = math.sqrt(2) * target * math.sin(math.tau * index / 8)
                    self.assertAlmostEqual(volts[index], expected, delta=scales[k] / 2)
            self.assertEqual(data.command(f"CLOSE {DEVICE}"), b"0\n")
            self.assertEqual(data.reader.read(1), b"")
            self.assertEqual(control.read("SamplingFrequency"), "4000")
        with self.connect(ready) as data:
            # The 2-channel card also supports capturing a contiguous prefix.
            self.assertEqual(data.open("00000201"), b"0\n")
            self.assertEqual(len(data.block(8, b"00000201", 1)), 1)

    def test_eight_channel_mask_and_broadcast_defaults(self):
        ready = self.start("--channels", "8")
        with self.connect(ready) as wire:
            self.assertEqual(wire.read("INPUT voltage7 InputRange"), "10")
            self.assertLess(wire.read("INPUT voltage8 InputRange"), 0)
            self.assertEqual(wire.open("000002ff"), b"0\n")
            self.assertEqual(len(wire.block(72, b"000002ff", 8)), 2)

    def test_rate_mismatch_only_after_write(self):
        ready = self.start("--fault-mode", "rate_mismatch")
        with self.connect(ready) as wire:
            self.assertEqual(wire.read("SamplingFrequency"), "51200")
            self.assertEqual(wire.write("SamplingFrequency", b"48000"), 5)
            self.assertTrue(wire.read("SamplingFrequency").isascii())
            self.assertNotEqual(int(wire.read("SamplingFrequency")), 48000)

    def test_drop_after_exact_total_even_when_request_exceeds_remaining_frames(self):
        ready = self.start("--fault-mode", "drop_after_frames:256")
        with self.connect(ready) as wire:
            self.assertEqual(wire.open("00000201"), b"0\n")
            self.assertEqual(len(wire.block(8 * 128, b"00000201", 1)), 128)
            self.assertEqual(len(wire.block(8 * 512, b"00000201", 1)), 128)
            try:
                self.assertEqual(wire.reader.read(1), b"")  # unsolicited disconnect, no CLOSE
            except (ConnectionResetError, ConnectionAbortedError):
                pass
        with self.connect(ready) as control:
            self.assertEqual(control.read("DeviceStatus"), "Available")

    def test_stall_after_exact_total_replies_only_zero_until_close(self):
        ready = self.start("--fault-mode", "stall_after_frames:7")
        with self.connect(ready) as wire:
            self.assertEqual(wire.open("00000201"), b"0\n")
            self.assertEqual(len(wire.block(8 * 32, b"00000201", 1)), 7)
            for _ in range(3):
                self.assertEqual(wire.block(8 * 32, b"00000201", 1), [])
            self.assertEqual(wire.command(f"CLOSE {DEVICE}"), b"0\n")

    def test_bad_packet_is_rejected_by_the_wire_shape(self):
        ready = self.start("--fault-mode", "bad_packet")
        with self.connect(ready) as wire:
            self.assertEqual(wire.open("00000201"), b"0\n")
            with self.assertRaisesRegex(AssertionError, "invalid READBUF2 length or mask"):
                wire.block(16, b"00000201", 1)

    def test_unavailable_status(self):
        ready = self.start("--fault-mode", "unavailable")
        with self.connect(ready) as wire:
            self.assertEqual(wire.read("DeviceStatus"), "Unavailable")

    def test_clip_hits_both_normalized_rails(self):
        # Even if the configured sine aliases to DC, the clip fault drives
        # both rails rather than depending on the sign of that sine.
        ready = self.start("--fault-mode", "clip", "--signal-freq-hz", "51200")
        with self.connect(ready) as wire:
            self.assertEqual(wire.write("INPUT voltage0 InputRange", b"2.5"), 3)
            self.assertEqual(wire.open("00000201"), b"0\n")
            frames = wire.block(8 * 128, b"00000201", 1)
            samples = [adc_voltage(word) / 2.5 for word, _ in frames]
            self.assertGreaterEqual(max(samples), 1.0)
            self.assertLessEqual(min(samples), -1.0)
            self.assertLess(max(map(abs, samples)), 1.000001)

    def test_clip_rejects_unrepresentable_range_until_reconfigured(self):
        ready = self.start("--fault-mode", "clip", "--channel-scales", "1:1000000")
        with self.connect(ready) as control, self.connect(ready) as data:
            self.assertEqual(control.read("INPUT voltage0 InputRange"), "10")
            self.assertLess(int(data.open("00000201")), 0)  # ADC tops out at 8.388607 V
            self.assertEqual(control.write("INPUT voltage0 InputRange", b"5"), 1)
            self.assertEqual(data.open("00000201"), b"0\n")
            frames = data.block(8 * 16, b"00000201", 1)
            samples = [adc_voltage(word, 1e-6) / 5 for word, _ in frames]
            self.assertGreaterEqual(max(samples), 1.0)
            self.assertLessEqual(min(samples), -1.0)

    def test_clip_uses_the_sensitivity_adjusted_divisor(self):
        ready = self.start("--fault-mode", "clip", "--channel-scales", "1:1000000")
        with self.connect(ready) as control, self.connect(ready) as data:
            self.assertEqual(int(data.open("00000201")), -errno.ERANGE)
            self.assertEqual(control.write("INPUT voltage0 AccelSensitivity", b"0.5"), 3)
            self.assertEqual(data.open("00000201"), b"0\n")
            frames = data.block(8 * 2, b"00000201", 1)
            volts_per_count = 1.0 / float(control.read("INPUT voltage0 ScaleDivisor"))
            self.assertEqual(len(frames), 2)
            for (word, _), rail in zip(frames, [10.0, -10.0]):
                self.assertAlmostEqual(adc_voltage(word, volts_per_count), rail, delta=volts_per_count)

    def test_clip_rejects_sensitivities_that_make_the_effective_scale_unusable(self):
        for divisor, sensitivity in [(0.5, b"5e-324"), (2.0, b"5e-324"), (2.0, b"1e308")]:
            with self.subTest(divisor=divisor, sensitivity=sensitivity):
                ready = self.start("--fault-mode", "clip", "--channel-scales", f"1:{divisor}")
                with self.connect(ready) as wire:
                    self.assertEqual(wire.write("INPUT voltage0 AccelSensitivity", sensitivity), len(sensitivity))
                    self.assertEqual(int(wire.open("00000201")), -errno.ERANGE)

    def test_clip_validates_each_enabled_channel_but_not_inactive_channels(self):
        ready = self.start("--fault-mode", "clip", "--channels", "2", "--channel-ranges", "5,10",
                           "--channel-scales", "1:1000000")
        with self.connect(ready) as data:
            self.assertLess(int(data.open("00000203")), 0)  # only the second channel is invalid
            self.assertEqual(data.open("00000201"), b"0\n")

    def test_invalid_cli_options_exit_before_publishing_ready(self):
        for args in [("--channels", "9"), ("--channels", "2", "--channel-rms-v", "0.1,0.2,0.3"),
                     ("--channel-ranges", "3.7"), ("--channel-scales", "1/0"),
                     ("--signal-freq-hz", "nan"), ("--fault-mode", "drop_after_frames:-1")]:
            with self.subTest(args=args), tempfile.TemporaryDirectory() as directory:
                ready = Path(directory) / "ready.json"
                result = subprocess.run([sys.executable, str(SIMULATOR), "--port", "0",
                                         "--ready-file", str(ready), *args], capture_output=True, timeout=5)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(b"error:", result.stderr)
                self.assertFalse(ready.exists())


if __name__ == "__main__":
    unittest.main()
