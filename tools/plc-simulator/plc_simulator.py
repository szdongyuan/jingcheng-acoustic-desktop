"""Standalone PySide6 GUI for the S7 PLC Simulator."""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path
from typing import Any

from PySide6.QtCore import Qt, QTimer
from PySide6.QtGui import QFont
from PySide6.QtWidgets import (
    QApplication,
    QCheckBox,
    QComboBox,
    QDoubleSpinBox,
    QFrame,
    QGridLayout,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QMainWindow,
    QMessageBox,
    QPushButton,
    QScrollArea,
    QSpinBox,
    QTextEdit,
    QVBoxLayout,
    QWidget,
)

from s7_sim_core import OFF_ROTATION_SPEED, PROCESS_PARAM_FIELDS, PlcSimulatorManager

APP_STYLESHEET = """
QMainWindow, QWidget#rootScrollContent {
  background: #e8edf3;
  color: #0f172a;
  font-family: "Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", sans-serif;
  font-size: 12px;
}
QFrame#headerBar {
  background: #142132;
  border-bottom: 2px solid #2563eb;
}
QLabel#headerBrandMark {
  background: #1d5fd6;
  color: #ffffff;
  font-weight: 700;
  font-size: 13px;
  border-radius: 4px;
  padding: 4px 8px;
}
QLabel#headerTitle {
  color: #f8fafc;
  font-size: 15px;
  font-weight: 700;
}
QLabel#headerPill {
  background: #1e293b;
  border: 1px solid #334155;
  border-radius: 4px;
  padding: 3px 9px;
  color: #e2e8f0;
  font-size: 12px;
}
QFrame.card {
  background: #ffffff;
  border: 1px solid #c5d1df;
  border-radius: 6px;
}
QFrame#readbackBox {
  background: #f4f7fb;
  border: 1px solid #dce4ee;
  border-radius: 4px;
}
QLabel.cardTitle {
  font-size: 14px;
  font-weight: 700;
  color: #0f172a;
}
QLabel.fieldLabel {
  color: #475569;
  font-size: 11px;
  font-weight: 700;
}
QLabel.metricValue {
  color: #0f172a;
  font-size: 12px;
  font-weight: 700;
}
QLabel.pillIdle {
  background: #f4f7fb;
  border: 1px solid #c5d1df;
  color: #475569;
  border-radius: 10px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 600;
}
QLabel.pillRunning {
  background: #eaf7ef;
  border: 1px solid #86efac;
  color: #15803d;
  border-radius: 10px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 600;
}
QLabel.pillError {
  background: #fef2f2;
  border: 1px solid #fca5a5;
  color: #dc2626;
  border-radius: 10px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 600;
}
QLabel.bitOff {
  background: #ffffff;
  border: 1px solid #c5d1df;
  color: #475569;
  border-radius: 4px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 700;
}
QLabel.bitBlue {
  background: #e8f0fe;
  border: 1px solid #93c5fd;
  color: #1d5fd6;
  border-radius: 4px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 700;
}
QLabel.bitGreen {
  background: #eaf7ef;
  border: 1px solid #86efac;
  color: #15803d;
  border-radius: 4px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 700;
}
QLabel.bitRed {
  background: #fef2f2;
  border: 1px solid #fca5a5;
  color: #dc2626;
  border-radius: 4px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 700;
}
QLineEdit, QSpinBox, QDoubleSpinBox, QComboBox {
  background: #ffffff;
  border: 1px solid #c5d1df;
  border-radius: 4px;
  padding: 4px 8px;
  min-height: 22px;
  color: #0f172a;
}
QLineEdit:focus, QSpinBox:focus, QDoubleSpinBox:focus, QComboBox:focus {
  border-color: #1d5fd6;
}
QLineEdit:disabled, QSpinBox:disabled, QDoubleSpinBox:disabled, QComboBox:disabled {
  background: #f1f5f9;
  color: #64748b;
}
QPushButton {
  background: #ffffff;
  border: 1px solid #c5d1df;
  border-radius: 4px;
  padding: 5px 12px;
  font-weight: 600;
  color: #0f172a;
}
QPushButton:hover:enabled {
  background: #e7eef7;
}
QPushButton:disabled {
  color: #94a3b8;
  background: #f8fafc;
}
QPushButton#primaryBtn {
  background: #1d5fd6;
  border-color: #1d5fd6;
  color: #ffffff;
}
QPushButton#primaryBtn:hover:enabled {
  background: #164eb5;
}
QPushButton#dangerBtn {
  background: #fef2f2;
  border-color: #fca5a5;
  color: #dc2626;
}
QPushButton#headerPrimaryBtn {
  background: #1d5fd6;
  border: 1px solid #60a5fa;
  color: #ffffff;
}
QPushButton#headerSecondaryBtn {
  background: #1e293b;
  border: 1px solid #475569;
  color: #f8fafc;
}
QTextEdit#logArea {
  background: #f8fafc;
  border: 1px solid #dce4ee;
  border-radius: 4px;
  color: #0f172a;
  font-family: Consolas, "Courier New", monospace;
  font-size: 11px;
}
"""

NODE_LABELS = {
    "stationA": "工位 A",
    "stationB": "工位 B",
    "processPlc": "工艺 PLC",
}


class StationCardWidget(QFrame):
    """Control & live readback card for one simulated S7 PLC station."""

    def __init__(
        self,
        station_id: str,
        title: str,
        default_port: int,
        default_sn: str,
        default_model: str,
        default_torque: float,
        manager: PlcSimulatorManager,
        on_error,
        on_refresh,
    ) -> None:
        super().__init__()
        self.station_id = station_id
        self.manager = manager
        self.on_error = on_error
        self.on_refresh = on_refresh
        self.setProperty("class", "card")

        root = QVBoxLayout(self)
        root.setContentsMargins(12, 12, 12, 12)
        root.setSpacing(9)

        # Header row
        head = QHBoxLayout()
        title_lbl = QLabel(title)
        title_lbl.setProperty("class", "cardTitle")
        self.status_pill = QLabel("未启动")
        self.status_pill.setProperty("class", "pillIdle")
        self.counter_pill = QLabel("连接 0 · 读 0 / 写 0")
        self.counter_pill.setProperty("class", "pillIdle")
        head.addWidget(title_lbl)
        head.addWidget(self.status_pill)
        head.addStretch(1)
        head.addWidget(self.counter_pill)
        root.addLayout(head)

        # Network row
        net = QGridLayout()
        net.setHorizontalSpacing(8)
        net.setVerticalSpacing(3)
        net.addWidget(self._field_lbl("TCP 端口 (127.0.0.1)"), 0, 0)
        net.addWidget(self._field_lbl("DB 块号"), 0, 1)
        self.port_spin = QSpinBox()
        self.port_spin.setRange(0, 65535)
        self.port_spin.setValue(default_port)
        self.db_spin = QSpinBox()
        self.db_spin.setRange(1, 65535)
        self.db_spin.setValue(1002)
        self.toggle_btn = QPushButton("启动服务")
        self.toggle_btn.setObjectName("primaryBtn")
        self.toggle_btn.clicked.connect(self._toggle_server)
        net.addWidget(self.port_spin, 1, 0)
        net.addWidget(self.db_spin, 1, 1)
        net.addWidget(self.toggle_btn, 1, 2)
        net.setColumnStretch(0, 2)
        net.setColumnStretch(1, 1)
        root.addLayout(net)

        # Workorder grid
        form = QGridLayout()
        form.setHorizontalSpacing(8)
        form.setVerticalSpacing(4)
        self.sn_edit = QLineEdit(default_sn)
        self.model_edit = QLineEdit(default_model)
        self.speed_spin = QDoubleSpinBox()
        self.speed_spin.setRange(-32768, 32767)
        self.speed_spin.setDecimals(2)
        self.speed_spin.setValue(1500.0)
        self.current_spin = QDoubleSpinBox()
        self.current_spin.setRange(-9999.0, 9999.0)
        self.current_spin.setDecimals(2)
        self.current_spin.setValue(1.50)
        self.torque_spin = QDoubleSpinBox()
        self.torque_spin.setRange(-9999.0, 9999.0)
        self.torque_spin.setDecimals(2)
        self.torque_spin.setValue(default_torque)

        form.addWidget(self._field_lbl("条码 SN (62.0)"), 0, 0)
        form.addWidget(self._field_lbl("产品型号 (80.0)"), 0, 1)
        form.addWidget(self._field_lbl("电流 REAL/A (2.0)"), 0, 2)
        form.addWidget(self.sn_edit, 1, 0)
        form.addWidget(self.model_edit, 1, 1)
        form.addWidget(self.current_spin, 1, 2)
        form.addWidget(self._field_lbl(f"转速 REAL ({OFF_ROTATION_SPEED}.0)"), 2, 0)
        form.addWidget(self._field_lbl("扭矩 (预留 B120)"), 2, 1)
        form.addWidget(self.speed_spin, 3, 0)
        form.addWidget(self.torque_spin, 3, 1)
        root.addLayout(form)

        # Action row
        actions = QHBoxLayout()
        self.write_btn = QPushButton("写入工单")
        self.write_btn.clicked.connect(self._write_workorder)
        self.trigger_btn = QPushButton("单次触发 (Start=1)")
        self.trigger_btn.setObjectName("primaryBtn")
        self.trigger_btn.clicked.connect(self._trigger_once)
        self.reset_btn = QPushButton("复位信号")
        self.reset_btn.clicked.connect(self._reset_station)
        actions.addWidget(self.write_btn)
        actions.addWidget(self.trigger_btn)
        actions.addWidget(self.reset_btn)
        actions.addStretch(1)
        root.addLayout(actions)

        # Live readback panel
        rb_box = QFrame()
        rb_box.setObjectName("readbackBox")
        rb_layout = QVBoxLayout(rb_box)
        rb_layout.setContentsMargins(10, 8, 10, 8)
        rb_layout.setSpacing(8)

        bit_row = QHBoxLayout()
        bit_row.setSpacing(6)
        self.bit_start = QLabel("Start(0.0): 0")
        self.bit_testing = QLabel("测试中(8.0): 0")
        self.bit_finish = QLabel("已完成(8.1): 0")
        self.bit_result = QLabel("判定(12.0): 待测 (0)")
        for w in (self.bit_start, self.bit_testing, self.bit_finish, self.bit_result):
            w.setProperty("class", "bitOff")
            bit_row.addWidget(w)
        bit_row.addStretch(1)
        rb_layout.addLayout(bit_row)

        metrics = QGridLayout()
        metrics.setHorizontalSpacing(10)
        metrics.setVerticalSpacing(2)
        headers = [
            ("当前工单 SN (62.0)", "sn"),
            ("当前型号 (80.0)", "model"),
            ("电流 (2.0 A)", "current"),
            ("故障码 (10.0)", "err"),
            ("评分 (14.0)", "score"),
            ("声压级 (18.0)", "spl"),
            ("响度 (22.0)", "loudness"),
            ("AI分 / 振动 (30/26)", "ai_vib"),
        ]
        self.metric_labels: dict[str, QLabel] = {}
        for idx, (label_text, key) in enumerate(headers):
            row_base = (idx // 4) * 2
            col = idx % 4
            metrics.addWidget(self._field_lbl(label_text), row_base, col)
            val_lbl = QLabel("-")
            val_lbl.setProperty("class", "metricValue")
            self.metric_labels[key] = val_lbl
            metrics.addWidget(val_lbl, row_base + 1, col)
        rb_layout.addLayout(metrics)
        root.addWidget(rb_box)

    @staticmethod
    def _field_lbl(text: str) -> QLabel:
        lbl = QLabel(text)
        lbl.setProperty("class", "fieldLabel")
        return lbl

    @staticmethod
    def _set_class(widget: QWidget, class_name: str) -> None:
        if widget.property("class") != class_name:
            widget.setProperty("class", class_name)
            widget.style().unpolish(widget)
            widget.style().polish(widget)

    def _toggle_server(self) -> None:
        try:
            snap = self.manager.get_state()["servers"][self.station_id]
            if snap["running"]:
                self.manager.stop_server(self.station_id)
            else:
                self.manager.start_server(
                    self.station_id,
                    port=self.port_spin.value(),
                    db_number=self.db_spin.value(),
                )
            self.on_refresh()
        except Exception as exc:
            self.on_error(str(exc))

    def _write_workorder(self) -> None:
        try:
            self.manager.update_workorder(
                self.station_id,
                sn=self.sn_edit.text(),
                model=self.model_edit.text(),
                rotation_speed=self.speed_spin.value(),
                torque=self.torque_spin.value(),
                current=self.current_spin.value(),
            )
            self.on_refresh()
        except Exception as exc:
            self.on_error(str(exc))

    def _trigger_once(self) -> None:
        try:
            self.manager.trigger_once(
                self.station_id,
                sn=self.sn_edit.text(),
                model=self.model_edit.text(),
                rotation_speed=self.speed_spin.value(),
                torque=self.torque_spin.value(),
                current=self.current_spin.value(),
            )
            self.on_refresh()
        except Exception as exc:
            self.on_error(str(exc))

    def _reset_station(self) -> None:
        try:
            self.manager.reset_station(self.station_id)
            self.on_refresh()
        except Exception as exc:
            self.on_error(str(exc))

    def sync_state(self, snap: dict[str, Any], loop_active: bool) -> None:
        running = bool(snap["running"])
        bound = snap["bound_port"] or snap["port"]
        if running:
            self.status_pill.setText(f"运行中 127.0.0.1:{bound} (DB{snap['db_number']})")
            self._set_class(self.status_pill, "pillRunning")
            self.toggle_btn.setText("停止服务")
            self.toggle_btn.setObjectName("dangerBtn")
            self.port_spin.setValue(int(bound))
        else:
            self.status_pill.setText("启动失败" if snap["last_error"] else "未启动")
            self._set_class(self.status_pill, "pillError" if snap["last_error"] else "pillIdle")
            self.toggle_btn.setText("启动服务")
            self.toggle_btn.setObjectName("primaryBtn")
        self.toggle_btn.style().unpolish(self.toggle_btn)
        self.toggle_btn.style().polish(self.toggle_btn)

        self.counter_pill.setText(f"连接 {snap['connections']} · 读 {snap['read_count']} / 写 {snap['write_count']}")
        self.port_spin.setEnabled(not running)
        self.db_spin.setEnabled(not running)
        for w in (self.sn_edit, self.model_edit, self.current_spin, self.speed_spin, self.torque_spin, self.write_btn, self.reset_btn):
            w.setEnabled(not loop_active)
        self.trigger_btn.setEnabled(running and not loop_active)

        rb = snap["readback"]
        self.bit_start.setText(f"Start(0.0): {1 if rb['start'] else 0}")
        self._set_class(self.bit_start, "bitBlue" if rb["start"] else "bitOff")
        self.bit_testing.setText(f"测试中(8.0): {1 if rb['res_testing'] else 0}")
        self._set_class(self.bit_testing, "bitBlue" if rb["res_testing"] else "bitOff")
        self.bit_finish.setText(f"已完成(8.1): {1 if rb['res_finish'] else 0}")
        self._set_class(self.bit_finish, "bitGreen" if rb["res_finish"] else "bitOff")

        has_verdict = rb["res_finish"] or rb["res_error_code"] != 0 or rb["res_result"]
        if rb["res_result"]:
            self.bit_result.setText("判定(12.0): OK (1)")
            self._set_class(self.bit_result, "bitGreen")
        elif has_verdict:
            self.bit_result.setText("判定(12.0): NG (0)")
            self._set_class(self.bit_result, "bitRed")
        else:
            self.bit_result.setText("判定(12.0): 待测 (0)")
            self._set_class(self.bit_result, "bitOff")

        self.metric_labels["sn"].setText(rb["sn"] or "-")
        self.metric_labels["model"].setText(rb["model"] or "-")
        self.metric_labels["current"].setText(f"{rb['current']:.2f}")
        self.metric_labels["err"].setText(str(rb["res_error_code"]))
        self.metric_labels["score"].setText(f"{rb['res_score']:.2f}")
        self.metric_labels["spl"].setText(f"{rb['res_spl']:.1f}")
        self.metric_labels["loudness"].setText(f"{rb['res_loudness']:.2f}")
        self.metric_labels["ai_vib"].setText(f"{rb['res_ai_score']:.2f} / {rb['res_vibrate']:.2f}")


class PlcSimulatorWindow(QMainWindow):
    """Main window hosting Station A, Station B, Random Trigger, DB2 Process PLC, and Traffic Log."""

    def __init__(self, manager: PlcSimulatorManager) -> None:
        super().__init__()
        self.manager = manager
        self._last_log_seq = -1
        self.setWindowTitle("PLC 仿真模拟器 (独立测试程序)")
        self.resize(1240, 820)
        self.setMinimumSize(1020, 640)

        outer = QWidget()
        self.setCentralWidget(outer)
        outer_layout = QVBoxLayout(outer)
        outer_layout.setContentsMargins(0, 0, 0, 0)
        outer_layout.setSpacing(0)

        # Header Bar
        header = QFrame()
        header.setObjectName("headerBar")
        header_layout = QHBoxLayout(header)
        header_layout.setContentsMargins(16, 8, 16, 8)
        header_layout.setSpacing(10)

        brand = QLabel("S7")
        brand.setObjectName("headerBrandMark")
        title = QLabel("PLC 仿真模拟器")
        title.setObjectName("headerTitle")
        self.summary_pill = QLabel("运行节点: 0 / 3 · TCP 连接: 0")
        self.summary_pill.setObjectName("headerPill")
        self.loop_header_pill = QLabel("")
        self.loop_header_pill.setObjectName("headerPill")
        self.loop_header_pill.setVisible(False)

        start_all_btn = QPushButton("全部启动")
        start_all_btn.setObjectName("headerPrimaryBtn")
        start_all_btn.clicked.connect(self._start_all)
        stop_all_btn = QPushButton("全部停止")
        stop_all_btn.setObjectName("headerSecondaryBtn")
        stop_all_btn.clicked.connect(self._stop_all)

        header_layout.addWidget(brand)
        header_layout.addWidget(title)
        header_layout.addWidget(self.summary_pill)
        header_layout.addWidget(self.loop_header_pill)
        header_layout.addStretch(1)
        header_layout.addWidget(start_all_btn)
        header_layout.addWidget(stop_all_btn)
        outer_layout.addWidget(header)

        # Scroll Area
        scroll = QScrollArea()
        scroll.setWidgetResizable(True)
        scroll.setFrameShape(QFrame.Shape.NoFrame)
        scroll_content = QWidget()
        scroll_content.setObjectName("rootScrollContent")
        main_layout = QVBoxLayout(scroll_content)
        main_layout.setContentsMargins(14, 12, 14, 14)
        main_layout.setSpacing(12)
        scroll.setWidget(scroll_content)
        outer_layout.addWidget(scroll, 1)

        # Stations Row
        stations_row = QHBoxLayout()
        stations_row.setSpacing(12)
        self.station_a = StationCardWidget(
            "stationA", "右侧 / 工位 A (Station A · DB 1002)", 11021, "SN-A-0001", "JC-M100", 12.5,
            self.manager, self._show_error, self._refresh_state,
        )
        self.station_b = StationCardWidget(
            "stationB", "左侧 / 工位 B (Station B · DB 1002)", 11022, "SN-B-0001", "JC-M200", 16.8,
            self.manager, self._show_error, self._refresh_state,
        )
        stations_row.addWidget(self.station_a, 1)
        stations_row.addWidget(self.station_b, 1)
        main_layout.addLayout(stations_row)

        # Random Alternating Trigger Card
        main_layout.addWidget(self._build_random_loop_card())

        # Process PLC DB2 Card
        main_layout.addWidget(self._build_process_plc_card())

        # Traffic Log Card
        main_layout.addWidget(self._build_log_card())

        self.timer = QTimer(self)
        self.timer.setInterval(100)
        self.timer.timeout.connect(self._refresh_state)
        self.timer.start()
        self._refresh_state()

    def _build_random_loop_card(self) -> QFrame:
        card = QFrame()
        card.setProperty("class", "card")
        layout = QVBoxLayout(card)
        layout.setContentsMargins(12, 12, 12, 12)
        layout.setSpacing(8)

        head = QHBoxLayout()
        title = QLabel("随机交替触发控制 (黑盒联调)")
        title.setProperty("class", "cardTitle")
        self.loop_status_pill = QLabel("待命")
        self.loop_status_pill.setProperty("class", "pillIdle")
        self.loop_counts_pill = QLabel("已触发 0 · Finish完成 0")
        self.loop_counts_pill.setProperty("class", "pillIdle")
        head.addWidget(title)
        head.addWidget(self.loop_status_pill)
        head.addStretch(1)
        head.addWidget(self.loop_counts_pill)
        layout.addLayout(head)

        checks = QHBoxLayout()
        checks.setSpacing(14)
        checks.addWidget(QLabel("参与工位："))
        self.chk_a = QCheckBox("工位 A")
        self.chk_a.setChecked(True)
        self.chk_b = QCheckBox("工位 B")
        self.chk_b.setChecked(True)
        checks.addWidget(self.chk_a)
        checks.addWidget(self.chk_b)
        checks.addStretch(1)
        layout.addLayout(checks)

        grid = QGridLayout()
        grid.setHorizontalSpacing(8)
        grid.setVerticalSpacing(4)

        self.mode_combo = QComboBox()
        self.mode_combo.addItem("Finish 结束后立即下一笔", "finish_edge")
        self.mode_combo.addItem("固定间隔触发 (支持重叠)", "interval")
        self.mode_combo.currentIndexChanged.connect(self._on_mode_changed)

        self.timing_label = QLabel("结束后等待 (ms)")
        self.timing_label.setProperty("class", "fieldLabel")
        self.timing_spin = QSpinBox()
        self.timing_spin.setRange(0, 60000)
        self.timing_spin.setValue(0)

        self.cycles_spin = QSpinBox()
        self.cycles_spin.setRange(0, 10000)
        self.cycles_spin.setValue(10)

        self.sn_prefix_edit = QLineEdit("SIM-SN-")

        self.torque_min_spin = QDoubleSpinBox()
        self.torque_min_spin.setRange(-9999.0, 9999.0)
        self.torque_min_spin.setDecimals(2)
        self.torque_min_spin.setValue(8.5)

        self.torque_max_spin = QDoubleSpinBox()
        self.torque_max_spin.setRange(-9999.0, 9999.0)
        self.torque_max_spin.setDecimals(2)
        self.torque_max_spin.setValue(24.5)

        self.loop_speed_spin = QDoubleSpinBox()
        self.loop_speed_spin.setRange(0, 32767)
        self.loop_speed_spin.setDecimals(2)
        self.loop_speed_spin.setValue(1500.0)

        self.models_edit = QLineEdit("JC-M100, JC-M200, JC-M300, JC-M400")

        specs = [
            ("触发模式", self.mode_combo, 0, 0),
            (None, self.timing_spin, 0, 1),
            ("总轮数 (0=持续)", self.cycles_spin, 0, 2),
            ("SN 前缀", self.sn_prefix_edit, 0, 3),
            ("扭矩下限 (N·m)", self.torque_min_spin, 2, 0),
            ("扭矩上限 (N·m)", self.torque_max_spin, 2, 1),
            ("转速 (rpm)", self.loop_speed_spin, 2, 2),
            ("随机型号列表 (逗号分隔)", self.models_edit, 2, 3),
        ]
        for lbl_text, widget, r, c in specs:
            if lbl_text is None:
                grid.addWidget(self.timing_label, r, c)
            else:
                lbl = QLabel(lbl_text)
                lbl.setProperty("class", "fieldLabel")
                grid.addWidget(lbl, r, c)
            grid.addWidget(widget, r + 1, c)
        layout.addLayout(grid)

        btn_row = QHBoxLayout()
        self.loop_toggle_btn = QPushButton("开始随机交替触发")
        self.loop_toggle_btn.setObjectName("primaryBtn")
        self.loop_toggle_btn.clicked.connect(self._toggle_random_loop)
        btn_row.addWidget(self.loop_toggle_btn)
        btn_row.addStretch(1)
        layout.addLayout(btn_row)
        return card

    def _build_process_plc_card(self) -> QFrame:
        card = QFrame()
        card.setProperty("class", "card")
        layout = QVBoxLayout(card)
        layout.setContentsMargins(12, 12, 12, 12)
        layout.setSpacing(8)

        head = QHBoxLayout()
        title = QLabel("工艺 PLC (Process PLC · DB 1001)")
        title.setProperty("class", "cardTitle")
        self.proc_status_pill = QLabel("未启动")
        self.proc_status_pill.setProperty("class", "pillIdle")
        self.proc_expand_btn = QPushButton("展开 DB1001 参数 (13项)")
        self.proc_expand_btn.clicked.connect(self._toggle_process_panel)
        self.proc_toggle_btn = QPushButton("启动工艺 PLC")
        self.proc_toggle_btn.setObjectName("primaryBtn")
        self.proc_toggle_btn.clicked.connect(self._toggle_process_server)

        head.addWidget(title)
        head.addWidget(self.proc_status_pill)
        head.addStretch(1)
        head.addWidget(self.proc_expand_btn)
        head.addWidget(self.proc_toggle_btn)
        layout.addLayout(head)

        net = QGridLayout()
        net.setHorizontalSpacing(8)
        net.setVerticalSpacing(3)
        lbl_p = QLabel("工艺 PLC TCP 端口 (127.0.0.1)")
        lbl_p.setProperty("class", "fieldLabel")
        lbl_d = QLabel("DB 块号")
        lbl_d.setProperty("class", "fieldLabel")
        self.proc_port_spin = QSpinBox()
        self.proc_port_spin.setRange(0, 65535)
        self.proc_port_spin.setValue(11023)
        self.proc_db_spin = QSpinBox()
        self.proc_db_spin.setRange(1, 65535)
        self.proc_db_spin.setValue(1001)
        apply_btn = QPushButton("应用 DB1001 参数")
        apply_btn.clicked.connect(self._apply_process_values)
        net.addWidget(lbl_p, 0, 0)
        net.addWidget(lbl_d, 0, 1)
        net.addWidget(self.proc_port_spin, 1, 0)
        net.addWidget(self.proc_db_spin, 1, 1)
        net.addWidget(apply_btn, 1, 2)
        net.setColumnStretch(0, 2)
        net.setColumnStretch(1, 1)
        layout.addLayout(net)

        self.proc_params_widget = QWidget()
        self.proc_params_widget.setVisible(False)
        pgrid = QGridLayout(self.proc_params_widget)
        pgrid.setContentsMargins(0, 4, 0, 0)
        pgrid.setHorizontalSpacing(8)
        pgrid.setVerticalSpacing(4)
        self.proc_spins: dict[str, QDoubleSpinBox] = {}
        for idx, (key, label_text, _offset, default_val) in enumerate(PROCESS_PARAM_FIELDS):
            r = (idx // 5) * 2
            c = idx % 5
            lbl = QLabel(label_text)
            lbl.setProperty("class", "fieldLabel")
            spin = QDoubleSpinBox()
            spin.setRange(-99999.0, 99999.0)
            spin.setDecimals(2)
            spin.setValue(default_val)
            self.proc_spins[key] = spin
            pgrid.addWidget(lbl, r, c)
            pgrid.addWidget(spin, r + 1, c)
        layout.addWidget(self.proc_params_widget)
        return card

    def _build_log_card(self) -> QFrame:
        card = QFrame()
        card.setProperty("class", "card")
        layout = QVBoxLayout(card)
        layout.setContentsMargins(12, 12, 12, 12)
        layout.setSpacing(8)

        head = QHBoxLayout()
        self.log_title = QLabel("通信与触发日志 (0 / 100 条)")
        self.log_title.setProperty("class", "cardTitle")
        clear_btn = QPushButton("清空日志")
        clear_btn.clicked.connect(self._clear_logs)
        head.addWidget(self.log_title)
        head.addStretch(1)
        head.addWidget(clear_btn)
        layout.addLayout(head)

        self.log_area = QTextEdit()
        self.log_area.setObjectName("logArea")
        self.log_area.setReadOnly(True)
        self.log_area.setMinimumHeight(140)
        self.log_area.setMaximumHeight(180)
        self.log_area.setPlaceholderText("暂无日志，点击“全部启动”或单工位“启动服务”开始监听。")
        layout.addWidget(self.log_area)
        return card

    def _show_error(self, message: str) -> None:
        QMessageBox.warning(self, "PLC 模拟器提示", message)

    def _start_all(self) -> None:
        try:
            self.manager.start_all()
            self._refresh_state()
        except Exception as exc:
            self._show_error(str(exc))

    def _stop_all(self) -> None:
        try:
            self.manager.stop_all()
            self._refresh_state()
        except Exception as exc:
            self._show_error(str(exc))

    def _on_mode_changed(self) -> None:
        mode = self.mode_combo.currentData()
        if mode == "finish_edge":
            self.timing_label.setText("结束后等待 (ms)")
            self.timing_spin.setRange(0, 60000)
            if self.timing_spin.value() == 1200:
                self.timing_spin.setValue(0)
        else:
            self.timing_label.setText("触发间隔 (ms)")
            self.timing_spin.setRange(100, 60000)
            if self.timing_spin.value() == 0:
                self.timing_spin.setValue(1200)

    def _toggle_random_loop(self) -> None:
        try:
            state = self.manager.get_state()
            if state["random_loop"]["active"]:
                self.manager.stop_random_loop()
            else:
                stations = []
                if self.chk_a.isChecked():
                    stations.append("stationA")
                if self.chk_b.isChecked():
                    stations.append("stationB")
                models = [
                    part.strip()
                    for part in self.models_edit.text().replace("，", ",").split(",")
                    if part.strip()
                ]
                mode = str(self.mode_combo.currentData())
                self.manager.start_random_loop(
                    stations=stations,
                    mode=mode,
                    total_cycles=self.cycles_spin.value(),
                    delay_ms=self.timing_spin.value() if mode == "finish_edge" else 0,
                    interval_ms=self.timing_spin.value() if mode == "interval" else 1200,
                    sn_prefix=self.sn_prefix_edit.text(),
                    models=models,
                    torque_min=self.torque_min_spin.value(),
                    torque_max=self.torque_max_spin.value(),
                    rotation_speed=self.loop_speed_spin.value(),
                )
            self._refresh_state()
        except Exception as exc:
            self._show_error(str(exc))

    def _toggle_process_panel(self) -> None:
        opened = not self.proc_params_widget.isVisible()
        self.proc_params_widget.setVisible(opened)
        self.proc_expand_btn.setText("收起参数表" if opened else "展开 DB1001 参数 (13项)")

    def _toggle_process_server(self) -> None:
        try:
            snap = self.manager.get_state()["servers"]["processPlc"]
            if snap["running"]:
                self.manager.stop_server("processPlc")
            else:
                self.manager.start_server(
                    "processPlc",
                    port=self.proc_port_spin.value(),
                    db_number=self.proc_db_spin.value(),
                )
            self._refresh_state()
        except Exception as exc:
            self._show_error(str(exc))

    def _apply_process_values(self) -> None:
        try:
            values = {key: spin.value() for key, spin in self.proc_spins.items()}
            self.manager.update_process_values(values)
            self._refresh_state()
        except Exception as exc:
            self._show_error(str(exc))

    def _clear_logs(self) -> None:
        self.manager.clear_logs()
        self._last_log_seq = -1
        self._refresh_state()

    def _refresh_state(self) -> None:
        state = self.manager.get_state()
        servers = state["servers"]
        loop = state["random_loop"]
        loop_active = bool(loop["active"])

        running_cnt = sum(1 for s in servers.values() if s["running"])
        conn_cnt = sum(int(s["connections"]) for s in servers.values())
        self.summary_pill.setText(f"运行节点: {running_cnt} / 3 · TCP 连接: {conn_cnt}")

        self.station_a.sync_state(servers["stationA"], loop_active)
        self.station_b.sync_state(servers["stationB"], loop_active)

        # Loop card state
        self.loop_header_pill.setVisible(loop_active)
        if loop_active:
            self.loop_header_pill.setText(
                f"随机循环中: 已发 {loop['dispatched_cycles']} / 完成 {loop['completed_cycles']}"
            )
            last_label = "工位 B" if loop["last_triggered_station"] == "stationB" else "工位 A"
            self.loop_status_pill.setText(f"运行中 · 上次={last_label} ({loop['last_sn']})")
            StationCardWidget._set_class(self.loop_status_pill, "pillRunning")
            self.loop_toggle_btn.setText("停止随机触发")
            self.loop_toggle_btn.setObjectName("dangerBtn")
        else:
            self.loop_status_pill.setText("待命")
            StationCardWidget._set_class(self.loop_status_pill, "pillIdle")
            self.loop_toggle_btn.setText("开始随机交替触发")
            self.loop_toggle_btn.setObjectName("primaryBtn")
        self.loop_toggle_btn.style().unpolish(self.loop_toggle_btn)
        self.loop_toggle_btn.style().polish(self.loop_toggle_btn)

        self.loop_counts_pill.setText(
            f"已触发 {loop['dispatched_cycles']} · Finish完成 {loop['completed_cycles']}"
        )
        for w in (
            self.chk_a,
            self.chk_b,
            self.mode_combo,
            self.timing_spin,
            self.cycles_spin,
            self.sn_prefix_edit,
            self.torque_min_spin,
            self.torque_max_spin,
            self.loop_speed_spin,
            self.models_edit,
        ):
            w.setEnabled(not loop_active)

        # Process PLC card state
        proc = servers["processPlc"]
        if proc["running"]:
            p_port = proc["bound_port"] or proc["port"]
            self.proc_status_pill.setText(f"运行中 127.0.0.1:{p_port} (DB{proc['db_number']})")
            StationCardWidget._set_class(self.proc_status_pill, "pillRunning")
            self.proc_toggle_btn.setText("停止工艺 PLC")
            self.proc_toggle_btn.setObjectName("dangerBtn")
            self.proc_port_spin.setValue(int(p_port))
        else:
            self.proc_status_pill.setText("未启动")
            StationCardWidget._set_class(self.proc_status_pill, "pillIdle")
            self.proc_toggle_btn.setText("启动工艺 PLC")
            self.proc_toggle_btn.setObjectName("primaryBtn")
        self.proc_toggle_btn.style().unpolish(self.proc_toggle_btn)
        self.proc_toggle_btn.style().polish(self.proc_toggle_btn)
        self.proc_port_spin.setEnabled(not proc["running"])
        self.proc_db_spin.setEnabled(not proc["running"])

        # Logs
        logs = state["logs"]
        top_seq = logs[0]["seq"] if logs else 0
        if top_seq != self._last_log_seq:
            self._last_log_seq = top_seq
            self.log_title.setText(f"通信与触发日志 (最近 {len(logs)} / 100 条)")
            lines = [
                f"{item['timestamp']}  [{NODE_LABELS.get(item['node_id'], item['node_id'])}]  {item['message']}"
                for item in logs
            ]
            self.log_area.setPlainText("\n".join(lines))

    def closeEvent(self, event) -> None:
        self.timer.stop()
        self.manager.shutdown_all()
        super().closeEvent(event)


def _start_demo_servers_for_screenshot(manager: PlcSimulatorManager) -> None:
    for node_id, default_port in (("stationA", 11021), ("stationB", 11022), ("processPlc", 11023)):
        try:
            manager.start_server(node_id, port=default_port)
        except OSError:
            manager.start_server(node_id, port=0)
    manager.trigger_once("stationA", sn="DEMO-SN-0001", model="JC-M100", torque=14.2)


def main() -> int:
    parser = argparse.ArgumentParser(description="Standalone S7 PLC Simulator GUI")
    parser.add_argument("--screenshot", default="", help="Render window, save PNG screenshot, and exit")
    args = parser.parse_args()

    app = QApplication(sys.argv)
    app.setFont(QFont("Microsoft YaHei UI", 9))
    app.setStyleSheet(APP_STYLESHEET)

    manager = PlcSimulatorManager()
    window = PlcSimulatorWindow(manager)

    if args.screenshot:
        out_path = Path(args.screenshot)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        _start_demo_servers_for_screenshot(manager)
        window._refresh_state()
        window.show()

        def _capture() -> None:
            window._refresh_state()
            app.processEvents()
            pixmap = window.grab()
            ok = pixmap.save(str(out_path))
            window.close()
            app.exit(0 if ok else 2)

        QTimer.singleShot(250, _capture)
        code = app.exec()
        manager.shutdown_all()
        return code

    window.show()
    code = app.exec()
    manager.shutdown_all()
    return code


if __name__ == "__main__":
    raise SystemExit(main())
