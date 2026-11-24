# 精诚电机 - 声学检测系统

基于 **Electron 39 + React 19 + TypeScript + Rust (`jingchen-backend` / CPAL)** 的电机声学与振动工业检测桌面应用（已完成从原版 PyQt6 架构的全量重构）。

## 目录结构

- `desktop/`：Electron 主进程、Preload IPC 桥、React 19 工业精密浅灰界面、TypeScript 类型检查与 Playwright／Node 测试。
- `rust-backend/`：Rust 侧车后端（CPAL WASAPI/ASIO 音频采集与实时前缀完整性校验、DSP 声学／振动计算、S7 PLC 控制、SQLite 配置与运行库读写、Excel/ZIP 导出、本地 AI 执行与回放），内含自研补丁 `vendor/cpal`。
- `assets/`：应用图标及静态品牌资源。
- `scripts/`：独立硬件验收及已删音频保守恢复脚本（仅依赖 Python 3.12+ 标准库）。
- `MIGRATION.md` & `desktop/README.md`：重构功能清单、Windows 构建环境要求与验收命令说明。

## 开发、构建与测试

在仓库根目录启动 PowerShell，设置 `LIBCLANG_PATH`（LLVM `libclang.dll` 目录）与 `CPAL_ASIO_DIR`（ASIO SDK 根目录）后执行：

```powershell
# 1. 构建与测试 Rust 侧车（含 WASAPI / ASIO）
cargo build --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio
cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --lib --bin jingchen-backend
cargo test --locked --manifest-path .\rust-backend\Cargo.toml --features production-audio --tests

# 2. 构建、单元测试与端到端验收桌面端（含真实董源声卡的测试务必单 worker 串行运行）
npm --prefix .\desktop ci
npm --prefix .\desktop run build
npm --prefix .\desktop test
npx --prefix .\desktop playwright test tests/develop-fault-types.spec.cjs tests/develop-dongyuan.spec.cjs tests/develop-full-random-e2e.spec.cjs --workers=1 --reporter=line
```

## 业务说明

### 可选 AI 合格分数阈值

在「AI管理」中选择工具链，填写「合格分数阈值（可选）」即可设置 0 到 1 的有限数值（包含 0 和 1）。数值越高越严格：执行成功且分数有效时，分数 ≥ 阈值为合格；此设置优先于 AI 返回的阈值及普通判定标签。清空后恢复 AI 返回阈值（缺失或无效时默认 0.5）及原有标签策略。该设置对使用此工具链的配置生效，保存在工具链参数中；保存后从下一次运行开始使用，已开始的运行和历史记录保持原值。
