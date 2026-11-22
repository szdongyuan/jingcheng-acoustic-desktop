//! A replaceable window of preview PCM, evaluated on a lower-priority worker.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jingchen_backend::loudness::LiveLoudness;
use jingchen_backend::loudness_units::LoudnessUnit;
use serde::Serialize;
use serde_json::Value;

use super::{latest::Worker, LiveView, RollingInput, Settings as PreviewSettings};

const REFRESH: Duration = Duration::from_millis(250);
const MAX_WINDOW_FRAMES: usize = 65_536;
pub(super) const MAX_PCM_AGE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy)]
pub(super) struct Settings {
    unit: LoudnessUnit,
    sensitivity: f64,
}

pub(super) fn settings(row: Option<&Value>, sensitivity: f64) -> Result<Settings, Unavailable> {
    let unit = match row.and_then(|row| row.get("loudness_unit")) {
        None | Some(Value::Null) => Some(LoudnessUnit::Sone),
        Some(Value::String(unit)) => LoudnessUnit::parse(unit),
        Some(_) => None,
    }
    .ok_or(Unavailable::InvalidSettings)?;
    if !sensitivity.is_finite() || sensitivity == 0.0 {
        return Err(Unavailable::Uncalibrated);
    }
    Ok(Settings { unit, sensitivity })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Unavailable {
    Uncalibrated,
    InvalidSettings,
    AwaitingSamples,
    Stale,
    CalculationFailed,
}

#[derive(Clone, Copy)]
struct Lane {
    column: usize,
    source_channel: usize,
    settings: Result<Settings, Unavailable>,
}

#[derive(Serialize)]
pub(super) struct Entry {
    source_channel: usize,
    #[serde(flatten)]
    reading: Reading,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reading {
    Measured {
        unit: &'static str,
        value: f64,
        end_frame: String,
    },
    Unavailable {
        reason: Unavailable,
    },
}

struct Complete {
    generation: u64,
    end_frame: u64,
    pcm_at: Instant,
    values: Vec<Result<f64, Unavailable>>,
}

#[derive(Default)]
struct State {
    lanes: Arc<[Lane]>,
    latest: Option<Complete>,
}

#[derive(Default)]
pub(super) struct View {
    requested: AtomicBool,
    state: Mutex<State>,
}

impl View {
    pub(super) fn read(&self, now: Instant, generation: u64) -> Vec<Entry> {
        self.requested.store(true, Ordering::Relaxed);
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let latest = state
            .latest
            .as_ref()
            .filter(|item| item.generation == generation);
        state
            .lanes
            .iter()
            .enumerate()
            .map(|(index, lane)| {
                let reading = match (lane.settings, latest) {
                    (Err(reason), _) => Reading::Unavailable { reason },
                    (Ok(_), None) => Reading::Unavailable {
                        reason: Unavailable::AwaitingSamples,
                    },
                    (Ok(_), Some(item)) if now.duration_since(item.pcm_at) > MAX_PCM_AGE => {
                        Reading::Unavailable {
                            reason: Unavailable::Stale,
                        }
                    }
                    (Ok(settings), Some(item)) => match item.values[index] {
                        Ok(value) => Reading::Measured {
                            unit: settings.unit.as_str(),
                            value,
                            end_frame: item.end_frame.to_string(),
                        },
                        Err(reason) => Reading::Unavailable { reason },
                    },
                };
                Entry {
                    source_channel: lane.source_channel,
                    reading,
                }
            })
            .collect()
    }
}

pub(super) struct Plan {
    sample_rate: u32,
    frames: usize,
    lanes: Arc<[Lane]>,
    next_due: Option<Instant>,
    submitted_through: Option<u64>,
}

impl Plan {
    pub(super) fn configure(
        sample_rate: u32,
        settings: &[PreviewSettings],
        view: &LiveView,
        worker_available: bool,
    ) -> Option<Self> {
        let frames = LiveLoudness::window_frames(sample_rate)
            .filter(|&frames| (1..=MAX_WINDOW_FRAMES).contains(&frames));
        let lanes: Arc<[_]> = settings
            .iter()
            .enumerate()
            .filter_map(|(column, preview)| {
                let settings = preview.loudness?.and_then(|settings| {
                    if frames.is_none() {
                        Err(Unavailable::InvalidSettings)
                    } else if !worker_available {
                        Err(Unavailable::CalculationFailed)
                    } else {
                        Ok(settings)
                    }
                });
                Some(Lane {
                    column,
                    source_channel: preview.source_channel,
                    settings,
                })
            })
            .collect();
        view.loudness
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .lanes = Arc::clone(&lanes);
        let frames = frames.filter(|_| lanes.iter().any(|lane| lane.settings.is_ok()))?;
        Some(Self {
            sample_rate,
            frames,
            lanes,
            next_due: None,
            submitted_through: None,
        })
    }

    pub(super) fn frames(&self) -> usize {
        self.frames
    }

    pub(super) fn gap(&mut self) {
        self.submitted_through = None;
    }

    pub(super) fn submit_due(
        &mut self,
        view: &Arc<LiveView>,
        input: &RollingInput,
        now: Instant,
        offer: impl FnOnce(Task) -> bool,
    ) {
        let Some(task) = self.take_due(view, input, now) else {
            return;
        };
        let end_frame = task.end_frame;
        if offer(task) {
            self.next_due = Some(now + REFRESH);
            self.submitted_through = Some(end_frame);
        } else {
            // A consumer taking its pending task briefly owns the slot. The
            // same window is still eligible on the next tap iteration.
            view.loudness.requested.store(true, Ordering::Relaxed);
        }
    }

    fn take_due(&self, view: &Arc<LiveView>, input: &RollingInput, now: Instant) -> Option<Task> {
        let end_frame = input.end_frame?;
        let pcm_at = input.pcm_at?;
        let columns = input.channels.len();
        let tail = input.samples.len().checked_sub(self.frames * columns)?;
        if view.finished()
            || self.next_due.is_some_and(|due| now < due)
            || now.duration_since(pcm_at) > MAX_PCM_AGE
            || self.submitted_through == Some(end_frame)
            || !view.loudness.requested.swap(false, Ordering::Relaxed)
        {
            return None;
        }
        Some(Task {
            view: Arc::clone(view),
            generation: view.generation(),
            pcm_at,
            end_frame,
            sample_rate: self.sample_rate,
            columns,
            lanes: Arc::clone(&self.lanes),
            samples: input.samples.range(tail..).copied().collect(),
        })
    }
}

pub(super) struct Task {
    view: Arc<LiveView>,
    generation: u64,
    pcm_at: Instant,
    end_frame: u64,
    sample_rate: u32,
    columns: usize,
    lanes: Arc<[Lane]>,
    samples: Vec<f32>,
}

impl Task {
    fn active(&self, now: Instant) -> bool {
        !self.view.finished()
            && now.duration_since(self.pcm_at) <= MAX_PCM_AGE
            && self.view.generation() == self.generation
    }

    fn publish(self, values: Vec<Result<f64, Unavailable>>, now: Instant) {
        if self.active(now) {
            self.view
                .loudness
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .latest = Some(Complete {
                generation: self.generation,
                pcm_at: self.pcm_at,
                end_frame: self.end_frame,
                values,
            });
        }
    }
}

#[derive(Default)]
struct Calculator {
    meter: Option<(u32, LiveLoudness)>,
    mono: Vec<f32>,
}

impl Calculator {
    fn measure(&mut self, task: &Task) -> Vec<Result<f64, Unavailable>> {
        if self.meter.as_ref().map(|(rate, _)| *rate) != Some(task.sample_rate) {
            self.meter = LiveLoudness::new(task.sample_rate)
                .ok()
                .map(|meter| (task.sample_rate, meter));
        }
        task.lanes
            .iter()
            .map(|lane| {
                let settings = lane.settings?;
                let (_, meter) = self.meter.as_mut().ok_or(Unavailable::CalculationFailed)?;
                self.mono.clear();
                self.mono.extend(
                    task.samples
                        .chunks_exact(task.columns)
                        .map(|frame| frame[lane.column]),
                );
                let sone = meter
                    .measure(&self.mono, settings.sensitivity)
                    .map_err(|_| Unavailable::CalculationFailed)?;
                settings
                    .unit
                    .from_sone(sone)
                    .ok_or(Unavailable::CalculationFailed)
            })
            .collect()
    }
}

pub(super) fn worker() -> std::io::Result<Worker<Task>> {
    let mut calculator = Calculator::default();
    Worker::start("live-loudness", move |task: Task| {
        if !task.active(Instant::now()) {
            return;
        }
        let values =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| calculator.measure(&task)))
                .unwrap_or_else(|_| {
                    calculator = Calculator::default();
                    vec![Err(Unavailable::CalculationFailed); task.lanes.len()]
                });
        task.publish(values, Instant::now());
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_preview_rpc::{settings_for, MAX_PCM_FRAMES};
    use crate::test_run_plan::ChannelPlan;
    use jingchen_backend::dsp::DspEngine;
    use serde_json::json;
    use std::sync::mpsc;

    fn settings_with(config: &Value, channels: &[(usize, f64)]) -> Vec<PreviewSettings> {
        let plan: Vec<_> = channels
            .iter()
            .enumerate()
            .map(
                |(output_column, &(physical_index, sensitivity_pa_per_v))| ChannelPlan {
                    physical_index,
                    output_column,
                    sensitivity_pa_per_v,
                },
            )
            .collect();
        settings_for(config, &plan)
    }

    fn take_accepted(
        plan: &mut Plan,
        view: &Arc<LiveView>,
        input: &RollingInput,
        now: Instant,
    ) -> Option<Task> {
        let mut accepted = None;
        plan.submit_due(view, input, now, |task| {
            accepted = Some(task);
            true
        });
        accepted
    }

    #[test]
    fn exact_native_window_keeps_physical_order_calibration_and_frozen_unit() {
        let rate = 48_000;
        let settings = settings_with(
            &json!({"channels":[
                {"channel_index":0,"loudness_unit":"phon"},
                {"channel_index":5,"loudness_unit":"sone"}
            ]}),
            &[(5, -1.0), (0, 2.0)],
        );
        let view = Arc::new(LiveView::default());
        let mut plan = Plan::configure(rate, &settings, &view, true).unwrap();
        assert_eq!(plan.frames(), 8192);
        let mut rolling = RollingInput::new(rate, settings, MAX_PCM_FRAMES, plan.frames());
        let origin = 9_007_199_254_740_993_u64;
        let now = Instant::now();
        let frames = (0..8192)
            .flat_map(|frame| {
                [
                    0.0,
                    0.014142136_f32 * (std::f32::consts::TAU * frame as f32 / 48.0).sin(),
                ]
            })
            .collect::<Vec<_>>();
        rolling.push(origin, &frames[..16_382], now);
        let waiting = view.read_at("job", 9, true, None, now);
        assert_eq!(waiting["loudness"][0]["reason"], "awaiting_samples");
        assert!(take_accepted(&mut plan, &view, &rolling, now).is_none());
        rolling.push(origin + 8191, &frames[16_382..], now);
        let task = take_accepted(&mut plan, &view, &rolling, now).unwrap();
        let measured = Calculator::default().measure(&task);
        task.publish(measured, now);

        let reply = view.read_at("job", 9, true, None, now + MAX_PCM_AGE);
        assert!(reply["snapshot"].is_null());
        assert_eq!(
            reply["loudness"][0],
            json!({"source_channel":5,"status":"measured",
            "unit":"sone","value":0.0,"end_frame":(origin + 8192).to_string()})
        );
        assert_eq!(reply["loudness"][1]["source_channel"], 0);
        assert_eq!(reply["loudness"][1]["unit"], "phon");
        assert!((50.0..75.0).contains(&reply["loudness"][1]["value"].as_f64().unwrap()));
        let stale = view.read_at(
            "job",
            9,
            true,
            None,
            now + MAX_PCM_AGE + Duration::from_millis(1),
        );
        assert_eq!(stale["loudness"][0]["reason"], "stale");
        assert!(stale["loudness"][0].get("value").is_none());
    }

    #[test]
    fn gaps_and_finished_jobs_drop_late_results_and_omit_vibration() {
        let config = json!({"vibration_view_channel_index":5});
        let settings = settings_with(&config, &[(5, 1.0), (0, 1.0)]);
        let view = Arc::new(LiveView::default());
        let mut plan = Plan::configure(48_000, &settings, &view, true).unwrap();
        let mut rolling = RollingInput::new(48_000, settings, MAX_PCM_FRAMES, plan.frames());
        let first = Instant::now();
        let read = |now| view.read_at("job", 9, true, None, now);
        let samples = vec![0.0; 8192 * 2];
        rolling.push(0, &samples, first);
        read(first);
        take_accepted(&mut plan, &view, &rolling, first)
            .unwrap()
            .publish(vec![Ok(0.0)], first);
        assert_eq!(read(first)["loudness"].as_array().unwrap().len(), 1);
        assert_eq!(read(first)["loudness"][0]["source_channel"], 0);

        let before_gap = first + REFRESH;
        rolling.push(8192, &samples, before_gap);
        let delayed = take_accepted(&mut plan, &view, &rolling, before_gap).unwrap();
        view.generation.fetch_add(1, Ordering::Release);
        plan.gap();
        rolling.push(17_408, &samples[..2_048], before_gap);
        delayed.publish(vec![Ok(77.0)], before_gap);
        assert_eq!(
            read(before_gap)["loudness"][0]["reason"],
            "awaiting_samples"
        );
        assert!(take_accepted(&mut plan, &view, &rolling, before_gap + REFRESH).is_none());

        let after_gap = before_gap + REFRESH;
        rolling.push(18_432, &samples[2_048..], after_gap);
        let queued = take_accepted(&mut plan, &view, &rolling, after_gap).unwrap();
        assert_eq!(queued.end_frame, 17_408 + 8192);
        view.finish();
        queued.publish(vec![Ok(99.0)], after_gap);
        assert_eq!(read(after_gap)["phase"], "unavailable");
        let old_generation = view
            .loudness
            .state
            .lock()
            .unwrap()
            .latest
            .as_ref()
            .unwrap()
            .generation;
        assert_eq!(old_generation, 0);
        let new = LiveView::default();
        assert!(new.read_at("next", 9, true, None, after_gap)["loudness"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn bad_calibration_units_and_preview_spawn_failure_are_explicit() {
        let now = Instant::now();
        let settings = settings_with(
            &json!({"channels":[{"channel_index":0,"loudness_unit":"invalid"}]}),
            &[(5, 0.0), (0, 1.0)],
        );
        let view = LiveView::default();
        assert!(Plan::configure(48_000, &settings, &view, true).is_none());
        let sample = view.read_at("job", 9, true, None, now);
        assert_eq!(sample["loudness"][0]["reason"], "uncalibrated");
        assert_eq!(sample["loudness"][1]["reason"], "invalid_settings");

        let view = LiveView::default();
        let settings = settings_with(&Value::Null, &[(0, 1.0)]);
        assert!(Plan::configure(48_000, &settings, &view, false).is_none());
        assert_eq!(
            view.read_at("job", 9, true, None, now)["loudness"][0]["reason"],
            "calculation_failed"
        );
    }

    #[test]
    fn sustained_high_rate_windows_do_not_wait_for_max_overlap_graphs() {
        for rate in [192_000, 384_000] {
            let settings = settings_with(
                &json!({"channels":[
                    {"channel_index":5,"spl_weighting":"Z","stft_nfft":1024,"stft_overlap":0.875},
                    {"channel_index":0,"spl_weighting":"Z","stft_nfft":1024,"stft_overlap":0.875}
                ]}),
                &[(5, 1.0), (0, 1.0)],
            );
            let view = Arc::new(LiveView::default());
            let mut plan = Plan::configure(rate, &settings, &view, true).unwrap();
            assert_eq!(plan.frames(), (rate as usize / 48_000) * 8192);
            let mut rolling = RollingInput::new(rate, settings, MAX_PCM_FRAMES, plan.frames());
            let block = [0.0; 1024 * 2];
            let start = Instant::now();

            // Hold one real, maximally overlapping graph job until the tap
            // has delivered a full second of PCM and multiple metric jobs.
            let (graph_started, started) = mpsc::sync_channel(1);
            let (release_graph, release) = mpsc::sync_channel(0);
            let (done, finished) = mpsc::sync_channel(1);
            let graph = Worker::start(
                "synthetic-graph",
                move |input: super::super::graphs::Input| {
                    graph_started.send(input.samples.len()).unwrap();
                    release.recv().unwrap();
                    let result = input.compute(1, 0, &mut DspEngine::new());
                    let _ = done.send(result);
                },
            )
            .unwrap();

            let mut submissions = Vec::new();
            let mut newest = None;
            for end in (1024..=u64::from(rate)).step_by(1024) {
                let now = start + Duration::from_secs_f64(end as f64 / f64::from(rate));
                rolling.push(end - 1024, &block, now);
                if end == MAX_PCM_FRAMES as u64 {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !graph.offer(rolling.graph_input()) {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    assert_eq!(
                        started.recv_timeout(Duration::from_secs(2)).unwrap(),
                        MAX_PCM_FRAMES * 2
                    );
                }
                view.loudness.requested.store(true, Ordering::Relaxed);
                if let Some(task) = take_accepted(&mut plan, &view, &rolling, now) {
                    assert_eq!(task.samples.len(), plan.frames() * 2);
                    assert_eq!(task.end_frame, end);
                    submissions.push(now);
                    newest = Some(task);
                }
            }
            assert!(submissions.len() >= 4);
            assert!(submissions
                .windows(2)
                .all(|pair| pair[1] - pair[0] >= REFRESH));
            assert!(rolling.samples.len() <= plan.frames() * 2);
            assert_eq!(rolling.graph_input().samples.len(), MAX_PCM_FRAMES * 2);
            let newest = newest.unwrap();
            assert_eq!(Calculator::default().measure(&newest), [Ok(0.0), Ok(0.0)]);
            release_graph.send(()).unwrap();
            let chart = finished.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(chart.channels.iter().all(|channel| channel.stft.is_some()));
        }
    }
}
