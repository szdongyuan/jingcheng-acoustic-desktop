# 本地音频依赖补丁

此目录保留上游许可证，构建时通过仓库 `Cargo.toml` 的 `[patch.crates-io]` 使用本地副本；请勿移除该覆盖，否则录音完整性检查和 ASIO 安全构建修复会失效。

* `cpal/`：crates.io CPAL **0.18.2**，上游提交 `e1612d5d98152f8dc2a62e1b51ef7cbf4f7f26b7`，crate SHA-256 `6f02e8d0327b42d3e2e4ab2119af397344eb9fc54a34bf0ddeaa1277af8681f1`，Apache-2.0，见 `cpal/LICENSE`。
* `asio-sys/`：crates.io asio-sys **0.4.0**，同一上游提交，crate SHA-256 `477f1cf5b65679fc2e5422af426f87becba79d1cfa2cd77eff3433e36c8021b9`，Apache-2.0，见 `asio-sys/LICENSE`。本地构建脚本不打印完整进程环境，并修复 Windows SDK 下载/解压。

CPAL 的 Windows 采集扩展为 `StreamTrait::capture_integrity_handle()`。WASAPI/ASIO 输入返回可克隆的句柄，其他后端返回 `None`。`faults()` 和 `warnings()` 分别返回不可清除的原子位图；提权失败是 `REALTIME_PRIORITY_UNAVAILABLE` 警告，不单独判为丢帧。调用者必须在专门的收尾线程释放 stream，等待句柄 `is_quiescent()` 且确认设备释放完成，之后读取最终故障；无句柄、等待超时或任何 fault 均不能报完整。`pause()` 本身不是回调屏障。

`diagnostic()` 返回首个通用错误的原子诊断（`stage`、HRESULT 和两个数值上下文）；在控制或采集工作线程读取并格式化，音频回调本身不做日志或阻塞式错误通知。原生 HRESULT 可能是零（无对应系统码），故障位仍是判定依据。

WASAPI 的 SILENT 包从预分配对齐缓存生成正确格式的静音，不读取系统可能提供的空指针；从第二个包开始的 discontinuity、设备采样位置跳变、错误时间戳和流错误会先原子锁存。对明确选择的固定设备，回调必须在应用队列成功接收整块后调用 `acknowledge_input_block(start, end)`，其中首块 start 为 0、后续区间连续。`clean_through_frames()` 只有在确认序号连续、数据回调完成且 `ReleaseBuffer` 成功后才前进；任何丢块或遗漏确认都会冻结上界。默认设备和 ASIO 返回 `None`。调用方仍须分别核对录音窗口接收完整性、WAV 同步和数据库提交。输入故障不在实时回调里执行用户的错误回调，消费端必须主动检查句柄。

ASIO 的 overload、reset、resync 和运行配置变化先直接锁存；输入回调遇到 `asio_streams` 锁竞争或活动时缓冲大小变化会退出当前采集并锁存故障，不在回调中等待或扩容。回调从 ASIO 有效位读取设备绝对采样位置：缺失位置或时间标志、位置回退/跳跃、配置变化均视为不完整；只忽略位置和缓冲索引均相同的重复回调。`asio-sys` 的 buffer/event 注册表在驱动回调中采用 `try_lock`，竞争时递增全局故障代际；CPAL 句柄检查代际并等待在途分发结束。代际是进程范围，其他流的冲突也可能让录音保守地判为 partial。

这些补丁并不保证 ASIO 运行时全链路无锁无分配：上游事件分发仍创建回调快照，其他共享输出回调及驱动本身也可能阻塞；硬件/驱动可能不报告所有丢帧。需要在目标 WASAPI/ASIO 设备上进行回环、长时和故障注入测试，才能评估实际时效性和完整性。
