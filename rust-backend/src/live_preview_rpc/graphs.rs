//! Waveform and STFT from a bounded copy of the preview tail.

use std::ops::Range;
use std::sync::{Arc, Weak};
use std::time::Instant;

use jingchen_backend::dsp::{DspEngine, Stft};

use super::{
    latest::Worker, loudness_preview::MAX_PCM_AGE, Channel, Heatmap, LiveView, Snapshot,
    SplSnapshot, StftSettings, WavePoint, MAX_FREQUENCIES, MAX_TIMES, MAX_WAVEFORM_POINTS,
};

pub(super) struct Lane {
    pub(super) source_channel: usize,
    pub(super) stft: StftSettings,
    pub(super) spl: Option<SplSnapshot>,
}

pub(super) struct Input {
    pub(super) first_frame: u64,
    pub(super) pcm_at: Option<Instant>,
    pub(super) sample_rate: u32,
    pub(super) samples: Vec<f32>,
    pub(super) lanes: Vec<Lane>,
}

impl Input {
    pub(super) fn compute(self, revision: u64, generation: u64, dsp: &mut DspEngine) -> Snapshot {
        let channel_count = self.lanes.len();
        let rate = f64::from(self.sample_rate);
        let channels = self
            .lanes
            .into_iter()
            .enumerate()
            .map(|(column, lane)| {
                let samples: Vec<f64> = self
                    .samples
                    .iter()
                    .skip(column)
                    .step_by(channel_count)
                    .map(|&sample| f64::from(sample))
                    .collect();
                let waveform = groups(samples.len(), MAX_WAVEFORM_POINTS)
                    .filter_map(|group| {
                        let start = group.start;
                        let (min, max) = samples[group]
                            .iter()
                            .copied()
                            .filter(|value| value.is_finite())
                            .fold((f64::INFINITY, f64::NEG_INFINITY), |(min, max), sample| {
                                (min.min(sample), max.max(sample))
                            });
                        min.is_finite().then_some(WavePoint {
                            time_sec: (self.first_frame as f64 + start as f64) / rate,
                            min,
                            max,
                        })
                    })
                    .collect();
                let stft = if samples.len() >= lane.stft.nfft {
                    dsp.stft(&samples, rate, lane.stft.nfft, lane.stft.overlap)
                        .ok()
                        .map(|stft| {
                            heatmap(
                                stft,
                                self.first_frame as f64 / rate,
                                lane.stft.color_scale_db,
                            )
                        })
                } else {
                    None
                };
                Channel {
                    source_channel: lane.source_channel,
                    waveform,
                    stft,
                    spl: lane.spl,
                }
            })
            .collect();
        Snapshot {
            revision,
            generation,
            pcm_at: self.pcm_at,
            sample_rate: self.sample_rate,
            channels,
        }
    }
}

pub(super) struct Task {
    pub(super) view: Arc<LiveView>,
    pub(super) revision: u64,
    pub(super) generation: u64,
    pub(super) input: Input,
}

fn fresh(pcm_at: Option<Instant>) -> bool {
    pcm_at.is_none_or(|received| received.elapsed() <= MAX_PCM_AGE)
}

pub(super) fn worker() -> std::io::Result<Worker<Task>> {
    let mut cached_view: Weak<LiveView> = Weak::new();
    let mut dsp = DspEngine::new();
    Worker::start("live-graphs", move |task: Task| {
        let Task {
            view,
            revision,
            generation,
            input,
        } = task;
        if !view.accepts(generation) || !fresh(input.pcm_at) {
            return;
        }
        let identity = Arc::downgrade(&view);
        if !cached_view.ptr_eq(&identity) {
            cached_view = identity;
            dsp = DspEngine::new();
        }
        let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            input.compute(revision, generation, &mut dsp)
        }));
        match computed {
            Ok(snapshot) if view.accepts(generation) && fresh(snapshot.pcm_at) => {
                let previous = view
                    .latest
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .replace(Arc::new(snapshot));
                drop(previous);
            }
            Ok(_) => {}
            Err(_) => dsp = DspEngine::new(),
        }
    })
}

fn groups(len: usize, limit: usize) -> impl Iterator<Item = Range<usize>> {
    let count = len.min(limit);
    (0..count).map(move |index| index * len / count..(index + 1) * len / count)
}

fn heatmap(stft: Stft, origin_sec: f64, color_scale_db: Option<[f64; 2]>) -> Heatmap {
    let frequency_groups: Vec<_> = groups(stft.frequencies.len(), MAX_FREQUENCIES).collect();
    let time_groups: Vec<_> = groups(stft.times.len(), MAX_TIMES).collect();
    let frequencies_hz = frequency_groups
        .iter()
        .map(|group| stft.frequencies[group.start])
        .collect();
    let times_sec = time_groups
        .iter()
        .map(|group| origin_sec + stft.times[group.start])
        .collect();
    let levels_db = frequency_groups
        .into_iter()
        .map(|frequencies| {
            time_groups
                .iter()
                .map(|times| {
                    stft.levels_db[frequencies.clone()]
                        .iter()
                        .flat_map(|row| &row[times.clone()])
                        .copied()
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .collect()
        })
        .collect();
    Heatmap {
        times_sec,
        frequencies_hz,
        levels_db,
        color_scale_db,
    }
}
