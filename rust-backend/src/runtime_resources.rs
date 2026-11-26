//! Admission for sidecar operations that share the driver or storage.
//! A lease covers the operation's lifetime. The mutex is held only while
//! admitting or releasing work and is never used by an audio callback.

#[cfg(windows)]
use std::collections::BTreeSet;
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use std::time::Instant;

#[cfg(all(windows, not(test)))]
use jingchen_backend::audio_process_lease::{RecordingStorageLease, RecordingStorageLeaseError};

#[cfg(all(windows, not(test)))]
type StorageGuard = RecordingStorageLease;
// Unit tests exercise the exact shared-owner lifecycle without touching the
// production system-wide event used by another application instance.
#[cfg(all(windows, test))]
type StorageGuard = ();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Work {
    Capture,
    #[cfg(windows)]
    ResidentCapture,
    #[cfg(all(windows, feature = "production-audio"))]
    DevelopArm,
    DeviceScan,
    NetworkDeviceScan,
    DyblueEndpointsWrite,
    DeviceChange,
    Playback,
    #[cfg(windows)]
    DevelopPlayback,
    CalibrationSave,
    Storage,
    #[cfg(windows)]
    AnalysisCommit,
    #[cfg(windows)]
    FactoryAnalysisCommit,
    #[cfg(windows)]
    RunJudgmentCommit,
    DatabaseRead,
    #[cfg(windows)]
    PackageIo,
}

#[derive(Default)]
struct State {
    capture: bool,
    #[cfg(windows)]
    resident_captures: usize,
    #[cfg(windows)]
    capture_started: Option<Instant>,
    #[cfg(all(windows, feature = "production-audio"))]
    develop_armed: bool,
    #[cfg(windows)]
    develop_playback: bool,
    #[cfg(windows)]
    resident_storage: Option<Arc<StorageGuard>>,
    driver: Option<Work>,
    network: Option<Work>,
    storage: bool,
    calibration_save: bool,
    #[cfg(windows)]
    analysis_commit: bool,
    #[cfg(windows)]
    analysis_storage: Option<Arc<StorageGuard>>,
    #[cfg(windows)]
    judgment_commit: bool,
    #[cfg(windows)]
    judgment_storage: Option<Arc<StorageGuard>>,
    readers: usize,
    #[cfg(windows)]
    package_io: bool,
}

impl State {
    fn capturing(&self) -> bool {
        #[cfg(windows)]
        if self.resident_captures != 0 {
            return true;
        }
        self.capture
    }
}

#[cfg(windows)]
#[derive(Default)]
struct RunFileLocks {
    playing: BTreeSet<String>,
    deleting: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct RuntimeResources {
    state: Mutex<State>,
    #[cfg(windows)]
    result_writers: Mutex<BTreeSet<String>>,
    #[cfg(windows)]
    run_file_locks: Mutex<RunFileLocks>,
    #[cfg(all(windows, feature = "production-audio"))]
    resident_sources: Arc<crate::develop_resident_actor::ResidentFleet>,
    #[cfg(windows)]
    ai_registry_generation: AtomicU64,
    #[cfg(windows)]
    capture_activity: Arc<AtomicU64>,
}

pub(crate) struct Lease {
    resources: Arc<RuntimeResources>,
    work: Work,
    #[cfg(windows)]
    recording_storage: Option<Arc<StorageGuard>>,
}

#[cfg(windows)]
pub(crate) struct RunResultLease<'a> {
    resources: &'a RuntimeResources,
    run_id: String,
}

#[cfg(windows)]
pub(crate) struct OwnedPlaybackRunLease {
    resources: Arc<RuntimeResources>,
    run_id: String,
}

#[cfg(windows)]
pub(crate) struct RunDeleteLease<'a> {
    resources: &'a RuntimeResources,
    run_ids: Vec<String>,
}

type RpcError = (&'static str, String);

#[cfg(all(windows, not(test)))]
fn acquire_storage_guard() -> Result<Arc<StorageGuard>, RpcError> {
    RecordingStorageLease::try_acquire()
        .map(Arc::new)
        .map_err(|error| {
            let code = match error {
                RecordingStorageLeaseError::Busy => "STORAGE_BUSY",
                RecordingStorageLeaseError::Unavailable(_) => "STORAGE_UNAVAILABLE",
            };
            (code, error.to_string())
        })
}

#[cfg(all(windows, test))]
fn acquire_storage_guard() -> Result<Arc<StorageGuard>, RpcError> {
    Ok(Arc::new(()))
}

#[cfg(windows)]
pub(crate) fn lower_current_thread_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        THREAD_PRIORITY_BELOW_NORMAL,
    };
    // SAFETY: the pseudo-handle names the live caller. Background mode
    // configures CPU and I/O priority for this thread alone.
    unsafe {
        let thread = GetCurrentThread();
        if SetThreadPriority(thread, THREAD_MODE_BACKGROUND_BEGIN) == 0 {
            let _ = SetThreadPriority(thread, THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}

#[cfg(windows)]
pub(crate) struct BackgroundIo(bool);

#[cfg(windows)]
impl BackgroundIo {
    pub(crate) fn enter() -> Self {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // The guard is only used during one synchronous worker operation.
        Self(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } != 0)
    }
}

#[cfg(windows)]
impl Drop for BackgroundIo {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_END,
        };
        if self.0 {
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
        }
    }
}

impl RuntimeResources {
    #[cfg(windows)]
    pub(crate) fn lock_run_for_playback(
        self: &Arc<Self>,
        run_id: &str,
    ) -> Result<OwnedPlaybackRunLease, RpcError> {
        let mut locks = self
            .run_file_locks
            .lock()
            .map_err(|_| ("BACKEND_ERROR", "运行文件资源不可用".into()))?;
        if locks.deleting.contains(run_id) {
            return Err(("RUN_DELETE_BUSY", "所选运行正在删除，请稍后重试".into()));
        }
        // A second guard for the same ID must not clear the first guard's lock.
        if !locks.playing.insert(run_id.to_owned()) {
            return Err(("PLAYBACK_BUSY", "请先停止当前播放".into()));
        }
        Ok(OwnedPlaybackRunLease {
            resources: Arc::clone(self),
            run_id: run_id.into(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn lock_runs_for_delete(
        &self,
        run_ids: &[String],
    ) -> Result<RunDeleteLease<'_>, RpcError> {
        let mut locks = self
            .run_file_locks
            .lock()
            .map_err(|_| ("BACKEND_ERROR", "运行文件资源不可用".into()))?;
        if run_ids.iter().any(|id| locks.playing.contains(id)) {
            return Err((
                "PLAYBACK_BUSY",
                "所选运行正在回放录音，请先停止回放后再删除".into(),
            ));
        }
        if run_ids.iter().any(|id| locks.deleting.contains(id)) {
            return Err(("RUN_DELETE_BUSY", "所选运行正在删除，请稍后重试".into()));
        }
        locks.deleting.extend(run_ids.iter().cloned());
        Ok(RunDeleteLease {
            resources: self,
            run_ids: run_ids.to_vec(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn is_develop_armed(&self) -> bool {
        #[cfg(feature = "production-audio")]
        {
            self.state.lock().map_or(true, |state| state.develop_armed)
        }
        #[cfg(not(feature = "production-audio"))]
        {
            false
        }
    }

    #[cfg(windows)]
    pub(crate) fn protect_run_result(&self, run_id: &str) -> Result<RunResultLease<'_>, RpcError> {
        let mut writers = self
            .result_writers
            .lock()
            .map_err(|_| ("BACKEND_ERROR", "运行结果资源不可用".into()))?;
        if !writers.insert(run_id.to_owned()) {
            return Err(("RUN_RESULT_BUSY", "这条运行的结果正在登记或回传".into()));
        }
        Ok(RunResultLease {
            resources: self,
            run_id: run_id.into(),
        })
    }

    #[cfg(all(windows, feature = "production-audio"))]
    pub(crate) fn resident_sources(&self) -> Arc<crate::develop_resident_actor::ResidentFleet> {
        Arc::clone(&self.resident_sources)
    }

    pub(crate) fn begin(self: &Arc<Self>, work: Work) -> Result<Lease, RpcError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ("BACKEND_ERROR", "资源状态不可用".into()))?;
        #[cfg(windows)]
        if state.develop_playback
            && matches!(
                work,
                Work::Capture | Work::DeviceScan | Work::DeviceChange | Work::Playback
            )
        {
            return Err(("BACKEND_BUSY", "设备正在使用，请稍后重试".into()));
        }
        #[cfg(all(windows, feature = "production-audio"))]
        if (state.develop_armed
            && matches!(
                work,
                Work::DevelopArm
                    | Work::Capture
                    | Work::DeviceScan
                    | Work::NetworkDeviceScan
                    | Work::DyblueEndpointsWrite
                    | Work::DeviceChange
                    | Work::Playback
            ))
            || (work == Work::DevelopArm
                && (state.driver.is_some()
                    || state.storage
                    || state.network.is_some()
                    || state.develop_playback))
        {
            return Err((
                "FACTORY_DEVICE_BUSY",
                "工位或音频设备正在使用，请先结束相关操作".into(),
            ));
        }
        #[cfg(windows)]
        if work == Work::ResidentCapture && state.resident_captures != 0 {
            if state.resident_storage.is_none() {
                return Err((
                    "STORAGE_UNAVAILABLE",
                    "驻留录音的跨进程存储保护不可用".into(),
                ));
            }
            state.resident_captures = state
                .resident_captures
                .checked_add(1)
                .ok_or(("BACKEND_ERROR", "驻留录音资源计数溢出".into()))?;
            return Ok(Lease {
                resources: Arc::clone(self),
                work,
                recording_storage: None,
            });
        }
        #[cfg(windows)]
        let shared_during_capture = matches!(
            work,
            Work::FactoryAnalysisCommit | Work::RunJudgmentCommit | Work::DevelopPlayback
        ) && state.resident_captures != 0;
        #[cfg(not(windows))]
        let shared_during_capture = false;
        if state.capturing() && !shared_during_capture {
            return Err((
                "CAPTURE_BUSY",
                "录音正在占用设备和存储，请在录音保存后重试".into(),
            ));
        }
        let capture_start = work == Work::Capture;
        #[cfg(windows)]
        let capture_start = capture_start || work == Work::ResidentCapture;
        #[cfg(windows)]
        let resident_during_commit =
            work == Work::ResidentCapture && (state.analysis_commit || state.judgment_commit);
        // Calibration capture uses the capture slot and applying a managed
        // measurement uses DeviceChange. Other calibration saves reserve
        // storage without a driver slot. Neither native scans nor unrelated
        // storage work contend with TCP discovery.
        let network_work = matches!(work, Work::NetworkDeviceScan | Work::DyblueEndpointsWrite);
        if (network_work
            && (state.network.is_some()
                || state.driver == Some(Work::DeviceChange)
                || state.calibration_save))
            || (work == Work::DyblueEndpointsWrite && state.driver == Some(Work::DeviceScan))
            || (state.network.is_some()
                && (capture_start || matches!(work, Work::DeviceChange | Work::CalibrationSave)))
            || (state.network == Some(Work::DyblueEndpointsWrite) && work == Work::DeviceScan)
        {
            return Err(("RESOURCE_BUSY", "网口设备正在扫描或更新，请稍后重试".into()));
        }
        if capture_start {
            #[cfg(windows)]
            if (state.analysis_commit || state.judgment_commit) && !resident_during_commit {
                return Err((
                    "ANALYSIS_COMMIT_PENDING",
                    "录音前正在完成一项分析或判定登记".into(),
                ));
            }
            #[cfg(windows)]
            let blocked_storage = state.storage && !resident_during_commit;
            #[cfg(not(windows))]
            let blocked_storage = state.storage;
            if state.driver.is_some() || blocked_storage || state.readers != 0 {
                return Err(("BACKEND_BUSY", "设备或存储正在使用，请稍后开始录音".into()));
            }
        }
        match work {
            #[cfg(windows)]
            Work::DevelopPlayback if state.develop_playback => {
                return Err(("PLAYBACK_BUSY", "请先停止当前播放".into()));
            }
            #[cfg(windows)]
            Work::DevelopPlayback if state.driver.is_some() => {
                return Err(("BACKEND_BUSY", "设备正在使用，请稍后重试".into()));
            }
            Work::DeviceScan | Work::DeviceChange | Work::Playback if state.driver.is_some() => {
                return Err(("BACKEND_BUSY", "设备正在使用，请稍后重试".into()));
            }
            Work::DeviceChange | Work::Playback | Work::Storage | Work::CalibrationSave
                if state.storage =>
            {
                return Err(("BACKEND_BUSY", "已有存储任务正在执行".into()));
            }
            #[cfg(windows)]
            Work::AnalysisCommit | Work::FactoryAnalysisCommit | Work::RunJudgmentCommit
                if state.storage =>
            {
                return Err(("BACKEND_BUSY", "已有存储任务正在执行".into()));
            }
            #[cfg(windows)]
            Work::PackageIo if state.package_io => {
                return Err(("BACKEND_BUSY", "已有配置包文件任务正在执行".into()));
            }
            _ => {}
        }
        // The global storage token is independent of the native driver token.
        // A failed acquisition leaves all in-process slots unchanged.
        #[cfg(windows)]
        let mut recording_storage = if resident_during_commit {
            // The commit already owns the cross-process event. Cloning its
            // in-process owner cannot admit another process, and preserves
            // the event until both commit and all resident windows finish.
            Some(Arc::clone(
                state
                    .analysis_storage
                    .as_ref()
                    .or(state.judgment_storage.as_ref())
                    .ok_or((
                        "STORAGE_UNAVAILABLE",
                        "分析或判定提交的跨进程存储保护不可用".into(),
                    ))?,
            ))
        } else if shared_during_capture && work != Work::DevelopPlayback {
            // Completed runs can commit analysis or manual judgment while another
            // resident window records. Both owners share the cross-process lease.
            Some(Arc::clone(state.resident_storage.as_ref().ok_or((
                "STORAGE_UNAVAILABLE",
                "驻留录音的跨进程存储保护不可用".to_string(),
            ))?))
        } else if capture_start
            || matches!(
                work,
                Work::DeviceChange
                    | Work::Storage
                    | Work::CalibrationSave
                    | Work::AnalysisCommit
                    | Work::FactoryAnalysisCommit
                    | Work::RunJudgmentCommit
            )
        {
            Some(acquire_storage_guard()?)
        } else {
            None
        };
        match work {
            #[cfg(windows)]
            Work::DevelopPlayback => state.develop_playback = true,
            Work::Capture => {
                state.capture = true;
                #[cfg(windows)]
                {
                    state.capture_started = Some(Instant::now());
                    self.capture_activity.fetch_add(1, Ordering::AcqRel);
                }
            }
            #[cfg(windows)]
            Work::ResidentCapture => {
                state.resident_captures = 1;
                state.resident_storage = recording_storage.take();
                state.capture_started = Some(Instant::now());
                self.capture_activity.fetch_add(1, Ordering::AcqRel);
            }
            #[cfg(all(windows, feature = "production-audio"))]
            Work::DevelopArm => state.develop_armed = true,
            Work::DeviceScan => state.driver = Some(work),
            Work::NetworkDeviceScan | Work::DyblueEndpointsWrite => state.network = Some(work),
            Work::DeviceChange | Work::Playback => {
                state.driver = Some(work);
                state.storage = true;
            }
            Work::CalibrationSave => {
                state.calibration_save = true;
                state.storage = true;
            }
            Work::Storage => state.storage = true,
            #[cfg(windows)]
            Work::AnalysisCommit | Work::FactoryAnalysisCommit => {
                state.storage = true;
                state.analysis_commit = true;
                state.analysis_storage = recording_storage.as_ref().cloned();
            }
            #[cfg(windows)]
            Work::RunJudgmentCommit => {
                state.storage = true;
                state.judgment_commit = true;
                state.judgment_storage = recording_storage.as_ref().cloned();
            }
            Work::DatabaseRead => state.readers += 1,
            #[cfg(windows)]
            Work::PackageIo => state.package_io = true,
        }
        Ok(Lease {
            resources: Arc::clone(self),
            work,
            #[cfg(windows)]
            recording_storage,
        })
    }

    pub(crate) fn storage_busy(&self) -> bool {
        self.state
            .lock()
            .map_or(true, |state| state.storage || state.capturing())
    }

    pub(crate) fn capture_active(&self) -> bool {
        self.state.lock().map_or(true, |state| state.capturing())
    }

    #[cfg(windows)]
    pub(crate) fn capture_activity(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.capture_activity)
    }

    #[cfg(windows)]
    pub(crate) fn capture_generation(&self) -> u64 {
        self.capture_activity.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    pub(crate) fn capture_started_at(&self, generation: u64) -> Option<Instant> {
        let state = self.state.lock().ok()?;
        (self.capture_generation() == generation)
            .then_some(state.capture_started)
            .flatten()
    }

    #[cfg(windows)]
    pub(crate) fn ai_registry_generation(&self) -> u64 {
        self.ai_registry_generation.load(Ordering::Acquire)
    }

    #[cfg(windows)]
    pub(crate) fn invalidate_ai_registry(&self) {
        self.ai_registry_generation.fetch_add(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
impl Drop for RunResultLease<'_> {
    fn drop(&mut self) {
        self.resources
            .result_writers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.run_id);
    }
}

#[cfg(windows)]
impl Drop for OwnedPlaybackRunLease {
    fn drop(&mut self) {
        self.resources
            .run_file_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .playing
            .remove(&self.run_id);
    }
}

#[cfg(windows)]
impl Drop for RunDeleteLease<'_> {
    fn drop(&mut self) {
        let mut locks = self
            .resources
            .run_file_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for run_id in &self.run_ids {
            locks.deleting.remove(run_id);
        }
    }
}

impl Lease {
    /// Retire conflicting native owners off the dispatcher. Develop review
    /// preserves attached residents and leaves all armed sources in place.
    #[cfg(windows)]
    pub(crate) fn prepare_driver(&self) -> Result<(), RpcError> {
        debug_assert!(matches!(
            self.work,
            Work::DeviceScan | Work::DeviceChange | Work::Playback | Work::DevelopPlayback
        ));
        #[cfg(feature = "production-audio")]
        match self.work {
            Work::DevelopPlayback if self.resources.is_develop_armed() => {}
            Work::DevelopPlayback => self.resources.resident_sources.retire_unused_bounded()?,
            _ => self.resources.resident_sources.retire_idle()?,
        }
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // No operation code runs under this mutex.
        let mut state = self
            .resources
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        #[cfg(windows)]
        drop(self.recording_storage.take());
        match self.work {
            #[cfg(windows)]
            Work::DevelopPlayback => state.develop_playback = false,
            Work::Capture => {
                state.capture = false;
                #[cfg(windows)]
                {
                    state.capture_started = None;
                    self.resources
                        .capture_activity
                        .fetch_add(1, Ordering::AcqRel);
                }
            }
            #[cfg(windows)]
            Work::ResidentCapture => {
                state.resident_captures -= 1;
                if state.resident_captures == 0 {
                    state.capture_started = None;
                    drop(state.resident_storage.take());
                    self.resources
                        .capture_activity
                        .fetch_add(1, Ordering::AcqRel);
                }
            }
            #[cfg(all(windows, feature = "production-audio"))]
            Work::DevelopArm => state.develop_armed = false,
            Work::DeviceScan => state.driver = None,
            Work::NetworkDeviceScan | Work::DyblueEndpointsWrite => state.network = None,
            Work::DeviceChange | Work::Playback => {
                state.driver = None;
                state.storage = false;
            }
            Work::CalibrationSave => {
                state.calibration_save = false;
                state.storage = false;
            }
            Work::Storage => state.storage = false,
            #[cfg(windows)]
            Work::AnalysisCommit | Work::FactoryAnalysisCommit => {
                state.storage = false;
                state.analysis_commit = false;
                drop(state.analysis_storage.take());
            }
            #[cfg(windows)]
            Work::RunJudgmentCommit => {
                state.storage = false;
                state.judgment_commit = false;
                drop(state.judgment_storage.take());
            }
            Work::DatabaseRead => state.readers -= 1,
            #[cfg(windows)]
            Work::PackageIo => state.package_io = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dyblue_scan_is_independent_of_native_driver_scans_but_excludes_endpoint_edits() {
        let resources = Arc::new(RuntimeResources::default());
        let native = resources.begin(Work::DeviceScan).unwrap();
        let network = resources.begin(Work::NetworkDeviceScan).unwrap();
        assert!(matches!(resources.begin(Work::DyblueEndpointsWrite), Err(("RESOURCE_BUSY", _))));
        drop(native);
        assert!(resources.state.lock().unwrap().driver.is_none());
        assert!(resources.begin(Work::DeviceScan).is_ok());
        drop(network);
        let write = resources.begin(Work::DyblueEndpointsWrite).unwrap();
        for work in [Work::DeviceScan, Work::NetworkDeviceScan, Work::DyblueEndpointsWrite] {
            assert!(matches!(resources.begin(work), Err(("RESOURCE_BUSY", _))));
        }
        drop(write);
        assert!(resources.begin(Work::NetworkDeviceScan).is_ok());
    }

    #[test]
    fn dyblue_network_work_excludes_capture_and_calibration_in_both_directions() {
        let resources = Arc::new(RuntimeResources::default());
        let conflicts = [Work::Capture, Work::DeviceChange];
        #[cfg(windows)]
        let conflicts = [conflicts.as_slice(), &[Work::ResidentCapture]].concat();
        for work in [Work::NetworkDeviceScan, Work::DyblueEndpointsWrite] {
            for &other in conflicts.as_slice() {
                let busy = resources.begin(other).unwrap();
                assert!(resources.begin(work).is_err(), "{work:?} while {other:?}");
                drop(busy);
                let network = resources.begin(work).unwrap();
                assert!(resources.begin(other).is_err(), "{other:?} while {work:?}");
                drop(network);
            }
        }
    }

    #[test]
    fn dyblue_network_work_and_calibration_save_exclude_each_other() {
        for work in [Work::NetworkDeviceScan, Work::DyblueEndpointsWrite] {
            let resources = Arc::new(RuntimeResources::default());
            let calibration = resources.begin(Work::CalibrationSave).unwrap();
            assert!(resources.storage_busy());
            #[cfg(windows)]
            assert!(calibration.recording_storage.is_some());
            assert!(matches!(resources.begin(Work::Storage), Err(("BACKEND_BUSY", _))));
            assert!(
                matches!(resources.begin(work), Err(("RESOURCE_BUSY", _))),
                "{work:?} during calibration save"
            );
            drop(calibration);
            assert!(!resources.storage_busy());
            let network = resources.begin(work).unwrap();
            assert!(
                matches!(resources.begin(Work::CalibrationSave), Err(("RESOURCE_BUSY", _))),
                "calibration save during {work:?}"
            );
            drop(network);
            assert!(resources.begin(Work::CalibrationSave).is_ok());
        }
    }

    #[test]
    fn dyblue_scan_allows_unrelated_storage_work_in_both_directions() {
        let resources = Arc::new(RuntimeResources::default());
        let storage = resources.begin(Work::Storage).unwrap();
        assert!(resources.begin(Work::NetworkDeviceScan).is_ok());
        drop(storage);
        let network = resources.begin(Work::NetworkDeviceScan).unwrap();
        assert!(resources.begin(Work::Storage).is_ok());
        drop(network);
    }

    #[cfg(all(windows, feature = "production-audio"))]
    #[test]
    fn dyblue_network_work_and_plc_arming_exclude_each_other() {
        let resources = Arc::new(RuntimeResources::default());
        for work in [Work::NetworkDeviceScan, Work::DyblueEndpointsWrite] {
            let arm = resources.begin(Work::DevelopArm).unwrap();
            assert!(matches!(resources.begin(work), Err(("FACTORY_DEVICE_BUSY", _))));
            drop(arm);
            let network = resources.begin(work).unwrap();
            assert!(matches!(resources.begin(Work::DevelopArm), Err(("FACTORY_DEVICE_BUSY", _))));
            drop(network);
        }
    }

    #[cfg(windows)]
    #[test]
    fn analysis_registration_and_recording_admission_are_ordered() {
        let resources = Arc::new(RuntimeResources::default());
        let commit = resources.begin(Work::AnalysisCommit).unwrap();
        assert!(matches!(
            resources.begin(Work::Capture),
            Err(("ANALYSIS_COMMIT_PENDING", _))
        ));
        assert_eq!(resources.capture_generation(), 0);
        drop(commit);
        let capture = resources.begin(Work::Capture).unwrap();
        assert_eq!(resources.capture_generation(), 1);
        assert!(matches!(
            resources.begin(Work::AnalysisCommit),
            Err(("CAPTURE_BUSY", _))
        ));
        drop(capture);
        assert_eq!(resources.capture_generation(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn resident_capture_admits_during_an_existing_commit_and_owns_same_token() {
        for capture_finishes_first in [false, true] {
            let resources = Arc::new(RuntimeResources::default());
            let commit = resources.begin(Work::AnalysisCommit).unwrap();
            let token = {
                let state = resources.state.lock().unwrap();
                Arc::downgrade(state.analysis_storage.as_ref().unwrap())
            };
            let capture = resources.begin(Work::ResidentCapture).unwrap();
            let second = resources.begin(Work::ResidentCapture).unwrap();
            {
                let state = resources.state.lock().unwrap();
                assert!(Arc::ptr_eq(
                    state.analysis_storage.as_ref().unwrap(),
                    state.resident_storage.as_ref().unwrap(),
                ));
                assert_eq!(state.resident_captures, 2);
            }
            assert_eq!(resources.capture_generation(), 1);
            assert!(resources.capture_active());
            assert!(matches!(
                resources.begin(Work::AnalysisCommit),
                Err(("CAPTURE_BUSY", _))
            ));
            assert!(matches!(
                resources.begin(Work::Capture),
                Err(("CAPTURE_BUSY", _))
            ));
            if capture_finishes_first {
                drop(capture);
                assert_eq!(resources.capture_generation(), 1);
                drop(second);
                assert_eq!(resources.capture_generation(), 2);
                assert!(!resources.capture_active());
                assert!(token.upgrade().is_some());
                assert!(matches!(
                    resources.begin(Work::Capture),
                    Err(("ANALYSIS_COMMIT_PENDING", _))
                ));
                drop(commit);
            } else {
                drop(commit);
                assert!(token.upgrade().is_some());
                assert!(resources.capture_active());
                drop(capture);
                assert!(token.upgrade().is_some());
                assert_eq!(resources.capture_generation(), 1);
                drop(second);
                assert_eq!(resources.capture_generation(), 2);
            }
            assert!(token.upgrade().is_none());
            assert!(!resources.storage_busy());
            assert!(resources.begin(Work::AnalysisCommit).is_ok());
        }
    }

    #[cfg(windows)]
    #[test]
    fn factory_analysis_can_commit_after_the_next_resident_recording_has_started() {
        for recording_finishes_first in [false, true] {
            let resources = Arc::new(RuntimeResources::default());
            let capture = resources.begin(Work::ResidentCapture).unwrap();
            let commit = resources.begin(Work::FactoryAnalysisCommit).unwrap();
            let token = {
                let state = resources.state.lock().unwrap();
                let capture_token = state.resident_storage.as_ref().unwrap();
                assert!(Arc::ptr_eq(capture_token, state.analysis_storage.as_ref().unwrap()));
                Arc::downgrade(capture_token)
            };
            assert!(matches!(resources.begin(Work::Storage), Err(("CAPTURE_BUSY", _))));
            assert!(matches!(resources.begin(Work::FactoryAnalysisCommit), Err(("BACKEND_BUSY", _))));
            if recording_finishes_first {
                drop(capture);
                assert!(token.upgrade().is_some());
                drop(commit);
            } else {
                drop(commit);
                assert!(token.upgrade().is_some());
                drop(capture);
            }
            assert!(token.upgrade().is_none());
            assert!(!resources.storage_busy());
            let exclusive = resources.begin(Work::Capture).unwrap();
            assert!(matches!(resources.begin(Work::FactoryAnalysisCommit), Err(("CAPTURE_BUSY", _))));
            drop(exclusive);
        }
    }

    #[cfg(windows)]
    #[test]
    fn resident_cannot_share_a_missing_or_unrelated_storage_guard() {
        let resources = Arc::new(RuntimeResources::default());
        let commit = resources.begin(Work::AnalysisCommit).unwrap();
        {
            let mut state = resources.state.lock().unwrap();
            state.analysis_storage = None;
        }
        assert!(matches!(
            resources.begin(Work::ResidentCapture),
            Err(("STORAGE_UNAVAILABLE", _))
        ));
        assert_eq!(resources.capture_generation(), 0);
        drop(commit);
        let writer = resources.begin(Work::Storage).unwrap();
        assert!(matches!(
            resources.begin(Work::ResidentCapture),
            Err(("BACKEND_BUSY", _))
        ));
        drop(writer);
        assert!(resources.begin(Work::ResidentCapture).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn resident_recordings_share_one_storage_epoch_until_the_last_finishes() {
        let resources = Arc::new(RuntimeResources::default());
        let first = resources.begin(Work::ResidentCapture).unwrap();
        let second = resources.begin(Work::ResidentCapture).unwrap();
        assert!(resources.capture_active());
        assert_eq!(resources.capture_generation(), 1);
        for work in [
            Work::Capture,
            Work::DeviceScan,
            Work::Playback,
            Work::DatabaseRead,
            Work::AnalysisCommit,
        ] {
            assert!(matches!(resources.begin(work), Err(("CAPTURE_BUSY", _))));
        }
        drop(first);
        assert_eq!(resources.capture_generation(), 1);
        assert!(resources.storage_busy());
        drop(second);
        assert_eq!(resources.capture_generation(), 2);
        assert!(!resources.capture_active());
        assert!(resources.begin(Work::AnalysisCommit).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_plc_result_and_manual_judgment_exclude_each_other_for_the_same_run() {
        let resources = Arc::new(RuntimeResources::default());
        let first = resources.protect_run_result("run-a").unwrap();
        assert!(matches!(
            resources.protect_run_result("run-a"),
            Err(("RUN_RESULT_BUSY", _))
        ));
        assert!(resources.protect_run_result("run-b").is_ok());
        assert!(resources.begin(Work::ResidentCapture).is_ok());
        drop(first);
        assert!(resources.protect_run_result("run-a").is_ok());
    }

    #[cfg(all(windows, feature = "production-audio"))]
    #[test]
    fn an_armed_station_keeps_its_sources_available_and_allows_resident_capture() {
        let resources = Arc::new(RuntimeResources::default());
        let arm = resources.begin(Work::DevelopArm).unwrap();
        assert_eq!(resources.capture_generation(), 0);
        assert!(resources.begin(Work::DatabaseRead).is_ok());
        for work in [
            Work::DevelopArm,
            Work::DeviceScan,
            Work::DeviceChange,
            Work::Playback,
            Work::Capture,
        ] {
            assert!(matches!(
                resources.begin(work),
                Err(("FACTORY_DEVICE_BUSY", _))
            ));
        }
        let recording = resources.begin(Work::ResidentCapture).unwrap();
        assert_eq!(resources.capture_generation(), 1);
        drop(recording);
        drop(arm);
        assert!(resources.begin(Work::DeviceScan).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn develop_playback_does_not_occupy_storage_or_block_independent_work() {
        let resources = Arc::new(RuntimeResources::default());
        for work in [Work::AnalysisCommit, Work::FactoryAnalysisCommit, Work::RunJudgmentCommit,
            Work::DatabaseRead, Work::Storage, Work::PackageIo, Work::NetworkDeviceScan, Work::DyblueEndpointsWrite] {
            let playback = resources.begin(Work::DevelopPlayback).unwrap();
            assert!(!resources.storage_busy());
            assert!(resources.begin(work).is_ok(), "{work:?} during playback");
            drop(playback);
            let other = resources.begin(work).unwrap();
            assert!(resources.begin(Work::DevelopPlayback).is_ok(), "playback during {work:?}");
            drop(other);
        }
    }

    #[cfg(windows)]
    #[test]
    fn develop_playback_blocks_only_competing_driver_work_and_can_share_resident_capture() {
        let resources = Arc::new(RuntimeResources::default());
        for work in [Work::Capture, Work::DeviceChange, Work::DeviceScan, Work::Playback] {
            let competing = resources.begin(work).unwrap();
            let expected = if work == Work::Capture { "CAPTURE_BUSY" } else { "BACKEND_BUSY" };
            assert!(matches!(resources.begin(Work::DevelopPlayback), Err((code, _)) if code == expected));
            drop(competing);
        }
        #[cfg(feature = "production-audio")]
        let arm = resources.begin(Work::DevelopArm).unwrap();
        for capture_first in [true, false] {
            let mut capture = capture_first.then(|| resources.begin(Work::ResidentCapture).unwrap());
            let playback = resources.begin(Work::DevelopPlayback).unwrap();
            let capture = capture.take().unwrap_or_else(|| resources.begin(Work::ResidentCapture).unwrap());
            assert!(playback.recording_storage.is_none());
            assert!(matches!(resources.begin(Work::DevelopPlayback), Err(("PLAYBACK_BUSY", _))));
            for work in [Work::Capture, Work::DeviceScan, Work::DeviceChange, Work::Playback] {
                assert!(matches!(resources.begin(work), Err(("BACKEND_BUSY", _))), "{work:?}");
            }
            #[cfg(feature = "production-audio")]
            assert!(matches!(resources.begin(Work::DevelopArm), Err(("FACTORY_DEVICE_BUSY", _))));
            drop((playback, capture));
        }
        #[cfg(feature = "production-audio")]
        {
            assert!(resources.is_develop_armed());
            drop(arm);
            assert!(!resources.is_develop_armed());
            let playback = resources.begin(Work::DevelopPlayback).unwrap();
            assert!(matches!(resources.begin(Work::DevelopArm), Err(("FACTORY_DEVICE_BUSY", _))));
            drop(playback);
            assert!(resources.begin(Work::DevelopArm).is_ok());
        }
    }

    #[cfg(windows)]
    #[test]
    fn run_file_locks_exclude_the_same_runs_atomically_but_not_result_edits() {
        let resources = Arc::new(RuntimeResources::default());
        let both = ["run-b".into(), "run-a".into()];
        let playing = resources.lock_run_for_playback("run-a").unwrap();
        assert!(matches!(resources.lock_run_for_playback("run-a"), Err(("PLAYBACK_BUSY", _))));
        let result_edit = resources.protect_run_result("run-a").unwrap();
        assert!(matches!(resources.lock_runs_for_delete(&both), Err(("PLAYBACK_BUSY", _))));
        assert!(resources.lock_run_for_playback("run-b").is_ok());
        std::thread::spawn(move || drop(playing)).join().unwrap();
        let deleting = resources.lock_runs_for_delete(&both).unwrap();
        for id in &both {
            assert!(matches!(resources.lock_run_for_playback(id), Err(("RUN_DELETE_BUSY", _))));
        }
        let overlapping = ["run-c".into(), "run-b".into()];
        assert!(matches!(resources.lock_runs_for_delete(&overlapping), Err(("RUN_DELETE_BUSY", _))));
        assert!(resources.lock_runs_for_delete(&overlapping[..1]).is_ok());
        drop((deleting, result_edit));
        assert!(resources.lock_run_for_playback("run-a").is_ok());
        assert!(resources.lock_runs_for_delete(&both).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn staged_package_io_never_reserves_the_capture_slot() {
        let resources = Arc::new(RuntimeResources::default());
        let generation = resources.capture_activity();
        let package = resources.begin(Work::PackageIo).unwrap();
        assert_eq!(generation.load(Ordering::Acquire), 0);
        assert!(matches!(
            resources.begin(Work::PackageIo),
            Err(("BACKEND_BUSY", _))
        ));
        let capture = resources.begin(Work::Capture).unwrap();
        assert!(resources.capture_active());
        assert_eq!(generation.load(Ordering::Acquire), 1);
        assert!(matches!(
            resources.begin(Work::Storage),
            Err(("CAPTURE_BUSY", _))
        ));
        drop(capture);
        assert_eq!(generation.load(Ordering::Acquire), 2);
        drop(package);
        assert!(resources.begin(Work::PackageIo).is_ok());
    }

    #[test]
    fn capture_excludes_driver_storage_and_reads_in_both_directions() {
        let resources = Arc::new(RuntimeResources::default());
        for work in [
            Work::DeviceScan,
            Work::DeviceChange,
            Work::Playback,
            Work::Storage,
            Work::DatabaseRead,
        ] {
            let first = resources.begin(work).unwrap();
            assert!(matches!(
                resources.begin(Work::Capture),
                Err(("BACKEND_BUSY", _))
            ));
            drop(first);
            let capture = resources.begin(Work::Capture).unwrap();
            assert!(resources.capture_active());
            assert!(matches!(resources.begin(work), Err(("CAPTURE_BUSY", _))));
            drop(capture);
            assert!(!resources.capture_active());
        }
    }

    #[test]
    fn independent_work_can_overlap_and_combined_admission_is_atomic() {
        let resources = Arc::new(RuntimeResources::default());
        let export = resources.begin(Work::Storage).unwrap();
        assert!(resources.begin(Work::DeviceChange).is_err());
        let scan = resources.begin(Work::DeviceScan).unwrap();
        let read = resources.begin(Work::DatabaseRead).unwrap();
        assert!(resources.storage_busy());
        drop(export);
        assert!(!resources.storage_busy());
        assert!(resources.begin(Work::DeviceChange).is_err());
        drop(scan);
        let bind = resources.begin(Work::DeviceChange).unwrap();
        assert!(resources.begin(Work::Storage).is_err());
        assert!(resources.begin(Work::DeviceScan).is_err());
        drop(bind);
        assert!(resources.begin(Work::Capture).is_err());
        drop(read);
        assert!(resources.begin(Work::Capture).is_ok());
    }

    #[test]
    fn playback_holds_device_and_storage_while_table_reads_remain_available() {
        let resources = Arc::new(RuntimeResources::default());
        let playback = resources.begin(Work::Playback).unwrap();
        assert!(resources.begin(Work::DeviceScan).is_err());
        assert!(resources.begin(Work::DeviceChange).is_err());
        assert!(resources.begin(Work::Storage).is_err());
        assert!(resources.begin(Work::DatabaseRead).is_ok());
        drop(playback);
        assert!(resources.begin(Work::Capture).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn run_judgment_commit_coexists_with_resident_capture_and_develop_arm() {
        for capture_finishes_first in [false, true] {
            let resources = Arc::new(RuntimeResources::default());
            #[cfg(feature = "production-audio")]
            let _arm = resources.begin(Work::DevelopArm).unwrap();

            let capture = resources.begin(Work::ResidentCapture).unwrap();
            let judgment = resources.begin(Work::RunJudgmentCommit).unwrap();
            let token = {
                let state = resources.state.lock().unwrap();
                let resident_token = state.resident_storage.as_ref().unwrap();
                assert!(Arc::ptr_eq(
                    resident_token,
                    state.judgment_storage.as_ref().unwrap()
                ));
                Arc::downgrade(resident_token)
            };
            assert!(matches!(
                resources.begin(Work::RunJudgmentCommit),
                Err(("BACKEND_BUSY", _))
            ));
            if capture_finishes_first {
                drop(capture);
                assert!(token.upgrade().is_some());
                drop(judgment);
            } else {
                drop(judgment);
                assert!(token.upgrade().is_some());
                drop(capture);
            }
            assert!(token.upgrade().is_none());
            assert!(!resources.storage_busy());

            // Reverse order: judgment starts first, then incoming resident capture joins without BACKEND_BUSY.
            let judgment = resources.begin(Work::RunJudgmentCommit).unwrap();
            let capture = resources.begin(Work::ResidentCapture).unwrap();
            {
                let state = resources.state.lock().unwrap();
                assert!(Arc::ptr_eq(
                    state.judgment_storage.as_ref().unwrap(),
                    state.resident_storage.as_ref().unwrap(),
                ));
            }
            drop(judgment);
            drop(capture);
            assert!(!resources.storage_busy());
        }
    }

    #[cfg(windows)]
    #[test]
    fn run_judgment_commit_still_excludes_legacy_capture_and_storage() {
        let resources = Arc::new(RuntimeResources::default());
        let judgment = resources.begin(Work::RunJudgmentCommit).unwrap();
        assert!(matches!(
            resources.begin(Work::Capture),
            Err(("ANALYSIS_COMMIT_PENDING", _))
        ));
        assert!(matches!(
            resources.begin(Work::Storage),
            Err(("BACKEND_BUSY", _))
        ));
        assert!(matches!(
            resources.begin(Work::AnalysisCommit),
            Err(("BACKEND_BUSY", _))
        ));
        drop(judgment);

        let legacy_capture = resources.begin(Work::Capture).unwrap();
        assert!(matches!(
            resources.begin(Work::RunJudgmentCommit),
            Err(("CAPTURE_BUSY", _))
        ));
        drop(legacy_capture);

        let storage = resources.begin(Work::Storage).unwrap();
        assert!(matches!(
            resources.begin(Work::RunJudgmentCommit),
            Err(("BACKEND_BUSY", _))
        ));
        drop(storage);
        assert!(resources.begin(Work::RunJudgmentCommit).is_ok());
    }
}
