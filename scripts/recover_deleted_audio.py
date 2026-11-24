"""Inspect and conservatively recover interrupted legacy audio deletions.

The default mode is read-only. A recovery requires an explicit record ID and
uses an exclusive hard link; the staged file is intentionally retained.
"""
from __future__ import annotations

import argparse
from contextlib import closing, contextmanager
import ctypes
from ctypes import wintypes
from functools import wraps
import hashlib
import os
from pathlib import Path
import re
import sqlite3
import stat
import struct
import sys
import threading
from dataclasses import dataclass
from typing import BinaryIO, Iterable


_NAME = re.compile(r"^\.audio-delete-([0-9a-f]{64})-(.+)\.wav$")
_PCM_GUID = bytes.fromhex("0100000000001000800000aa00389b71")
_FLOAT_GUID = bytes.fromhex("0300000000001000800000aa00389b71")
_ROOT = Path(__file__).resolve().parents[1]
_RECORDING_STORAGE_EVENT = r"Global\JingChen.Acoustic.RecordingStorage.v1"
_ERROR_ALREADY_EXISTS = 183
_LEASE_LOCK = threading.Lock()


class RecordingStorageBusy(RuntimeError):
    """Recording storage is in use by an incompatible operation."""


class RecordingStorageUnavailable(RuntimeError):
    """The recording storage protection could not be established."""


def _kernel32():
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateEventW.argtypes = (wintypes.LPVOID, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR)
    kernel.CreateEventW.restype = wintypes.HANDLE
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.CloseHandle.restype = wintypes.BOOL
    return kernel


@contextmanager
def _maintenance_lease():
    if not _LEASE_LOCK.acquire(blocking=False):
        raise RecordingStorageBusy("另一个录音存储操作正在进行，请稍后重试。")
    handle = None
    try:
        if os.name == "nt":
            try:
                kernel = _kernel32()
                ctypes.set_last_error(0)
                handle = kernel.CreateEventW(None, True, False, _RECORDING_STORAGE_EVENT)
                last_error = ctypes.get_last_error()
            except Exception as exc:
                raise RecordingStorageUnavailable(f"录音存储保护不可用，请检查程序状态：{exc}") from exc
            if not handle:
                raise RecordingStorageUnavailable(f"录音存储保护不可用，Windows 错误 {last_error}")
            if last_error == _ERROR_ALREADY_EXISTS:
                closed = kernel.CloseHandle(handle)
                handle = None
                if not closed:
                    raise RecordingStorageUnavailable("无法关闭录音存储保护探测句柄，请重新启动程序。")
                raise RecordingStorageBusy("录音存储正在被其他录音、导出或程序使用，请稍后重试。")
        yield
    finally:
        try:
            if handle is not None and not _kernel32().CloseHandle(handle):
                raise RecordingStorageUnavailable("录音存储保护句柄关闭结果未确认，请重新启动程序。")
        finally:
            _LEASE_LOCK.release()


def with_maintenance_lease(function):
    @wraps(function)
    def guarded(*args, **kwargs):
        with _maintenance_lease():
            return function(*args, **kwargs)
    return guarded


class RecoveryError(RuntimeError):
    pass


@dataclass(frozen=True)
class Record:
    record_id: str
    stored_path: str
    sample_rate: int
    original_path: Path


@dataclass(frozen=True)
class Candidate:
    path: Path
    valid: bool
    detail: str


@dataclass(frozen=True)
class Finding:
    record: Record
    original_exists: bool
    candidates: tuple[Candidate, ...]


def _open_database(path: str | os.PathLike[str]) -> sqlite3.Connection:
    database = Path(path).expanduser().resolve()
    if not database.is_file():
        raise RecoveryError(f"数据库文件不存在：{database}")
    try:
        connection = sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=2)
        try:
            connection.execute("PRAGMA query_only=ON")
        except BaseException:
            connection.close()
            raise
        return connection
    except sqlite3.Error as exc:
        raise RecoveryError(f"无法只读打开数据库：{exc}") from exc


def _original_path(value: object, base_dir: Path | None) -> Path:
    if not isinstance(value, str) or not value.strip():
        raise RecoveryError("数据库中的音频路径为空")
    expanded = os.path.expanduser(value.strip())
    path = Path(expanded)
    if not path.is_absolute():
        if path.drive or path.root:
            raise RecoveryError(f"磁盘相对或缺少盘符的路径无法安全解析：{value}")
        if base_dir is None:
            raise RecoveryError(f"相对音频路径需要显式指定 --base-dir：{value}")
        path = base_dir / path
    return Path(os.path.abspath(path))


def _record(row: tuple, base_dir: Path | None) -> Record:
    record_id, stored_path, sample_rate = row
    if not isinstance(record_id, str) or not record_id:
        raise RecoveryError("数据库中存在无效录音 ID")
    if not isinstance(sample_rate, int) or isinstance(sample_rate, bool) or sample_rate <= 0:
        raise RecoveryError(f"录音 {record_id!r} 的采样率无效")
    return Record(record_id, stored_path, sample_rate, _original_path(stored_path, base_dir))


def _records(connection: sqlite3.Connection, base_dir: Path | None, record_id: str | None, warnings: list[str] | None = None) -> Iterable[Record]:
    # Fetch bounded pages so a directory scan does not hold a SQLite read lock.
    if record_id is not None:
        row = connection.execute("SELECT audio_data_id,file_path,sample_rate FROM audio_data_table WHERE audio_data_id=?", (record_id,)).fetchone()
        if row is None:
            raise RecoveryError(f"数据库中没有录音记录：{record_id}")
        yield _record(row, base_dir)
        return
    last: str | None = None
    while True:
        if last is None:
            rows = connection.execute("SELECT audio_data_id,file_path,sample_rate FROM audio_data_table WHERE audio_data_id IS NOT NULL ORDER BY audio_data_id LIMIT 500").fetchall()
        else:
            rows = connection.execute("SELECT audio_data_id,file_path,sample_rate FROM audio_data_table WHERE audio_data_id > ? ORDER BY audio_data_id LIMIT 500", (last,)).fetchall()
        if not rows:
            break
        for row in rows:
            try:
                yield _record(row, base_dir)
            except RecoveryError as exc:
                if warnings is None:
                    raise
                warnings.append(str(exc))
        last = rows[-1][0]
        if not isinstance(last, str):
            raise RecoveryError("数据库中的录音 ID 类型无效，无法继续分页")


def _scan_directory(directory: Path) -> dict[str, list[Path]]:
    found: dict[str, list[Path]] = {}
    try:
        with os.scandir(directory) as entries:
            for entry in entries:
                match = _NAME.fullmatch(entry.name)
                if match:
                    found.setdefault(match.group(1), []).append(Path(entry.path))
    except OSError as exc:
        raise RecoveryError(f"无法扫描目录 {directory}：{exc}") from exc
    return found


def _entry_exists(path: Path) -> bool:
    try:
        os.lstat(path)
        return True
    except FileNotFoundError:
        return False
    except OSError as exc:
        raise RecoveryError(f"无法检查原路径 {path}：{exc}") from exc


def _same_file_state(left: os.stat_result, right: os.stat_result) -> bool:
    return os.path.samestat(left, right) and left.st_size == right.st_size and left.st_mtime_ns == right.st_mtime_ns


def _read_exact(file: BinaryIO, size: int) -> bytes:
    data = file.read(size)
    if len(data) != size:
        raise RecoveryError("WAV 文件头或数据块被截断")
    return data


def _verify_wav(file: BinaryIO, expected_rate: int) -> str:
    """Check legacy PCM/IEEE-float RIFF or RF64 structure without loading audio."""
    file.seek(0)
    size = os.fstat(file.fileno()).st_size
    if size == 0:
        raise RecoveryError("空文件可能是尚未移动录音的占位文件")
    if size < 44:
        raise RecoveryError("WAV 文件过短")
    riff, size32, wave = struct.unpack("<4sI4s", _read_exact(file, 12))
    if wave != b"WAVE" or riff not in (b"RIFF", b"RF64"):
        raise RecoveryError("不是可确认的 RIFF/RF64 WAV")

    rf64_data_size: int | None = None
    rf64_sample_count: int | None = None
    if riff == b"RF64":
        if size32 != 0xFFFFFFFF:
            raise RecoveryError("RF64 文件头无效")
        kind, chunk_size = struct.unpack("<4sI", _read_exact(file, 8))
        if kind != b"ds64" or chunk_size < 28:
            raise RecoveryError("RF64 缺少有效 ds64 数据块")
        riff_size, rf64_data_size, rf64_sample_count, table_length = struct.unpack("<QQQI", _read_exact(file, 28))
        if table_length != 0 or riff_size + 8 != size:
            raise RecoveryError("RF64 大小或扩展表无法确认")
    elif size32 + 8 != size:
        raise RecoveryError("RIFF 声明长度与文件长度不一致")

    fmt: tuple[int, int, int] | None = None
    data_size: int | None = None
    fact_count: int | None = None
    position = 12
    while position < size:
        if size - position < 8:
            raise RecoveryError("WAV 数据块头不完整")
        file.seek(position)
        kind, raw_length = struct.unpack("<4sI", _read_exact(file, 8))
        length = raw_length
        if raw_length == 0xFFFFFFFF:
            if riff != b"RF64" or kind != b"data" or rf64_data_size is None:
                raise RecoveryError("WAV 数据块长度无法确认")
            length = rf64_data_size
        start = position + 8
        end = start + length
        if end > size:
            raise RecoveryError("WAV 数据块被截断")
        if kind == b"fmt ":
            if fmt is not None or length < 16:
                raise RecoveryError("WAV 格式数据块无效")
            file.seek(start)
            tag, channels, rate, byte_rate, block_align, bits = struct.unpack("<HHIIHH", _read_exact(file, 16))
            if tag == 0xFFFE:
                if length < 40:
                    raise RecoveryError("WAV 扩展格式不完整")
                extra = _read_exact(file, 24)
                extension_size, valid_bits = struct.unpack("<HH", extra[:4])
                guid = extra[8:24]
                if extension_size < 22 or not (0 < valid_bits <= bits) or guid not in (_PCM_GUID, _FLOAT_GUID):
                    raise RecoveryError("WAV 扩展格式无法确认")
                tag = 1 if guid == _PCM_GUID else 3
            allowed_bits = {8, 16, 24, 32, 64} if tag == 1 else {32, 64} if tag == 3 else set()
            if channels <= 0 or rate <= 0 or bits not in allowed_bits or bits % 8 or block_align != channels * (bits // 8) or byte_rate != rate * block_align:
                raise RecoveryError("WAV 格式参数不一致或不受支持")
            if rate != expected_rate:
                raise RecoveryError(f"WAV 采样率 {rate} 与数据库 {expected_rate} 不一致")
            fmt = (channels, rate, block_align)
        elif kind == b"data":
            if data_size is not None or length == 0:
                raise RecoveryError("WAV 音频数据为空或存在多个数据块")
            if riff == b"RF64" and rf64_data_size != length:
                raise RecoveryError("RF64 音频长度与 ds64 不一致")
            data_size = length
        elif kind == b"fact":
            if fact_count is not None or length < 4:
                raise RecoveryError("WAV fact 数据块无效")
            file.seek(start)
            fact_count = struct.unpack("<I", _read_exact(file, 4))[0]
        # Some legacy writers omit padding after the final odd-sized data chunk.
        if end + (length & 1) > size and kind != b"data":
            raise RecoveryError("WAV 数据块填充不完整")
        position = end + (length & 1) if end + (length & 1) <= size else end

    if position != size or fmt is None or data_size is None or data_size % fmt[2] != 0:
        raise RecoveryError("WAV 数据块或采样帧长度不完整")
    frames = data_size // fmt[2]
    if fact_count not in (None, 0, 0xFFFFFFFF, frames):
        raise RecoveryError("WAV fact 采样帧数不一致")
    if rf64_sample_count not in (None, 0, frames):
        raise RecoveryError("RF64 采样帧数不一致")
    return f"WAV 结构可读，{fmt[0]} 通道，{fmt[1]} Hz，{frames} 帧"


def _inspect_open_candidate(path: Path, file: BinaryIO, before: os.stat_result, rate: int) -> str:
    if not stat.S_ISREG(before.st_mode):
        raise RecoveryError("候选不是普通文件")
    opened = os.fstat(file.fileno())
    if not _same_file_state(before, opened):
        raise RecoveryError("候选文件在打开时发生变化")
    detail = _verify_wav(file, rate)
    after = os.lstat(path)
    if not stat.S_ISREG(after.st_mode) or not _same_file_state(before, after) or not _same_file_state(before, os.fstat(file.fileno())):
        raise RecoveryError("候选文件在检查期间发生变化")
    return detail


def _inspect_candidate(path: Path, rate: int) -> Candidate:
    try:
        before = os.lstat(path)
        if not stat.S_ISREG(before.st_mode):
            raise RecoveryError("候选不是普通文件（包括符号链接）")
        with open(path, "rb") as file:
            detail = _inspect_open_candidate(path, file, before, rate)
        return Candidate(path, True, detail)
    except (OSError, RecoveryError) as exc:
        return Candidate(path, False, str(exc))


@contextmanager
def _open_for_restore(path: Path):
    if os.name != "nt":
        with open(path, "rb") as file:
            yield file
        return

    # Hold the recording open without write/delete sharing on Windows. This
    # prevents another writer from changing or replacing it during verification
    # and exclusive-link creation; an already-open writer makes the open fail.
    import ctypes
    import msvcrt
    from ctypes import wintypes

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    create = kernel.CreateFileW
    create.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE]
    create.restype = wintypes.HANDLE
    close = kernel.CloseHandle
    close.argtypes = [wintypes.HANDLE]
    close.restype = wintypes.BOOL
    handle = create(str(path), 0x80000000, 1, None, 3, 0x00200000, None)
    if handle == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        fd = msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY)
    except BaseException:
        close(handle)
        raise
    try:
        file = os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise
    with file:
        yield file


def _verify_all_bytes_readable(file: BinaryIO, expected_size: int) -> None:
    file.seek(0)
    count = 0
    while True:
        chunk = file.read(1024 * 1024)
        if not chunk:
            break
        count += len(chunk)
    if count != expected_size:
        raise RecoveryError("候选文件在完整读取期间长度发生变化")


def inspect_candidates(connection: sqlite3.Connection, *, record_id: str | None = None, base_dir: Path | None = None, scan_dirs: Iterable[Path] = ()) -> tuple[list[Finding], list[Path], list[str]]:
    cache: dict[str, dict[str, list[Path]]] = {}
    failed_dirs: dict[str, str] = {}
    matched: set[str] = set()
    findings: list[Finding] = []
    warnings: list[str] = []

    def index(directory: Path) -> dict[str, list[Path]]:
        key = os.path.normcase(os.path.abspath(directory))
        if key in failed_dirs:
            raise RecoveryError(failed_dirs[key])
        if key not in cache:
            try:
                cache[key] = _scan_directory(directory)
            except RecoveryError as exc:
                failed_dirs[key] = str(exc)
                raise
        return cache[key]

    try:
        for record in _records(connection, base_dir, record_id, None if record_id is not None else warnings):
            digest = hashlib.sha256(record.record_id.encode("utf-8")).hexdigest()
            try:
                paths = sorted(index(record.original_path.parent).get(digest, []))
            except RecoveryError as exc:
                if record_id is not None:
                    raise
                message = str(exc)
                if message not in warnings:
                    warnings.append(message)
                continue
            if paths:
                matched.update(os.path.normcase(os.path.abspath(path)) for path in paths)
                findings.append(Finding(record, _entry_exists(record.original_path), tuple(_inspect_candidate(path, record.sample_rate) for path in paths)))
        for directory in scan_dirs:
            try:
                index(directory)
            except RecoveryError as exc:
                message = str(exc)
                if message not in warnings:
                    warnings.append(message)
    except sqlite3.Error as exc:
        raise RecoveryError(f"无法读取音频记录：{exc}") from exc
    orphans = sorted(path for entries in cache.values() for paths in entries.values() for path in paths if os.path.normcase(os.path.abspath(path)) not in matched)
    return findings, orphans, warnings


@with_maintenance_lease
def restore_record(connection: sqlite3.Connection, record_id: str, *, base_dir: Path | None = None) -> Path:
    try:
        record = next(iter(_records(connection, base_dir, record_id)))
        if _entry_exists(record.original_path):
            raise RecoveryError(f"原路径已存在，拒绝覆盖：{record.original_path}")
        digest = hashlib.sha256(record.record_id.encode("utf-8")).hexdigest()
        candidates = _scan_directory(record.original_path.parent).get(digest, [])
        if len(candidates) != 1:
            raise RecoveryError(f"候选数量为 {len(candidates)}，必须恰好为 1；未恢复")
        candidate = candidates[0]
        before = os.lstat(candidate)
        if not stat.S_ISREG(before.st_mode):
            raise RecoveryError("候选不是普通文件，未恢复")
        with _open_for_restore(candidate) as file:
            _inspect_open_candidate(candidate, file, before, record.sample_rate)
            _verify_all_bytes_readable(file, before.st_size)
            current = next(iter(_records(connection, base_dir, record_id)))
            if current != record:
                raise RecoveryError("数据库记录在恢复期间发生变化，未恢复")
            again = _scan_directory(record.original_path.parent).get(digest, [])
            if len(again) != 1 or again[0] != candidate:
                raise RecoveryError("候选文件在恢复期间发生变化，未恢复")
            if _entry_exists(record.original_path):
                raise RecoveryError(f"原路径已出现，拒绝覆盖：{record.original_path}")
            if not _same_file_state(before, os.lstat(candidate)) or not _same_file_state(before, os.fstat(file.fileno())):
                raise RecoveryError("候选文件在恢复期间发生变化，未恢复")
            try:
                # Hard link creation fails if the destination exists, including
                # a file created concurrently after the preceding check.
                os.link(candidate, record.original_path)
            except OSError as exc:
                raise RecoveryError(f"恢复状态未确认，请检查原路径 {record.original_path} 和暂存文件 {candidate}：{exc}") from exc
            try:
                original_stat = os.lstat(record.original_path)
                candidate_stat = os.lstat(candidate)
                post_candidates = _scan_directory(record.original_path.parent).get(digest, [])
                post_record = next(iter(_records(connection, base_dir, record_id)))
                if (
                    not stat.S_ISREG(original_stat.st_mode)
                    or not stat.S_ISREG(candidate_stat.st_mode)
                    or not _same_file_state(before, original_stat)
                    or not _same_file_state(before, candidate_stat)
                    or not _same_file_state(before, os.fstat(file.fileno()))
                    or len(post_candidates) != 1
                    or post_candidates[0] != candidate
                    or post_record != record
                ):
                    raise RecoveryError("文件或数据库记录发生变化")
            except (OSError, sqlite3.Error, RecoveryError) as exc:
                raise RecoveryError(f"恢复结果状态未确认，请检查 {record.original_path} 和 {candidate}；工具未删除任何文件：{exc}") from exc
        return record.original_path
    except sqlite3.Error as exc:
        raise RecoveryError(f"无法读取音频记录：{exc}") from exc
    except OSError as exc:
        raise RecoveryError(f"恢复检查失败；工具未删除任何暂存文件，请检查原路径及暂存文件：{exc}") from exc


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="检查旧版中断删除留下的音频暂存文件；默认只列出，不修改文件。")
    parser.add_argument("--db", default=os.environ.get("APP_DB_PATH", str(_ROOT / "data" / "jingchen.db")), help="已有 jingchen.db 路径（只读）")
    parser.add_argument("--record-id", help="只检查指定录音 ID")
    parser.add_argument("--base-dir", type=Path, help="旧程序的工作目录；仅用于解析数据库中的相对音频路径")
    parser.add_argument("--scan-dir", type=Path, action="append", default=[], help="额外检查孤儿暂存文件的目录；不递归，可多次指定")
    parser.add_argument("--restore", action="store_true", help="明确恢复指定 --record-id 的唯一有效候选")
    args = parser.parse_args(argv)
    if args.restore and not args.record_id:
        parser.error("--restore 必须同时指定 --record-id")
    base_dir = args.base_dir.expanduser().resolve() if args.base_dir is not None else None
    if base_dir is not None and not base_dir.is_dir():
        parser.error("--base-dir 必须是存在的目录")
    try:
        with closing(_open_database(args.db)) as connection:
            if args.restore:
                result = restore_record(connection, args.record_id, base_dir=base_dir)
                print(f"已创建原路径：{result}\n暂存备份仍保留；请核验音频后再自行处理备份。")
                return 0
            findings, orphans, warnings = inspect_candidates(connection, record_id=args.record_id, base_dir=base_dir, scan_dirs=args.scan_dir)
            for finding in findings:
                print(f"录音 ID：{finding.record.record_id}\n  原路径：{finding.record.original_path}（{'已存在' if finding.original_exists else '不存在'}）")
                for candidate in finding.candidates:
                    print(f"  候选：{candidate.path}\n    {'可检查' if candidate.valid else '不可自动恢复'}：{candidate.detail}")
                if len(finding.candidates) != 1:
                    print("  多个候选，不能自动恢复。")
            for path in orphans:
                print(f"未与本次查询匹配的候选：{path}（不自动恢复；可能是其他记录或孤儿）")
            for warning in warnings:
                print(f"未检查完整：{warning}", file=sys.stderr)
            if not findings and not orphans and not warnings:
                print("未发现候选暂存文件。")
            return 1 if warnings else 0
    except (RecoveryError, RecordingStorageBusy, RecordingStorageUnavailable, sqlite3.Error, OSError) as exc:
        print(f"操作失败：{exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
