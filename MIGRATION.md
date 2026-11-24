# Develop 重构交接与迁移完成记录

工作分支为 `codex/develop-refactor`，业务与界面基线为 `develop` 的 `82b8ed0a02cb00d0b6d04d27f8df4a4c6defa1aa`。桌面端采用 Electron 39、React 19、TypeScript、Rust 侧车与 CPAL；旧版 PyQt6 源码与 `requirements.txt` 已在 Phase 5 中剥离移除。

## 已完成的业务路径与阶段演进

- **录音与恢复（含 ASIO 前缀校验）**。手动、扫码和 PLC 共用驻留输入。录音以主机已发布的回调帧为源边界，独立锁定窗口、写入 WAV、同步校验后登记音频。实时预览与录音使用独立队列，预览拥塞时可跳过图表数据。中断恢复可核对并另存已同步的原始 PCM 前缀。Phase 3 已在 `vendor/cpal`（`capture_integrity.rs`、`host/asio/stream.rs`）和 `cpal_input.rs` 中加入 ASIO 1 周期延迟提交栅栏与干净前缀代次校验，使非 WASAPI/ASIO 驻留输入在不具备硬件采集时钟时仍可独立完成持续前缀凭证认证。
- **分析与历史**。录音提交后按冻结配置、帧窗口、校准和黄金样本凭据发起初次分析。已接入原版 zlib 分析附件、历史图表、结果表、终态人工判定和本地 AI V1 驻留 JSONL／一次性 JSON 协议。首页从配置管理读取生产配置，主区域无整页滚动，历史卡片使用所选运行的工单和结果。首页和数据管理共用当前登录及数据库范围内最近访问的 10 条已保存分析。再次打开同一版本直接显示图表，改判、手动刷新或切换登录时会清理相应缓存。
- **配置与硬件**。在配置管理选择生产配置。名称、时长、物理通道顺序、振动和监听通道、AI 绑定以及 PLC 绑定可按需一次提交，提交前核对配置与设备版本。硬件页可登记输入、改别名、校准、确认本机绑定及移除未被配置引用的设备。本机 CPAL 绑定在硬件或校准版本变化后需再次核对。
- **现场工位与限值同步（Phase 3）**。PLC 生产连接从硬件页进入。运行时核对已登记的每站协议、配置代数、地址布局和现场字段类型。开机已高的 Start 进入等待低位，接收有效边沿后锁定源帧，原始前缀同步后才复位并读回。S7 建连及后续在待命态通过「下发限值」（`plc.limit_status` / `plc.sync_limits`）可自动将产品型号（优先 `product_model`、回退 `config_name`）及 SPL／响度／振动／AI 阈值下发至 PLC，并支持通过 `develop.factory_update_protocol` 原子替换已登记的现场 PLC 协议（存在未终结流水线记录时拒绝替换）。
- **数据管理完整导出与删除（Phase 1）**。支持按 SN、型号、判定、故障和时间查询，跨页勾选及无限制按当前筛选全选（单次最多 10,000 条）。支持原生保存对话框导出独立 Excel 汇总（`检测记录.xlsx`）、完整混合 v2 ZIP（含 Excel、逐声道 WAV、`copy_data.sqlite3` 只读安全副本、电流 CSV、`ai.score`/`ai.label` 元数据与 `export_manifest.json` 校验）以及安全单条／批量删除（`develop.run_delete`，按 `analysis_attempt -> audio -> run` 外键顺序删库并清理 WAV／`.JCR`／zlib 产物，拒绝删除 `ACTIVE` 或队列中的运行）。
- **离线导入与重采样（Phase 2）**。导入 WAV 时可选择通道映射，保存完整文件并登记精确的运行与音频关联。已接入 `develop_ai_analysis` 与 `develop_analysis_rpc` 完成包含本地 AI 的正式初次分析，并在 `develop_goldens`／`develop_import_analysis` 中支持与目标采样率不一致的受管黄金样本线性插值重采样（`resample_linear`）及可核对黄金样本凭据校验；仅绘图映射保存为无判定的 `NO_RESULT` 尝试并可打开对应声学预览。
- **工业浅灰精密界面重构（Phase 4）**。全站统一为 Industrial Precision Light 视觉体系（`#eef1f5` 底板、`#1d5fd6` 工业蓝强调色、1px `#d4dce6` 硬边框、紧凑表单与表格行高），顶部导航新增 PLC／工艺 LED 指示灯，底部新增 24px 固定状态栏（`footer.industrial-statusbar`）；恢复与原版 Qt 对齐的图表卡片指标胶囊（`STFT X.X 分`、`主频均值`／`主频抖动`、`脉冲强度`／`冲击密度`／`峰值包络`）及画布坐标轴自适应防重叠保护，并通过 `1440×1080` 与 `1100×720` 双分辨率零滚动与视觉截图走查。
- **扭矩／工艺 PLC、实时监听、双驻留 AI 与重叠握手闭环**。接入工位 PLC 工单扭矩（REAL 数值读取与 `0.0` 按 SN／型号规则查表、`sn > model` 优先级及 IEEE-754 DB 回写校验）与独立工艺 PLC（状态 LED 与按需 DB 参数读取）；实现不阻塞原始采样的 WASAPI 实时输出监听（`develop_live_monitor`／`live_monitor_output`，增益上限 `+35 dB`）；支持双配置错位或完全相同的多通道与振动视图通道选择、双温并发驻留 Python AI 工具链及每配置 `decision_threshold` 覆盖；修复同工位紧邻连续触发下 `ResultCommit` 对异步 `Start=true`／快扫描清 `Finish=false` 的误判与 `on_trigger` 复位前等待前一 `Finish=false` 清零逻辑；完成 12 项故障分类（`良品`＋`不良`＋10 自定义分类）主页／数据管理跨页全选批量修改闭环，以及全流程 `desktop/tests/develop-full-random-e2e.spec.cjs` 串行端到端验收。
- **独立交付与脚本解耦（Phase 5）**。彻底移除旧版 Python/PyQt6 源码（`app/`、`base/`、`consts/`、`model/`、`native/`、`ui/`、`tests/`、`main.py`、`main.spec`、`requirements.txt`）及兼容校验 Rust 子进程测试；保留的测试夹具与运维脚本（`desktop/tests/fixture_schema.py`、`develop_fault_fixture.py`、`create_fixture.py`、`scripts/verify_*`、`scripts/recover_deleted_audio.py`）全部迁移为仅依赖 Python 3.12+ 标准库。

数据根下的 `data/jingchen.db` 默认保存业务配置。`data/run_v2.db` 保存运行、音频和分析关联，`data/develop_cpal_bindings.db` 保存本机确认的 CPAL 端点和版本。旧机升级时按设备和配置核对业务数据，录音资料、黄金样本、AI 包和本机授权使用相应的数据根保留。

应用的协作租约仍兼容 Windows 命名事件协议，防止录音与存储维护并发冲突。

## Windows 构建与检查

验证使用 Windows x64、MSVC Rust/Cargo 1.91.0、Node 22.23.4 / npm 10.9.9、Python 3.12.3。锁定版 jsdom 要求 Node 22 系列至少 22.22.2。准备 Visual Studio 的 C++ 工具和 Windows SDK。带 `production-audio` 的构建还需要 LLVM/Clang 与 ASIO SDK。按本机安装将 `LIBCLANG_PATH` 指向含 `libclang.dll` 的目录，将 `CPAL_ASIO_DIR` 指向含 `common/asio.h`、`common/asiosys.h` 和 `host/asiodrivers.h` 的 SDK 根目录。端点驱动单独由设备厂商提供。

从检出的仓库根目录运行 PowerShell。保留独立构建目录，并复用这套侧车执行桌面端验收。

```powershell
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
$env:CPAL_ASIO_DIR = 'C:\Users\DY\AppData\Local\Temp\jingchen-asio-sdk-powershell\ASIOSDK'
$backendTarget = Join-Path $PWD 'rust-backend\target\handoff'
cargo build --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --target-dir $backendTarget
npm --prefix .\desktop ci
npm --prefix .\desktop run build

cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --lib --bin jingchen-backend --target-dir $backendTarget
npm --prefix .\desktop test
```

所有测试夹具与验收脚本已解耦为仅使用 Python 3.12+ 标准库，不再需要安装 `requirements.txt`。需要制作 Windows x64 安装包时，在 `desktop` 执行 `npm run dist`，本地产物位于 `desktop/release`。

## 双工位交替验收

验收使用真实董源 WASAPI 输入、两个本机 S7 模拟站和一套固定种子的本地 AI 替身。请使用唯一可识别的董源 48 kHz 双声道输入，先关闭占用该端点的应用。每次生成新的临时目录，夹具会在其中安装测试 PLC 声明。实际验收请使用专用测试环境，两个模拟端点均绑定 IPv4 回环。

```powershell
$backend = Join-Path $backendTarget 'debug\jingchen-backend.exe'
$testArtifacts = cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --target-dir $backendTarget --bin jingchen-backend --no-run --message-format=json
$testExe = ($testArtifacts | ForEach-Object { $_ | ConvertFrom-Json } |
  Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'jingchen-backend' -and $_.profile.test -and $_.executable } |
  Select-Object -Last 1).executable

python .\scripts\verify_develop_dongyuan_recording.py --backend $backend --host Wasapi --verify-overlap --verify-analysis --verify-scan
$fixtureRoot = Read-Host '请输入上一步打印的隔离声卡测试目录'
$env:JINGCHEN_DEVELOP_TEST_BACKEND = $backend
node .\desktop\tests\develop-plc-trigger-fixture.cjs $fixtureRoot $testExe --verify-electron-alternating
```

实际完成 A、B 各 8 轮，每轮各产生唯一运行、录音和正式分析。A 每轮 384,000 帧，B 每轮 192,000 帧，共 4,608,000 帧／声道，来自同一个驻留源代数。完整逐条验收覆盖 WAV 与日志的 PCM16 摘要、分析窗口、种子 AI 分数、工单关联和 32 条确认的 PLC 复位／结果回执。计时从首个 Start 到最后一个工位结果确认共 98.002 秒，到最后一份原始录音封存共 97.315 秒。

| 统计项 | 样本 | 范围 | 均值 |
| --- | ---: | ---: | ---: |
| 相邻录音源窗口之间的空档，按 48 kHz 的源帧测量 | 15 | 40–230 ms | 84 ms |
| 夹具观察到录音封存到拉高另一工位模拟 Start，按 Node 单调时钟测量 | 15 | 0.0154–0.1098 ms | 0.0324 ms |
| 夹具观察到录音封存到该轮 PLC 结果确认，按 Node 单调时钟测量 | 16 | 686.683–887.998 ms | 763.929 ms |

结果位、SN、INT16 错误码、频谱评分、SPL、响度、振动、AI 分数和握手均核对了实写与回执。工单型号和转速每轮更新。电流、型号输出和各限值地址预填了符合协议的测试值。产线型号输出和限值下发仍需接入及现场核对。本轮结果经本地回环验证，现场 PLC 控制器、网络和物理触发时钟需另行测量。

运行会打印 `evidence.json` 的路径。交接机器上的实测记录位于 `%TEMP%\jingchen-develop-dongyuan-thub2drm\plc-trigger-fixture-OTaKaz\evidence.json`，属于临时验收产物。可使用同目录的采集与恢复证据独立复核，无需重开声卡或应用。

```powershell
$runEvidence = Read-Host '请输入上述 plc-trigger-fixture-* 目录的绝对路径'
python .\desktop\tests\fixtures\develop-s7-stress-verify.py verify $fixtureRoot (Join-Path $runEvidence 'alternating-captures.json') (Join-Path $runEvidence 'alternating-capture-recovery.json')
```

## 剩余现场硬件与联调验收

软件侧 Phase 1–5 功能迁移、工业界面重构及旧版 Python 代码清理已全部完成，以下项目需在实际产线硬件到齐后完成现场实测：

- **带麦克风的实测与声学校准**。使用接入真实传感器／麦克风的设备核对实际 Pa 换算灵敏度及黄金样本判定阈值。
- **实际生产 AI 工具链包**。验证现场 AI 运行包及所配模型、参数、合格分数阈值在真实测试音频下的表现。
- **物理 PLC 与网络时序**。连接现场西门子 S7 PLC 实体控制器，实测触发边沿、型号／限值自动与手动下发、结果写回及真实网络波动表现。
- **物理 ASIO 设备通道验证**。在现场物理 ASIO 声卡硬件上验证 `vendor/cpal` ASIO 延迟提交栅栏与干净前缀认证流。
