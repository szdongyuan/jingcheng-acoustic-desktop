//! On-demand export of the native FFT or octave grid for one analyzed channel.

use std::fmt::Write as _;
use std::ops::Range;

use crate::dsp::Spectrum;
use crate::limit_judgment::{
    self, BandResult, GoldenMode, LimitError, LimitTable, Metric, ReferenceBins,
};

use super::{check_cancelled, AnalysisError, ChannelRole, MAX_FFT_SIZE, PRESSURE_REFERENCE};

const MAX_BINS: usize = MAX_FFT_SIZE / 2 + 1;
const CHECK_BINS: usize = 256;
// Five f64s with 17 significant digits in scientific notation, plus separators,
// one flag and CRLF. A full channel fits the existing chart save bridge.
const MAX_ROW_BYTES: usize = 132;

/// All values are from the weighted native transform, before plot projection or
/// conversion to dB SPL. The caller supplies only its verified golden spectrum.
#[derive(Debug)]
pub(crate) struct SpectrumExport {
    pub(crate) metric: Metric,
    pub(crate) source_channel: u16,
    pub(crate) role: ChannelRole,
    pub(crate) calibrated: bool,
    pub(crate) weighting: &'static str,
    pub(crate) mode: GoldenMode,
    pub(crate) overlay: bool,
    pub(crate) measured: Spectrum,
    pub(crate) golden: Option<Spectrum>,
    /// None means the frozen configuration did not yield usable typed tables.
    pub(crate) limits: Option<Vec<LimitTable>>,
}

impl SpectrumExport {
    /// Scope is always physical Hz, inclusive. Without a scope the zero bin is
    /// included even when the chart uses a logarithmic axis.
    pub(crate) fn render(
        &self,
        visible_hz: Option<[f64; 2]>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<String, AnalysisError> {
        check_cancelled(cancelled)?;
        let frequencies = &self.measured.frequencies;
        let rows = self.row_range(visible_hz, cancelled)?;
        let sound_pressure = self.role == ChannelRole::Sound && self.calibrated;
        let reference_db = if sound_pressure {
            20.0 * PRESSURE_REFERENCE.log10()
        } else {
            0.0
        };
        let golden = self.golden.as_ref().filter(|golden| {
            golden.frequencies == *frequencies
                && golden.levels_db.len() == frequencies.len()
                && golden.levels_db.iter().any(|value| value.is_finite())
        });
        let delta = self.mode == GoldenMode::Delta && golden.is_some();
        let golden_overlay = golden.filter(|_| self.overlay && !delta);
        let bands = self.judged_bands(golden, sound_pressure, reference_db, cancelled)?;
        let first_band = frequencies.get(rows.start).map_or(0, |&first| {
            bands.partition_point(|band| band.frequency < first)
        });
        let mut bands = bands[first_band..].iter().peekable();
        let header = match (self.metric, self.role) {
            (Metric::Fft, ChannelRole::Sound) => {
                "frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,failed\r\n"
            }
            (Metric::Octave, ChannelRole::Sound) => {
                "center_frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,passed\r\n"
            }
            (Metric::Fft, ChannelRole::Vibration) => {
                "frequency_hz,calibrated_amplitude,golden_calibrated_amplitude,lower_limit,upper_limit,failed\r\n"
            }
            (Metric::Octave, ChannelRole::Vibration) => {
                "center_frequency_hz,calibrated_amplitude,golden_calibrated_amplitude,lower_limit,upper_limit,passed\r\n"
            }
        };
        let mut csv = String::new();
        csv.try_reserve_exact(header.len() + rows.len() * MAX_ROW_BYTES)
            .map_err(|_| AnalysisError::Unavailable("无法为频带 CSV 分配内存"))?;
        csv.push_str(header);
        for index in rows {
            if index % CHECK_BINS == 0 {
                check_cancelled(cancelled)?;
            }
            let frequency = frequencies[index];
            let band = bands.next_if(|band| band.frequency == frequency);
            let measured = self.measured.levels_db[index] - reference_db;
            let level = band.map_or_else(
                || match golden.filter(|_| delta) {
                    Some(golden) => measured - (golden.levels_db[index] - reference_db),
                    None => measured,
                },
                |band| band.level,
            );
            let golden_level = golden_overlay.map(|golden| golden.levels_db[index] - reference_db);
            write_number(&mut csv, Some(frequency));
            write_number(&mut csv, Some(level));
            write_number(&mut csv, golden_level);
            write_number(&mut csv, band.and_then(|band| band.lower));
            write_number(&mut csv, band.and_then(|band| band.upper));
            if let Some(band) = band {
                let flag = match self.metric {
                    Metric::Fft => !band.passed,
                    Metric::Octave => band.passed,
                };
                csv.push(if flag { '1' } else { '0' });
            }
            csv.push_str("\r\n");
        }
        check_cancelled(cancelled)?;
        Ok(csv)
    }

    fn row_range(
        &self,
        visible_hz: Option<[f64; 2]>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Range<usize>, AnalysisError> {
        let frequencies = &self.measured.frequencies;
        if frequencies.len() > MAX_BINS || frequencies.len() != self.measured.levels_db.len() {
            return Err(AnalysisError::Unavailable(
                "频带 CSV 数据超出容量或长度不一致",
            ));
        }
        let mut previous = None;
        for block in frequencies.chunks(CHECK_BINS) {
            check_cancelled(cancelled)?;
            for &frequency in block {
                if !frequency.is_finite()
                    || frequency < 0.0
                    || previous.is_some_and(|last| last >= frequency)
                {
                    return Err(AnalysisError::Unavailable("频带 CSV 的频率轴无效"));
                }
                previous = Some(frequency);
            }
        }
        match visible_hz {
            None => Ok(0..frequencies.len()),
            Some([low, high]) if low.is_finite() && high.is_finite() && low <= high => {
                let start = frequencies.partition_point(|&frequency| frequency < low);
                let end = frequencies.partition_point(|&frequency| frequency <= high);
                Ok(start..end)
            }
            Some(_) => Err(AnalysisError::Unavailable("频带 CSV 的可见频率范围无效")),
        }
    }

    fn judged_bands(
        &self,
        golden: Option<&Spectrum>,
        sound_pressure: bool,
        reference_db: f64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Vec<BandResult>, AnalysisError> {
        let Some(tables) = self.limits.as_deref().filter(|tables| !tables.is_empty()) else {
            return Ok(Vec::new());
        };
        if !sound_pressure
            || !matches!(self.weighting, "A" | "C" | "Z")
            || (self.mode != GoldenMode::Off && golden.is_none())
        {
            return Ok(Vec::new());
        }
        let measured = absolute_levels(&self.measured.levels_db, reference_db, cancelled)?;
        let golden = golden.filter(|_| self.mode != GoldenMode::Off);
        let golden_levels = golden
            .map(|golden| absolute_levels(&golden.levels_db, reference_db, cancelled))
            .transpose()?;
        let reference = golden
            .zip(golden_levels.as_deref())
            .map(|(golden, levels_db)| ReferenceBins {
                frequencies: &golden.frequencies,
                levels_db,
            });
        match limit_judgment::compare_all_bins(
            self.mode,
            &self.measured.frequencies,
            &measured,
            reference,
            tables,
            cancelled,
        ) {
            Ok(bands) => Ok(bands),
            Err(LimitError::Cancelled) => Err(AnalysisError::Cancelled),
            Err(_) => Ok(Vec::new()),
        }
    }
}

fn absolute_levels(
    levels: &[f64],
    reference_db: f64,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<f64>, AnalysisError> {
    let mut absolute = Vec::new();
    absolute
        .try_reserve_exact(levels.len())
        .map_err(|_| AnalysisError::Unavailable("无法为频带 CSV 分配内存"))?;
    for block in levels.chunks(CHECK_BINS) {
        check_cancelled(cancelled)?;
        absolute.extend(block.iter().map(|level| level - reference_db));
    }
    Ok(absolute)
}

fn write_number(csv: &mut String, value: Option<f64>) {
    if let Some(value) = value.filter(|value| value.is_finite()) {
        write!(csv, "{value:.16e}").expect("formatting a String cannot fail");
    }
    csv.push(',');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limit_judgment::{LimitKind, LimitPoint};

    fn upper(start: (f64, f64), end: (f64, f64)) -> LimitTable {
        LimitTable {
            kind: LimitKind::Upper,
            points: [start, end]
                .into_iter()
                .map(|(frequency, limit)| LimitPoint { frequency, limit })
                .collect(),
        }
    }

    fn fft() -> SpectrumExport {
        SpectrumExport {
            metric: Metric::Fft,
            source_channel: 3,
            role: ChannelRole::Sound,
            calibrated: true,
            weighting: "Z",
            mode: GoldenMode::Delta,
            overlay: true,
            measured: Spectrum {
                frequencies: vec![0.0, 100.0, 200.0, 300.0, 400.0],
                levels_db: vec![-120.0, -85.0, -82.0, -79.0, -70.0],
            },
            golden: Some(Spectrum {
                frequencies: vec![0.0, 100.0, 200.0, 300.0, 400.0],
                levels_db: vec![-122.0, -90.0, -89.0, -91.0, -75.0],
            }),
            limits: Some(vec![upper((100.0, 6.0), (300.0, 8.0))]),
        }
    }

    fn columns(csv: &str) -> Vec<Vec<&str>> {
        csv.lines()
            .skip(1)
            .map(|row| row.split(',').collect())
            .collect()
    }

    fn numeric(cell: &str) -> f64 {
        cell.parse().unwrap()
    }

    #[test]
    fn full_fft_keeps_dc_and_every_bin_visible_fft_uses_inclusive_hz() {
        let fft = fft();
        let csv = fft.render(None, &|| false).unwrap();
        assert!(csv.starts_with(
            "frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,failed\r\n"
        ));
        let full = columns(&csv);
        assert_eq!(full.len(), fft.measured.frequencies.len());
        assert_eq!(numeric(full[0][0]), 0.0);
        assert_eq!(numeric(full[0][1]), 2.0);
        assert_eq!(&full[0][2..], &["", "", "", ""]);
        assert_eq!(numeric(full[1][4]), 6.0);
        assert_eq!(full[1][5], "0");
        assert_eq!(numeric(full[2][4]), 7.0);
        assert_eq!(full[2][5], "0"); // Exact limit equality passes.
        assert_eq!(numeric(full[3][1]), 12.0);
        assert_eq!(full[3][5], "1");
        assert_eq!(&full[4][2..], &["", "", "", ""]);

        let visible = fft.render(Some([200.0, 300.0]), &|| false).unwrap();
        assert_eq!(columns(&visible), full[2..4]);
    }

    #[test]
    fn absolute_octave_exports_shifted_limits_and_pass_flags() {
        let mut octave = fft();
        octave.metric = Metric::Octave;
        octave.mode = GoldenMode::Absolute;
        octave.weighting = "A";
        octave.measured.frequencies = vec![100.0, 200.0, 250.0, 315.0, 400.0];
        octave.golden.as_mut().unwrap().frequencies = octave.measured.frequencies.clone();
        octave.limits = Some(vec![upper((200.0, 6.0), (315.0, 8.0))]);
        let csv = octave.render(None, &|| false).unwrap();
        assert!(csv.starts_with(
            "center_frequency_hz,level_db,golden_level_db,lower_limit_db,upper_limit_db,passed\r\n"
        ));
        let rows = columns(&csv);
        let reference = 20.0 * PRESSURE_REFERENCE.log10();
        assert_eq!(numeric(rows[1][1]), -85.0 - reference);
        assert_eq!(numeric(rows[1][2]), -90.0 - reference);
        assert_eq!(numeric(rows[1][4]), (-90.0 - reference) + 6.0);
        assert_eq!(rows[1][5], "1");
        assert_eq!(rows[3][5], "0");
        assert_eq!(rows[4][5], "");
    }

    #[test]
    fn unsupported_checks_do_not_invent_bounds_or_flags() {
        let mut fft = fft();
        fft.limits
            .as_mut()
            .unwrap()
            .push(upper((1000.0, 1.0), (2000.0, 1.0)));
        let csv = fft.render(None, &|| false).unwrap();
        assert!(columns(&csv).iter().all(|row| row[3..] == ["", "", ""]));

        fft.limits.as_mut().unwrap().pop();
        fft.golden = None;
        let csv = fft.render(None, &|| false).unwrap();
        assert!(columns(&csv).iter().all(|row| row[2..] == ["", "", "", ""]));

        fft.calibrated = false;
        fft.mode = GoldenMode::Off;
        let csv = fft.render(None, &|| false).unwrap();
        assert!(columns(&csv).iter().all(|row| row[3..] == ["", "", ""]));

        fft.role = ChannelRole::Vibration;
        fft.calibrated = true;
        let csv = fft.render(None, &|| false).unwrap();
        assert!(csv.starts_with("frequency_hz,calibrated_amplitude,golden_calibrated_amplitude,lower_limit,upper_limit,failed\r\n"));
        let rows = columns(&csv);
        assert_eq!(numeric(rows[1][1]), -85.0);
        assert_eq!(&rows[1][2..], &["", "", "", ""]);
    }

    #[test]
    fn cancelled_or_invalid_scope_does_not_return_a_partial_file() {
        let fft = fft();
        let calls = std::cell::Cell::new(0);
        let cancelled = || {
            calls.set(calls.get() + 1);
            calls.get() > 4
        };
        assert!(matches!(
            fft.render(None, &cancelled),
            Err(AnalysisError::Cancelled)
        ));
        assert!(matches!(
            fft.render(Some([300.0, 100.0]), &|| false),
            Err(AnalysisError::Unavailable(_))
        ));
    }

    #[test]
    fn maximum_fft_grid_with_extreme_finite_cells_fits_the_csv_budget() {
        let mut fft = fft();
        fft.mode = GoldenMode::Off;
        fft.calibrated = false;
        fft.measured.frequencies = (0..MAX_BINS).map(|index| index as f64).collect();
        fft.measured.levels_db = vec![-f64::from_bits(1); MAX_BINS];
        fft.golden = Some(fft.measured.clone());
        let csv = fft.render(None, &|| false).unwrap();
        assert_eq!(csv.lines().count(), MAX_BINS + 1);
        assert!(csv.len() < MAX_BINS * MAX_ROW_BYTES);
    }
}
