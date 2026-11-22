"""Capture develop's real Qt UI with isolated synthetic data and no devices.

    python scripts/capture_develop_layout_reference.py --output desktop/test-results/develop-qt-reference

The output directory must not exist. A git-archive copy is run in a temporary
directory; SQLite databases and QSettings are isolated, audio/camera/PLC are
disabled, and the terminal result is a synthetic UI history event. Simulated
PLC connection indicators are identified explicitly in the output manifest.
"""
from __future__ import annotations

import argparse
import io
import hashlib
import json
import os
from pathlib import Path
import site
import subprocess
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
REVISION = "82b8ed0a02cb00d0b6d04d27f8df4a4c6defa1aa"
FAULTS = ("振动频率异常", "转子碰擦", "轴承异响", "低频噪声", "高频尖鸣",
          "间歇性冲击", "风扇松动", "转速波动", "电流偏高", "装配失衡")


def user_settings_fingerprint() -> str:
    """Fingerprint, without writing or exposing values, the real user settings."""
    import winreg
    values = []
    base = r"Software\JingChen\JingChenMechanical"
    try:
        root = winreg.OpenKey(winreg.HKEY_CURRENT_USER, base, 0, winreg.KEY_READ)
    except FileNotFoundError:
        return "absent"

    def visit(key, path):
        subkeys, count, _ = winreg.QueryInfoKey(key)
        entries = [winreg.EnumValue(key, index) for index in range(count)]
        for name, value, kind in sorted(entries, key=lambda item: item[0]):
            values.append((path, name, kind, repr(value)))
        children = sorted(winreg.EnumKey(key, index) for index in range(subkeys))
        for name in children:
            values.append((path, name, "subkey"))
            with winreg.OpenKey(key, name, 0, winreg.KEY_READ) as child:
                visit(child, path + "\\" + name)

    with root:
        visit(root, "")
    return hashlib.sha256(repr(values).encode("utf-8")).hexdigest()


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--output", required=True)
    parser.add_argument("--width", type=int, default=1440)
    parser.add_argument("--height", type=int, default=1080)
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    output = Path(args.output).resolve()
    if args.worker:
        worker(output, args.width, args.height)
        return
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    if revision != REVISION:
        raise RuntimeError(f"expected develop {REVISION}, got {revision}")
    output.mkdir(parents=True, exist_ok=False)
    archive = subprocess.check_output(
        ["git", "archive", "--format=zip", REVISION, "app", "base", "consts", "model", "ui", "assets", "main.py"], cwd=ROOT)
    with tempfile.TemporaryDirectory(prefix="jingchen-develop-reference-") as folder:
        scratch = Path(folder).resolve()
        source = scratch / "source"
        source.mkdir()
        with zipfile.ZipFile(io.BytesIO(archive)) as data:
            for item in data.infolist():
                target = (source / item.filename).resolve()
                if target != source and source not in target.parents:
                    raise RuntimeError("unsafe Git archive path")
            data.extractall(source)
        for name in ("qt-user", "qt-system", "tmp"):
            (scratch / name).mkdir()
        env = dict(os.environ)
        paths = [site.getusersitepackages()]
        if env.get("PYTHONPATH"):
            paths.append(env["PYTHONPATH"])
        env.update({"REFERENCE_SOURCE": str(source), "REFERENCE_SCRATCH": str(scratch),
                    "APP_DB_PATH": str(scratch / "fixture.db"),
                    "QT_QPA_PLATFORM": "offscreen", "QT_SCALE_FACTOR": "1",
                    "QT_AUTO_SCREEN_SCALE_FACTOR": "0", "APPDATA": str(scratch / "qt-user"),
                    "LOCALAPPDATA": str(scratch / "qt-user"), "TEMP": str(scratch / "tmp"),
                    "TMP": str(scratch / "tmp"), "PYTHONPATH": os.pathsep.join(paths),
                    "PYTHONDONTWRITEBYTECODE": "1"})
        before = user_settings_fingerprint()
        try:
            subprocess.run([sys.executable, str(Path(__file__).resolve()), "--worker",
                            "--output", str(output), "--width", str(args.width),
                            "--height", str(args.height)], cwd=source, env=env, check=True)
        finally:
            after = user_settings_fingerprint()
            if before != after:
                raise RuntimeError("real user QSettings changed during the reference run")
        print("Real HKCU JingChen settings unchanged during this run")
    print(f"Develop Qt reference: {output}")


def worker(output: Path, width: int, height: int) -> None:
    from datetime import datetime, timedelta
    import hashlib
    import shutil
    import socket
    import sqlite3
    import types

    source = Path(os.environ["REFERENCE_SOURCE"]).resolve()
    scratch = Path(os.environ["REFERENCE_SCRATCH"]).resolve()
    database = Path(os.environ["APP_DB_PATH"]).resolve()
    if scratch not in database.parents or database.exists() or not output.is_dir():
        raise RuntimeError("reference requires a new isolated database and output")
    sys.path.insert(0, str(source))

    def blocked(*_args, **_kwargs):
        raise RuntimeError("device/network I/O is disabled in the reference")

    original_socket = socket.socket
    class BlockedSocket(original_socket):
        def connect(self, *_args, **_kwargs):
            return blocked()
        def connect_ex(self, *_args, **_kwargs):
            return blocked()
    socket.socket = BlockedSocket
    socket.create_connection = blocked
    sound = types.ModuleType("sounddevice")
    sound.query_devices = lambda *a, **k: []
    sound.query_hostapis = lambda *a, **k: []
    sound._initialize = lambda: None
    sound._terminate = lambda: None
    sound.stop = lambda: None
    sound.default = types.SimpleNamespace(device=(-1, -1))
    sound.PortAudioError = type("PortAudioError", (Exception,), {})
    sound.CallbackStop = type("CallbackStop", (Exception,), {})
    sound.CallbackAbort = type("CallbackAbort", (Exception,), {})
    sound.InputStream = sound.OutputStream = sound.rec = sound.play = blocked
    sys.modules["sounddevice"] = sound
    snap = types.ModuleType("snap7")
    snap_client = types.ModuleType("snap7.client")
    snap_util = types.ModuleType("snap7.util")
    snap_error = types.ModuleType("snap7.error")
    snap_error.S7Error = type("S7Error", (Exception,), {})
    snap_client.Client = blocked
    snap.client, snap.util, snap.error = snap_client, snap_util, snap_error
    sys.modules.update({"snap7": snap, "snap7.client": snap_client,
                        "snap7.util": snap_util, "snap7.error": snap_error})
    cv2 = types.ModuleType("cv2")
    cv2.VideoCapture = blocked
    sys.modules["cv2"] = cv2

    from PyQt6 import QtCore
    from PyQt6.QtCore import QPoint
    from PyQt6.QtGui import QFont, QFontDatabase
    from PyQt6.QtTest import QTest
    from PyQt6.QtWidgets import QApplication, QWidget
    NativeQSettings = QtCore.QSettings
    ini_path = scratch / "selection.ini"
    class IsolatedQSettings(NativeQSettings):
        def __init__(self, *args):
            if args != ("JingChen", "JingChenMechanical"):
                raise RuntimeError(f"unexpected QSettings constructor: {args!r}")
            super().__init__(str(ini_path), NativeQSettings.Format.IniFormat)
            self.setFallbacksEnabled(False)
    # Patch before importing any application module. On Windows the explicit
    # organization/application constructor ignores setDefaultFormat and would
    # otherwise access the user's registry. All app QSettings are routed here.
    QtCore.QSettings = IsolatedQSettings
    probe = IsolatedQSettings("JingChen", "JingChenMechanical")
    if Path(probe.fileName()).resolve() != ini_path or probe.format() != NativeQSettings.Format.IniFormat:
        raise RuntimeError("QSettings is not bound to the temporary INI")
    app = QApplication([])
    fonts = []
    for name in ("segoeui.ttf", "msyh.ttc"):
        font = QFontDatabase.addApplicationFont(str(Path(os.environ.get("WINDIR", r"C:\Windows")) / "Fonts" / name))
        if font < 0:
            raise RuntimeError(f"cannot load offscreen font {name}")
        fonts.extend(QFontDatabase.applicationFontFamilies(font))
    app.setFont(QFont("Microsoft YaHei UI", 9))

    database.touch(exist_ok=False)
    from model.base_mode import db
    from model.plc_table import PlcTable
    from model.plc_field_offset_table import PlcFieldOffsetTable
    from model.plc_process_param_offset_table import PlcProcessParamOffsetTable
    from model.test_config_table import TestConfigTable
    from model.channel_config_table import ChannelConfigTable
    from model.ai_toolchain_table import AiToolchainTable
    from model.test_config_ai_binding_table import TestConfigAiBindingTable
    from model.ai_execution_table import AiExecutionTable
    from model.device_table import DeviceTable
    from model.input_hardware_table import InputHardwareTable
    from model.managed_audio_input_table import ManagedAudioInputTable
    from model.audio_data_table import AudioDataTable
    from model.historical_metric_cache_table import HistoricalMetricCacheTable
    from model.users_table import UsersTable
    from model.system_info_table import SystemInfoTable
    from model.training_model_table import TrainingModelTable
    from model.malfunction_type_table import MalfunctionTypeTable, ensure_builtin_malfunction_type
    from app.service.fault_types import encode_fault_types_json
    from app.service.torque.migration import apply_torque_migration
    db.connect()
    db.create_tables([PlcTable, PlcFieldOffsetTable, PlcProcessParamOffsetTable,
                      TestConfigTable, ChannelConfigTable, AiToolchainTable,
                      TestConfigAiBindingTable, AiExecutionTable, DeviceTable,
                      InputHardwareTable, ManagedAudioInputTable, AudioDataTable,
                      HistoricalMetricCacheTable, UsersTable, SystemInfoTable,
                      TrainingModelTable, MalfunctionTypeTable])
    apply_torque_migration(db)
    ensure_builtin_malfunction_type()
    for index, name in enumerate(FAULTS, 1):
        MalfunctionTypeTable.create(malfunction_number=f"F{index:02}", malfunction_name=name)
    plcs = [PlcTable.create(plc_name=name, plc_ip=ip, plc_rack=0, plc_slot=1,
                             plc_db_number=1, plc_poll_interval_ms=100,
                             plc_reconnect_interval_ms=1000, plc_open_state=0)
            for name, ip in (("布局 PLC A", "127.0.0.1"), ("布局 PLC B", "127.0.0.2"))]
    for plc in plcs:
        PlcFieldOffsetTable.create(plc_id=plc.id)
    configs = [TestConfigTable.create(config_name=name, plc=plc, selected_channels="[]",
                                     fault_types_json=encode_fault_types_json(FAULTS),
                                     manual_judgment_buttons_visible=True)
               for name, plc in zip(("布局-定子", "布局-转子"), plcs)]
    ids = tuple(row.config_id for row in configs)
    from app.service.factory_selection_settings import FactorySelectionSettings
    settings = FactorySelectionSettings()
    error = settings.save_selected_config_ids(ids)
    if error:
        raise RuntimeError(f"cannot save isolated selection: {error}")
    from app.service.run_persistence.prepare_database import prepare_run_persistence_database
    run_db = prepare_run_persistence_database(scratch / "run_v2.db")
    from ui.modules.video import VideoModule
    VideoModule.start_camera = lambda _self: None
    from app.services_container import ServiceContainer
    class DisabledProduction:
        def prepare(self):
            raise RuntimeError("layout reference disables production capture")
    services = ServiceContainer(run_persistence_path=run_db, production_composition_builder=DisabledProduction())
    if services.startup_failure:
        raise RuntimeError(services.startup_failure)
    if services.factory_mode.state.selected_config_ids != ids:
        raise RuntimeError(f"selection mismatch: {services.factory_mode.state.selected_config_ids!r}")
    from app.main_window import MainWindow
    window = MainWindow(services)
    window.current_user_name, window.current_user_role = "layout_fixture", "管理员"
    window.set_role()
    window.resize(width, height)
    window.show()
    app.processEvents()

    def capture(name):
        app.processEvents()
        image = window.grab()
        if image.isNull() or not image.save(str(output / name), "PNG"):
            raise RuntimeError(f"cannot save {name}")

    disconnected = window.selected_plc_state_label.text()
    capture("01-test-disconnected.png")
    for plc in plcs:
        services.plc_state[plc.id] = "已连接"
    window._refresh_plc_state_labels()
    connected = window.selected_plc_state_label.text()

    from app.service.factory_review_payloads import FactoryReviewPayload
    from app.service.result_history import (FrozenConfigSummary, ResultHistoryCardSnapshot,
        ResultPhase, ResultConclusion, ReviewDisplayPayload, RunTerminated)
    # Freeze the actual stored configuration, including develop's default
    # dashboard layout. The chart data is synthetic and no channel is bound.
    chart_config = services.config_service.load_config_for_result_dashboard(ids[0])
    start = datetime(2026, 7, 26, 1, 0)
    card = ResultHistoryCardSnapshot(run_id="synthetic-layout-run", config=FrozenConfigSummary(
        config_id=ids[0], name=configs[0].config_name, fault_types=FAULTS,
        manual_judgment_buttons_visible=True), sn="模拟 SN", trigger_source="manual",
        started_at=start, terminated_at=start + timedelta(seconds=5), phase=ResultPhase.TERMINAL,
        conclusion=ResultConclusion.OK, reason=None, is_active_run=False,
        manual_judgment_allowed=True, manual_reanalysis_allowed=True, revision=0)
    review = ReviewDisplayPayload(FactoryReviewPayload(displayed_config_id=ids[0],
        run_id=card.run_id, trigger_source="manual", chart_payload={0: {"fft": {
            "frequencies_hz": [100.0, 200.0], "levels_db": [1.0, 2.0]}}}), chart_config)
    window.result_dashboard.apply_history_event(RunTerminated(card, review_payload=review))
    # The real result card animates its manual controls over 140 ms. A plain
    # processEvents() can report visible widgets while their parent clips them.
    QTest.qWait(400)
    app.processEvents()
    buttons = window.control.manual_fault_buttons
    if tuple(button.text() for button in buttons) != FAULTS:
        raise RuntimeError("fault button names differ from configured types")
    if not all(button.isVisibleTo(window) for button in buttons):
        raise RuntimeError("synthetic result did not expose all fault buttons")
    if not all(button.visibleRegion().boundingRect().height() >= button.height() - 2
               for button in buttons):
        raise RuntimeError("fault buttons are clipped by the result card")
    panels = window.result_dashboard.cards_by_panel_id()
    expected_panels = {panel["id"] for panel in chart_config["result_dashboard_layout"]["panels"]}
    if set(panels) != expected_panels:
        raise RuntimeError("displayed chart panels differ from the saved configuration")
    capture("02-test-ten-faults-simulated.png")

    def rect(widget: QWidget | None):
        if widget is None:
            return None
        position = widget.mapTo(window, QPoint(0, 0))
        return {"x": position.x(), "y": position.y(), "width": widget.width(),
                "height": widget.height(), "visible": widget.isVisibleTo(window)}
    geometry = {"window": {"width": window.width(), "height": window.height(),
                            "device_pixel_ratio": window.devicePixelRatioF()},
                "workorder": rect(window.workorder), "control": rect(window.control),
                "statistics": rect(window.today_statistics_card), "video": rect(window.video_card),
                "dashboard": rect(window.result_dashboard),
                "history": rect(window.result_dashboard._history_module),
                "charts": {name: rect(panel) for name, panel in panels.items()},
                "pass_button": rect(window.control.btn_pass),
                "plc_status": rect(window.selected_plc_state_label),
                "manual_buttons": {b.text(): rect(b) for b in buttons},
                "tabs": {name: rect(button) for name, button in window.top_button_dict.items()}}
    window.tab.setCurrentIndex(2)
    app.processEvents()
    config_view = window.config_module
    config_view._select_config_by_id(ids[0])
    app.processEvents()
    if (config_view.combo_plc.currentData() != plcs[0].id or
            tuple(config_view.fault_types_editor.text().split(", ")) != FAULTS):
        raise RuntimeError("first configuration did not show its PLC and ten types")
    geometry["configuration"] = {"module": rect(config_view), "list": rect(config_view.config_list),
                                 "fault_types": rect(config_view.fault_types_editor),
                                 "plc": rect(config_view.combo_plc)}
    capture("03-config-a.png")
    config_view._select_config_by_id(ids[1])
    app.processEvents()
    if (config_view.combo_plc.currentData() != plcs[1].id or
            tuple(config_view.fault_types_editor.text().split(", ")) != FAULTS):
        raise RuntimeError("second configuration did not show its PLC and ten types")
    capture("04-config-b.png")
    from ui.popups.factory_config_selection_dialog import FactoryConfigSelectionDialog
    selection = FactoryConfigSelectionDialog(services, window)
    selection.show()
    app.processEvents()
    if selection.config_selector.enabled_config_ids() != ids:
        raise RuntimeError("configuration dialog did not select both configurations")
    image = selection.grab()
    if image.isNull() or not image.save(str(output / "05-selected-configs.png"), "PNG"):
        raise RuntimeError("cannot save configuration selector")
    selection.close()
    from ui.modules.config import _MalfunctionTypeManageDialog
    faults = _MalfunctionTypeManageDialog(window)
    faults.show()
    app.processEvents()
    catalog_names = [faults.table.item(row, 2).text() for row in range(faults.table.rowCount())]
    if catalog_names != ["不良", *FAULTS]:
        raise RuntimeError(f"fault catalog mismatch: {catalog_names!r}")
    image = faults.grab()
    if image.isNull() or not image.save(str(output / "06-fault-catalog.png"), "PNG"):
        raise RuntimeError("cannot save fault catalog")
    faults.table.scrollToBottom()
    QTest.qWait(150)
    image = faults.grab()
    if image.isNull() or not image.save(str(output / "07-fault-catalog-lower.png"), "PNG"):
        raise RuntimeError("cannot save lower fault catalog")
    faults.close()

    destination = sqlite3.connect(str(output / "fixture.db"))
    try:
        db.connection().backup(destination)
    finally:
        destination.close()
    reference_settings = settings._open_settings()
    reference_settings.sync()
    settings_path = Path(reference_settings.fileName()).resolve()
    if scratch not in settings_path.parents or not settings_path.is_file():
        raise RuntimeError(f"QSettings file was not isolated: {settings_path} (scratch {scratch}, exists {settings_path.is_file()})")
    shutil.copyfile(settings_path, output / "selection.ini")
    (output / "geometry.json").write_text(json.dumps(geometry, ensure_ascii=False, indent=2), encoding="utf-8")
    report = {"revision": REVISION, "viewport_requested": [width, height],
              "viewport_actual": [window.width(), window.height()],
              "configurations": [{"id": c.config_id, "name": c.config_name,
                                    "plc_id": p.id, "plc_name": p.plc_name}
                                   for c, p in zip(configs, plcs)],
              "selected_config_ids": ids, "faults": FAULTS,
              "builtin_fault": "不良", "plc_disconnected_html": disconnected,
              "plc_simulated_connected_html": connected,
              "result": "synthetic terminal history event; no recording or judgment was performed",
              "hardware": "camera/audio/PLC disabled; connected PLC status simulated",
              "production": "production graph disabled; display reference only",
              "charts": "original default layout; synthetic result with no configured audio input",
              "qsettings": "isolated INI", "fonts": fonts}
    (output / "fixture.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    (output / "SHA256SUMS.txt").write_text("".join(
        f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n" for p in sorted(output.iterdir()) if p.is_file()), encoding="utf-8")
    window.hide()
    app.quit()


if __name__ == "__main__":
    main()
