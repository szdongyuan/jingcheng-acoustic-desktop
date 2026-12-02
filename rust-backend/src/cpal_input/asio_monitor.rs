//! Resolve optional ASIO monitoring without a second driver enumeration.

use cpal::traits::DeviceTrait;

use crate::audio_output::{OutputHost, OutputRoute};

use super::{HostKind, InputConfig};

pub(super) enum AsioMonitorTarget {
    Exact,
    Legacy(LegacyTarget),
}

impl AsioMonitorTarget {
    pub(super) fn for_input(route: OutputRoute, input: &InputConfig) -> Result<Self, String> {
        if input.host != HostKind::Asio {
            return Err("ASIO 实时监听需要使用 ASIO 录音输入".into());
        }
        match route {
            // Duplex has a single clock. The saved output rate remains the
            // preference for standalone playback, not a change to capture.
            OutputRoute::Bound(endpoint)
                if endpoint.host == OutputHost::Asio && endpoint.device_id == input.device_id =>
            {
                Ok(Self::Exact)
            }
            OutputRoute::Legacy {
                host: OutputHost::Asio,
                device_name,
                ..
            } => Ok(Self::Legacy(LegacyTarget {
                name: device_name,
                matching_input: Ok(None),
            })),
            OutputRoute::Unavailable(reason) => Err(reason),
            _ => Err("ASIO 实时监听需要指定与录音输入相同的驱动".into()),
        }
    }

    pub(super) fn observe(&mut self, device: &cpal::Device, is_recording_input: bool) {
        if let Self::Legacy(legacy) = self {
            if legacy.matching_input.is_err() {
                return;
            }
            // ASIO descriptions use channel counts cached in the current
            // input enumeration. Querying a separate output host could open
            // driver buffers and change the hardware clock.
            match device.description() {
                Ok(description) => legacy.observe(
                    description.name(),
                    description.direction() == cpal::DeviceDirection::Duplex,
                    is_recording_input,
                ),
                Err(error) => {
                    legacy.matching_input = Err(format!("无法核对 ASIO 监听设备：{error}"));
                }
            }
        }
    }

    pub(super) fn confirm(self) -> Result<(), String> {
        match self {
            Self::Exact => Ok(()),
            Self::Legacy(legacy) => match legacy.matching_input? {
                Some(true) => Ok(()),
                Some(false) => Err("配置的 ASIO 监听设备与录音输入使用不同驱动".into()),
                None => Err("未找到与旧配置同名且可输出的 ASIO 输入设备".into()),
            },
        }
    }
}

pub(super) struct LegacyTarget {
    name: String,
    matching_input: Result<Option<bool>, String>,
}

impl LegacyTarget {
    fn observe(&mut self, name: &str, duplex: bool, is_recording_input: bool) {
        if name != self.name || !duplex || self.matching_input.is_err() {
            return;
        }
        self.matching_input = if matches!(self.matching_input, Ok(None)) {
            Ok(Some(is_recording_input))
        } else {
            Err("存在多个同名 ASIO 监听设备，请重新选择确切端点".into())
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_output::OutputEndpoint;

    fn input() -> InputConfig {
        InputConfig {
            dyblue: None,
            host: HostKind::Asio,
            device_id: "asio:recording".into(),
            sample_rate: 48_000,
            channels: 2,
            channel_scales_v: vec![1.0; 2],
            max_callback_frames: 4096,
            queue_capacity: 16,
        }
    }

    #[test]
    fn bound_monitor_requires_asio_and_exact_recording_driver() {
        let input = input();
        let endpoint = |host, device_id: &str| {
            OutputRoute::Bound(OutputEndpoint {
                host,
                device_id: device_id.into(),
                device_name: "shared display name".into(),
                sample_rate: 44_100,
            })
        };
        assert!(
            AsioMonitorTarget::for_input(endpoint(OutputHost::Asio, &input.device_id), &input)
                .and_then(AsioMonitorTarget::confirm)
                .is_ok()
        );
        assert!(
            AsioMonitorTarget::for_input(endpoint(OutputHost::Asio, "asio:other"), &input).is_err()
        );
        assert!(AsioMonitorTarget::for_input(
            endpoint(OutputHost::Wasapi, &input.device_id),
            &input
        )
        .is_err());
        assert!(AsioMonitorTarget::for_input(OutputRoute::DefaultWasapi, &input).is_err());
    }

    #[test]
    fn legacy_monitor_requires_unique_duplex_name_on_recording_driver() {
        let route = OutputRoute::Legacy {
            host: OutputHost::Asio,
            device_name: "Interface".into(),
            sample_rate: None,
        };
        let confirm = |records: &[(&str, bool, bool)]| {
            let mut target = AsioMonitorTarget::for_input(route.clone(), &input()).unwrap();
            let AsioMonitorTarget::Legacy(legacy) = &mut target else {
                panic!("legacy route must check cached device metadata");
            };
            for &(name, duplex, is_recording_input) in records {
                legacy.observe(name, duplex, is_recording_input);
            }
            target.confirm()
        };
        assert!(confirm(&[("Interface", false, false), ("Interface", true, true)]).is_ok());
        assert!(confirm(&[("Interface", false, true)])
            .unwrap_err()
            .contains("未找到"));
        assert!(
            confirm(&[("Other", true, true), ("Interface", true, false)])
                .unwrap_err()
                .contains("不同驱动")
        );
        assert!(
            confirm(&[("Interface", true, true), ("Interface", true, false)])
                .unwrap_err()
                .contains("多个同名")
        );
    }
}
