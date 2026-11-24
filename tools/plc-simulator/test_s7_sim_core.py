import socket
import struct
import time
import unittest

from s7_sim_core import PlcSimulatorManager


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
                rotation_speed=1800,
                current=2.35,
                torque=21.75,
            )

            client_a = S7TestClient(port_a)
            block = client_a.read_bytes(1002, 0, 140)
            self.assertTrue((block[0] & 0x01) != 0)
            self.assertAlmostEqual(struct.unpack_from(">f", block, 2)[0], 2.35, places=3)
            self.assertEqual(struct.unpack_from(">h", block, 6)[0], 1800)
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
            )
            self.assertTrue(started["random_loop"]["active"])
            self.assertEqual(started["random_loop"]["dispatched_cycles"], 1)

            c1 = client_a if started["random_loop"]["current_station"] == "stationA" else client_b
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

            # Interval random loop (2 cycles)
            iv_started = mgr.start_random_loop(
                stations=["stationA", "stationB"],
                mode="interval",
                total_cycles=2,
                interval_ms=100,
                sn_prefix="IV-",
                models=["MOD-Y"],
            )
            self.assertTrue(iv_started["random_loop"]["active"])
            time.sleep(0.28)
            iv_done = mgr.get_state()
            self.assertFalse(iv_done["random_loop"]["active"])
            self.assertEqual(iv_done["random_loop"]["dispatched_cycles"], 2)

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


if __name__ == "__main__":
    unittest.main()
