"""Standalone passive RFC1006 / COTP / S7 TCP PLC simulator core.

Supports up to 3 independent loopback S7 servers matching the Acoustic Inspection Desktop schema:
- stationA (default 127.0.0.1:11021, DB 1002)
- stationB (default 127.0.0.1:11022, DB 1002)
- processPlc (default 127.0.0.1:11023, DB 1001)
"""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import datetime
import random
import socket
import struct
import sys
import threading
import time
from typing import Any, TypedDict

DB_MEMORY_BYTES = 512
MAX_LOGS = 100

DEFAULT_STATION_DB = 1002
DEFAULT_PROCESS_DB = 1001

PROCESS_PARAM_FIELDS: tuple[tuple[str, str, int, float], ...] = (
    ("load_cw_scan_offset", "负载正转扫描", 0, 1.25),
    ("load_cw_load_offset", "负载正转加载", 4, 2.50),
    ("load_pause_offset", "负载暂停", 8, 3.75),
    ("load_ccw_scan_offset", "负载反转扫描", 12, 1.50),
    ("load_ccw_load_offset", "负载反转加载", 16, 2.00),
    ("load_to_noload_waiting_time_offset", "负载转空载等待", 20, 0.50),
    ("switch_sound_cw_1_offset", "异响切换正转 1", 24, 0.80),
    ("switch_sound_ccw_1_offset", "异响切换反转 1", 28, 0.80),
    ("switch_sound_cw_2_offset", "异响切换正转 2", 32, 0.80),
    ("switch_sound_ccw_2_offset", "异响切换反转 2", 36, 0.80),
    ("noload_cw_offset", "空载正转", 40, 1.20),
    ("noload_pause_offset", "空载暂停", 44, 0.50),
    ("noload_ccw_offset", "空载反转", 48, 1.20),
)

BIT_START = 0          # 0.0
OFF_CURRENT = 2        # 2.0 REAL
BIT_TESTING = 64       # 8.0 (byte 8 bit 0)
BIT_FINISH = 65        # 8.1 (byte 8 bit 1)
OFF_RES_ERROR_CODE = 10 # 10.0 INT16
BIT_RESULT = 96        # 12.0 (byte 12 bit 0)
OFF_RES_SCORE = 14     # 14.0 REAL
OFF_RES_SPL = 18       # 18.0 REAL
OFF_RES_LOUDNESS = 22  # 22.0 REAL
OFF_RES_VIBRATE = 26   # 26.0 REAL
OFF_RES_AI_SCORE = 30  # 30.0 REAL
OFF_RES_SPL_LIMIT_UP = 34        # 34.0 REAL
OFF_RES_SPL_LIMIT_DOWN = 38      # 38.0 REAL
OFF_RES_LOUDNESS_LIMIT_UP = 42   # 42.0 REAL
OFF_RES_LOUDNESS_LIMIT_DOWN = 46 # 46.0 REAL
OFF_RES_VIBRATE_LIMIT_UP = 50    # 50.0 REAL
OFF_RES_VIBRATE_LIMIT_DOWN = 54  # 54.0 REAL
OFF_RES_AI_SCORE_LIMIT_DOWN = 58 # 58.0 REAL
OFF_SN = 62            # 62.0 STRING[16] (18 bytes: 62..80; runtime max 15 ASCII chars)
CAP_SN = 16
MAX_SN_LEN = 15
OFF_MODEL = 80         # 80.0 STRING[36] (38 bytes: 80..118)
CAP_MODEL = 36
OFF_TORQUE = 120       # 120.0 REAL (optional non-overlapping test slot)
OFF_RES_SN = 124       # 124.0 optional writeback STRING[16]
CAP_RES_SN = 16
OFF_RES_PRODUCT_MODEL = 142 # 142.0 optional writeback STRING[36]
CAP_RES_PRODUCT_MODEL = 36
OFF_ROTATION_SPEED = 180 # 180.0 REAL

LIMIT_OFFSETS: tuple[int, ...] = (
    OFF_RES_SPL_LIMIT_UP,
    OFF_RES_SPL_LIMIT_DOWN,
    OFF_RES_LOUDNESS_LIMIT_UP,
    OFF_RES_LOUDNESS_LIMIT_DOWN,
    OFF_RES_VIBRATE_LIMIT_UP,
    OFF_RES_VIBRATE_LIMIT_DOWN,
    OFF_RES_AI_SCORE_LIMIT_DOWN,
)

STATION_STRINGS: tuple[tuple[int, int], ...] = (
    (OFF_SN, CAP_SN),
    (OFF_MODEL, CAP_MODEL),
    (OFF_RES_SN, CAP_RES_SN),
    (OFF_RES_PRODUCT_MODEL, CAP_RES_PRODUCT_MODEL),
)


def _tpkt(body: bytes) -> bytes:
    return b"\x03\x00" + struct.pack(">H", len(body) + 4) + body


def _s7_ack(request: bytes, parameters: bytes, data: bytes = b"") -> bytes:
    pdu_ref = request[7:9]
    body = (
        b"\x02\xf0\x80\x32\x03\x00\x00"
        + pdu_ref
        + struct.pack(">HH", len(parameters), len(data))
        + b"\x00\x00"
        + parameters
        + data
    )
    return _tpkt(body)


def _init_station_db(buf: bytearray) -> None:
    buf[:] = b"\x00" * len(buf)
    for offset, max_cap in STATION_STRINGS:
        buf[offset] = max_cap
        buf[offset + 1] = 0
    struct.pack_into(">f", buf, OFF_CURRENT, 1.50)
    struct.pack_into(">f", buf, OFF_ROTATION_SPEED, 1500.0)
    struct.pack_into(">f", buf, OFF_TORQUE, 12.5)
    for limit_off in LIMIT_OFFSETS:
        struct.pack_into(">f", buf, limit_off, -1.0)


def _init_process_db(buf: bytearray, seed: dict[str, float] | None = None) -> None:
    buf[:] = b"\x00" * len(buf)
    for key, _label, byte_offset, default_val in PROCESS_PARAM_FIELDS:
        val = seed[key] if seed and key in seed else default_val
        struct.pack_into(">f", buf, byte_offset, float(val))


def _get_bit(buf: bytearray, bit_addr: int) -> bool:
    byte_idx = bit_addr // 8
    if byte_idx < 0 or byte_idx >= len(buf):
        return False
    return (buf[byte_idx] & (1 << (bit_addr % 8))) != 0


def _set_bit(buf: bytearray, bit_addr: int, high: bool) -> None:
    byte_idx = bit_addr // 8
    if byte_idx < 0 or byte_idx >= len(buf):
        return
    mask = 1 << (bit_addr % 8)
    if high:
        buf[byte_idx] |= mask
    else:
        buf[byte_idx] &= (~mask & 0xFF)


def _set_s7_string(
    buf: bytearray,
    offset: int,
    max_cap: int,
    value: str,
    max_body_len: int | None = None,
) -> None:
    safe_cap = min(max_cap, max(0, len(buf) - offset - 2))
    body_limit = safe_cap if max_body_len is None else min(safe_cap, max_body_len)
    buf[offset : offset + 2 + safe_cap] = b"\x00" * (2 + safe_cap)
    raw = value.replace("\x00", "").encode("utf-8")[:body_limit]
    buf[offset] = safe_cap
    buf[offset + 1] = len(raw)
    buf[offset + 2 : offset + 2 + len(raw)] = raw


def _get_s7_string(buf: bytearray, offset: int, fallback_cap: int) -> str:
    if offset + 2 > len(buf):
        return ""
    cap = min(buf[offset], fallback_cap) if buf[offset] > 0 else fallback_cap
    length = min(buf[offset + 1], cap, len(buf) - offset - 2)
    if length <= 0:
        return ""
    return bytes(buf[offset + 2 : offset + 2 + length]).decode("utf-8", errors="replace")


def _now_str() -> str:
    return datetime.now().strftime("%H:%M:%S.%f")[:-3]


@dataclass
class _NodeRuntime:
    node_id: str
    kind: str  # "station" | "process"
    name: str
    port: int
    db_number: int
    bound_port: int | None = None
    running: bool = False
    read_count: int = 0
    write_count: int = 0
    last_error: str | None = None
    last_updated_at: float | None = None
    dbs: dict[int, bytearray] = field(default_factory=dict)
    server_sock: socket.socket | None = None
    accept_thread: threading.Thread | None = None
    stop_event: threading.Event = field(default_factory=threading.Event)
    client_sockets: set[socket.socket] = field(default_factory=set)
    client_threads: set[threading.Thread] = field(default_factory=set)


class _StationCycle(TypedDict):
    loop_id: int
    cycle_id: int
    db_number: int
    saw_testing_high: bool
    timer: threading.Timer | None


class PlcSimulatorManager:
    """Thread-safe standalone S7 TCP simulator for two stations and one process PLC."""

    def __init__(self) -> None:
        self._lock = threading.RLock()
        self._closed = False
        self._log_seq = 0
        self._logs: list[dict[str, Any]] = []

        self._nodes: dict[str, _NodeRuntime] = {
            "stationA": self._make_node("stationA", "station", "右侧 / 工位 A (Station A)", 11021, DEFAULT_STATION_DB),
            "stationB": self._make_node("stationB", "station", "左侧 / 工位 B (Station B)", 11022, DEFAULT_STATION_DB),
            "processPlc": self._make_node("processPlc", "process", "工艺 PLC (Process PLC)", 11023, DEFAULT_PROCESS_DB),
        }

        buf_a = self._memory_for(self._nodes["stationA"], DEFAULT_STATION_DB)
        _set_s7_string(buf_a, OFF_SN, CAP_SN, "SN-A-0001", MAX_SN_LEN)
        _set_s7_string(buf_a, OFF_MODEL, CAP_MODEL, "JC-M100")
        struct.pack_into(">f", buf_a, OFF_CURRENT, 1.50)
        struct.pack_into(">f", buf_a, OFF_TORQUE, 12.5)

        buf_b = self._memory_for(self._nodes["stationB"], DEFAULT_STATION_DB)
        _set_s7_string(buf_b, OFF_SN, CAP_SN, "SN-B-0001", MAX_SN_LEN)
        _set_s7_string(buf_b, OFF_MODEL, CAP_MODEL, "JC-M200")
        struct.pack_into(">f", buf_b, OFF_CURRENT, 1.80)
        struct.pack_into(">f", buf_b, OFF_TORQUE, 16.8)

        # Random alternating trigger loop state
        self._loop_active = False
        self._loop_config: dict[str, Any] = {
            "stations": ["stationA", "stationB"],
            "mode": "finish_edge",
            "total_cycles": 10,
            "delay_ms": 0,
            "interval_ms": 1200,
            "sn_prefix": "SIM-SN-",
            "models": ["JC-M100", "JC-M200", "JC-M300", "JC-M400"],
            "torque_min": 8.5,
            "torque_max": 24.5,
            "rotation_speed": 1500.0,
        }
        self._loop_dispatched = 0
        self._loop_completed = 0
        self._loop_current_station: str | None = None
        self._loop_last_station: str | None = None
        self._loop_last_sn = ""
        self._loop_last_model = ""
        self._loop_last_torque: float | None = None
        self._loop_started_at: float | None = None

        self._loop_id = 0
        self._next_cycle_id = 0
        self._station_cycles: dict[str, _StationCycle] = {}
        self._delay_timer: threading.Timer | None = None
        self._interval_stop = threading.Event()
        self._interval_thread: threading.Thread | None = None

    def _make_node(self, node_id: str, kind: str, name: str, port: int, db_number: int) -> _NodeRuntime:
        buf = bytearray(DB_MEMORY_BYTES)
        if kind == "station":
            _init_station_db(buf)
        else:
            _init_process_db(buf)
        return _NodeRuntime(
            node_id=node_id,
            kind=kind,
            name=name,
            port=port,
            db_number=db_number,
            dbs={db_number: buf},
        )

    def _memory_for(self, node: _NodeRuntime, db_number: int) -> bytearray:
        if (
            node.kind == "station"
            and "processPlc" in self._nodes
            and db_number != node.db_number
            and db_number == self._nodes["processPlc"].db_number
        ):
            proc = self._nodes["processPlc"]
            return self._memory_for(proc, db_number)
        buf = node.dbs.get(db_number)
        if buf is None:
            buf = bytearray(DB_MEMORY_BYTES)
            if node.kind == "station":
                _init_station_db(buf)
            else:
                _init_process_db(buf)
            node.dbs[db_number] = buf
        return buf

    def _append_log(self, node_id: str, kind: str, message: str) -> None:
        self._log_seq += 1
        self._logs.insert(
            0,
            {
                "seq": self._log_seq,
                "timestamp": _now_str(),
                "node_id": node_id,
                "kind": kind,
                "message": message,
            },
        )
        if len(self._logs) > MAX_LOGS:
            del self._logs[MAX_LOGS:]

    def _snapshot_node(self, node: _NodeRuntime) -> dict[str, Any]:
        buf = self._memory_for(node, node.db_number)
        snap: dict[str, Any] = {
            "id": node.node_id,
            "kind": node.kind,
            "name": node.name,
            "port": node.port,
            "bound_port": node.bound_port,
            "db_number": node.db_number,
            "running": node.running,
            "connections": len(node.client_sockets),
            "read_count": node.read_count,
            "write_count": node.write_count,
            "last_error": node.last_error,
        }
        if node.kind == "station":
            snap["readback"] = {
                "start": _get_bit(buf, BIT_START),
                "res_testing": _get_bit(buf, BIT_TESTING),
                "res_finish": _get_bit(buf, BIT_FINISH),
                "res_result": _get_bit(buf, BIT_RESULT),
                "current": round(struct.unpack_from(">f", buf, OFF_CURRENT)[0], 3),
                "rotation_speed": struct.unpack_from(">f", buf, OFF_ROTATION_SPEED)[0],
                "sn": _get_s7_string(buf, OFF_SN, CAP_SN),
                "model": _get_s7_string(buf, OFF_MODEL, CAP_MODEL),
                "torque": round(struct.unpack_from(">f", buf, OFF_TORQUE)[0], 3),
                "res_error_code": struct.unpack_from(">h", buf, OFF_RES_ERROR_CODE)[0],
                "res_sn": _get_s7_string(buf, OFF_RES_SN, CAP_RES_SN),
                "res_product_model": _get_s7_string(buf, OFF_RES_PRODUCT_MODEL, CAP_RES_PRODUCT_MODEL),
                "res_spl": round(struct.unpack_from(">f", buf, OFF_RES_SPL)[0], 3),
                "res_ai_score": round(struct.unpack_from(">f", buf, OFF_RES_AI_SCORE)[0], 3),
                "res_score": round(struct.unpack_from(">f", buf, OFF_RES_SCORE)[0], 3),
                "res_loudness": round(struct.unpack_from(">f", buf, OFF_RES_LOUDNESS)[0], 3),
                "res_vibrate": round(struct.unpack_from(">f", buf, OFF_RES_VIBRATE)[0], 3),
                "res_spl_limit_up": round(struct.unpack_from(">f", buf, OFF_RES_SPL_LIMIT_UP)[0], 3),
                "res_spl_limit_down": round(struct.unpack_from(">f", buf, OFF_RES_SPL_LIMIT_DOWN)[0], 3),
                "res_loudness_limit_up": round(struct.unpack_from(">f", buf, OFF_RES_LOUDNESS_LIMIT_UP)[0], 3),
                "res_loudness_limit_down": round(struct.unpack_from(">f", buf, OFF_RES_LOUDNESS_LIMIT_DOWN)[0], 3),
                "res_vibrate_limit_up": round(struct.unpack_from(">f", buf, OFF_RES_VIBRATE_LIMIT_UP)[0], 3),
                "res_vibrate_limit_down": round(struct.unpack_from(">f", buf, OFF_RES_VIBRATE_LIMIT_DOWN)[0], 3),
                "res_ai_score_limit_down": round(struct.unpack_from(">f", buf, OFF_RES_AI_SCORE_LIMIT_DOWN)[0], 3),
                "last_updated_at": node.last_updated_at,
            }
        else:
            snap["process_values"] = {
                key: round(struct.unpack_from(">f", buf, byte_offset)[0], 3)
                for key, _label, byte_offset, _default in PROCESS_PARAM_FIELDS
            }
        return snap

    def get_state(self) -> dict[str, Any]:
        with self._lock:
            return {
                "servers": {k: self._snapshot_node(v) for k, v in self._nodes.items()},
                "random_loop": {
                    "active": self._loop_active,
                    "config": {
                        **self._loop_config,
                        "stations": list(self._loop_config["stations"]),
                        "models": list(self._loop_config["models"]),
                    },
                    "dispatched_cycles": self._loop_dispatched,
                    "completed_cycles": self._loop_completed,
                    "current_station": self._loop_current_station,
                    "last_triggered_station": self._loop_last_station,
                    "last_sn": self._loop_last_sn,
                    "last_model": self._loop_last_model,
                    "last_torque": self._loop_last_torque,
                    "started_at": self._loop_started_at,
                },
                "logs": [dict(entry) for entry in self._logs],
            }

    def start_server(
        self,
        node_id: str,
        port: int | None = None,
        db_number: int | None = None,
    ) -> dict[str, Any]:
        with self._lock:
            if self._closed:
                raise RuntimeError("PLC 模拟器已关闭")
            node = self._nodes.get(node_id)
            if node is None:
                raise ValueError(f"未知节点: {node_id}")

            req_port = int(port) if port is not None else node.port
            req_db = int(db_number) if db_number is not None else node.db_number
            if req_port < 0 or req_port > 65535:
                raise ValueError("端口号必须是 0 到 65535 之间的整数")
            if req_db < 1 or req_db > 65535:
                raise ValueError("DB 块号必须是 1 到 65535 之间的整数")

            if node.running:
                port_changed = req_port != 0 and req_port != node.bound_port and req_port != node.port
                db_changed = req_db != node.db_number
                if not port_changed and not db_changed:
                    return self.get_state()
                self.stop_server(node_id)

            if req_db != node.db_number:
                prev_buf = self._memory_for(node, node.db_number)
                node.dbs[req_db] = bytearray(prev_buf)
                node.db_number = req_db

            node.port = req_port
            node.last_error = None
            node.stop_event = threading.Event()

            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                if sys.platform != "win32":
                    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                srv.bind(("127.0.0.1", req_port))
                srv.listen(16)
                srv.settimeout(0.2)
                actual_port = srv.getsockname()[1]
            except OSError as exc:
                srv.close()
                node.last_error = str(exc)
                self._append_log(node_id, "error", f"启动失败 (127.0.0.1:{req_port}): {exc}")
                raise

            node.server_sock = srv
            node.running = True
            node.bound_port = actual_port
            if req_port == 0:
                node.port = actual_port

            t = threading.Thread(
                target=self._accept_loop,
                args=(node, srv, node.stop_event),
                name=f"plc-sim-accept-{node_id}",
                daemon=True,
            )
            node.accept_thread = t
            t.start()
            self._append_log(node_id, "info", f"已在 127.0.0.1:{actual_port} (DB {node.db_number}) 启动监听")
            return self.get_state()

    def stop_server(self, node_id: str) -> dict[str, Any]:
        accept_thread: threading.Thread | None = None
        client_threads: list[threading.Thread] = []
        srv: socket.socket | None = None

        with self._lock:
            node = self._nodes.get(node_id)
            if node is None:
                raise ValueError(f"未知节点: {node_id}")

            if self._loop_active and node.kind == "station":
                if node_id in self._station_cycles:
                    self._stop_random_loop_locked(f"工位 {node_id} 在循环中停止，已中止随机交替测试")
                elif not any(
                    sid != node_id and self._nodes[sid].running
                    for sid in self._loop_config["stations"]
                ):
                    self._stop_random_loop_locked("已停止选中工位服务，自动轮询终止")

            was_running = node.running or node.server_sock is not None
            node.running = False
            node.bound_port = None
            node.stop_event.set()
            srv = node.server_sock
            node.server_sock = None
            accept_thread = node.accept_thread
            node.accept_thread = None

            socks = list(node.client_sockets)
            node.client_sockets.clear()
            client_threads = list(node.client_threads)

        if srv is not None:
            try:
                srv.close()
            except OSError:
                pass
        for sock in socks:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass

        cur = threading.current_thread()
        if accept_thread is not None and accept_thread.is_alive() and accept_thread is not cur:
            accept_thread.join(timeout=1.5)
        for ct in client_threads:
            if ct.is_alive() and ct is not cur:
                ct.join(timeout=1.0)

        with self._lock:
            if was_running:
                self._append_log(node_id, "info", "服务已停止")
            return self.get_state()

    def start_all(self) -> dict[str, Any]:
        for node_id in ("stationA", "stationB", "processPlc"):
            with self._lock:
                already = self._nodes[node_id].running
            if not already:
                self.start_server(node_id)
        return self.get_state()

    def stop_all(self) -> dict[str, Any]:
        with self._lock:
            self._stop_random_loop_locked("全部服务已停止")
        for node_id in ("stationA", "stationB", "processPlc"):
            self.stop_server(node_id)
        return self.get_state()

    def _apply_workorder_locked(
        self,
        buf: bytearray,
        *,
        sn: str | None = None,
        model: str | None = None,
        rotation_speed: int | float | None = None,
        torque: int | float | None = None,
        current: int | float | None = None,
    ) -> None:
        # Encode all REALs first so an overflow cannot leave a partial workorder.
        reals = [
            (offset, struct.pack(">f", float(value)))
            for offset, value in (
                (OFF_ROTATION_SPEED, rotation_speed), (OFF_TORQUE, torque), (OFF_CURRENT, current),
            )
            if value is not None
        ]
        if sn is not None:
            _set_s7_string(buf, OFF_SN, CAP_SN, str(sn).strip(), MAX_SN_LEN)
        if model is not None:
            _set_s7_string(buf, OFF_MODEL, CAP_MODEL, str(model).strip())
        for offset, encoded in reals:
            buf[offset : offset + len(encoded)] = encoded

    def update_workorder(
        self,
        station_id: str,
        *,
        sn: str | None = None,
        model: str | None = None,
        rotation_speed: int | float | None = None,
        torque: int | float | None = None,
        current: int | float | None = None,
    ) -> dict[str, Any]:
        with self._lock:
            node = self._nodes.get(station_id)
            if node is None or node.kind != "station":
                raise ValueError(f"无效工位: {station_id}")
            buf = self._memory_for(node, node.db_number)
            self._apply_workorder_locked(
                buf, sn=sn, model=model, rotation_speed=rotation_speed, torque=torque, current=current
            )
            node.last_updated_at = time.time()
            return self.get_state()

    def trigger_once(
        self,
        station_id: str,
        *,
        sn: str | None = None,
        model: str | None = None,
        rotation_speed: int | float | None = None,
        torque: int | float | None = None,
        current: int | float | None = None,
    ) -> dict[str, Any]:
        with self._lock:
            node = self._nodes.get(station_id)
            if node is None or node.kind != "station":
                raise ValueError(f"无效工位: {station_id}")
            buf = self._memory_for(node, node.db_number)
            self._apply_workorder_locked(
                buf, sn=sn, model=model, rotation_speed=rotation_speed, torque=torque, current=current
            )
            _set_bit(buf, BIT_FINISH, False)
            _set_bit(buf, BIT_TESTING, False)
            struct.pack_into(">h", buf, OFF_RES_ERROR_CODE, 0)
            _set_bit(buf, BIT_START, True)
            node.last_updated_at = time.time()
            cur_sn = _get_s7_string(buf, OFF_SN, CAP_SN)
            cur_model = _get_s7_string(buf, OFF_MODEL, CAP_MODEL)
            cur_val = struct.unpack_from(">f", buf, OFF_CURRENT)[0]
            self._append_log(
                station_id,
                "trigger",
                f"触发测试 Start(0.0)=1 · SN={cur_sn or '-'} · 型号={cur_model or '-'} · 电流={cur_val:.2f}A",
            )
            return self.get_state()

    def reset_station(self, station_id: str) -> dict[str, Any]:
        with self._lock:
            node = self._nodes.get(station_id)
            if node is None or node.kind != "station":
                raise ValueError(f"无效工位: {station_id}")
            buf = self._memory_for(node, node.db_number)
            _set_bit(buf, BIT_START, False)
            _set_bit(buf, BIT_TESTING, False)
            _set_bit(buf, BIT_FINISH, False)
            _set_bit(buf, BIT_RESULT, False)
            struct.pack_into(">h", buf, OFF_RES_ERROR_CODE, 0)
            _set_s7_string(buf, OFF_RES_SN, CAP_RES_SN, "")
            _set_s7_string(buf, OFF_RES_PRODUCT_MODEL, CAP_RES_PRODUCT_MODEL, "")
            for off in (OFF_RES_SPL, OFF_RES_AI_SCORE, OFF_RES_SCORE, OFF_RES_LOUDNESS, OFF_RES_VIBRATE):
                struct.pack_into(">f", buf, off, 0.0)
            node.last_updated_at = time.time()
            self._append_log(station_id, "info", "已复位状态位与结果区")
            return self.get_state()

    def update_process_values(self, values: dict[str, float]) -> dict[str, Any]:
        with self._lock:
            node = self._nodes["processPlc"]
            buf = self._memory_for(node, node.db_number)
            for key, _label, byte_offset, _default in PROCESS_PARAM_FIELDS:
                if key in values:
                    struct.pack_into(">f", buf, byte_offset, float(values[key]))
            node.last_updated_at = time.time()
            self._append_log("processPlc", "info", f"已更新 DB{node.db_number} 工艺参数")
            return self.get_state()

    def clear_logs(self) -> dict[str, Any]:
        with self._lock:
            self._logs.clear()
            return self.get_state()

    def start_random_loop(
        self,
        *,
        stations: list[str] | None = None,
        mode: str = "finish_edge",
        total_cycles: int = 10,
        delay_ms: int = 0,
        interval_ms: int = 1200,
        sn_prefix: str = "SIM-SN-",
        models: list[str] | None = None,
        torque_min: float = 8.5,
        torque_max: float = 24.5,
        rotation_speed: float = 1500.0,
    ) -> dict[str, Any]:
        with self._lock:
            requested = stations if stations else list(self._loop_config["stations"])
            active_stations = [
                sid for sid in requested
                if sid in ("stationA", "stationB") and self._nodes[sid].running
            ]
            if not active_stations:
                raise RuntimeError("请先启动至少一个工位仿真服务器（工位 A 或工位 B）后再开启随机触发")

            clean_models = [str(m).strip() for m in (models or []) if str(m).strip()]
            if not clean_models:
                clean_models = list(self._loop_config["models"]) or ["JC-M100"]
            t_lo = min(float(torque_min), float(torque_max))
            t_hi = max(float(torque_min), float(torque_max))
            speed = float(rotation_speed)
            # A candidate loop must fit the PLC REAL fields before it replaces the current loop.
            struct.pack(">fff", speed, t_lo, t_hi)

            config = {
                "stations": active_stations,
                "mode": "interval" if mode == "interval" else "finish_edge",
                "total_cycles": max(0, int(total_cycles)),
                "delay_ms": max(0, min(30_000, int(delay_ms))),
                "interval_ms": max(100, min(60_000, int(interval_ms))),
                "sn_prefix": str(sn_prefix).strip() or "SIM-SN-",
                "models": clean_models,
                "torque_min": t_lo,
                "torque_max": t_hi,
                "rotation_speed": speed,
            }
            self._clear_loop_timers_locked()
            self._loop_config = config
            self._loop_id += 1
            self._loop_active = True
            self._loop_dispatched = 0
            self._loop_completed = 0
            self._loop_current_station = None
            self._loop_last_station = None
            self._loop_last_sn = ""
            self._loop_last_model = ""
            self._loop_last_torque = None
            self._loop_started_at = time.time()

            desc = (
                "Finish完成后触发下一笔"
                if self._loop_config["mode"] == "finish_edge"
                else f"每 {self._loop_config['interval_ms']}ms 间隔"
            )
            self._append_log(active_stations[0], "loop", f"开始随机触发循环 ({desc})")

            self._dispatch_next_cycle_locked()
            if self._loop_config["mode"] == "interval" and self._loop_active:
                self._interval_stop = threading.Event()
                stop_ev = self._interval_stop
                iv_sec = self._loop_config["interval_ms"] / 1000.0
                t = threading.Thread(
                    target=self._interval_worker,
                    args=(stop_ev, iv_sec, self._loop_id),
                    name="plc-sim-interval-loop",
                    daemon=True,
                )
                self._interval_thread = t
                t.start()
            return self.get_state()

    def stop_random_loop(self) -> dict[str, Any]:
        with self._lock:
            if self._loop_active:
                self._stop_random_loop_locked("用户手动停止随机触发")
            return self.get_state()

    def _clear_loop_timers_locked(self) -> None:
        for cycle in self._station_cycles.values():
            if cycle["timer"] is not None:
                cycle["timer"].cancel()
        self._station_cycles.clear()
        if self._delay_timer is not None:
            self._delay_timer.cancel()
            self._delay_timer = None
        self._interval_stop.set()

    def _stop_random_loop_locked(self, reason: str) -> None:
        self._clear_loop_timers_locked()
        if self._loop_active:
            target = self._loop_current_station or self._loop_config["stations"][0]
            self._loop_active = False
            self._loop_current_station = None
            self._append_log(target, "loop", reason)

    def _owns_loop_locked(self, loop_id: int) -> bool:
        return not self._closed and self._loop_active and loop_id == self._loop_id

    def _interval_worker(self, stop_ev: threading.Event, iv_sec: float, loop_id: int) -> None:
        while not stop_ev.wait(iv_sec):
            with self._lock:
                if stop_ev.is_set() or not self._owns_loop_locked(loop_id):
                    return
                total = self._loop_config["total_cycles"]
                if total > 0 and self._loop_dispatched >= total:
                    # The last writeback, not the dispatch worker, ends the loop.
                    return
                self._dispatch_next_cycle_locked()

    def _dispatch_next_cycle_locked(self) -> None:
        if not self._loop_active or self._closed:
            return
        running = [sid for sid in self._loop_config["stations"] if self._nodes[sid].running]
        if not running:
            self._stop_random_loop_locked("无运行中的目标工位，随机触发已停止")
            return

        idle = [sid for sid in running if sid not in self._station_cycles]
        if not idle:
            return
        station_id = random.choice(idle)
        seq = self._loop_dispatched + 1
        sn = f"{self._loop_config['sn_prefix']}{seq:04d}"
        model = random.choice(self._loop_config["models"])
        raw_t = random.uniform(self._loop_config["torque_min"], self._loop_config["torque_max"])
        torque = round(raw_t, 2)

        self._loop_dispatched = seq
        self._loop_current_station = station_id
        self._loop_last_station = station_id
        self._loop_last_sn = sn
        self._loop_last_model = model
        self._loop_last_torque = torque
        self._next_cycle_id += 1
        self._station_cycles[station_id] = {
            "loop_id": self._loop_id,
            "cycle_id": self._next_cycle_id,
            "db_number": self._nodes[station_id].db_number,
            "saw_testing_high": False,
            "timer": None,
        }

        self.trigger_once(
            station_id,
            sn=sn,
            model=model,
            torque=torque,
            rotation_speed=self._loop_config["rotation_speed"],
        )

    def _check_finish_edge_locked(self, node: _NodeRuntime, db_number: int) -> None:
        cycle = self._station_cycles.get(node.node_id)
        if not self._loop_active or cycle is None or db_number != cycle["db_number"]:
            return

        buf = self._memory_for(node, db_number)
        testing = _get_bit(buf, BIT_TESTING)
        finish = _get_bit(buf, BIT_FINISH)
        if testing:
            cycle["saw_testing_high"] = True
        finish_done = finish and not testing
        testing_fallback = (
            not finish
            and cycle["saw_testing_high"]
            and not testing
            and not _get_bit(buf, BIT_START)
        )
        if cycle["timer"] is not None or not (finish_done or testing_fallback):
            return

        t = threading.Timer(
            0.04, self._on_finish_debounced,
            args=(node.node_id, db_number, cycle["loop_id"], cycle["cycle_id"]),
        )
        t.daemon = True
        cycle["timer"] = t
        t.start()

    def _on_finish_debounced(self, node_id: str, db_number: int, loop_id: int, cycle_id: int) -> None:
        with self._lock:
            cycle = self._station_cycles.get(node_id)
            if (
                not self._owns_loop_locked(loop_id)
                or cycle is None
                or (cycle["loop_id"], cycle["cycle_id"], cycle["db_number"]) != (loop_id, cycle_id, db_number)
            ):
                return
            self._station_cycles.pop(node_id)
            buf = self._memory_for(self._nodes[node_id], db_number)
            _set_bit(buf, BIT_FINISH, False)
            self._loop_completed += 1
            result_ok = _get_bit(buf, BIT_RESULT)
            err_code = struct.unpack_from(">h", buf, OFF_RES_ERROR_CODE)[0]
            spl = struct.unpack_from(">f", buf, OFF_RES_SPL)[0]
            verdict = "OK" if result_ok else f"NG(故障码 {err_code})"
            self._append_log(
                node_id,
                "writeback",
                f"周期完成 #{self._loop_completed} · {verdict} · SPL={spl:.1f}",
            )

            total = self._loop_config["total_cycles"]
            if total > 0 and self._loop_completed >= total:
                self._stop_random_loop_locked(f"已完成全部 {total} 轮随机交替测试")
                return

            if self._loop_config["mode"] == "interval":
                return
            delay_ms = self._loop_config["delay_ms"]
            if delay_ms == 0:
                self._dispatch_next_cycle_locked()
            else:
                dt = threading.Timer(delay_ms / 1000.0, self._on_delay_elapsed, args=(loop_id,))
                dt.daemon = True
                self._delay_timer = dt
                dt.start()

    def _on_delay_elapsed(self, loop_id: int) -> None:
        with self._lock:
            if not self._owns_loop_locked(loop_id):
                return
            self._delay_timer = None
            self._dispatch_next_cycle_locked()

    def _accept_loop(
        self,
        node: _NodeRuntime,
        srv: socket.socket,
        stop_event: threading.Event,
    ) -> None:
        while not stop_event.is_set():
            try:
                client_sock, addr = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break

            client_sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            client_sock.settimeout(0.2)
            ct = threading.Thread(
                target=self._client_loop,
                args=(node, client_sock, addr, stop_event),
                name=f"plc-sim-client-{node.node_id}",
                daemon=True,
            )
            with self._lock:
                if stop_event.is_set() or not node.running:
                    try:
                        client_sock.close()
                    except OSError:
                        pass
                    break
                node.client_sockets.add(client_sock)
                node.client_threads.add(ct)
                self._append_log(node.node_id, "conn", f"客户端接入 ({addr[0]}:{addr[1]})")
            ct.start()

    def _client_loop(
        self,
        node: _NodeRuntime,
        sock: socket.socket,
        addr: tuple[str, int],
        stop_event: threading.Event,
    ) -> None:
        recv_buf = bytearray()
        cur_thread = threading.current_thread()
        try:
            while not stop_event.is_set():
                try:
                    chunk = sock.recv(4096)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                recv_buf.extend(chunk)
                while len(recv_buf) >= 4:
                    if recv_buf[0] != 3 or recv_buf[1] != 0:
                        raise ValueError(f"无效 TPKT 报文头 [{recv_buf[0]}, {recv_buf[1]}]")
                    frame_len = struct.unpack_from(">H", recv_buf, 2)[0]
                    if frame_len < 4:
                        raise ValueError(f"非法 TPKT 长度 {frame_len}")
                    if len(recv_buf) < frame_len:
                        break
                    body = bytes(recv_buf[4:frame_len])
                    del recv_buf[:frame_len]
                    reply = self._handle_s7_frame(node, body)
                    if reply is not None:
                        sock.sendall(reply)
        except Exception as exc:
            with self._lock:
                node.last_error = str(exc)
                self._append_log(node.node_id, "error", f"协议解析失败 ({addr[0]}:{addr[1]}): {exc}")
        finally:
            try:
                sock.close()
            except OSError:
                pass
            with self._lock:
                node.client_sockets.discard(sock)
                node.client_threads.discard(cur_thread)

    def _handle_s7_frame(self, node: _NodeRuntime, body: bytes) -> bytes | None:
        if len(body) < 2:
            raise ValueError("报文体过短")
        # COTP Connection Request
        if body[1] == 0xE0:
            return _tpkt(bytes([9, 0xD0, 0, 1, 0, 7, 0, 0xC0, 1, 10]))

        if len(body) < 15 or body[:5] != b"\x02\xf0\x80\x32\x01":
            raise ValueError("不支持的 S7 COTP/PDU 报文头")

        param_len = struct.unpack_from(">H", body, 9)[0]
        param_offset = 13
        if param_offset + param_len > len(body):
            raise ValueError("S7 参数区越界")

        operation = body[param_offset]
        if operation == 0xF0:
            return _s7_ack(body, bytes([0xF0, 0, 0, 1, 0, 1, 0, 240]))

        item_count = body[param_offset + 1]
        if item_count < 1 or param_offset + 2 + item_count * 12 > param_offset + param_len:
            raise ValueError(f"非法 S7 请求项数量 {item_count}")

        with self._lock:
            if operation == 4:
                # Read Var
                node.read_count += 1
                data_parts: list[bytes] = []
                for i in range(item_count):
                    item = body[param_offset + 2 + i * 12 : param_offset + 2 + (i + 1) * 12]
                    transport_size = item[3]  # 1=BIT, 2=BYTE
                    length = struct.unpack_from(">H", item, 4)[0]
                    db_num = struct.unpack_from(">H", item, 6)[0]
                    area = item[8]
                    bit_addr = (item[9] << 16) | (item[10] << 8) | item[11]
                    byte_offset = bit_addr // 8

                    if db_num < 1 or area != 0x84:
                        data_parts.append(b"\x05\x00\x00\x00")
                        continue
                    target = self._memory_for(node, db_num)
                    if transport_size == 1 and length == 1 and byte_offset < len(target):
                        val = 1 if _get_bit(target, bit_addr) else 0
                        pad = b"\x00" if i + 1 < item_count else b""
                        data_parts.append(bytes([0xFF, 3, 0, 1, val]) + pad)
                    elif (
                        transport_size == 2
                        and bit_addr % 8 == 0
                        and length > 0
                        and byte_offset + length <= len(target)
                    ):
                        raw = bytes(target[byte_offset : byte_offset + length])
                        pad = b"\x00" if (i + 1 < item_count and length % 2 == 1) else b""
                        data_parts.append(b"\xff\x04" + struct.pack(">H", length * 8) + raw + pad)
                    else:
                        data_parts.append(b"\x05\x00\x00\x00")

                return _s7_ack(body, bytes([operation, item_count]), b"".join(data_parts))

            if operation == 5:
                # Write Var
                node.write_count += 1
                node.last_updated_at = time.time()
                cursor = param_offset + param_len
                ack_items: list[bytes] = []
                touched_dbs: set[int] = set()

                for i in range(item_count):
                    item = body[param_offset + 2 + i * 12 : param_offset + 2 + (i + 1) * 12]
                    transport_size = item[3]
                    length = struct.unpack_from(">H", item, 4)[0]
                    db_num = struct.unpack_from(">H", item, 6)[0]
                    area = item[8]
                    bit_addr = (item[9] << 16) | (item[10] << 8) | item[11]
                    byte_offset = bit_addr // 8

                    if cursor + 4 > len(body):
                        raise ValueError("S7 Write Var 数据头越界")
                    raw_bit_or_byte_len = struct.unpack_from(">H", body, cursor + 2)[0]
                    byte_payload_len = (raw_bit_or_byte_len + 7) // 8
                    cursor += 4
                    if cursor + byte_payload_len > len(body):
                        raise ValueError("S7 Write Var 数据体越界")
                    payload = body[cursor : cursor + byte_payload_len]
                    cursor += byte_payload_len + (
                        1 if (i + 1 < item_count and byte_payload_len % 2 == 1) else 0
                    )

                    if db_num < 1 or area != 0x84:
                        ack_items.append(b"\x05")
                        continue
                    target = self._memory_for(node, db_num)
                    if (
                        transport_size == 1
                        and length == 1
                        and len(payload) == 1
                        and byte_offset < len(target)
                    ):
                        _set_bit(target, bit_addr, payload[0] != 0)
                        touched_dbs.add(db_num)
                        ack_items.append(b"\xff")
                    elif (
                        transport_size == 2
                        and bit_addr % 8 == 0
                        and length > 0
                        and len(payload) == length
                        and byte_offset + length <= len(target)
                    ):
                        target[byte_offset : byte_offset + length] = payload
                        touched_dbs.add(db_num)
                        ack_items.append(b"\xff")
                    else:
                        ack_items.append(b"\x05")

                for db_num in touched_dbs:
                    self._check_finish_edge_locked(node, db_num)
                return _s7_ack(body, bytes([operation, item_count]), b"".join(ack_items))

        raise ValueError(f"未实现的 S7 功能码 0x{operation:02x}")

    def shutdown_all(self) -> None:
        with self._lock:
            self._closed = True
            self._clear_loop_timers_locked()
            self._loop_active = False
            iv_thread = self._interval_thread
            self._interval_thread = None

        if iv_thread is not None and iv_thread.is_alive() and iv_thread is not threading.current_thread():
            iv_thread.join(timeout=1.5)

        for node_id in ("stationA", "stationB", "processPlc"):
            self.stop_server(node_id)
