# Electron 宿主

本工作树以 develop 为基线，并已移除旧版 PyQt6 源码与 Python 依赖。配置与运行档案分开使用 `data/jingchen.db` 和 `data/run_v2.db`。手动、扫码和 PLC 生产录音（WASAPI／ASIO 持续前缀校验）、多通道错位／同通道与振动通道映射、WASAPI 非阻塞实时监听、PLC 工单扭矩（实值与 SN／型号规则覆盖写回）与工艺 PLC（独立 DB 连接读取）、双温驻留 AI 工具链与配置阈值覆盖、PLC 限值与型号同步、现场协议登记、初次分析、历史回放、12 类故障人工判定与跨页批量编辑、数据 Excel／混合 ZIP／DB／CSV 导出与通用批量删除，以及离线导入（含完整 AI 与黄金样本重采样）均已接入。Windows 构建、交替验收和现场硬件核对清单见 [交接记录](../MIGRATION.md)。

构建界面与侧车后，从本目录串行运行 `npx playwright test tests/develop-full-random-e2e.spec.cjs --workers=1 --reporter=line`，可在真实董源 WASAPI 输入＋董源扬声器环境下一键闭环验证双模拟站＋工艺 DB 2、双配置错位／同通道切换、18 轮随机连续交替触发、双温 AI、扭矩与规则优先、实时监听零丢帧及 12 项故障分类跨页批量修改。另可运行 `npx playwright test tests/develop-fault-types.spec.cjs --workers=1 --reporter=line`，在无采集硬件条件下单独核对双配置的十项故障设置和终态人工判定。用例生成独立用户配置和临时数据库，PLC 仅使用本机回环。使用其他构建目录时，将 `JINGCHEN_DEVELOP_TEST_BACKEND` 设为被测侧车的绝对路径。

使用交接记录生成的 WASAPI 夹具，将 `JINGCHEN_DEVELOP_WASAPI_FIXTURE` 设为夹具根目录，再运行 `npx playwright test tests/develop-run-audio-export-dialog.spec.cjs --workers=1 --reporter=line`。该用例复核单条和批量 ZIP、PCM24 导入、正式初次分析和预览。

在 `desktop` 目录运行 `npm ci` 后，`npm run dev` 会构建 Rust 调试版并启动 Vite 和 Electron。`npm run build` 检查并构建界面，`npm test` 验证进程通信和布局，`npm run dist` 在本地生成 Windows x64 安装包。包内 Rust 侧车使用专门的 release 配置静态链接 C 运行库。桌面 Rust 构建启用 `production-audio`，包含 WASAPI、ASIO 及实时线程优先级。基础后端单测可省略该 feature。

开发模式读取 `../rust-backend/target/debug/jingchen-backend.exe`，安装包读取 `resources/backend/jingchen-backend.exe`。可用 `JINGCHEN_BACKEND_PATH` 显式指定侧车。数据根默认为开发仓库或安装版 exe 所在目录。迁移旧机时，可将 `JINGCHEN_BASE_DIR` 设为旧安装的完整绝对路径，继续使用该路径下的录音和黄金样本。数据库默认读取数据根下的 `data/jingchen.db`，`APP_DB_PATH` 可单独指定数据库。安装时需要准备旧库或配置好的业务数据库。

## 干净启动

完成交接记录中的构建后，可用生成的隔离库查看界面。请在仓库根目录的新 PowerShell 窗口运行，隔离夹具和验证脚本仅依赖 Python 3.12+ 标准库，无需安装 `requirements.txt`。本次启动使用独立的 Electron 用户目录和本机测试账户。

```powershell
$smokeRoot = Join-Path ([System.IO.Path]::GetTempPath()) ('jingchen-develop-faults-' + [guid]::NewGuid().ToString('N'))
$env:JINGCHEN_BASE_DIR = Join-Path $smokeRoot 'application'
$env:APP_DB_PATH = Join-Path $smokeRoot 'database\settings.db'
$env:TEMP = Join-Path $smokeRoot 'scratch'
$env:TMP = $env:TEMP
$env:JINGCHEN_TEST_S7_PORTS = $null
$env:JINGCHEN_SMOKE_TEST = $null
$env:ELECTRON_RENDERER_URL = $null
$env:JINGCHEN_BACKEND_PATH = (Resolve-Path .\rust-backend\target\handoff\debug\jingchen-backend.exe).Path
New-Item -ItemType Directory -Force -Path (Split-Path $env:APP_DB_PATH), (Join-Path $env:JINGCHEN_BASE_DIR 'data'), $env:TEMP | Out-Null
python .\desktop\tests\develop_fault_fixture.py create $smokeRoot
& .\desktop\node_modules\.bin\electron.cmd .\desktop "--user-data-dir=$smokeRoot\profile"
```

登录角色选「管理员」，测试账号为 `fixture_admin`，密码为 `fixture-only-password`。夹具账户随生成它的机器绑定。完成后从应用安全退出，再关闭这个 PowerShell 窗口。

## 安装与打包验收

如已运行 `npm run dist`，可在上述隔离环境中关闭开发窗口，运行 `$env:JINGCHEN_BACKEND_PATH = $null`，再从仓库根目录执行 `& '.\desktop\release\win-unpacked\精成电机声学检测系统.exe' "--user-data-dir=$smokeRoot\profile"`，使用包内侧车查看相同夹具。

录音和数据库由运行应用的账户写入数据根。全用户安装到受保护目录时，将 `JINGCHEN_BASE_DIR` 指向可写数据根。更新和卸载前，从应用完成安全退出。安装器在解包和调用旧卸载器前检查录音程序与侧车的进程快照。卸载按安装包的文件清单逐项清理，保留业务数据及其他文件。升级时核对旧卸载器的登记命令和文件摘要。未通过核对时，须先把业务数据迁移到独立目录再处理旧安装。

设置 `JINGCHEN_PLAYWRIGHT_PACKAGED_EXE` 为打包版应用 EXE 的绝对路径，并设置 `JINGCHEN_PLAYWRIGHT_DONGYUAN=1`，可用 `npm run test:packaged` 在隔离旧库中验证冷启动、包内侧车、董源录音、重启核验和安全退出。

将 `JINGCHEN_PLAYWRIGHT_PACKAGED_SOAK` 设为 `idle` 或 `loaded` 可运行 120 秒 WASAPI 验收。两种模式都核对采集中的同步前缀、完整 WAV、入库及重启凭证。负载模式在同一临时数据卷上并发计算和同步写入，测试记录从点击开始到界面观察到采集状态和波形的时间。

Windows 下运行 `node --test tests/installer-preservation.test.cjs` 可用同一 NSIS 编译器复测进程保护和数据保留。测试在临时目录编译最小程序并执行安装器的实际检查与清理宏。运行前先从录音程序安全退出。

侧车通过 stdin/stdout 使用每行一条 JSON：请求 `{id,method,params}`，响应 `{id,result}` 或 `{id,error:{code,message}}`，通知 `{event,data}`。stdout 只用于协议；日志写 stderr。渲染进程通过 preload 使用 `window.backend.invoke(method, params)` 获取结果，以及 `window.backend.onEvent(listener)` 订阅通知（返回取消订阅函数）。后端崩溃、协议错误和超时会显式报告。超时不代表操作已经取消。

`records.export` 只接受渲染进程提供的 `ids`，保存位置由 Electron 原生对话框选取；取消返回 `{cancelled:true}`，确认后才向后端发送 `target_path`。渲染进程传入的其他字段不会用于选择保存路径。请求发出后若通信中断或超时，界面会保留目标路径并提示结果未确认。

`config.export` 由原生对话框选择 `.dy` 路径，可按选项附带配置绑定的黄金样本、AI 工具链及本机程序。若通信中断或超时使导出结果待核对，界面会保留目标路径。

关闭窗口时宿主发送 `system.shutdown`，等待明确的 `{ok:true}` 结果和后端退出码 0；后端必须先停止采集、保存并释放录音数据、输出并刷新成功响应，再正常退出。未收到确认、异常退出或超时会给出重试、取消退出或由用户明确选择强制退出。录音数据不得经前端或 UI 的实时事件队列转发；图表显示可以降频，原始音频采集和保存不得丢帧。
