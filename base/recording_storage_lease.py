"""Cooperative legacy/Rust recording storage admission.

The Windows event is an ownership token, never a signal. Capture references
may coexist in this process; maintenance is locally exclusive and fails fast
instead of delaying a recording callback. Other programs must use the same
protocol for this to protect their file/metadata operations.
"""
from __future__ import annotations

from functools import wraps
import threading

from base.audio_driver_lease import (
    AudioDriverBusy,
    AudioDriverUnavailable,
    _DriverLeaseManager,
)

RECORDING_STORAGE_EVENT_NAME = r"Global\JingChen.Acoustic.RecordingStorage.v1"
_manager = _DriverLeaseManager(RECORDING_STORAGE_EVENT_NAME)
_maintenance_lock = threading.Lock()


class RecordingStorageBusy(RuntimeError):
    """Recording storage is in use by an incompatible operation."""


class RecordingStorageUnavailable(RuntimeError):
    """The recording storage protection could not be established."""


def _acquire(kind):
    try:
        return _manager.acquire(kind)
    except AudioDriverBusy as exc:
        raise RecordingStorageBusy("录音存储正在被其他录音、导出或程序使用，请稍后重试。") from exc
    except AudioDriverUnavailable as exc:
        raise RecordingStorageUnavailable(f"录音存储保护不可用，请检查程序状态：{exc}") from exc


def capture_lease():
    """One nonblocking reference; acquire before a run can accept samples."""
    return _acquire("stream")


def maintenance_lease():
    """Exclusive even under a reentrant callback; never wait for capture."""
    if not _maintenance_lock.acquire(blocking=False):
        raise RecordingStorageBusy("另一个录音存储操作正在进行，请稍后重试。")
    try:
        lease = _acquire("exclusive")
    except BaseException:
        _maintenance_lock.release()
        raise
    try:
        return _MaintenanceLease(lease)
    except BaseException:
        try:
            lease.release()
        finally:
            _maintenance_lock.release()
        raise


class _MaintenanceLease:
    def __init__(self, lease):
        self._lock = threading.Lock()
        self._lease = lease

    def release(self):
        with self._lock:
            lease, self._lease = self._lease, None
        if lease is not None:
            try:
                lease.release()
            finally:
                _maintenance_lock.release()

    def __enter__(self):
        return self

    def __exit__(self, *_args):
        self.release()


def with_maintenance_lease(function):
    @wraps(function)
    def guarded(*args, **kwargs):
        with maintenance_lease():
            return function(*args, **kwargs)
    return guarded


def with_capture_lease(function):
    @wraps(function)
    def guarded(*args, **kwargs):
        with capture_lease():
            return function(*args, **kwargs)
    return guarded


class SessionStorageReservation:
    """A capture admission shared by overlapping terminal paths.

    Terminal paths take a scope while still under the manager lifecycle lock.
    Retirement releases the event only after all such paths have left, so a
    stop racing the completion path cannot expose a half-finalized recording.
    """

    def __init__(self):
        self._lock = threading.Lock()
        self._scopes = 0
        self._retired = False
        self._registered = False
        self._lease = capture_lease()

    def mark_registered(self):
        """Publish while holding the owning manager's lifecycle lock."""
        with self._lock:
            if self._retired:
                raise RuntimeError("录音存储保护已结束，不能注册录音")
            self._registered = True

    def enter(self):
        with self._lock:
            if self._retired:
                return False
            self._scopes += 1
            return True

    def leave(self, *, retire, force_retire=False):
        lease = None
        with self._lock:
            if self._scopes <= 0:
                raise RuntimeError("录音存储保护范围状态异常")
            self._scopes -= 1
            # A live shared recorder may invoke completion before the manager
            # has registered this session. That is not terminal: startup still
            # owns the capture and will settle the completion after registration.
            self._retired |= retire and (self._registered or force_retire)
            if self._retired and self._scopes == 0:
                lease, self._lease = self._lease, None
        if lease is not None:
            lease.release()


def session_terminal_scope(function):
    """Keep an admitted session reserved across a terminal manager action."""
    @wraps(function)
    def guarded(manager, config_id, *args, **kwargs):
        with manager._lifecycle_lock:
            # cleanup_failed_start_setup gets its session as the first positional
            # argument; completion routes normally supply expected_session.
            candidate = kwargs.get("expected_session") or kwargs.get("session")
            if candidate is None and function.__name__ == "_cleanup_failed_start_setup" and args:
                candidate = args[0]
            if candidate is None:
                candidate = manager._sessions.get(config_id)
            reservation = getattr(candidate, "_manager_storage_reservation", None)
            entered = isinstance(reservation, SessionStorageReservation) and reservation.enter()
        try:
            return function(manager, config_id, *args, **kwargs)
        finally:
            if entered:
                with manager._lifecycle_lock:
                    retire = manager._sessions.get(config_id) is not candidate
                    reservation.leave(
                        retire=retire,
                        force_retire=function.__name__ == "_cleanup_failed_start_setup",
                    )
    return guarded
