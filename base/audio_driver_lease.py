"""Cooperative cross-process protection for the legacy PortAudio driver.

The named event is an ownership token, never a signal.  A token is acquired
before driver access and retained until the last local stream has closed.
This cannot exclude programs that do not participate in the protocol.
"""
from __future__ import annotations

import ctypes
import os
import sys
import threading
from ctypes import wintypes


AUDIO_DRIVER_EVENT_NAME = r"Global\JingChen.Acoustic.AudioDriver.v1"
_ERROR_ALREADY_EXISTS = 183


class AudioDriverBusy(RuntimeError):
    """A different process, or an incompatible local operation, owns audio."""


class AudioDriverUnavailable(RuntimeError):
    """The cross-process driver protection could not be established."""


class _DriverLeaseManager:
    def __init__(self, name: str = AUDIO_DRIVER_EVENT_NAME):
        self._name = name
        self._lock = threading.RLock()
        self._handle: int | None = None
        self._refs = 0
        self._exclusive_owner: int | None = None
        self._exclusive_depth = 0
        self._failed_close = False

    @staticmethod
    def _kernel():
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.CreateEventW.argtypes = (wintypes.LPVOID, wintypes.BOOL, wintypes.BOOL, wintypes.LPCWSTR)
        kernel.CreateEventW.restype = wintypes.HANDLE
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        kernel.CloseHandle.restype = wintypes.BOOL
        return kernel

    def acquire(self, kind: str = "stream") -> "AudioDriverLease":
        if kind not in {"stream", "shared", "exclusive"}:
            raise ValueError("invalid audio driver lease kind")
        owner = threading.get_ident()
        with self._lock:
            if self._failed_close:
                raise AudioDriverUnavailable("音频设备保护句柄关闭结果未确认，请重新启动程序。")
            if kind == "exclusive":
                if self._exclusive_owner is None:
                    if self._refs:
                        raise AudioDriverBusy("音频设备正在录音或播放，暂时无法刷新或扫描。")
                elif self._exclusive_owner != owner:
                    raise AudioDriverBusy("音频设备正在由其他操作扫描，请稍后重试。")
            elif self._exclusive_owner is not None and (kind == "stream" or self._exclusive_owner != owner):
                raise AudioDriverBusy("音频设备正在刷新或扫描，请稍后重试。")
            if self._refs == 0 and os.name == "nt":
                try:
                    kernel = self._kernel()
                    ctypes.set_last_error(0)
                    handle = kernel.CreateEventW(None, True, False, self._name)
                    last_error = ctypes.get_last_error()
                except Exception as exc:
                    raise AudioDriverUnavailable(f"无法获取音频设备跨进程保护：{exc}") from exc
                if not handle:
                    raise AudioDriverUnavailable(f"无法获取音频设备跨进程保护：Windows 错误 {last_error}")
                if last_error == _ERROR_ALREADY_EXISTS:
                    if not kernel.CloseHandle(handle):
                        self._handle = handle
                        self._failed_close = True
                        raise AudioDriverUnavailable("无法关闭音频设备保护探测句柄，请重新启动程序。")
                    raise AudioDriverBusy("音频设备正被其他任务或程序占用，请先停止其他录音、播放或关闭其他实例。")
                self._handle = handle
            self._refs += 1
            if kind == "exclusive":
                self._exclusive_owner = owner
                self._exclusive_depth += 1
            return AudioDriverLease(self, kind, owner)

    def release(self, kind: str, owner: int) -> None:
        with self._lock:
            if self._refs <= 0:
                raise AudioDriverUnavailable("音频设备保护引用状态异常。")
            if kind == "exclusive":
                if self._exclusive_owner != owner or self._exclusive_depth <= 0:
                    raise AudioDriverUnavailable("音频设备扫描保护状态异常。")
                self._exclusive_depth -= 1
                if self._exclusive_depth == 0:
                    self._exclusive_owner = None
            self._refs -= 1
            if self._refs == 0 and self._handle is not None:
                handle = self._handle
                try:
                    closed = self._kernel().CloseHandle(handle)
                except Exception as exc:
                    self._failed_close = True
                    raise AudioDriverUnavailable(f"音频设备保护句柄关闭结果未确认：{exc}") from exc
                if not closed:
                    self._failed_close = True
                    raise AudioDriverUnavailable("音频设备保护句柄关闭结果未确认，请重新启动程序。")
                self._handle = None


class AudioDriverLease:
    """One reference; release only after the corresponding operation closes."""

    def __init__(self, manager: _DriverLeaseManager, kind: str, owner: int):
        self._manager = manager
        self._kind = kind
        self._owner = owner
        self._released = False
        self._retain = False

    def retain_for_process(self) -> None:
        """Keep protection until process exit when stream closure is unknown."""
        with self._manager._lock:
            self._retain = True
            self._manager._failed_close = True

    def release(self) -> None:
        if not self._released and not self._retain:
            self._released = True
            self._manager.release(self._kind, self._owner)

    def __enter__(self) -> "AudioDriverLease":
        return self

    def __exit__(self, *_args: object) -> None:
        self.release()

    def __copy__(self):
        raise TypeError("audio driver leases cannot be copied")

    def __deepcopy__(self, _memo):
        raise TypeError("audio driver leases cannot be copied")


_manager = _DriverLeaseManager()


def audio_driver_lease(*, exclusive: bool = False, shared: bool = False) -> AudioDriverLease:
    if exclusive and shared:
        raise ValueError("audio driver lease cannot be both shared and exclusive")
    return _manager.acquire("exclusive" if exclusive else "shared" if shared else "stream")


class _GuardedStream:
    """Close a PortAudio stream explicitly before its caller releases lease."""

    def __init__(self, lease: AudioDriverLease, factory, kwargs: dict):
        self._lease = lease
        self._factory = factory
        self._kwargs = kwargs
        self._stream = None
        self._closed = False

    def prepare(self):
        if self._closed:
            raise AudioDriverUnavailable("音频流已经关闭。")
        if self._stream is not None:
            return self._stream
        is_sounddevice = (isinstance(self._factory, type)
                          and getattr(self._factory, "__module__", None) == "sounddevice")
        if is_sounddevice:
            # Keep the partially initialized instance: sounddevice first stores
            # a NULL PaStream**, then replaces it with PaStream* after a
            # successful Pa_OpenStream, before later setup can still fail.
            stream = self._factory.__new__(self._factory)
            try:
                self._factory.__init__(stream, **self._kwargs)
            except BaseException:
                module = sys.modules.get("sounddevice")
                if module is None or not _close_partial_sounddevice_stream(stream, getattr(module, "_ffi", None)):
                    self._lease.retain_for_process()
                raise
            self._stream = stream
        else:
            self._stream = self._factory(**self._kwargs)
        return self._stream

    def __enter__(self):
        stream = self.prepare()
        try:
            return stream.__enter__()
        except BaseException:
            self._close(None, None, None)
            raise

    def _close(self, exc_type, exc, traceback):
        stream = self._stream
        if stream is None or self._closed:
            return False
        if hasattr(stream, "_ptr") and callable(getattr(stream, "close", None)):
            # sounddevice.__exit__ suppresses PortAudio stop/close errors.
            # Attempt close even if stop fails; only a confirmed close allows
            # the event to be released. CallbackStop may already have stopped.
            stop_error = None
            try:
                stream.stop(ignore_errors=False)
            except BaseException as error:
                stop_error = error
            try:
                stream.close(ignore_errors=False)
            except BaseException:
                self._lease.retain_for_process()
                raise
            finally:
                self._closed = True
            if stop_error is not None and not isinstance(stop_error, Exception):
                raise stop_error
            return False
        # Lightweight test/adapter context managers do not own a PortAudio
        # pointer; their exit still has to complete before releasing the token.
        try:
            return bool(stream.__exit__(exc_type, exc, traceback))
        except BaseException:
            self._lease.retain_for_process()
            raise
        finally:
            self._closed = True

    def close(self):
        return self._close(None, None, None)

    def __exit__(self, exc_type, exc, traceback):
        return self._close(exc_type, exc, traceback)


def guarded_stream(lease: AudioDriverLease, factory, **kwargs):
    return _GuardedStream(lease, factory, kwargs)


def _close_partial_sounddevice_stream(stream, ffi) -> bool:
    """Return true only when a failed constructor has no open stream."""
    pointer = getattr(stream, "_ptr", None)
    if pointer is None:
        return True
    try:
        pointer_type = ffi.typeof(pointer)
        if pointer_type.kind != "pointer":
            return False
        if pointer_type.item.kind == "pointer":
            # Pa_OpenStream has not returned success. An unexpected non-NULL
            # output is uncertain and must not be closed as a valid stream.
            return pointer[0] == ffi.NULL
        if pointer == ffi.NULL:
            return True
        stream.close(ignore_errors=False)
        return True
    except BaseException:
        return False
