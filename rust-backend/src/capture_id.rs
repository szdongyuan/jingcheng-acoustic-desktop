//! Persistent identifiers for recordings. Never derive filenames from SNs.
//!
//! Entropy failure is an explicit error, rather than a time/process fallback.
//! Exclusive file creation and database conflict checks remain mandatory even
//! with random IDs; the journal persists these IDs before the first sample.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureIds {
    pub run_id: String,
    pub audio_data_id: String,
}

impl CaptureIds {
    pub fn generate() -> Result<Self, String> {
        Self::with_entropy(|bytes| getrandom::fill(bytes).map_err(|error| error.to_string()))
    }

    fn with_entropy(fill: impl FnOnce(&mut [u8]) -> Result<(), String>) -> Result<Self, String> {
        let mut bytes = [0u8; 32];
        fill(&mut bytes).map_err(|error| format!("cannot allocate capture identifiers: {error}"))?;
        fn identifier(prefix: &str, bytes: &[u8]) -> String {
            use std::fmt::Write;
            let mut output = String::with_capacity(prefix.len() + bytes.len() * 2);
            output.push_str(prefix);
            for byte in bytes { let _ = write!(output, "{byte:02x}"); }
            output
        }
        Ok(Self { run_id: identifier("run-", &bytes[..16]), audio_data_id: identifier("audio-", &bytes[16..]) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_path_safe_and_distinct_even_when_made_at_the_same_time() {
        let first = CaptureIds::generate().unwrap();
        let second = CaptureIds::generate().unwrap();
        assert_ne!(first, second);
        assert!(first.run_id.starts_with("run-"));
        assert!(first.audio_data_id.starts_with("audio-"));
        assert!(first.run_id.bytes().chain(first.audio_data_id.bytes()).all(|c| c.is_ascii_alphanumeric() || c == b'-'));
    }

    #[test]
    fn entropy_failure_never_falls_back_to_collidable_ids() {
        assert!(CaptureIds::with_entropy(|_| Err("source unavailable".into())).unwrap_err().contains("source unavailable"));
    }
}
