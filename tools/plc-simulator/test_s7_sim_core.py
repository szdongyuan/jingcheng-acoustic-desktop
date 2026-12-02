import socket
import struct
import threading
import time
import unittest
from unittest.mock import Mock, patch

from s7_sim_core import (
    BIT_FINISH, BIT_START, BIT_TESTING, DB_MEMORY_BYTES, DEFAULT_STATION_DB, PlcSimulatorManager,
)


def _tpkt(body: bytes) -> bytes:
    return b"\x03\x00" + struct.pack(">H", len(body) + 4) + body


def _read_s7_string(buf: bytes, offset: int) -> str:
    cap = buf[offset]
    length = min(buf[offset + 1], cap)
    return buf[offset + 2 : offset + 2 + length].decode("utf-8")


class S7TestClient:
    def __init__(self, port: int) -> None:
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=3.0)
        self.sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.pdu = 1
        # COTP CR
        cr = _tpkt(bytes([0x11, 0xE0, 0, 0, 0, 1, 0, 0xC0, 1, 0x0A, 0xC1, 2, 1, 0, 0xC2, 2, 1, 2]))
        cc = self._exchange(cr)
        assert cc[1] == 0xD0
        # S7 Setup
        pdu = self.pdu
        self.pdu += 1
        setup = _tpkt(
            bytes([2, 0xF0, 0x80, 0x32, 1, 0, 0])
            + struct.pack(">HHHHH", pdu, 8, 0, 0xF000, 1)
            + bytes([0, 1, 0, 0xF0])
        )
        ack = self._exchange(setup)
        assert ack[3] == 0x32 and ack[4] == 3

    def _recv_frame(self) -> bytes:
        hdr = bytearray()
        while len(hdr) < 4:
            chunk = self.sock.recv(4 - len(hdr))
            if not chunk:
                raise EOFError("unexpected EOF reading TPKT header")
            hdr.extend(chunk)
        frame_len = struct.unpack(">H", hdr[2:4])[0]
        body = bytearray()
        while len(body) < frame_len - 4:
            chunk = self.sock.recv((frame_len - 4) - len(body))
            if not chunk:
                raise EOFError("unexpected EOF reading TPKT body")
            body.extend(chunk)
        return bytes(body)

    def _exchange(self, pkt: bytes) -> bytes:
        self.sock.sendall(pkt)
        return self._recv_frame()

    def read_bytes(self, db: int, byte_offset: int, length: int) -> bytes:
        pdu = self.pdu
        self.pdu += 1
        bit_addr = byte_offset * 8
        req = _tpkt(
            bytes([2, 0xF0, 0x80, 0x32, 1, 0, 0])
            + struct.pack(">HHHBB", pdu, 14, 0, 4, 1)
            + bytes([0x12, 0x0A, 0x10, 2])
            + struct.pack(">HHB", length, db, 0x84)
            + bit_addr.to_bytes(3, "big")
        )
        ack = self._exchange(req)
        assert ack[17] == 0xFF
        return ack[21 : 21 + length]

    def write_bit(self, db: int, bit_addr: int, value: bool) -> None:
        pdu = self.pdu
        self.pdu += 1
        req = _tpkt(
            bytes([2, 0xF0, 0x80, 0x32, 1, 0, 0])
            + struct.pack(">HHHBB", pdu, 14, 5, 5, 1)
            + bytes([0x12, 0x0A, 0x10, 1])
            + struct.pack(">HHB", 1, db, 0x84)
            + bit_addr.to_bytes(3, "big")
            + bytes([0, 3, 0, 1, 1 if value else 0])
        )
        ack = self._exchange(req)
        assert ack[17] == 0xFF

    def write_bytes(self, db: int, byte_offset: int, payload: bytes) -> None:
        pdu = self.pdu
        self.pdu += 1
        bit_addr = byte_offset * 8
        req = _tpkt(
            bytes([2, 0xF0, 0x80, 0x32, 1, 0, 0])
            + struct.pack(">HHHBB", pdu, 14, len(payload) + 4, 5, 1)
            + bytes([0x12, 0x0A, 0x10, 2])
            + struct.pack(">HHB", len(payload), db, 0x84)
            + bit_addr.to_bytes(3, "big")
            + struct.pack(">BBH", 0, 4, len(payload) * 8)
            + payload
        )
        ack = self._exchange(req)
        assert ack[17] == 0xFF

    def close(self) -> None:
        self.sock.close()


class TestPlcSimulatorCore(unittest.TestCase):
    def test_s7_station_process_and_random_loops(self) -> None:
        mgr = PlcSimulatorManager()
        try:
            st = mgr.start_server("stationA", port=0, db_number=1002)
            port_a = st["servers"]["stationA"]["bound_port"]
            st = mgr.start_server("stationB", port=0, db_number=1002)
            port_b = st["servers"]["stationB"]["bound_port"]
            st = mgr.start_server("processPlc", port=0, db_number=1001)
            port_proc = st["servers"]["processPlc"]["bound_port"]
            self.assertGreater(port_a, 0)
            self.assertGreater(port_b, 0)
            self.assertGreater(port_proc, 0)

            mgr.trigger_once(
                "stationA",
                sn="MOTOR-SN-7788990",
                model="JC-900",
                rotation_speed=-1800.25,
                current=2.35,
                torque=21.75,
            )

            client_a = S7TestClient(port_a)
            block = client_a.read_bytes(1002, 0, 140)
            self.assertTrue((block[0] & 0x01) != 0)
            self.assertAlmostEqual(struct.unpack_from(">f", block, 2)[0], 2.35, places=3)
            self.assertEqual(client_a.read_bytes(1002, 180, 4), struct.pack(">f", -1800.25))
            self.assertEqual(block[62], 16)
            self.assertEqual(block[63], 15)
            self.assertEqual(_read_s7_string(block, 62), "MOTOR-SN-778899")
            self.assertEqual(block[80], 36)
            self.assertEqual(_read_s7_string(block, 80), "JC-900")
            self.assertAlmostEqual(struct.unpack_from(">f", block, 120)[0], 21.75, places=3)

            # Backend writes back completion + Score + SPL + Loudness + Vibration + AiScore + OK
            client_a.write_bit(1002, 0, False)   # Start 0.0 -> 0
            client_a.write_bit(1002, 64, False)  # Testing 8.0 -> 0
            client_a.write_bit(1002, 96, True)   # Result 12.0 -> 1
            client_a.write_bytes(1002, 10, struct.pack(">h", 0))
            client_a.write_bytes(1002, 14, struct.pack(">fffff", 88.5, 62.5, 4.25, -1.0, -1.0))
            client_a.write_bit(1002, 65, True)   # Finish 8.1 -> 1

            after = mgr.get_state()["servers"]["stationA"]["readback"]
            self.assertTrue(after["res_finish"])
            self.assertTrue(after["res_result"])
            self.assertEqual(after["rotation_speed"], -1800.25)
            self.assertEqual(client_a.read_bytes(1002, 180, 4), struct.pack(">f", -1800.25))
            self.assertAlmostEqual(after["res_score"], 88.5, places=2)
            self.assertAlmostEqual(after["res_spl"], 62.5, places=2)
            self.assertAlmostEqual(after["res_loudness"], 4.25, places=2)
            self.assertAlmostEqual(after["res_vibrate"], -1.0, places=2)
            self.assertAlmostEqual(after["res_ai_score"], -1.0, places=2)

            # DB 1001 Process PLC (accessible on processPlc port AND via stationA for single-IP testing)
            mgr.update_process_values({"load_cw_scan_offset": 3.5, "load_cw_load_offset": 7.25})
            client_proc = S7TestClient(port_proc)
            db1001 = client_proc.read_bytes(1001, 0, 8)
            v1, v2 = struct.unpack(">ff", db1001)
            self.assertAlmostEqual(v1, 3.5, places=3)
            self.assertAlmostEqual(v2, 7.25, places=3)
            via_station = client_a.read_bytes(1001, 0, 8)
            self.assertEqual(via_station, db1001)
            client_proc.close()

            # Finish-edge random alternating loop (2 cycles)
            client_b = S7TestClient(port_b)
            started = mgr.start_random_loop(
                stations=["stationA", "stationB"],
                mode="finish_edge",
                total_cycles=2,
                delay_ms=0,
                sn_prefix="RND-",
                models=["MOD-X"],
                torque_min=10.0,
                torque_max=15.0,
                rotation_speed=1500.5,
            )
            self.assertTrue(started["random_loop"]["active"])
            self.assertEqual(started["random_loop"]["dispatched_cycles"], 1)

            c1 = client_a if started["random_loop"]["current_station"] == "stationA" else client_b
            self.assertEqual(c1.read_bytes(1002, 180, 4), struct.pack(">f", 1500.5))
            c1.write_bit(1002, 64, True)
            c1.write_bit(1002, 64, False)
            c1.write_bit(1002, 65, True)

            time.sleep(0.15)
            mid = mgr.get_state()
            self.assertEqual(mid["random_loop"]["completed_cycles"], 1)
            self.assertEqual(mid["random_loop"]["dispatched_cycles"], 2)

            c2 = client_a if mid["random_loop"]["current_station"] == "stationA" else client_b
            c2.write_bit(1002, 64, True)
            c2.write_bit(1002, 64, False)
            c2.write_bit(1002, 65, True)

            time.sleep(0.15)
            done = mgr.get_state()
            self.assertFalse(done["random_loop"]["active"])
            self.assertEqual(done["random_loop"]["completed_cycles"], 2)

            client_a.close()
            client_b.close()
        finally:
            t0 = time.monotonic()
            mgr.shutdown_all()
            elapsed = time.monotonic() - t0
            self.assertLess(elapsed, 2.0)
            final_state = mgr.get_state()
            for k in ("stationA", "stationB", "processPlc"):
                self.assertFalse(final_state["servers"][k]["running"])


class TestRandomLoopFinishAck(unittest.TestCase):
    def setUp(self) -> None:
        self.mgr = PlcSimulatorManager()
        self.addCleanup(self.mgr.shutdown_all)
        self.a = self.connect("stationA")

    def connect(self, station: str) -> S7TestClient:
        state = self.mgr.start_server(station, port=0)
        client = S7TestClient(state["servers"][station]["bound_port"])
        self.addCleanup(client.close)
        return client

    def wait_for_cycles(self, field: str, count: int) -> dict:
        deadline = time.monotonic() + 2
        while True:
            state = self.mgr.get_state()
            if state["random_loop"][field] == count:
                return state
            self.assertLess(time.monotonic(), deadline, state["random_loop"])
            time.sleep(0.01)

    def start_testing(self, client: S7TestClient) -> None:
        client.write_bit(DEFAULT_STATION_DB, BIT_TESTING, True)
        client.write_bit(DEFAULT_STATION_DB, BIT_START, False)

    def finish(self, client: S7TestClient) -> None:
        # Finish only qualifies once Testing falls.
        client.write_bit(DEFAULT_STATION_DB, BIT_FINISH, True)
        client.write_bit(DEFAULT_STATION_DB, BIT_TESTING, False)

    def test_rejected_real_workorder_update_leaves_db_and_state_unchanged(self) -> None:
        for field in ("rotation_speed", "torque", "current"):
            with self.subTest(field=field):
                before_bytes = self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES)
                before_state = self.mgr.get_state()
                values = dict(rotation_speed=1234.5, torque=21.75, current=2.5)
                values[field] = 1e39
                with self.assertRaises(OverflowError):
                    self.mgr.update_workorder("stationA", sn="changed", model="changed", **values)
                self.assertEqual(self.mgr.get_state(), before_state)
                self.assertEqual(self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES), before_bytes)

    def test_rejected_real_loop_start_leaves_idle_state_and_db_unchanged(self) -> None:
        for values in (dict(rotation_speed=1e39), dict(torque_min=-1e39), dict(torque_max=1e39)):
            with self.subTest(values=values):
                before_bytes = self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES)
                before_state = self.mgr.get_state()
                # Invalid bounds must fail even if the first sampled torque would fit.
                with patch("s7_sim_core.random.uniform", return_value=12.5):
                    with self.assertRaises(OverflowError):
                        self.mgr.start_random_loop(stations=["stationA"], **values)
                self.assertEqual(self.mgr.get_state(), before_state)
                self.assertEqual(self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES), before_bytes)

    def test_rejected_loop_restart_keeps_existing_finish_ack(self) -> None:
        with patch("s7_sim_core.threading.Timer") as timer:
            self.mgr.start_random_loop(stations=["stationA"], total_cycles=1)
            self.start_testing(self.a)
            self.finish(self.a)
            ack = timer.call_args
            before_bytes = self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES)
            before_state = self.mgr.get_state()
            with self.assertRaises(OverflowError):
                self.mgr.start_random_loop(stations=["stationA"], rotation_speed=1e39)
            timer.return_value.cancel.assert_not_called()
            self.assertEqual(self.mgr.get_state(), before_state)
            self.assertEqual(self.a.read_bytes(DEFAULT_STATION_DB, 0, DB_MEMORY_BYTES), before_bytes)
            ack.args[1](*ack.kwargs["args"])
            state = self.mgr.get_state()["random_loop"]
            self.assertEqual(state["completed_cycles"], 1)
            self.assertFalse(state["active"])

    def test_interval_skips_busy_ticks_and_acks_both_cycles(self) -> None:
        self.mgr.start_random_loop(mode="interval", total_cycles=2, interval_ms=100)
        self.start_testing(self.a)
        # Even a high Finish is not an acknowledgement while Testing stays high.
        self.a.write_bit(DEFAULT_STATION_DB, BIT_FINISH, True)
        time.sleep(0.25)
        state = self.mgr.get_state()
        self.assertEqual(state["random_loop"]["dispatched_cycles"], 1)
        self.assertEqual(state["random_loop"]["completed_cycles"], 0)
        self.assertTrue(state["servers"]["stationA"]["readback"]["res_testing"])
        self.assertTrue(state["servers"]["stationA"]["readback"]["res_finish"])
        self.finish(self.a)
        state = self.wait_for_cycles("completed_cycles", 1)
        self.assertFalse(state["servers"]["stationA"]["readback"]["res_finish"])

        self.wait_for_cycles("dispatched_cycles", 2)
        self.start_testing(self.a)
        time.sleep(0.25)  # Dispatch budget is exhausted, but cycle 2 is still running.
        self.assertTrue(self.mgr.get_state()["random_loop"]["active"])
        self.finish(self.a)
        state = self.wait_for_cycles("completed_cycles", 2)
        self.assertFalse(state["servers"]["stationA"]["readback"]["res_finish"])
        self.assertFalse(state["random_loop"]["active"])
        self.assertEqual(sum(log["kind"] == "writeback" for log in state["logs"]), 2)

    def test_interval_stations_ack_staggered_writebacks_independently(self) -> None:
        b = self.connect("stationB")
        with patch("s7_sim_core.random.choice", side_effect=lambda values: values[0]):
            self.mgr.start_random_loop(mode="interval", total_cycles=2, interval_ms=100)
            self.start_testing(self.a)
            state = self.wait_for_cycles("dispatched_cycles", 2)
        self.assertEqual(state["random_loop"]["last_triggered_station"], "stationB")
        self.start_testing(b)
        self.finish(b)
        state = self.wait_for_cycles("completed_cycles", 1)
        self.assertFalse(state["servers"]["stationB"]["readback"]["res_finish"])
        self.assertTrue(state["servers"]["stationA"]["readback"]["res_testing"])
        self.assertTrue(state["random_loop"]["active"])
        # Exercise the Testing-only fallback on the still-owned first station.
        self.a.write_bit(DEFAULT_STATION_DB, BIT_TESTING, False)
        state = self.wait_for_cycles("completed_cycles", 2)
        self.assertFalse(state["random_loop"]["active"])
        self.assertEqual(
            [log["node_id"] for log in state["logs"] if log["kind"] == "writeback"],
            ["stationA", "stationB"],
        )

    def test_stopping_in_flight_station_aborts_interval_loop(self) -> None:
        b = self.connect("stationB")
        with patch("s7_sim_core.random.choice", side_effect=lambda values: values[0]):
            self.mgr.start_random_loop(mode="interval", total_cycles=2, interval_ms=100)
            self.start_testing(self.a)
            self.wait_for_cycles("dispatched_cycles", 2)
        self.start_testing(b)

        with patch("s7_sim_core.threading.Timer") as timer:
            # Queue B's testing-fallback debounce without letting it run yet.
            b.write_bit(DEFAULT_STATION_DB, BIT_TESTING, False)
            ack = timer.call_args
            stopped = self.mgr.stop_server("stationA")
            self.mgr.start_server("stationA", port=0, db_number=DEFAULT_STATION_DB + 1)
            self.finish(b)
            # Simulate the canceled callback already being scheduled to run.
            ack.args[1](*ack.kwargs["args"])

            state = self.mgr.get_state()
            self.assertFalse(state["random_loop"]["active"], state["random_loop"])
            self.assertFalse(stopped["random_loop"]["active"])
            self.assertEqual(state["random_loop"]["dispatched_cycles"], 2)
            self.assertEqual(state["random_loop"]["completed_cycles"], 0)
            self.assertEqual(self.mgr._station_cycles, {})
            timer.return_value.cancel.assert_called_once()
            self.assertTrue(state["servers"]["stationB"]["readback"]["res_finish"])
            self.assertIn(
                "工位 stationA 在循环中停止，已中止随机交替测试",
                [log["message"] for log in state["logs"] if log["kind"] == "loop"],
            )

    def test_restarted_loop_ignores_stale_ack_and_dispatch_callbacks(self) -> None:
        # Capture real scheduled callbacks but invoke them explicitly after cancel.
        with patch("s7_sim_core.threading.Timer") as timer:
            self.mgr.start_random_loop(delay_ms=500, total_cycles=2)
            self.start_testing(self.a)
            self.finish(self.a)
            old_ack = timer.call_args
            old_ack.args[1](*old_ack.kwargs["args"])
            old_delay = timer.call_args
            old_loop_id = old_delay.kwargs["args"][0]
            self.mgr.stop_random_loop()
            timer.return_value.cancel.assert_called_once()
            timer.reset_mock()

            self.mgr.start_random_loop(delay_ms=500, total_cycles=2)
            self.start_testing(self.a)
            self.finish(self.a)
            new_ack = timer.call_args
            before = self.mgr.get_state()
            old_ack.args[1](*old_ack.kwargs["args"])
            self.assertEqual(self.mgr.get_state(), before)
            new_ack.args[1](*new_ack.kwargs["args"])
            new_delay = timer.call_args
            before = self.mgr.get_state()
            delay_timer = self.mgr._delay_timer
            old_delay.args[1](*old_delay.kwargs["args"])
            self.assertEqual(self.mgr.get_state(), before)
            self.assertIs(self.mgr._delay_timer, delay_timer)

            # An already-woken worker must still check ownership under the lock.
            stop_event = Mock(spec=threading.Event)
            stop_event.wait.side_effect = [False, True]
            stop_event.is_set.return_value = False
            self.mgr._interval_worker(stop_event, 0, old_loop_id)
            self.assertEqual(self.mgr.get_state(), before)
            new_delay.args[1](*new_delay.kwargs["args"])
            self.assertEqual(self.mgr.get_state()["random_loop"]["dispatched_cycles"], 2)

            self.start_testing(self.a)
            self.finish(self.a)
            before = self.mgr.get_state()
            # Even within one loop, only the current cycle owns the Finish bit.
            new_ack.args[1](*new_ack.kwargs["args"])
            self.assertEqual(self.mgr.get_state(), before)
            self.mgr.stop_random_loop()
            timer.return_value.cancel.assert_called_once()

    def test_manual_finish_is_not_auto_acknowledged(self) -> None:
        self.mgr.trigger_once("stationA")
        self.start_testing(self.a)
        self.finish(self.a)
        time.sleep(0.16)
        state = self.mgr.get_state()
        self.assertTrue(state["servers"]["stationA"]["readback"]["res_finish"])
        self.assertFalse(any(log["kind"] == "writeback" for log in state["logs"]))
        self.mgr.reset_station("stationA")
        self.assertFalse(self.mgr.get_state()["servers"]["stationA"]["readback"]["res_finish"])


if __name__ == "__main__":
    unittest.main()
