# Develop 重构交接

工作分支为 `codex/develop-refactor`，业务与界面基线为 `develop` 的 `82b8ed0a02cb00d0b6d04d27f8df4a4c6defa1aa`。2026-11-22 的交接点保留已实现及已验收的功能，后续迁移暂停。桌面端采用 Electron、React、Rust 和 CPAL。

## 已完成的业务路径

- **录音与恢复**。手动、扫码和 PLC 共用驻留输入。录音以主机已发布的回调帧为源边界，独立锁定窗口、写入 WAV、同步校验后登记音频。实时预览与录音使用独立队列，预览拥塞时可跳过图表数据。中断恢复可核对并另存已同步的原始 PCM 前缀。受阻写入可保留未交接的数据，并在隔离故障演练中完成原始样本保全。
- **分析与历史**。录音提交后按冻结配置、帧窗口、校准和黄金样本凭据发起初次分析。已接入原版 zlib 分析附件、历史图表、结果表、终态人工判定和本地 AI V1 驻留 JSONL／一次性 JSON 协议。首页从配置管理读取生产配置，主区域无整页滚动，历史卡片使用所选运行的工单和结果。首页和数据管理共用当前登录及数据库范围内最近访问的 10 条已保存分析。再次打开同一版本直接显示图表，改判、手动刷新或切换登录时会清理相应缓存。
- **配置与硬件**。在配置管理选择生产配置。名称、时长、物理通道顺序、振动和监听通道以及 PLC 绑定可按需一次提交，提交前核对配置与设备版本。硬件页可登记输入、改别名、校准、确认本机绑定及移除未被配置引用的设备。本机 CPAL 绑定在硬件或校准版本变化后需再次核对。
- **现场工位**。PLC 生产连接从硬件页进入。运行时核对已登记的每站协议、配置代数、地址布局和现场字段类型。开机已高的 Start 进入等待低位。接收有效边沿后锁定源帧。原始前缀同步后才复位并读回。正式结果从已封存 WAV 和已提交分析生成，按冻结的对应工位写入并登记确认回执。
- **数据管理**。支持按 SN、型号、判定、故障和时间查询，跨页勾选和按当前筛选全选，可核对历史分析、回放和改判。数据管理可从原生保存对话框将单条或最多 100 条不依赖 AI 的原生 PCM16 录音导出为 v2 ZIP。批量按运行与音频编号整批校验，再发布一个归档。验收核对了清单、逐声道 WAV 和原 PCM 样本。
- **离线导入**。导入 WAV 时可选择通道映射，保存完整文件并登记精确的运行与音频关联。已接入正式初次分析。验收中的双声道 PCM24 逐字节保持一致，仅绘图映射保存为无判定的 `NO_RESULT` 尝试，并可打开对应的声学预览。

数据根下的 `data/jingchen.db` 默认保存业务配置。`data/run_v2.db` 保存运行、音频和分析关联，`data/develop_cpal_bindings.db` 保存本机确认的 CPAL 端点和版本。旧机升级时按设备和配置核对业务数据，录音资料、黄金样本、AI 包和本机授权使用相应的数据根保留。

应用的协作租约覆盖 Electron/Rust 运行时。切换到现场生产前，从原 Qt 应用安全退出，确认旧进程已释放声卡、业务数据库和 PLC 连接，再启动本应用。

## Windows 构建与检查

验证使用 Windows x64、MSVC Rust/Cargo 1.91.0、Node 22.23.4 / npm 10.9.9、Python 3.12.3。锁定版 jsdom 要求 Node 22 系列至少 22.22.2。准备 Visual Studio 的 C++ 工具和 Windows SDK。带 `production-audio` 的构建还需要 LLVM/Clang 与 ASIO SDK。按本机安装将 `LIBCLANG_PATH` 指向含 `libclang.dll` 的目录，将 `CPAL_ASIO_DIR` 指向含 `common/asio.h`、`common/asiosys.h` 和 `host/asiodrivers.h` 的 SDK 根目录。端点驱动单独由设备厂商提供。

从检出的仓库根目录运行 PowerShell。保留独立构建目录，并复用这套侧车执行桌面端验收。

```powershell
$backendTarget = Join-Path $PWD 'rust-backend\target\handoff'
cargo build --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --target-dir $backendTarget
npm --prefix .\desktop ci
npm --prefix .\desktop run build

cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --lib --bin jingchen-backend --target-dir $backendTarget
npm --prefix .\desktop test
```

交接验收记录为 Rust 库 991 项通过、Rust 二进制 552 项通过、9 项明确忽略，桌面单测 213 项通过。生成隔离夹具前，用 `python -m pip install -r .\requirements.txt` 安装测试所需的旧版模型和复核依赖。需要制作 Windows x64 安装包时，在 `desktop` 执行 `npm run dist`，本地产物位于 `desktop/release`。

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

## 剩余迁移与现场验收

- 数据管理还需补齐 Excel 汇总、混合 ZIP、数据库副本、电流 CSV、含 AI 的原版归档元数据，以及 develop 页面的通用批量删除。
- 依赖 AI 或缺少可核对黄金样本凭据的离线导入仍需补齐处理与验收。
- 生产 PLC 还需接入并核对型号与限值下发、现场工位协议及实际网络时序。已验收的结果回传与双工位调度可在独立回环夹具复跑。
- 现场还需验收带麦克风的信号和校准、实际 AI 包、董源物理 ASIO 路由及生产负载。当前 PLC 回写要求已验收的 WASAPI 持续前缀凭据，ASIO 工位接管会报告 `PLC_LIVE_PREFIX_REQUIRED`。原版按整数 PCM 尺度调出的阈值需按实际 Pa 换算及黄金样本重新核对。
