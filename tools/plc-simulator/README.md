# 独立 PLC 仿真模拟器 (`tools/plc-simulator`)

用于精成电机声学检测系统黑盒联调测试的**独立 S7 TCP PLC 仿真程序**（不耦合在桌面主程序中）。

## 启动方式

- 双击 `启动PLC模拟器.bat`
- 或命令行运行：`python tools/plc-simulator/plc_simulator.py`

依赖：Python 3.10+ 与 `PySide6`（核心仿真引擎 `s7_sim_core.py` 仅使用 Python 标准库）。

## 默认节点配置 (`127.0.0.1`)

| 节点 | 默认地址 | 默认 DB | 用途 |
| --- | --- | --- | --- |
| 右侧 / 工位 A (Station A) | `127.0.0.1:11021` | DB 1002 | 右侧工位工单、触发、限值下发、声学/AI 结果回写（同时兼容透传 DB 1001 工艺参数） |
| 左侧 / 工位 B (Station B) | `127.0.0.1:11022` | DB 1002 | 左侧工位工单、触发、限值下发、声学/AI 结果回写 |
| 工艺 PLC (Process PLC) | `127.0.0.1:11023` | DB 1001 | 13 项工艺时间参数 (`REAL` f32 BE) |

## S7 DB 1002 偏移量定义（工位 PLC）

- `0.0` (`BOOL`): `StartSignal`（测试触发位）
- `2.0` (`REAL`): `CurrentValue`（电流 REAL/A）
- `8.0` (`BOOL`): `ResTestingSignal`（检测中反馈）
- `8.1` (`BOOL`): `ResFinishSignal`（完成反馈）
- `10.0` (`INT16`): `ResErrorCode`（异常代码）
- `12.0` (`BOOL`): `ResResult`（`1=OK` / `0=NG`）
- `14.0` (`REAL`): `ResScore`（返回评分）
- `18.0` (`REAL`): `ResSPL`（返回平均声压级）
- `22.0` (`REAL`): `ResLoudness`（返回响度）
- `26.0` (`REAL`): `ResVibrateData`（返回中频振动）
- `30.0` (`REAL`): `ResAIScore`（返回 AI 评分）
- `34.0` (`REAL`): `ResSplLimitUp`（返回声压级上限）
- `38.0` (`REAL`): `ResSplLimitDown`（返回声压级下限）
- `42.0` (`REAL`): `ResLoudnessLimitUp`（返回响度上限）
- `46.0` (`REAL`): `ResLoudnessLimitDown`（返回响度下限）
- `50.0` (`REAL`): `ResVibrateLimitUp`（返回振动上限）
- `54.0` (`REAL`): `ResVibrateLimitDown`（返回振动下限）
- `58.0` (`REAL`): `ResAiScoreLimitDown`（返回 AI 评分下限）
- `62.0` (`STRING[16]`): `SnCode`（输入 SN 码，正文最长 15 ASCII 字符）
- `80.0` (`STRING[36]`): `ProductModel`（输入产品型号）
- `180.0` (`REAL`, f32 BE): `RotationSpeed`（转速 rpm）。旧版 `6.0` 地址需改为 `180.0`，以避开 `8.0` 和 `8.1` 握手位。

## S7 DB 1001 偏移量定义（工艺 PLC）

`0.0` 起每 4 字节一个 `REAL` (f32 BE)，依次对应：`load_cw_scan_offset`、`load_cw_load_offset`、`load_pause_offset`、`load_ccw_scan_offset`、`load_ccw_load_offset`、`load_to_noload_waiting_time_offset`、`switch_sound_cw_1_offset`、`switch_sound_ccw_1_offset`、`switch_sound_cw_2_offset`、`switch_sound_ccw_2_offset`、`noload_cw_offset`、`noload_pause_offset`、`noload_ccw_offset`。
