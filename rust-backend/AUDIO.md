# Rust 音频采集与验证

Rust 录音库使用 CPAL 的 Windows WASAPI 和 ASIO 后端。它提供独立的采集、样本窗口、恢复清单和 WAV 存储接口，目前尚未接入 Electron 的生产测试流程，也没有自动提交录音数据库或最终产品判定。Python 旧版仍是当前完整测试流程。

恢复清单检查应在录音停止后运行。旧的单次扫描最多遍历 4096 个目录项、读取 256 个候选清单和 8 MiB 的清单字节；分页扫描器可继续遍历更大的目录，但结果不是文件系统快照，且不自动恢复或提交任何文件。

本机 Dongyuan 输入在旧 sounddevice 和 CPAL 中的设备名称完全相同，均为 `麦克风 (Dongyuan 6CH Microphone/Line ADC)`；Host API 名称分别是 `Windows WASAPI` 和 `WASAPI`。新端保存 CPAL 设备 ID 和旧库兼容的设备信息；旧记录、跨机器或失效绑定必须由用户显式重新选择设备并确认校准，不能自动猜测。同名候选也不能自动绑定。ASIO 的 CPAL ID 是驱动名称，不能单凭它证明物理声卡身份。

## 构建

基础构建支持 WASAPI。`production-audio` 同时启用 ASIO 和 CPAL 的 `realtime` 音频线程优先级支持；ASIO 构建需要与目标架构匹配的 Steinberg ASIO SDK、LLVM/libclang 和 MSVC C++ 工具链。例如，在已安装 SDK 和 LLVM 的 PowerShell 开发环境中：

```powershell
$env:CPAL_ASIO_DIR = 'C:\path\to\ASIOSDK'
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
cargo build --features production-audio
```

实际 ASIO 可用性取决于已安装的设备驱动和硬件。仅构建 WASAPI 不代表 ASIO 功能可用。`vendor/cpal` 为 CPAL 0.18.2 的本地补丁，包含 WASAPI 静音包、输入完整性锁存与固定设备包截止帧，以及 ASIO 故障跟踪；`vendor/asio-sys` 包含构建和故障跟踪修补。上游和驱动仍可能无法报告所有物理丢帧。

## 流程和完整性

- CPAL 数据回调只转换并复制到预分配、有界的内存队列，不写磁盘也不访问 Electron/IPC。采集线程按绝对样本序号裁切共享流，允许多个窗口重叠；每个 WAV 独立写线程，默认每约两秒同步音频及 WAV 头。库层会为未同步的实时块保留有界副本，源块尚未被全部窗口接收时保留原块；队列耗尽、写入失败和设备故障按未完成处理。数据仍在内存时，断电或进程强退会丢失它，且生产恢复流程尚未接通。
- 为限制单次处理的内存量，预分配的单个回调块按转换后的 f32 样本最多 4 MiB，整个输入池最多 512 MiB。超出单块预算的设备配置会明确拒绝；实际回调超过配置的帧数时会锁存故障、保留此前队列并报告未完成，不截断后冒充完整数据。这个限制可能不适合高通道、大驱动块的设备；它也不控制驱动实际回调大小，更不构成处理时限保证。董源 6 通道、8192 帧的配置为 196,608 字节。
- `AudioReceived` 表示该窗口目标帧已接收，`DurableProgress` 和 `AudioDurable` 表示普通 WAV 的同步状态；使用恢复清单的录音则发出带清单路径的 `JournaledProgress`、`JournaledDurable` 或 `JournaledPartial`。清单和 WAV 都同步后才报告对应的 journaled 进度或终态。这些事件均不代表数据库记录已经提交。
- 已同步前缀在相同帧数下的摘要不可替换；终态只接受相同报告和摘要的幂等重放。收尾命令携带任何失败原因时按 partial 处理，空原因有明确诊断；过长原因会报错并保留 partial。已完成后收到冲突收尾命令会返回错误，既有文件不会被覆盖或重新分类。
- 固定 WASAPI 设备的短窗口可在其全部帧进入写队列、CPAL 已校验并释放对应输入包、无已知故障且 WAV 同步成功后提前确认 WAV；其他会话继续录音。ASIO 目前没有同等包级确认，短窗口须等待共享流停采并通过回调退出屏障。手动中止、溢出、磁盘错误、关闭超时和未确认连续性均产生 partial；CPAL 线程提权失败只产生性能告警，实际丢帧仍是故障。
- 触发时刻质量与窗口边界在首个样本写入前写入清单。真实 CPAL 输入的时钟映射误差尚未量化：WASAPI 估计值标记 `UnverifiedCaptureClock`，无法使用可信时间戳的情况标记 `CallbackBoundary`；ASIO 合成时间戳不用于精确对齐。它们不能自动通过时间校验或写入旧音频表。此前 Dongyuan 一次运行中后挂窗口的软件估计约晚 0.014 ms，当时的代码将它标记为 `EstimatedCaptureClock`；复审后发现调度误差无上界，这个数字不能证明实际触发精度。启动首窗的 `CallbackBoundary` 曾晚约 26.096 ms。
- `qpc_alignment` 可用整数将本机触发 QPC 与 WASAPI 包首的 100 ns QPC 计算成候选帧范围，明确报告可能跨包的边界；默认关闭的预触发 worker 实验会使用该计算，但尚未接入生产会话，也不能跨机器或跨开机比较。QPC 量化范围不涵盖驱动、模拟采集、PLC 传输或事件处理前的未知延迟，不能自行作为硬件校准证据。
- 接入方关闭进程前必须在工作线程调用 `CpalCaptureWorker::shutdown(timeout)`，检查源回调已退出、所有 writer 已完成并处理返回事件，再等待数据库事务落盘；超时可以继续等待，不能确认安全关闭。仅依赖对象析构或进程强退不能保证 writer 收尾，周期 checkpoint 是崩溃后的恢复前缀而非最终完成确认。
- 停流后的实验性 `.JCR` 恢复片段使用目录句柄独占建档，包含原始 f32 位模式、帧范围、通道和调用方提供的会话上下文；同步后会从同一持锁句柄读回并校验摘要。新版原始块会声明是否已提交给采集引擎，v1 原始块缺少该状态时一律视为未知，其 owner 字段只作诊断，跨进程重新打开后也不能据此重放、释放或完成业务。文件中的声明本身不能证明来源，必须与冻结的 worker 状态核对。不完整文件保留供检查，失败不会形成可释放内存的回执。单个片段和元数据有固定上限，大块必须拆分并在完整核对全部片段后才能确认；目前尚未成为生产恢复流程，也不等于完整录音或时钟校准。

## Dongyuan 实机验证

这些命令会选择名称包含 `Dongyuan` 的 WASAPI 输入，创建临时 WAV，并检查头部、六通道、48 kHz、帧数及数据长度。成功时删除临时目录；失败时保留目录以便检查部分录音：

```powershell
# 1 秒窗口 + 0.45 秒后附着的 3 秒窗口，以及手动停止 partial
cargo run --features production-audio --example dongyuan_capture_check

# 30 秒连续录音，验证接收、写入、持久化和中途 checkpoint
cargo run --features production-audio --example dongyuan_capture_check -- --long

# 120 秒连续录音；遇到故障会保留临时部分 WAV
cargo run --features production-audio --example dongyuan_capture_check -- --long120

# 录音与恢复清单联合验证；120 秒模式每约两秒同步一次
cargo run --features production-audio --example dongyuan_capture_check -- --journaled
cargo run --features production-audio --example dongyuan_capture_check -- --journaled30
cargo run --features production-audio --example dongyuan_capture_check -- --journaled120

# 保持固定 WASAPI 流预热，连续录制并退役两个独立窗口
cargo run --features production-audio --example dongyuan_capture_check -- --prewarm

# 八个重叠六通道窗口；停流后核对各清单摘要及共有帧
cargo run --features production-audio --example dongyuan_capture_check -- --overlap-stress
cargo run --features production-audio --example dongyuan_capture_check -- --overlap-stress --cpu-load

# 预触发环与单独历史回填诊断；失败时保留部分文件和收到的源样本
cargo run --features production-audio --example dongyuan_pretrigger_probe
cargo run --features production-audio --example dongyuan_history_capture_check
# 直接验证默认关闭的 worker 预触发实验；诊断文件会保留在新临时目录
cargo run --features production-audio --example dongyuan_worker_pretrigger_check
# 库层候选包络逐帧对照；仅验证人为假设下的样本与落盘一致性
cargo run --features production-audio --example dongyuan_candidate_envelope_check

# 只读检查恢复清单；不会修改或自动导入 WAV
cargo run --example inspect_capture_recovery -- 'C:\path\to\recordings'

# 单独检查一个实验性 JCR 片段的结构和摘要；不会导入、删除或认定录音完整
cargo run --example inspect_recovery_fragment -- 'C:\path\to\RECOV001.JCR'
```

2026-11-16 在本机 Dongyuan WASAPI 六通道、48 kHz 上，部分 30 秒测试的目标、接收、写入与最终持久化均为 1,440,000 帧；适度后台 CPU 和并发编译负载下也曾达到相同帧数，产生 14 个中途 checkpoint。随后一次 30 秒复测触发 `STREAM_ERROR`，当时没有足够诊断定位；加入阶段与错误码后，120 秒带负载复测在约 80.46 秒再次失败：`GetNextPacketSize` 返回 `0x88890004`（`AUDCLNT_E_DEVICE_INVALIDATED`），并以 partial 保存 3,857,760 帧。该错误表明 Windows 音频端点失效，不能单凭错误码确定设备被拔出、重配置或其他具体原因；**录音链路尚未通过验收**。测试设备未连接麦克风：这些验证覆盖软件报告、帧数、文件结构与落盘，不能证明实际物理波形、声卡内部缓冲或硬件丢帧完全无误。ASIO 实机和带已知信号的长时间回环测试仍待目标设备验证。

之后使用带恢复清单的写入链路完成一次 120 秒复测：目标及持久化均为 5,760,000 帧，产生 58 次检查点；首窗时钟为 `CallbackBoundary`。另一轮同时运行一个 CPU 负载线程，目标、接收、写入和同步均为 5,760,000 帧，共 59 次检查点。这些通过不能解释或消除前次端点失效，也不证明物理波形完整。

一次随后的 30 秒试录在首个检查点误报清单校验错误并按 partial 停止。原因是旧构建的 JSON 浮点解析未精确往返，清单原始字节本身并未损坏；WAV 保留了 94,560 帧，但清单尚未确认其同步前缀。启用精确解析并改为校验原始清单字节后，30 秒复测的接收、写入和同步均为 1,440,000 帧，共 14 次检查点；又一次带 CPU 负载的 120 秒复测均为 5,760,000 帧，共 58 次检查点。该轮冷启动首窗估计晚约 92 ms，不能自动通过触发时间校验。

固定 WASAPI 预热流的两次连续窗口均写入 48,000 帧，分别约 1.09 秒完成；一次标记 `UnverifiedCaptureClock`，另一次回退到 `CallbackBoundary`。这两种时间质量仍不允许自动通过业务时间校验。

加入实时块保留后，八个重叠的 5 秒六通道窗口在单线程 CPU 负载下均接收、写入并同步 240,000 帧，每窗至少完成 2 次检查点；七对共有区间合计 1,571,282 帧逐位一致，全部 WAV 的数据区摘要与各自清单一致。另一轮 120 秒带同样负载的录音接收、写入和同步均为 5,760,000 帧，完成 58 次检查点，摘要一致；首窗软件估计晚约 15.042 ms，标记 `EstimatedLateStart`。这些有限测试没有连接麦克风，不能证明物理波形和触发时序，也不解释此前的设备端点失效。

针对 QPC 的两轮探针在旧 CPAL 回调时间实现中分别发现 16/50、10/50 个包的回调时间不可用或早于包时间；改为直接读取同一 QPC 时钟后，一轮 50/50 可用。这只验证软件时间戳的基本一致性，不能证明模拟采集或外部触发的物理精度。
