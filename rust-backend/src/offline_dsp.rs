//! Process-isolated transforms for long, pinned WAV intervals.
//!
//! Capture publishes an admission generation without waiting on transform
//! work. A worker from any earlier generation loses publication authority,
//! even if a short capture begins and ends between supervisor polls.

use std::fmt;
use std::ops::Range;

use crate::playback_wav::WavInfo;
use crate::vibration::FrequencySummary;

#[cfg(windows)]
use {
    crate::anchored_wav::{AnchoredReadWav, OfflineWavPin},
    std::{
        ffi::OsStr,
        io,
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc, OnceLock,
        },
        time::{Duration, Instant},
    },
};

#[cfg(windows)]
pub(crate) mod protocol;
#[cfg(windows)]
mod restart_lease;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) const CHILD_ARGUMENT: &str = "--offline-dsp-worker-v1";
#[cfg(windows)]
const ISOLATION_MIN_FRAMES: u64 = 262_144;
#[cfg(windows)]
const TRANSFORM_TIMEOUT: Duration = Duration::from_secs(120);
#[cfg(windows)]
const TIMEOUT_MESSAGE: &str = "整窗分析超过进程时间限制";

#[cfg(windows)]
static CAPTURE_ACTIVITY: OnceLock<Arc<AtomicU64>> = OnceLock::new();
#[cfg(windows)]
static OWNER: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static NEXT_JOB: AtomicU64 = AtomicU64::new(1);

/// Only the normal sidecar enables process jobs. Library clients with generic
/// WAV readers can still use the in-process reference computations.
#[cfg(windows)]
pub fn connect_capture_activity(activity: Arc<AtomicU64>) -> Result<(), &'static str> {
    CAPTURE_ACTIVITY
        .set(activity)
        .map_err(|_| "分析进程的录音状态已连接")
}

#[cfg(windows)]
pub fn enter_child_mode_if_requested() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(OsStr::new(CHILD_ARGUMENT)) {
        let code = if args.next().is_none() && protocol::run_child().is_ok() {
            0
        } else {
            1
        };
        std::process::exit(code);
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    Cancelled,
    Capacity,
    Unavailable(String),
    Failed(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("分析已让位给录音或会话变更"),
            Self::Capacity => f.write_str("整窗变换超过受限进程的计算容量"),
            Self::Unavailable(detail) | Self::Failed(detail) => f.write_str(detail),
        }
    }
}

/// The full source geometry and the one frozen lane to measure.
pub(crate) struct Lane {
    pub(crate) info: WavInfo,
    pub(crate) frames: Range<u64>,
    pub(crate) column: u16,
    pub(crate) source_channel: u16,
    pub(crate) gain: f64,
}

#[derive(Default)]
pub(crate) struct Source {
    #[cfg(windows)]
    pin: Option<PinnedSource>,
}

#[cfg(windows)]
struct PinnedSource {
    admission: CaptureAdmission,
    wav: io::Result<OfflineWavPin>,
}

impl Source {
    #[cfg(windows)]
    pub(crate) fn for_pinned(wav: &AnchoredReadWav, frames: u64) -> Self {
        let pin = CAPTURE_ACTIVITY
            .get()
            .filter(|_| frames >= ISOLATION_MIN_FRAMES)
            .map(|activity| PinnedSource {
                admission: CaptureAdmission::new(activity.clone()),
                wav: wav.retain_for_offline_worker(),
            });
        Self { pin }
    }

    pub(crate) fn for_window(&self, frames: u64) -> Option<&Self> {
        #[cfg(windows)]
        {
            (frames >= ISOLATION_MIN_FRAMES && self.pin.is_some()).then_some(self)
        }
        #[cfg(not(windows))]
        {
            let _ = frames;
            None
        }
    }

    pub(crate) fn interrupted(&self) -> bool {
        #[cfg(windows)]
        {
            self.pin
                .as_ref()
                .is_some_and(|source| source.admission.revoked())
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub(crate) fn weighted_leq(
        &self,
        lane: &Lane,
        weighting: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<f64, Error> {
        #[cfg(windows)]
        {
            use protocol::{JobKind, Level, Outcome};
            let kind = match weighting {
                "A" => JobKind::ALeq,
                "C" => JobKind::CLeq,
                _ => return Err(Error::Unavailable("整窗进程不支持此声压级计权".into())),
            };
            let frames = lane.frames.end - lane.frames.start;
            let bytes = crate::record_analysis::weighted_leq::isolated_workspace_bytes(frames)
                .ok_or(Error::Capacity)?;
            match self.calculate(lane, kind, bytes, cancelled)? {
                Outcome::Leq {
                    level: Level::Finite { db },
                } => Ok(db),
                Outcome::Leq {
                    level: Level::NegativeInfinity,
                } => Ok(f64::NEG_INFINITY),
                _ => Err(Error::Unavailable(
                    "整窗进程结果与等效声压级请求不符".into(),
                )),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (lane, weighting, cancelled);
            Err(Error::Capacity)
        }
    }

    pub(crate) fn vibration_spectrum(
        &self,
        lane: &Lane,
        cancelled: &impl Fn() -> bool,
    ) -> Result<FrequencySummary, Error> {
        #[cfg(windows)]
        {
            use protocol::{JobKind, Outcome};
            let frames = lane.frames.end - lane.frames.start;
            let bytes = crate::vibration::isolated_frequency_workspace_bytes(frames)
                .ok_or(Error::Capacity)?;
            match self.calculate(lane, JobKind::VibrationSpectrum, bytes, cancelled)? {
                Outcome::Vibration {
                    dominant_frequency_hz,
                    low_frequency_energy_share,
                } => Ok(FrequencySummary {
                    dominant_frequency_hz,
                    low_frequency_energy_share,
                }),
                _ => Err(Error::Unavailable("整窗进程结果与振动频谱请求不符".into())),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (lane, cancelled);
            Err(Error::Capacity)
        }
    }

    #[cfg(windows)]
    fn calculate(
        &self,
        lane: &Lane,
        kind: protocol::JobKind,
        workspace_bytes: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<protocol::Outcome, Error> {
        use protocol::{Outcome, Request, UnavailableReason, WavGeometry};

        let source = self.pin.as_ref().ok_or(Error::Capacity)?;
        let stopped = || cancelled() || source.admission.revoked();
        let deadline = Instant::now() + TRANSFORM_TIMEOUT;
        let lease = Owner::acquire(&stopped, deadline)?;
        let pin = source
            .wav
            .as_ref()
            .map_err(|error| Error::Failed(format!("无法保留整窗分析所需的 WAV：{error}")))?;
        let file_bytes = pin
            .file_bytes()
            .map_err(|error| Error::Failed(format!("无法确认整窗分析的 WAV 长度：{error}")))?;
        let mut request = Request {
            version: protocol::PROTOCOL_VERSION,
            job_id: format!("{:032x}", NEXT_JOB.fetch_add(1, Ordering::Relaxed)),
            wav_handle: 0,
            geometry: WavGeometry::from_info(lane.info, file_bytes),
            start_frame: lane.frames.start,
            end_frame: lane.frames.end,
            wav_column: lane.column,
            source_channel: lane.source_channel,
            gain_bits: lane.gain.to_bits(),
            kind,
            memory_budget_bytes: workspace_bytes,
        };
        // Reserve separate commit for the executable, pipes and the bounded
        // decoding workspace in addition to the transform's own estimate.
        const PROCESS_OVERHEAD: usize = 32 * 1024 * 1024;
        let limit = usize::try_from(workspace_bytes)
            .ok()
            .and_then(|bytes| bytes.checked_add(PROCESS_OVERHEAD))
            .filter(|&bytes| bytes <= windows::MAX_COMMIT_BYTES)
            .ok_or(Error::Capacity)?;
        let issued = Arc::new(OnceLock::new());
        let encoded_request = Arc::clone(&issued);
        let admission = source.admission.clone();
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(Error::Unavailable(TIMEOUT_MESSAGE.into()));
        }
        let mut worker = windows::spawn(
            pin.clone(),
            lease,
            windows::Limits {
                process_commit_bytes: limit,
                job_commit_bytes: limit,
                timeout,
            },
            move |handle| {
                request.wav_handle = handle;
                let mut bytes = Vec::new();
                protocol::write_request(&mut bytes, &request)?;
                let _ = encoded_request.set(request);
                Ok(bytes)
            },
            move || admission.revoked(),
        )
        .map_err(|error| Error::Failed(format!("无法启动整窗分析：{error}")))?;
        let result = loop {
            if stopped() {
                worker.cancel();
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                worker.cancel();
                return Err(Error::Unavailable(TIMEOUT_MESSAGE.into()));
            }
            if let Some(result) = worker.try_result() {
                break result;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        if stopped() {
            return Err(Error::Cancelled);
        }
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(windows::Failure::Cancelled) => return Err(Error::Cancelled),
            Err(windows::Failure::TimedOut) => {
                return Err(Error::Unavailable(TIMEOUT_MESSAGE.into()));
            }
            Err(error) => return Err(Error::Failed(format!("整窗分析进程失败：{error}"))),
        };
        let expected = issued
            .get()
            .ok_or_else(|| Error::Failed("缺少已发送的整窗分析请求".into()))?;
        let response = protocol::read_response(&mut io::Cursor::new(bytes), expected)
            .map_err(|error| Error::Failed(format!("无法核对整窗分析结果：{error}")))?;
        if stopped() {
            return Err(Error::Cancelled);
        }
        match response.outcome {
            Outcome::Cancelled => Err(Error::Cancelled),
            Outcome::Unavailable {
                reason: UnavailableReason::Capacity,
            } => Err(Error::Capacity),
            Outcome::Unavailable { reason } => Err(Error::Unavailable(reason.to_string())),
            Outcome::Failed { reason } => Err(Error::Failed(reason.to_string())),
            outcome => Ok(outcome),
        }
    }
}

#[cfg(windows)]
struct Owner;

#[cfg(windows)]
impl Owner {
    fn acquire(cancelled: &impl Fn() -> bool, deadline: Instant) -> Result<Self, Error> {
        loop {
            if cancelled() {
                return Err(Error::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Error::Unavailable(TIMEOUT_MESSAGE.into()));
            }
            if OWNER
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(windows)]
impl Drop for Owner {
    fn drop(&mut self) {
        OWNER.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
#[derive(Clone)]
struct CaptureAdmission {
    activity: Arc<AtomicU64>,
    generation: u64,
}

#[cfg(windows)]
impl CaptureAdmission {
    fn new(activity: Arc<AtomicU64>) -> Self {
        let generation = activity.load(Ordering::Acquire);
        Self {
            activity,
            generation,
        }
    }

    fn revoked(&self) -> bool {
        self.generation & 1 == 1 || self.activity.load(Ordering::Acquire) != self.generation
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_capture_revokes_existing_transform_jobs_even_after_capture_has_exited() {
        let activity = Arc::new(AtomicU64::new(10));
        let first = CaptureAdmission::new(activity.clone());
        assert!(!first.revoked());
        activity.store(11, Ordering::Release);
        assert!(first.revoked());
        assert!(CaptureAdmission::new(activity.clone()).revoked());
        activity.store(12, Ordering::Release);
        assert!(first.revoked());
        assert!(!CaptureAdmission::new(activity).revoked());
    }
}
