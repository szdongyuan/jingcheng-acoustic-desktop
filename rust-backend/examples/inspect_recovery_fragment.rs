//! Inspect a stopped-source `.JCR` fragment without modifying or importing it.

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
    };

    let mut arguments = std::env::args_os().skip(1);
    let Some(path) = arguments.next() else {
        return Err("usage: inspect_recovery_fragment <path-to-JCR>".into());
    };
    if arguments.next().is_some() {
        return Err("provide exactly one recovery file".into());
    }
    // Deny write/delete sharing while reading and do not traverse a final
    // reparse point. This is an inspection, not a recovery authorization.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("recovery target is not an ordinary file".into());
    }
    let inspection = jingchen_backend::recovery_spool::inspect_recovery(&mut file)?;
    let description = inspection.descriptor;
    let digest = inspection
        .digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    println!("format: JCR v{}", description.version);
    println!("fragment: {:?}", description.kind);
    println!("stream generation: {:?}", description.stream_generation);
    println!("sample rate: {} Hz", description.sample_rate);
    println!("source channels: {:?}", description.source_channels);
    println!(
        "frame range: {}..{}",
        description.start_frame,
        description.start_frame + description.frames
    );
    println!("sample values: {}", inspection.sample_count);
    println!("owners: {}", description.owners.len());
    for owner in &description.owners {
        println!(
            "  capture {}: run {:?}, audio {:?}, original manifest {}",
            owner.capture_id,
            owner.run_id,
            owner.audio_data_id,
            if owner.original_manifest.is_some() {
                "present"
            } else {
                "missing"
            }
        );
    }
    if let Some(raw) = description.raw_observation {
        println!(
            "engine commitment state: {:?} (None means unknown)",
            raw.engine_commit_state
        );
        println!(
            "original input block: {}..{}",
            raw.block_start,
            raw.block_start + raw.block_frames
        );
        println!(
            "first software-rejected frame: {:?}",
            raw.first_software_rejected_sample
        );
        println!("backend fault flags: {}", raw.backend_faults);
    }
    println!("container SHA-256: {digest}");
    println!("Integrity check only; this file does not establish complete audio or physical trigger timing.");
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("JCR recovery inspection currently requires Windows.");
    std::process::exit(1);
}
