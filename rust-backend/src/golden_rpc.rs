//! Session-scoped WAV selection and golden binding orchestration. File
//! decoding happens before acquiring the recording storage lease.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use jingchen_backend::golden_assets::{GoldenClip, GoldenSource};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::golden_config::{self, BindingChange, GoldenMode, GoldenPolicy};
use crate::runtime_resources::{RuntimeResources, Work};
use crate::{database, Backend};

type Error = (&'static str, String);

#[derive(Default)]
pub(crate) struct GoldenEditor {
    source: Mutex<Option<SelectedSource>>,
}

struct SelectedSource {
    epoch: u64,
    token: String,
    source: Arc<Mutex<GoldenSource>>,
}

impl GoldenEditor {
    pub(crate) fn clear(&self) {
        let selected = self
            .source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(selected);
    }

    pub(crate) fn release(&self, epoch: u64, token: &str) -> Value {
        let mut selected = self
            .source
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let removed = if selected
            .as_ref()
            .is_some_and(|slot| slot.epoch == epoch && slot.token == token)
        {
            selected.take()
        } else {
            None
        };
        drop(selected);
        json!({"released": removed.is_some()})
    }

    fn opened_source(&self, epoch: u64, source: GoldenSource) -> Result<Value, Error> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes)
            .map_err(|error| ("BACKEND_ERROR", format!("无法建立 WAV 选择会话：{error}")))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut info = json!(source.info());
        info["token"] = Value::String(token.clone());
        let previous = self
            .source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(SelectedSource {
                epoch,
                token,
                source: Arc::new(Mutex::new(source)),
            });
        drop(previous);
        Ok(info)
    }

    fn with_source<T>(
        &self,
        epoch: u64,
        token: &str,
        run: impl FnOnce(&mut GoldenSource) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let source = self
            .source
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .filter(|slot| slot.epoch == epoch && slot.token == token)
            .map(|slot| Arc::clone(&slot.source))
            .ok_or((
                "STALE_GOLDEN_SOURCE",
                "WAV 选择已失效，请重新选择文件".into(),
            ))?;
        let mut source = source.lock().map_err(|_| {
            (
                "STALE_GOLDEN_SOURCE",
                "WAV 无法继续读取，请重新选择文件".into(),
            )
        })?;
        run(&mut source)
    }

    /// Complete only read-only work here. In particular, a cancelled picker
    /// or login change cannot publish an asset from an old editing session.
    pub(crate) fn prepare(
        &self,
        epoch: u64,
        method: &str,
        params: Value,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Pending, Error> {
        match method {
            "config.golden_status" => {
                let _lease = resources.begin(Work::DatabaseRead)?;
                let id = config_id(params.get("config_id"))?;
                let db = database::open_configuration(db_path, true).map_err(database_error)?;
                Ok(Pending::Read(json!(golden_config::inspect(&db, id)?)))
            }
            "config.golden_open_source" => {
                let path = text(&params, "source_path", "WAV 路径无效")?;
                GoldenSource::open(Path::new(path))
                    .map(Pending::Open)
                    .map_err(asset_error)
            }
            "config.golden_source_preview" => {
                let token = text(&params, "source_token", "WAV 选择无效")?;
                let channel = params
                    .get("source_channel")
                    .and_then(Value::as_u64)
                    .and_then(|channel| u16::try_from(channel).ok())
                    .ok_or_else(|| invalid("源通道无效"))?;
                let start = frame(&params, "start_frame")?;
                let end = frame(&params, "end_frame")?;
                let points = match params.get("points") {
                    None => 256,
                    Some(value) => value
                        .as_u64()
                        .filter(|value| (1..=1024).contains(value))
                        .ok_or_else(|| invalid("预览点数无效"))?
                        as usize,
                };
                let waveform = self.with_source(epoch, token, |source| {
                    source
                        .preview(usize::from(channel), start, end, points)
                        .map_err(asset_error)
                })?;
                let mut reply = json!(waveform);
                reply["source_token"] = json!(token);
                Ok(Pending::Read(reply))
            }
            "config.golden_apply" => {
                let request: ApplyRequest =
                    serde_json::from_value(params).map_err(|_| invalid("黄金样本保存参数无效"))?;
                if !matches!(&request.binding, BindingRequest::Clear)
                    && ((request.policy.fft_mode == GoldenMode::Delta
                        && request.policy.fft_overlay)
                        || (request.policy.octave_mode == GoldenMode::Delta
                            && request.policy.octave_overlay))
                {
                    return Err(invalid("差值模式不可同时叠加黄金样本曲线"));
                }
                let id = config_id(Some(&request.config_id))?;
                let config = {
                    let _lease = resources.begin(Work::DatabaseRead)?;
                    let db = database::open_configuration(db_path, true).map_err(database_error)?;
                    golden_config::inspect(&db, id)?
                };
                let channel = check_revision(&config, request.channel_index, &request.revision)?;
                let held_reference = if matches!(&request.binding, BindingRequest::Keep)
                    && request.policy.requires_binding()
                {
                    let binding = channel
                        .binding
                        .as_ref()
                        .ok_or_else(|| invalid("需要先绑定有效的黄金样本"))?;
                    let path = binding
                        .path
                        .as_deref()
                        .ok_or_else(|| invalid("需要先绑定有效的黄金样本"))?;
                    let reference =
                        GoldenSource::open_managed(&managed_root(), path).map_err(asset_error)?;
                    let info = reference.info();
                    if info.channels != 1
                        || Some(info.sample_rate) != config.sample_rate
                        || Some(info.frames) != binding.frames
                    {
                        return Err(invalid("黄金样本采样率、通道数或长度与当前分析窗口不符"));
                    }
                    Some(reference)
                } else {
                    None
                };
                let binding = match request.binding {
                    BindingRequest::Keep => DraftBinding::Keep,
                    BindingRequest::Clear => DraftBinding::Clear,
                    BindingRequest::Replace {
                        source_token,
                        source_channel,
                        start_frame,
                        label,
                    } => {
                        let rate = config
                            .sample_rate
                            .ok_or_else(|| invalid("配置采样率无效"))?;
                        let frames = config
                            .analysis_frames
                            .ok_or_else(|| invalid("配置分析窗口无效"))?;
                        let start = parse_frame(&start_frame)?;
                        let clip = self.with_source(epoch, &source_token, |source| {
                            source
                                .extract(
                                    usize::from(source_channel),
                                    start,
                                    frames,
                                    rate,
                                    label.as_deref(),
                                )
                                .map_err(asset_error)
                        })?;
                        DraftBinding::Replace(clip)
                    }
                };
                Ok(Pending::Save(Draft {
                    id,
                    channel: request.channel_index,
                    revision: request.revision,
                    policy: request.policy,
                    binding,
                    held_reference,
                }))
            }
            _ => Err(("METHOD_NOT_FOUND", "未知的黄金样本操作".into())),
        }
    }
}

pub(crate) enum Pending {
    Read(Value),
    Open(GoldenSource),
    Save(Draft),
}

impl Pending {
    /// The caller holds the current login gate until the result is published.
    pub(crate) fn finish(
        self,
        editor: &GoldenEditor,
        epoch: u64,
        db_path: &Path,
        resources: &Arc<RuntimeResources>,
    ) -> Result<Value, Error> {
        match self {
            Self::Read(value) => Ok(value),
            Self::Open(source) => editor.opened_source(epoch, source),
            Self::Save(draft) => draft.save(db_path, resources),
        }
    }
}

pub(crate) struct Draft {
    id: i64,
    channel: u16,
    revision: String,
    policy: GoldenPolicy,
    binding: DraftBinding,
    held_reference: Option<GoldenSource>,
}

enum DraftBinding {
    Keep,
    Clear,
    Replace(GoldenClip),
}

impl Draft {
    fn save(self, db_path: &Path, resources: &Arc<RuntimeResources>) -> Result<Value, Error> {
        let _held_reference = self.held_reference;
        let _lease = resources.begin(Work::Storage)?;
        let mut db = database::open_configuration(db_path, false).map_err(database_error)?;
        let config = golden_config::inspect(&db, self.id)?;
        check_revision(&config, self.channel, &self.revision)?;

        // Publish a new unique and synced asset before updating its reference.
        // On a failed or unconfirmed commit, never remove the previous asset
        // or a file that might now be referenced by an accepted commit.
        let mut published = None;
        let change = match self.binding {
            DraftBinding::Keep => BindingChange::Keep,
            DraftBinding::Clear => BindingChange::Clear,
            DraftBinding::Replace(clip) => {
                published = Some(
                    clip.publish(&managed_root(), self.id, usize::from(self.channel))
                        .map_err(asset_error)?,
                );
                BindingChange::Replace(
                    published
                        .as_ref()
                        .expect("published golden sample is held")
                        .binding(),
                )
            }
        };
        let channel = golden_config::update(
            &mut db,
            self.id,
            self.channel,
            &self.revision,
            self.policy,
            change,
        )?;
        drop(published);
        Ok(json!(channel))
    }
}

fn managed_root() -> PathBuf {
    database::configured_base_directory()
        .join("data")
        .join("golden_samples")
}

fn check_revision<'a>(
    config: &'a golden_config::GoldenConfig,
    channel: u16,
    revision: &str,
) -> Result<&'a golden_config::GoldenChannel, Error> {
    config
        .channels
        .iter()
        .find(|current| current.channel_index == channel && current.revision == revision)
        .ok_or(("STALE_CONFIG", "配置或黄金样本已变化，请重新读取".into()))
}

#[derive(Deserialize)]
struct ApplyRequest {
    config_id: Value,
    channel_index: u16,
    revision: String,
    policy: GoldenPolicy,
    binding: BindingRequest,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BindingRequest {
    Keep,
    Clear,
    Replace {
        source_token: String,
        source_channel: u16,
        start_frame: String,
        label: Option<String>,
    },
}

pub(crate) fn authorize(backend: &Backend) -> Result<(), Error> {
    match backend.user.as_ref().map(|(_, role)| role.as_str()) {
        Some("管理员" | "工程师") => Ok(()),
        Some(_) => Err(("FORBIDDEN", "当前用户没有修改配置的权限".into())),
        None => Err(("UNAUTHENTICATED", "请先登录".into())),
    }
}

pub(crate) fn text<'a>(params: &'a Value, field: &str, message: &str) -> Result<&'a str, Error> {
    params
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid(message))
}

fn config_id(value: Option<&Value>) -> Result<i64, Error> {
    value
        .and_then(|value| {
            if let Some(id) = value.as_str() {
                if id.bytes().all(|byte| byte.is_ascii_digit()) {
                    id.parse().ok()
                } else {
                    None
                }
            } else {
                value.as_i64().filter(|id| *id <= 9_007_199_254_740_991)
            }
        })
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid("配置 ID 无效"))
}

fn frame(params: &Value, field: &str) -> Result<u64, Error> {
    parse_frame(text(params, field, "采样帧位置无效")?)
}

fn parse_frame(value: &str) -> Result<u64, Error> {
    if value.len() <= 20 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        if let Ok(frame) = value.parse() {
            return Ok(frame);
        }
    }
    Err(invalid("采样帧位置无效"))
}

fn invalid(message: impl Into<String>) -> Error {
    ("INVALID_ARGUMENT", message.into())
}

fn asset_error(error: jingchen_backend::golden_assets::GoldenAssetError) -> Error {
    ("GOLDEN_WAV_ERROR", error.to_string())
}

fn database_error(message: String) -> Error {
    ("DATABASE_ERROR", message)
}
