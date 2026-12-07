# 精成电机 - 声学检测系统 (`jingcheng-acoustic-desktop`)

基于 **Electron 39 + React 19 + TypeScript + Rust (`jingchen-backend` / CPAL)** 构建的电机声学与振动工业检测桌面应用（已完成从旧版 PyQt6 架构的全量重构）。

## 目录结构

- `desktop/`：Electron 主进程、Preload IPC 桥、React 19 工业浅灰精密界面、TypeScript 类型检查、NSIS 安装包配置与 Node / Playwright 测试。
- `rust-backend/`：Rust 侧车后端（CPAL WASAPI / ASIO / 网络采集卡音频采集与实时前缀完整性校验、DSP 声学与振动分析、西门子 S7 PLC 控制、SQLite 配置与运行库读写、Excel / ZIP 导出、本地 AI 执行与历史回放），内含补丁版 `vendor/cpal`。
- `assets/`：应用图标及静态品牌资源。
- `scripts/`：独立硬件验收与已删音频恢复脚本（仅依赖 Python 3.12+ 标准库）。
- `MIGRATION.md` & `desktop/README.md`：架构演进说明、隔离环境启动与现场硬件联调手册。

---

## 编译环境要求（Windows x64）

本项目面向 **Windows 10 / 11 (x64)** 构建，编译前请准备以下工具链：

1. **Visual Studio C++ Build Tools**
   - 安装 *Visual Studio 2022 生成工具*（勾选 **使用 C++ 的桌面开发** 与 **Windows 10/11 SDK**）。
2. **Rust 工具链（MSVC x64）**
   - 安装 [rustup](https://rustup.rs/)，确保默认工具链为 `stable-x86_64-pc-windows-msvc`（建议 Rust `1.85+`，实测 `1.91.0`）：
     ```powershell
     rustup default stable-x86_64-pc-windows-msvc
     ```
3. **Node.js 与 npm**
   - 需 **Node.js `>= 22.22.2`**（测试依赖 `jsdom` 要求 Node 22.22.2 及以上）、`npm 10+`。
4. **LLVM / Clang（用于 `bindgen` 生成音频底层绑定）**
   - 安装 LLVM（例如 `winget install LLVM.LLVM`），记录包含 `libclang.dll` 的目录（默认 `C:\Program Files\LLVM\bin`）。
5. **Steinberg ASIO SDK（启用 `production-audio` 编译 WASAPI / ASIO 支持所需）**
   - 下载并解压 Steinberg ASIO SDK，确保根目录下包含 `common/asio.h`、`common/asiosys.h` 与 `host/asiodrivers.h`。
6. **Python 3.12+（可选）**
   - 仅运行测试夹具或硬件验收脚本时需要，只使用标准库，无需安装第三方包。

---

## 如何编译与运行

在仓库根目录打开 **PowerShell**，先设置本机的 `LIBCLANG_PATH` 与 `CPAL_ASIO_DIR` 环境变量：

```powershell
# 按本机实际安装位置修改以下两个路径
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
$env:CPAL_ASIO_DIR = 'C:\path\to\ASIOSDK'
```

### 1. 安装前端依赖

```powershell
npm --prefix .\desktop ci
```

### 2. 本地开发调试运行

自动以 Debug 模式构建 Rust 侧车（含 `production-audio` 特性），并同时启动 Vite 热更新服务与 Electron 桌面窗口：

```powershell
npm --prefix .\desktop run dev
```

### 3. 单独编译各模块

```powershell
# 编译 Rust 侧车（开发调试版 -> rust-backend\target\debug\jingchen-backend.exe）
cargo build --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio

# 编译 Rust 侧车（静态链接 CRT 发布版 -> rust-backend\target\x86_64-pc-windows-msvc\release\jingchen-backend.exe）
npm --prefix .\desktop run build:backend

# 类型检查并编译前端与 Electron 主进程（输出至 desktop\dist 与 desktop\dist-electron）
npm --prefix .\desktop run build
```

> **提示**：若当前机器暂未准备 ASIO SDK，仅需验证纯算法与非硬件基础逻辑，可在 `cargo check` / `cargo test` 时省略 `--features production-audio`。

### 4. 打包 Windows x64 安装包（NSIS `.exe`）

一键编译 Release 版 Rust 侧车、前端资源并生成安装包：

```powershell
npm --prefix .\desktop run dist
```

打包完成后产物位于 `desktop\release\`：
- 安装程序：`desktop\release\精成电机声学检测系统 Setup 0.1.0.exe`
- 免安装解包目录：`desktop\release\win-unpacked\精成电机声学检测系统.exe`

---

## 运行测试

```powershell
# 1. Rust 侧车单元测试与集成测试（涉及音频硬件资源时建议串行运行）
cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --lib --bin jingchen-backend -- --test-threads=1
cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --tests -- --test-threads=1

# 2. 桌面端进程通信、界面与组件测试
npm --prefix .\desktop test

# 3. Playwright 端到端测试（单 worker 串行运行）
npx --prefix .\desktop playwright test tests/develop-fault-types.spec.cjs --workers=1 --reporter=line
```

---

## 运行时环境变量与业务说明

- **数据与侧车路径**：
  - 默认读取应用目录（或仓库根目录）下的 `data/jingchen.db`（配置库）与 `data/run_v2.db`（运行记录库）。
  - 可通过 `JINGCHEN_BASE_DIR` 指定数据根目录、`APP_DB_PATH` 指定配置数据库路径、`JINGCHEN_BACKEND_PATH` 显式指定 `jingchen-backend.exe` 路径。
- **可选 AI 合格分数阈值**：
  - 在「AI管理」中选择工具链，填写「合格分数阈值（可选）」即可设置 `0` 到 `1` 的有限数值（含 `0` 和 `1`）。数值越高越严格：执行成功且分数有效时，`分数 ≥ 阈值` 判为合格，优先于 AI 返回阈值及普通判定标签；清空后恢复默认策略。保存后对后续新运行生效，历史记录保持原值。
