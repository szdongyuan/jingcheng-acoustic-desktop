//! Read-only inspection of capture journals; no recovery or deletion is done.

use jingchen_backend::capture_manifest::scan_recovery;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let directory = std::env::args_os().nth(1).ok_or("请指定录音清单目录")?;
    let directory = std::fs::canonicalize(directory)?;
    for entry in scan_recovery(&directory)? {
        match entry.manifest {
            Ok(manifest) => {
                println!("清单：{}", entry.path.display());
                if let Some(coverage) = &manifest.candidate_coverage {
                    println!("状态：{:?}；候选包络目标 {} 帧；业务窗口目标 {} 帧；接收 {}，写入 {}，已确认同步 {} 帧",
                        manifest.phase, manifest.expected_frames, coverage.business_target_frames,
                        manifest.received_frames, manifest.written_frames, manifest.durable_frames);
                    println!("候选附着帧：{}..={}；流代数 {}；原始 QPC {}/{}；该范围仅在记录的模型假设下成立，物理时序未验证",
                        coverage.earliest_attach, coverage.latest_attach, coverage.stream_generation,
                        coverage.trigger_qpc_ticks, coverage.trigger_qpc_frequency_hz);
                } else {
                    println!(
                        "状态：{:?}；目标 {} 帧；接收 {}，写入 {}，已确认同步 {} 帧",
                        manifest.phase,
                        manifest.expected_frames,
                        manifest.received_frames,
                        manifest.written_frames,
                        manifest.durable_frames
                    );
                }
                println!("WAV：{}", manifest.wav_path.display());
                match entry.wav_header_validation {
                    Some(Ok(())) => println!("WAV 头和文件长度通过检查；音频数据及其摘要尚未核验"),
                    Some(Err(error)) => println!("需要人工恢复：{error}"),
                    None => println!("清单未确认 WAV 头持久化；请保留文件并人工检查"),
                }
                if entry.staging {
                    println!("这是中断更新留下的暂存清单，未自动采用。");
                }
            }
            Err(error) => println!("清单无法读取，已保留 {}：{error}", entry.path.display()),
        }
    }
    Ok(())
}
