//! Keep the legacy scale at the settings and display boundaries. Measurement
//! statistics and automatic comparisons use sones internally.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoudnessUnit {
    Sone,
    Phon,
}

impl LoudnessUnit {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sone" => Some(Self::Sone),
            "phon" => Some(Self::Phon),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sone => "sone",
            Self::Phon => "phon",
        }
    }

    pub fn to_sone(self, value: f64) -> Option<f64> {
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        let sone = match self {
            Self::Sone => value,
            Self::Phon if value >= 40.0 => ((value - 40.0) / 10.0).exp2(),
            Self::Phon => ((value / 40.0).powf(1.0 / 0.35) - 0.0005).max(0.0),
        };
        sone.is_finite().then_some(sone)
    }

    pub fn from_sone(self, sone: f64) -> Option<f64> {
        if !sone.is_finite() || sone < 0.0 {
            return None;
        }
        let value = match self {
            Self::Sone => sone,
            Self::Phon if sone >= 1.0 => 40.0 + 10.0 * sone.log2(),
            Self::Phon => 40.0 * (sone + 0.0005).powf(0.35),
        };
        value.is_finite().then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_conversion_and_nonfinite_limit_check() {
        let phon = LoudnessUnit::Phon;
        assert_eq!(phon.to_sone(0.0), Some(0.0));
        assert_eq!(phon.to_sone(60.0), Some(4.0));
        assert_eq!(phon.from_sone(4.0), Some(60.0));
        let quiet = phon.from_sone(0.25).unwrap();
        assert!((phon.to_sone(quiet).unwrap() - 0.25).abs() < 1e-12);
        assert_eq!(phon.to_sone(999_999.0), None);
        assert_eq!(phon.to_sone(-1.0), None);
        assert_eq!(phon.from_sone(f64::INFINITY), None);
        assert_eq!(LoudnessUnit::Sone.to_sone(0.0), Some(0.0));
        assert_eq!(LoudnessUnit::parse("unknown"), None);
    }
}
