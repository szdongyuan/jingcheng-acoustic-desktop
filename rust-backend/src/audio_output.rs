//! Output intent is independent of audio input. A native route is resolved
//! when a clip opens, while a local binding can be frozen with its recording.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
#[cfg(windows)]
use windows_sys::Win32::System::Threading;

pub(crate) const LEGACY_OUTPUT_FIELDS: [&str; 3] = [
    "output_device_name",
    "output_device_hostapi",
    "output_device_samplerate",
];
pub(crate) const MAX_OUTPUT_TEXT_BYTES: usize = 4096;

/// Optional output metadata may come from older SQLite clients. Bad values
/// are retained for editing but cannot block input or authorize a sink.
pub fn legacy_output_fields_usable(config: &Map<String, Value>) -> bool {
    LEGACY_OUTPUT_FIELDS[..2].iter().all(|&field| {
        config.get(field).is_none_or(|value| {
            value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| text.len() <= MAX_OUTPUT_TEXT_BYTES && !text.contains('\0'))
        })
    }) && config.get(LEGACY_OUTPUT_FIELDS[2]).is_none_or(|value| {
        value.is_null()
            || value.as_str().is_some_and(|text| text.trim().is_empty())
            || legacy_rate(value).is_some()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputHost {
    Wasapi,
    Asio,
}

impl OutputHost {
    pub fn legacy_name(self) -> &'static str {
        match self {
            Self::Wasapi => "Windows WASAPI",
            Self::Asio => "ASIO",
        }
    }

    pub fn from_legacy(name: &str) -> Option<Self> {
        let name = name.trim();
        if name.eq_ignore_ascii_case("Windows WASAPI") || name.eq_ignore_ascii_case("WASAPI") {
            Some(Self::Wasapi)
        } else if name.eq_ignore_ascii_case("ASIO") {
            Some(Self::Asio)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputEndpoint {
    pub host: OutputHost,
    pub device_id: String,
    pub device_name: String,
    pub sample_rate: u32,
}

impl OutputEndpoint {
    pub fn is_valid(&self) -> bool {
        valid_label(&self.device_id) && valid_label(&self.device_name) && self.sample_rate > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FrozenOutput {
    Bound {
        endpoint: OutputEndpoint,
        machine_fingerprint: String,
    },
    RebindRequired,
}

impl FrozenOutput {
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Bound {
                endpoint,
                machine_fingerprint,
            } => {
                endpoint.is_valid()
                    && !machine_fingerprint.is_empty()
                    && machine_fingerprint.len() <= 128
                    && machine_fingerprint
                        .bytes()
                        .all(|byte| byte.is_ascii_graphic())
            }
            Self::RebindRequired => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputRoute {
    DefaultWasapi,
    Bound(OutputEndpoint),
    Legacy {
        host: OutputHost,
        device_name: String,
        sample_rate: Option<u32>,
    },
    Unavailable(String),
}

impl OutputRoute {
    pub fn host(&self) -> Option<OutputHost> {
        match self {
            Self::DefaultWasapi => Some(OutputHost::Wasapi),
            Self::Bound(endpoint) => Some(endpoint.host),
            Self::Legacy { host, .. } => Some(*host),
            Self::Unavailable(_) => None,
        }
    }

    /// Absent binding metadata is compatible with old configurations and
    /// journals. Once a binding was invalidated, its former name is no
    /// longer a substitute for the device that the user confirmed.
    pub fn from_snapshot(
        frozen: Option<&FrozenOutput>,
        config: &Value,
        machine_fingerprint: Option<&str>,
    ) -> Self {
        if let Some(frozen) = frozen {
            return match frozen {
                FrozenOutput::Bound {
                    endpoint,
                    machine_fingerprint: machine,
                } if frozen.is_valid() && machine_fingerprint == Some(machine.as_str()) => {
                    Self::Bound(endpoint.clone())
                }
                _ => Self::Unavailable("配置的音频输出需要在本机重新绑定".into()),
            };
        }

        if LEGACY_OUTPUT_FIELDS.iter().all(|name| {
            let value = &config[*name];
            value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
        }) {
            return Self::DefaultWasapi;
        }
        if config
            .as_object()
            .is_some_and(|config| !legacy_output_fields_usable(config))
        {
            return Self::Unavailable("配置的音频输出需要在本机重新绑定".into());
        }
        let Some(name) = config["output_device_name"]
            .as_str()
            .filter(|name| valid_label(name))
        else {
            return Self::Unavailable("配置的音频输出缺少设备名称".into());
        };
        let Some(host) = config["output_device_hostapi"]
            .as_str()
            .and_then(OutputHost::from_legacy)
        else {
            return Self::Unavailable("配置的音频输出需要选择 WASAPI 或 ASIO 驱动".into());
        };
        Self::Legacy {
            host,
            device_name: name.to_owned(),
            sample_rate: legacy_rate(&config["output_device_samplerate"]),
        }
    }
}

fn valid_label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_OUTPUT_TEXT_BYTES && !text.contains('\0')
}

fn legacy_rate(value: &Value) -> Option<u32> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|&hz| hz > 0.0 && hz <= f64::from(u32::MAX) && hz.fract() == 0.0)
        .map(|hz| hz as u32)
}

/// Best-effort reduction of the current compute thread's Windows CPU priority.
/// Does not change its I/O priority. Does nothing on other platforms.
pub fn lower_compute_thread_priority() {
    #[cfg(windows)]
    set_current_thread_priority(Threading::THREAD_PRIORITY_BELOW_NORMAL);
}

/// Best-effort increase of the current audio worker's Windows CPU priority.
/// Does nothing on other platforms.
pub fn elevate_audio_worker_thread() {
    #[cfg(windows)]
    set_current_thread_priority(Threading::THREAD_PRIORITY_ABOVE_NORMAL);
}

#[cfg(windows)]
fn set_current_thread_priority(priority: Threading::THREAD_PRIORITY) {
    // SAFETY: GetCurrentThread yields a valid pseudo-handle for this thread.
    unsafe {
        let _ = Threading::SetThreadPriority(Threading::GetCurrentThread(), priority);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn priority_helpers_are_safe_to_call_on_spawned_threads() {
        for set_priority in [
            lower_compute_thread_priority as fn(),
            elevate_audio_worker_thread,
        ] {
            std::thread::spawn(set_priority).join().unwrap();
        }
    }

    #[test]
    fn route_host_identifies_default_bound_legacy_and_unavailable_output() {
        for (route, expected) in [
            (OutputRoute::DefaultWasapi, Some(OutputHost::Wasapi)),
            (
                OutputRoute::Bound(OutputEndpoint {
                    host: OutputHost::Asio,
                    device_id: "asio:device".into(),
                    device_name: "driver".into(),
                    sample_rate: 48000,
                }),
                Some(OutputHost::Asio),
            ),
            (
                OutputRoute::Legacy {
                    host: OutputHost::Wasapi,
                    device_name: "speaker".into(),
                    sample_rate: None,
                },
                Some(OutputHost::Wasapi),
            ),
            (OutputRoute::Unavailable("invalid route".into()), None),
        ] {
            assert_eq!(route.host(), expected, "{route:?}");
        }
    }

    #[test]
    fn legacy_output_only_defaults_when_all_fields_are_empty() {
        assert_eq!(
            OutputRoute::from_snapshot(None, &json!({}), None),
            OutputRoute::DefaultWasapi
        );
        let legacy = json!({
            "output_device_name":"Speaker",
            "output_device_hostapi":"Windows WASAPI",
            "output_device_samplerate":48000.0,
        });
        assert_eq!(
            OutputRoute::from_snapshot(None, &legacy, None),
            OutputRoute::Legacy {
                host: OutputHost::Wasapi,
                device_name: "Speaker".into(),
                sample_rate: Some(48000)
            },
        );
        assert!(matches!(
            OutputRoute::from_snapshot(None, &json!({"output_device_name":"Speaker"}), None),
            OutputRoute::Unavailable(_)
        ));
        assert!(matches!(
            OutputRoute::from_snapshot(
                None,
                &json!({
                    "output_device_hostapi":"DirectSound","output_device_name":"Speaker"
                }),
                None
            ),
            OutputRoute::Unavailable(_)
        ));
    }

    #[test]
    fn frozen_binding_can_only_route_to_its_confirmed_endpoint_on_this_machine() {
        let endpoint = OutputEndpoint {
            host: OutputHost::Asio,
            device_id: "asio:device".into(),
            device_name: "driver".into(),
            sample_rate: 48000,
        };
        let value = FrozenOutput::Bound {
            endpoint: endpoint.clone(),
            machine_fingerprint: "this-machine".into(),
        };
        let encoded = serde_json::to_vec(&value).unwrap();
        let frozen: FrozenOutput = serde_json::from_slice(&encoded).unwrap();
        let config =
            json!({"output_device_name":"Speaker","output_device_hostapi":"Windows WASAPI"});
        assert_eq!(
            OutputRoute::from_snapshot(Some(&frozen), &config, Some("this-machine")),
            OutputRoute::Bound(endpoint)
        );
        for revoked in [None, Some("different-machine")] {
            assert!(matches!(
                OutputRoute::from_snapshot(Some(&frozen), &config, revoked),
                OutputRoute::Unavailable(_)
            ));
        }
        assert!(matches!(
            OutputRoute::from_snapshot(
                Some(&FrozenOutput::RebindRequired),
                &config,
                Some("this-machine")
            ),
            OutputRoute::Unavailable(_)
        ));
    }
}
