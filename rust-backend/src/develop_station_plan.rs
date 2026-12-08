//! Read-only develop station preflight. Nothing here opens a PLC or CPAL device.
//!
//! All configuration, PLC and managed-input rows are frozen in one SQLite
//! read transaction. The machine-local CPAL binding store is a separate DB:
//! `current` checks each binding against that configuration snapshot, but its
//! separate reads are not one atomic cross-database snapshot. The future owner
//! must hold its binding/edit gate and recheck before opening any device.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Instant;

use jingchen_backend::config_id_history::is_generation;
use jingchen_backend::cpal_input::HostKind;
use jingchen_backend::dyblue_protocol::DyblueInputType;
use jingchen_backend::plc_trigger::Observation;
use rusqlite::{Connection, Transaction};
use serde_json::{Map, Value};

use crate::develop_capture_plan::CapturePlan;
use crate::develop_native_binding::NativeBinding;
use crate::develop_plc_output_plan::{DeclaredOutputContract, FrozenPlcOutput};
use crate::develop_plc_trigger_input::{
    FrozenPlcInput, ObservedWorkorder, StartObservation, TriggerReader,
};

type PlanError = (&'static str, String);
type Result<T> = std::result::Result<T, PlanError>;

// Matches the currently supported concurrent resident recording windows.
pub(crate) const MAX_STATIONS: usize = 6;

#[derive(Clone, Debug)]
pub(crate) struct StationSelection {
    pub(crate) config_id: i64,
    /// None skips a caller-supplied check. Some(None) explicitly expects no
    /// stored generation; Some(Some(value)) requires that exact generation.
    pub(crate) expected_generation: Option<Option<String>>,
    /// No output is inferred for a read-only station. A write-capable plan
    /// requires both an explicit nonzero policy revision and declarations.
    pub(crate) output_contract: Option<VersionedOutputContract>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VersionedOutputContract {
    pub(crate) revision: NonZeroU64,
    pub(crate) declared: DeclaredOutputContract,
}

pub(crate) struct StationPlanSet {
    stations: Vec<StationPlan>,
}

/// These facts are immutable through this interface and preserve selection
/// order. A frozen plan is not a device lease or permission to start capture.
pub(crate) struct StationPlan {
    plc: FrozenPlcInput,
    capture: CapturePlan,
    binding: NativeBinding,
    channel_ranges_v: Option<Vec<f64>>,
    channel_input_types: Option<Vec<DyblueInputType>>,
    output: Option<StationOutput>,
}

#[derive(Clone, Debug)]
pub(crate) struct StationOutput {
    revision: NonZeroU64,
    plan: FrozenPlcOutput,
    layout_fingerprint: [u8; 32],
}

impl StationOutput {
    pub(crate) fn revision(&self) -> NonZeroU64 {
        self.revision
    }
    pub(crate) fn plan(&self) -> &FrozenPlcOutput {
        &self.plan
    }
    pub(crate) fn layout_fingerprint(&self) -> [u8; 32] {
        self.layout_fingerprint
    }
}

/// Data for a future run, coupled to the exact observed PLC event. This is
/// not an admission permit or a claim about PLC/ADC physical timing.
pub(crate) struct StationRunPlan {
    pub(crate) plc: FrozenPlcInput,
    pub(crate) capture: CapturePlan,
    pub(crate) binding: NativeBinding,
    pub(crate) workorder: ObservedWorkorder,
    /// Original Instant sampled next to this workorder's trigger QPC.
    pub(crate) observed_at: Instant,
    pub(crate) output: Option<StationOutput>,
}

impl StationPlanSet {
    /// No native enumeration or network access occurs here. SQLite and the
    /// binding-file open can block: run this before arming and off the source
    /// actor/dispatcher. The caller must later verify the endpoint and retain
    /// the exact configuration, binding, station-transport and source gates.
    pub(crate) fn load(
        config: &Connection,
        binding_path: &Path,
        selection: &[StationSelection],
    ) -> Result<Self> {
        let data = binding_path.parent().ok_or_else(|| invalid("缺少采集硬件配置目录"))?;
        let files = crate::develop_channel_workbench::lock(data)?;
        if let Some(path) = config.path().filter(|path| !path.is_empty()) {
            files.ensure_v2_migrated(Path::new(path))?;
        }
        let mut by_hardware = BTreeMap::new();
        let mut plans = Self::load_with(config, selection, |tx, hardware_id| {
            let (binding, ranges, input_types) = files.binding_and_ranges(tx, hardware_id)?;
            by_hardware.insert(hardware_id as u64, (ranges, input_types));
            Ok(binding)
        })?;
        let mut source_settings = BTreeMap::new();
        for station in &mut plans.stations {
            let settings = &by_hardware[&station.binding.hardware_id];
            if source_settings.insert(&station.binding.device_id, settings)
                .is_some_and(|prior| prior != settings)
            {
                return Err(("WORKBENCH_RANGE_CONFLICT", "同一输入设备的工位量程或输入模式不一致".into()));
            }
            (station.channel_ranges_v, station.channel_input_types) = settings.clone();
        }
        Ok(plans)
    }

    fn load_with(
        config: &Connection,
        selection: &[StationSelection],
        mut binding_lookup: impl FnMut(&Transaction<'_>, i64) -> Result<Option<NativeBinding>>,
    ) -> Result<Self> {
        validate_selection(selection)?;
        let tx = config.unchecked_transaction().map_err(|error| {
            (
                "CONFIG_SNAPSHOT_ERROR",
                format!("无法建立工位配置快照：{error}"),
            )
        })?;
        // Establish and validate all PLC routes before reading native binding
        // sidecars, and before any caller can open a socket.
        let plc_plans = freeze_plc_routes(&tx, selection)?;
        let mut routes = Vec::with_capacity(plc_plans.len());
        for (plc, selected) in plc_plans.into_iter().zip(selection) {
            let output = match selected.output_contract {
                None => None,
                Some(contract) => {
                    let plan = FrozenPlcOutput::load_in_transaction(&tx, &plc, contract.declared)
                        .map_err(|detail| {
                        (
                            "PLC_OUTPUT_INVALID",
                            format!("配置 {}：{detail}", plc.config_id),
                        )
                    })?;
                    Some(StationOutput {
                        revision: contract.revision,
                        layout_fingerprint: plan.layout_fingerprint(),
                        plan,
                    })
                }
            };
            routes.push((plc, output));
        }
        let mut bindings = BTreeMap::<u64, NativeBinding>::new();
        let mut stations: Vec<StationPlan> = Vec::with_capacity(selection.len());
        for (plc, output) in routes {
            let capture = CapturePlan::read(&tx, plc.config_id, &Value::Null)?;
            if capture.config_id != plc.config_id
                || capture.config_snapshot["config"]["plc_id"].as_i64() != Some(plc.plc_id)
                || !capture.config_snapshot["workorder"]
                    .as_object()
                    .is_some_and(Map::is_empty)
            {
                return Err((
                    "PLC_CONFIG_INVALID",
                    format!("配置 {} 的录音与 PLC 快照不一致", plc.config_id),
                ));
            }
            let hardware_id = capture.hardware.hardware_id;
            let binding = match bindings.get(&hardware_id) {
                Some(binding) => binding.clone(),
                None => {
                    let id = i64::try_from(hardware_id)
                        .map_err(|_| invalid("受管音频设备编号超出范围"))?;
                    let binding = binding_lookup(&tx, id)?.ok_or((
                        "NATIVE_BINDING_REQUIRED",
                        "请先在采集硬件中确认输入设备对应的系统设备".into(),
                    ))?;
                    validate_binding(&capture, &binding)?;
                    bindings.insert(hardware_id, binding.clone());
                    binding
                }
            };
            validate_binding(&capture, &binding)?;
            for prior in &stations {
                validate_source_pair(&prior.binding, &binding)?;
            }
            stations.push(StationPlan {
                plc,
                capture,
                binding,
                channel_ranges_v: None,
                channel_input_types: None,
                output,
            });
        }
        tx.commit().map_err(|error| {
            (
                "CONFIG_SNAPSHOT_ERROR",
                format!("无法结束工位配置快照：{error}"),
            )
        })?;
        Ok(Self { stations })
    }

    pub(crate) fn stations(&self) -> &[StationPlan] {
        &self.stations
    }

    pub(crate) fn into_stations(self) -> Vec<StationPlan> {
        self.stations
    }
}

impl StationPlan {
    pub(crate) fn plc(&self) -> &FrozenPlcInput {
        &self.plc
    }
    pub(crate) fn capture(&self) -> &CapturePlan {
        &self.capture
    }
    pub(crate) fn binding(&self) -> &NativeBinding {
        &self.binding
    }
    pub(crate) fn channel_ranges_v(&self) -> Option<Vec<f64>> {
        self.channel_ranges_v.clone()
    }
    pub(crate) fn channel_input_types(&self) -> Option<Vec<DyblueInputType>> {
        self.channel_input_types.clone()
    }
    pub(crate) fn output(&self) -> Option<&StationOutput> {
        self.output.as_ref()
    }

    /// Bind already-observed workorder fields to a copy of the original
    /// workorder-free plan, without rereading configuration. The caller must
    /// have protected the trigger/audio first: cloning this frozen JSON is not
    /// a real-time operation. The live coordinator must keep verifying the
    /// same source and tracker before admission and after asynchronous work.
    pub(crate) fn with_workorder(
        &self,
        reader: &TriggerReader,
        observation: &StartObservation,
        order: &ObservedWorkorder,
        audio_generation: NonZeroU64,
    ) -> Result<StationRunPlan> {
        if reader.plan() != &self.plc
            || !observation.level
            || !matches!(observation.observation, Observation::Detected(event) if event == order.trigger)
            || reader.observed_at_for(order.trigger) != Some(observation.observed_at)
            || order.config_id != self.plc.config_id
            || order.plc_id != self.plc.plc_id
            || order.trigger.id.generation == 0
            || order.trigger.id.sequence == 0
            || order.trigger.audio_generation != Some(audio_generation)
            || reader.tracker().pending().map(|pending| pending.event) != Some(order.trigger)
            || reader.tracker().fault().is_some()
            || reader.tracker().observation_gap().is_some()
        {
            return Err((
                "PLC_TRIGGER_STALE",
                "工单、PLC 触发或音频代数与冻结工位不一致".into(),
            ));
        }
        let mut workorder = Map::new();
        for (key, value, limit) in [("sn", &order.sn, 15), ("model", &order.model, 36)] {
            if let Some(text) = value {
                if text.len() > limit
                    || !text.is_ascii()
                    || text.contains('\0')
                    || text.trim() != text
                {
                    return Err(("PLC_WORKORDER_INVALID", "PLC 工单文字无效".into()));
                }
                // Match develop's saved workorder projection while retaining
                // Some("") versus None in the original typed observation.
                if !text.is_empty() {
                    workorder.insert(key.into(), Value::String(text.clone()));
                }
            }
        }
        if let Some(speed) = order.rotation_speed {
            workorder.insert("rotation_speed".into(), Value::from(f64::from(speed)));
        }
        if self.plc.torque_configured() {
            if let Some(torque) = order.torque {
                workorder.insert("torque".into(), serde_json::json!(f64::from(torque)));
            }
            if let Some(source) = &order.torque_source {
                workorder.insert("torque_source".into(), serde_json::json!(source));
            }
            if let Some(status) = &order.torque_status {
                workorder.insert("torque_status".into(), serde_json::json!(status));
            }
        }
        let mut config_snapshot = self.capture.config_snapshot.clone();
        let root = config_snapshot
            .as_object_mut()
            .ok_or_else(|| invalid("冻结配置快照无效"))?;
        if !root
            .get("workorder")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            return Err(invalid("预检配置意外含有其他工单"));
        }
        root.insert("workorder".into(), Value::Object(workorder));
        let capture = CapturePlan {
            config_id: self.capture.config_id,
            filter_policy: self.capture.filter_policy,
            hardware: self.capture.hardware.clone(),
            physical_columns: self.capture.physical_columns.clone(),
            spec: self.capture.spec,
            config_snapshot,
            calibration_snapshot: self.capture.calibration_snapshot.clone(),
            frozen_output: self.capture.frozen_output.clone(),
            current_meter: self.capture.current_meter.clone(),
        };
        Ok(StationRunPlan {
            plc: self.plc.clone(),
            capture,
            binding: self.binding.clone(),
            workorder: order.clone(),
            observed_at: observation.observed_at,
            output: self.output.clone(),
        })
    }
}

fn validate_selection(selection: &[StationSelection]) -> Result<()> {
    let mut ids = BTreeSet::new();
    if selection.is_empty()
        || selection.len() > MAX_STATIONS
        || selection.iter().any(|row| {
            row.config_id <= 0
                || !ids.insert(row.config_id)
                || row
                    .expected_generation
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some_and(|generation| !is_generation(generation))
        })
    {
        return Err((
            "STATION_SELECTION_INVALID",
            format!("请选择 1 至 {MAX_STATIONS} 个不同的有效配置"),
        ));
    }
    Ok(())
}

fn freeze_plc_routes(
    tx: &Transaction<'_>,
    selection: &[StationSelection],
) -> Result<Vec<FrozenPlcInput>> {
    let mut owners = BTreeSet::new();
    let mut routes = BTreeSet::new();
    let mut plans = Vec::with_capacity(selection.len());
    for row in selection {
        let plc =
            FrozenPlcInput::load_in_transaction(tx, row.config_id, None).map_err(|detail| {
                (
                    "PLC_CONFIG_INVALID",
                    format!("配置 {}：{detail}", row.config_id),
                )
            })?;
        if row
            .expected_generation
            .as_ref()
            .is_some_and(|expected| expected != &plc.config_generation)
        {
            return Err((
                "CONFIG_SELECTION_CHANGED",
                format!("配置 {} 的代数已变化", row.config_id),
            ));
        }
        let route = (plc.settings.endpoint, plc.settings.rack, plc.settings.slot, plc.db);
        if !owners.insert(plc.plc_id) || !routes.insert(route) {
            return Err((
                "PLC_ROUTE_CONFLICT",
                "多个配置绑定到同一 PLC 或同一连接端点的同一 DB 块".into(),
            ));
        }
        plans.push(plc);
    }
    Ok(plans)
}

fn validate_binding(capture: &CapturePlan, binding: &NativeBinding) -> Result<()> {
    let hardware = &capture.hardware;
    if binding.hardware_id != hardware.hardware_id
        || binding.hardware_revision != hardware.hardware_revision
        || binding.sample_rate_hz != capture.spec.sample_rate
        || binding.channel_count != hardware.descriptor.input_channels
        || binding.binding_revision == 0
        || binding.device_id.is_empty()
        || binding.sample_formats.is_empty()
    {
        return Err((
            "NATIVE_BINDING_STALE",
            "输入设备绑定与已保存配置不一致".into(),
        ));
    }
    Ok(())
}

fn validate_source_pair(first: &NativeBinding, second: &NativeBinding) -> Result<()> {
    let same_exact = first.host == second.host && first.device_id == second.device_id;
    if same_exact {
        if first.sample_rate_hz != second.sample_rate_hz
            || first.channel_count != second.channel_count
            || first.sample_formats != second.sample_formats
        {
            return Err((
                "CAPTURE_SOURCE_CONFLICT",
                "同一输入设备的采样格式不一致".into(),
            ));
        }
    } else if first.host == HostKind::Asio || second.host == HostKind::Asio {
        return Err((
            "CAPTURE_SOURCE_CONFLICT",
            "当前 ASIO 输入不能与其他设备同时驻留".into(),
        ));
    } else if first.host == HostKind::Wasapi && second.host == HostKind::Wasapi
        && first.device_id.eq_ignore_ascii_case(&second.device_id)
    {
        return Err((
            "CAPTURE_SOURCE_CONFLICT",
            "输入设备编号仅大小写不同，无法建立独立驻留源".into(),
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> PlanError {
    ("CONFIG_ERROR", message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jingchen_backend::audio_generation::ActiveAudioGeneration;
    use jingchen_backend::qpc_alignment::QpcClock;
    use rusqlite::params;
    use serde_json::json;

    use crate::develop_plc_output_plan::{ErrorEncoding, Field, S7Write};
    use crate::plc_transport::PlcTransport;

    fn selections(ids: &[i64]) -> Vec<StationSelection> {
        ids.iter()
            .map(|&config_id| StationSelection {
                config_id,
                expected_generation: Some(None),
                output_contract: None,
            })
            .collect()
    }

    fn fixture() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        install_fixture(&conn);
        conn
    }

    fn install_fixture(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE test_config_table(config_id INTEGER,config_name TEXT,plc_id INTEGER,
                 input_hardware_device_id INTEGER,input_device_samplerate REAL,selected_channels TEXT,
                 record_duration REAL,analysis_duration REAL,analysis_window_offset_ms INTEGER,
                 fault_types_json TEXT,manual_judgment_buttons_visible INTEGER);
             CREATE TABLE channel_config_table(channel_config_id INTEGER,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(binding_id INTEGER,config_id INTEGER);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER,alias TEXT,hardware_revision INTEGER,
                 stable_backend_uid TEXT,descriptor_device_name TEXT,descriptor_hostapi_name TEXT,
                 descriptor_sample_rate_hz REAL,descriptor_input_channels INTEGER,calibration_revision INTEGER,
                 calibration_json TEXT,created_time TEXT,updated_time TEXT);
             CREATE TABLE plc_table(id INTEGER,plc_name TEXT,plc_ip TEXT,plc_rack INTEGER,plc_slot INTEGER,
                 plc_db_number INTEGER,plc_poll_interval_ms INTEGER,plc_reconnect_interval_ms INTEGER);
             CREATE TABLE plc_field_offset_table(plc_id INTEGER,start_signal_offset TEXT,sn_code_offset TEXT,
                 product_model_offset TEXT,rotation_speed_offset TEXT,current_value_offset TEXT,
                 res_testing_signal_offset TEXT,res_finish_signal_offset TEXT,res_error_code_offset TEXT,
                 res_sn_code_offset TEXT,res_result_offset TEXT,res_score_offset TEXT,res_spl_offset TEXT,
                 res_loudness_offset TEXT,res_vibrate_data_offset TEXT,res_ai_score_offset TEXT,
                 res_product_model_offset TEXT,res_spl_limit_up_offset TEXT,res_spl_limit_down_offset TEXT,
                 res_loudness_limit_up_offset TEXT,res_loudness_limit_down_offset TEXT,
                 res_vibrate_limit_up_offset TEXT,res_vibrate_limit_down_offset TEXT,res_ai_score_limit_down_offset TEXT);
             INSERT INTO test_config_table VALUES
                 (1,'工位 A',11,31,48000,'[0,1]',1.0,1.0,0,'[]',1),
                 (2,'工位 B',12,31,48000,'[0,1]',1.0,1.0,0,'[]',1);
             INSERT INTO channel_config_table VALUES(1,1,0),(2,1,1),(3,2,0),(4,2,1);
             INSERT INTO plc_table VALUES(11,'PLC A','127.0.0.1:1102',0,1,7,50,3000),
                 (12,'PLC B','127.0.0.1:1103',0,1,8,50,3000);
             INSERT INTO plc_field_offset_table(plc_id,start_signal_offset,sn_code_offset,product_model_offset,rotation_speed_offset)
                 VALUES(11,'0.2','8.0','40.0','90.0'),
                 (12,'1.0',NULL,NULL,NULL);",
        ).unwrap();
        let calibration = r#"{"version":2,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0},{"channel_index":1,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}]}"#;
        conn.execute(
            "INSERT INTO managed_audio_input_table VALUES(31,'输入',2,NULL,'合成输入','Windows WASAPI',48000,2,3,?1,'2026','2026')",
            params![calibration],
        ).unwrap();
    }

    fn binding(id: i64, host: HostKind, device_id: &str) -> NativeBinding {
        NativeBinding {
            hardware_id: id as u64,
            hardware_revision: 2,
            hardware_signature: "a".repeat(64),
            binding_revision: 1,
            host,
            device_id: device_id.into(),
            device_name: "合成输入".into(),
            sample_rate_hz: 48_000,
            channel_count: 2,
            sample_formats: vec!["F32".into()],
        }
    }

    fn output_contract_for_first() -> VersionedOutputContract {
        VersionedOutputContract {
            revision: NonZeroU64::new(7).unwrap(),
            declared: DeclaredOutputContract {
                error_encoding: ErrorEncoding::Int16,
                input_sn_capacity: Some(15),
                input_model_capacity: Some(36),
                output_sn_capacity: Some(15),
                output_model_capacity: None,
            },
        }
    }

    fn add_output_layout(conn: &Connection) {
        conn.execute_batch(
            "UPDATE plc_field_offset_table SET res_testing_signal_offset='0.3',
                 res_finish_signal_offset='0.4',res_result_offset='0.5',
                 res_error_code_offset='104.0',res_sn_code_offset='112.0',res_score_offset='132.0'
             WHERE plc_id=11;
             UPDATE plc_field_offset_table SET res_testing_signal_offset='1.1',
                 res_finish_signal_offset='1.2',res_result_offset='1.3',
                 res_error_code_offset='104.0',res_score_offset='132.0' WHERE plc_id=12;",
        )
        .unwrap();
    }

    #[test]
    fn freezes_two_ordered_routes_one_config_snapshot_and_shared_binding_once() {
        let conn = fixture();
        let before = conn.total_changes();
        let mut calls = Vec::new();
        let plans = StationPlanSet::load_with(&conn, &selections(&[2, 1]), |_, id| {
            calls.push(id);
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        })
        .unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(calls, [31]);
        assert_eq!(
            plans
                .stations()
                .iter()
                .map(|p| p.plc().config_id)
                .collect::<Vec<_>>(),
            [2, 1]
        );
        assert_eq!(
            plans
                .stations()
                .iter()
                .map(|p| p.plc().plc_id)
                .collect::<Vec<_>>(),
            [12, 11]
        );
        assert_eq!(plans.stations()[0].capture().spec.expected_frames, 48_000);
        assert_eq!(plans.stations()[1].capture().physical_columns, [0, 1]);
        assert_eq!(
            plans.stations()[1].capture().config_snapshot["workorder"],
            json!({})
        );
        assert_eq!(plans.stations()[0].binding().binding_revision, 1);
        assert!(plans
            .stations()
            .iter()
            .all(|station| station.output().is_none()));
    }

    #[test]
    fn optional_output_is_frozen_with_an_explicit_revision_before_binding_lookup() {
        let conn = fixture();
        add_output_layout(&conn);
        let mut selection = selections(&[1, 2]);
        selection[0].output_contract = Some(output_contract_for_first());
        let before = conn.total_changes();
        let plans = StationPlanSet::load_with(&conn, &selection, |_, id| {
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        })
        .unwrap();
        assert_eq!(conn.total_changes(), before);
        let output = plans.stations()[0].output().unwrap();
        assert_eq!(output.revision(), NonZeroU64::new(7).unwrap());
        assert_eq!(output.plan().station(), plans.stations()[0].plc());
        assert_eq!(
            output.layout_fingerprint(),
            output.plan().layout_fingerprint()
        );
        assert_eq!(
            output.plan().reset_writes(),
            [
                S7Write::Bit {
                    field: Field::Testing,
                    db: 7,
                    byte: 0,
                    bit: 3,
                    value: true
                },
                S7Write::Bit {
                    field: Field::Start,
                    db: 7,
                    byte: 0,
                    bit: 2,
                    value: false
                },
            ]
        );
        assert!(plans.stations()[1].output().is_none());
        assert!(NonZeroU64::new(0).is_none());

        conn.execute(
            "UPDATE plc_field_offset_table SET res_error_code_offset='90.0' WHERE plc_id=11",
            [],
        )
        .unwrap();
        assert_eq!(
            StationPlanSet::load_with(&conn, &selection, |_, _| panic!(
                "invalid output must precede binding lookup"
            ))
            .err()
            .unwrap()
            .0,
            "PLC_OUTPUT_INVALID"
        );
    }

    #[test]
    fn concurrent_config_edit_does_not_mix_station_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("isolated-config.db");
        let reader = Connection::open(&path).unwrap();
        reader.pragma_update(None, "journal_mode", "WAL").unwrap();
        install_fixture(&reader);
        let writer = Connection::open(&path).unwrap();
        let plans = StationPlanSet::load_with(&reader, &selections(&[1, 2]), |_, id| {
            // This commit occurs after the first station is read but before
            // the second capture plan. WAL permits the independent writer.
            writer.execute(
                "UPDATE test_config_table SET config_name='changed',record_duration=2.0 WHERE config_id=2",
                [],
            ).unwrap();
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        }).unwrap();
        assert_eq!(plans.stations()[1].capture().spec.expected_frames, 48_000);
        assert_eq!(
            plans.stations()[1].capture().config_snapshot["config"]["config_name"],
            "工位 B"
        );
        assert_eq!(
            writer
                .query_row(
                    "SELECT config_name FROM test_config_table WHERE config_id=2",
                    [],
                    |row| row.get::<_, String>(0)
                )
                .unwrap(),
            "changed"
        );
    }

    #[test]
    fn concurrent_output_edit_cannot_change_already_frozen_station_layout() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("isolated-output.db");
        let reader = Connection::open(&path).unwrap();
        reader.pragma_update(None, "journal_mode", "WAL").unwrap();
        install_fixture(&reader);
        add_output_layout(&reader);
        let writer = Connection::open(&path).unwrap();
        let mut selection = selections(&[1]);
        selection[0].output_contract = Some(output_contract_for_first());
        let plans = StationPlanSet::load_with(&reader, &selection, |_, id| {
            writer
                .execute(
                    "UPDATE plc_field_offset_table SET res_score_offset='136.0' WHERE plc_id=11",
                    [],
                )
                .unwrap();
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        })
        .unwrap();
        let frozen_hash = plans.stations()[0].output().unwrap().layout_fingerprint();
        let refreshed = StationPlanSet::load_with(&reader, &selection, |_, id| {
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        })
        .unwrap();
        assert_ne!(
            frozen_hash,
            refreshed.stations()[0]
                .output()
                .unwrap()
                .layout_fingerprint()
        );
        assert_eq!(
            plans.stations()[0].output().unwrap().revision(),
            NonZeroU64::new(7).unwrap()
        );
    }

    #[test]
    fn rejects_invalid_selection_and_duplicate_plc_before_binding_lookup() {
        let conn = fixture();
        for selection in [
            vec![],
            selections(&[1, 1]),
            selections(&[0]),
            selections(&[1, 2, 3, 4, 5, 6, 7]),
        ] {
            assert_eq!(
                StationPlanSet::load_with(&conn, &selection, |_, _| panic!(
                    "must not read binding"
                ))
                .err()
                .unwrap()
                .0,
                "STATION_SELECTION_INVALID"
            );
        }
        conn.execute(
            "UPDATE test_config_table SET plc_id=11 WHERE config_id=2",
            [],
        )
        .unwrap();
        assert_eq!(
            StationPlanSet::load_with(&conn, &selections(&[1, 2]), |_, _| panic!(
                "duplicate must not read binding"
            ))
            .err()
            .unwrap()
            .0,
            "PLC_ROUTE_CONFLICT"
        );
        conn.execute(
            "UPDATE test_config_table SET plc_id=12 WHERE config_id=2",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE plc_table SET plc_ip='127.0.0.1:1102',plc_db_number=99 WHERE id=12",
            [],
        )
        .unwrap();
        let plans = StationPlanSet::load_with(&conn, &selections(&[1, 2]), |_, id| {
            Ok(Some(binding(id, HostKind::Wasapi, "same-endpoint")))
        })
        .expect("distinct DB blocks on the same PLC must load");
        assert_eq!(
            plans
                .stations()
                .iter()
                .map(|station| (station.plc().plc_id, station.plc().db))
                .collect::<Vec<_>>(),
            [(11, 7), (12, 99)]
        );
        conn.execute("UPDATE plc_table SET plc_db_number=7 WHERE id=12", [])
            .unwrap();
        assert_eq!(
            StationPlanSet::load_with(&conn, &selections(&[1, 2]), |_, _| panic!(
                "same S7 DB route must not read binding"
            ))
            .err()
            .unwrap()
            .0,
            "PLC_ROUTE_CONFLICT"
        );
        let wrong_generation = [StationSelection {
            config_id: 1,
            expected_generation: Some(Some("a".repeat(32))),
            output_contract: None,
        }];
        assert_eq!(
            StationPlanSet::load_with(&conn, &wrong_generation, |_, _| panic!(
                "stale id must not read binding"
            ))
            .err()
            .unwrap()
            .0,
            "CONFIG_SELECTION_CHANGED"
        );
    }

    #[test]
    fn dyblue_load_resolves_persisted_station_settings_and_rejects_mismatches() {
        use crate::develop_native_binding::{BindNativeInput, NativeBindingStore};
        use jingchen_backend::cpal_input::{InputDevice, InputFormat};
        use std::fs;

        let data = tempfile::tempdir().unwrap();
        let conn = Connection::open(data.path().join("settings.db")).unwrap();
        install_fixture(&conn);
        conn.execute(
            "UPDATE managed_audio_input_table SET descriptor_hostapi_name='dyblue',
                descriptor_input_channels=1, calibration_json=?1 WHERE hardware_id=31",
            [r#"{"version":1,"channels":[{"channel_index":0,"trusted":true,"channel_calibration_revision":1,"correction_db":0.0}]}"#],
        )
        .unwrap();
        conn.execute_batch(
            "UPDATE test_config_table SET selected_channels='[0]';
             DELETE FROM channel_config_table WHERE channel_index=1;
             INSERT INTO managed_audio_input_table SELECT 32,'另一工位',hardware_revision,
                 stable_backend_uid,descriptor_device_name,descriptor_hostapi_name,
                 descriptor_sample_rate_hz,descriptor_input_channels,calibration_revision,
                 calibration_json,created_time,updated_time FROM managed_audio_input_table WHERE hardware_id=31;
             UPDATE test_config_table SET input_hardware_device_id=32 WHERE config_id=2;",
        )
        .unwrap();

        let binding_path = data.path().join("develop_cpal_bindings.db");
        let endpoint = InputDevice {
            host: HostKind::Dyblue,
            id: "dyblue:station-fixture".into(),
            name: "Dyblue station fixture".into(),
            formats: vec![InputFormat {
                channels: 1,
                min_sample_rate: 4_000,
                max_sample_rate: 102_400,
                sample_format: "F32".into(),
            }],
        };
        let request = BindNativeInput {
            hardware_id: 31,
            expected_hardware_revision: 2,
            expected_binding_revision: None,
            host: endpoint.host,
            device_id: endpoint.id.clone(),
        };
        let saved_binding = NativeBindingStore::new(&binding_path)
            .bind(&conn, &request, std::slice::from_ref(&endpoint))
            .unwrap();
        NativeBindingStore::new(&binding_path)
            .bind(&conn, &BindNativeInput { hardware_id: 32, ..request }, &[endpoint])
            .unwrap();
        let schema_version = Connection::open(&binding_path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap();
        assert_eq!(schema_version, 2);
        let entry = json!({"channels":[{"channel_index":0,"full_scale_v_peak":2.5,"trusted":true,
            "correction_db":0.0,"channel_calibration_revision":1,"pending_update":null,"input_type":"SingleEnded"}]});
        let ranges = json!({"version":1,"assets":{"31":entry,"32":entry}});
        let range_path = data.path().join("develop_dyblue_channel_ranges.json");
        fs::write(&range_path, ranges.to_string()).unwrap();
        let write_workbench = |range| {
            fs::write(
                data.path().join("develop_channel_workbench.json"),
                json!({"version":1,"known_hardware_ids":["31"],"rows":[{
                    "hardware_id":"31","physical_channel":1,"full_scale_v_peak":range,"input_type":"SingleEnded"
                }]}).to_string(),
            )
            .unwrap();
        };
        write_workbench(2.5);
        let selection = selections(&[1]);
        let stations = StationPlanSet::load(&conn, &binding_path, &selection)
            .unwrap()
            .into_stations();
        let [station] = stations.as_slice() else {
            panic!("expected exactly one station");
        };
        assert_eq!(station.binding(), &saved_binding);
        assert_eq!(station.channel_ranges_v(), Some(vec![2.5]));

        write_workbench(5.0);
        let Err((code, _)) = StationPlanSet::load(&conn, &binding_path, &selection) else {
            panic!("station preflight admitted a stale workbench range");
        };
        assert_eq!(code, "DYBLUE_RANGE_MISMATCH");

        write_workbench(2.5);
        let selection = selections(&[1, 2]);
        let plans = StationPlanSet::load(&conn, &binding_path, &selection).unwrap();
        for station in plans.stations() {
            assert_eq!(station.channel_input_types(), Some(vec![DyblueInputType::SingleEnded]));
        }
        // Keep ranges and native formats identical; only the verified modes differ.
        let mut ranges: Value = serde_json::from_slice(&fs::read(&range_path).unwrap()).unwrap();
        ranges["assets"]["32"]["channels"][0]["input_type"] = json!("Differential");
        fs::write(&range_path, ranges.to_string()).unwrap();
        let Err((code, _)) = StationPlanSet::load(&conn, &binding_path, &selection) else {
            panic!("station preflight admitted different modes on the same source");
        };
        assert_eq!(code, "WORKBENCH_RANGE_CONFLICT");
    }

    #[test]
    fn dyblue_distinct_machine_ids_coexist_with_dyblue_or_wasapi_but_not_asio() {
        let network = binding(31, HostKind::Dyblue, "dyblue:Card");
        let other = binding(32, HostKind::Dyblue, "dyblue:card");
        assert!(validate_source_pair(&network, &other).is_ok());
        assert!(validate_source_pair(&network, &binding(32, HostKind::Wasapi, "wasapi-endpoint")).is_ok());
        assert_eq!(validate_source_pair(&network, &binding(32, HostKind::Asio, "asio")).unwrap_err().0,
            "CAPTURE_SOURCE_CONFLICT");
    }

    #[test]
    fn only_compatible_sources_can_share_or_coexist() {
        let base = binding(31, HostKind::Wasapi, "endpoint-A");
        assert!(validate_source_pair(&base, &binding(32, HostKind::Wasapi, "endpoint-A")).is_ok());
        assert!(validate_source_pair(&base, &binding(32, HostKind::Wasapi, "endpoint-B")).is_ok());
        assert!(validate_source_pair(&base, &binding(32, HostKind::Wasapi, "endpoint-a")).is_err());
        assert!(validate_source_pair(&base, &binding(32, HostKind::Asio, "asio")).is_err());
        let asio = binding(31, HostKind::Asio, "asio");
        assert!(validate_source_pair(&asio, &binding(32, HostKind::Asio, "asio")).is_ok());
        assert!(validate_source_pair(&asio, &binding(32, HostKind::Asio, "another")).is_err());
        let mut wrong = binding(32, HostKind::Wasapi, "endpoint-A");
        wrong.sample_rate_hz = 44_100;
        assert!(validate_source_pair(&base, &wrong).is_err());
    }

    struct Memory {
        bytes: Vec<u8>,
    }
    impl PlcTransport for Memory {
        fn read_bytes(
            &mut self,
            _: u16,
            start: u32,
            len: usize,
        ) -> std::result::Result<Vec<u8>, String> {
            self.bytes
                .get(start as usize..start as usize + len)
                .map(|bytes| bytes.to_vec())
                .ok_or("short read".into())
        }
        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> std::result::Result<(), String> {
            panic!("no PLC writes")
        }
        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> std::result::Result<(), String> {
            panic!("no PLC writes")
        }
    }

    #[test]
    fn workorder_uses_original_trigger_and_frozen_config_without_reread() {
        let conn = fixture();
        add_output_layout(&conn);
        let mut selection = selections(&[1, 2]);
        selection[0].output_contract = Some(output_contract_for_first());
        let plans = StationPlanSet::load_with(&conn, &selection, |_, id| {
            Ok(Some(binding(id, HostKind::Wasapi, "same")))
        })
        .unwrap();
        let station = &plans.stations()[0];
        let mut reader = TriggerReader::new(station.plc().clone(), 7).unwrap();
        let clock = QpcClock::new().unwrap();
        let audio = ActiveAudioGeneration::new(0);
        let generation = NonZeroU64::new(44).unwrap();
        audio.publish(generation).unwrap();
        let mut io = Memory {
            bytes: vec![0; 128],
        };
        reader.poll_start(&mut io, &audio, &clock).unwrap();
        io.bytes[0] = 4;
        let observation = reader.poll_start(&mut io, &audio, &clock).unwrap();
        let Observation::Detected(event) = observation.observation else {
            panic!("edge missing")
        };
        io.bytes[8] = 15;
        io.bytes[9] = 4;
        io.bytes[10..14].copy_from_slice(b"SN-1");
        io.bytes[40] = 36;
        io.bytes[41] = 2;
        io.bytes[42..44].copy_from_slice(b"M1");
        io.bytes[90..94].copy_from_slice(&(-12.25_f32).to_be_bytes());
        let order = reader.read_workorder(&mut io, event.id).unwrap();
        conn.execute(
            "UPDATE test_config_table SET config_name='changed' WHERE config_id=1",
            [],
        )
        .unwrap();
        let before = conn.total_changes();
        let run = station
            .with_workorder(&reader, &observation, &order, generation)
            .unwrap();
        assert_eq!(conn.total_changes(), before);
        assert_eq!(&run.plc, station.plc());
        assert_eq!(&run.binding, station.binding());
        assert_eq!(
            run.capture.config_snapshot["config"]["config_name"],
            "工位 A"
        );
        assert_eq!(
            run.capture.config_snapshot["workorder"],
            json!({"sn":"SN-1","model":"M1","rotation_speed":-12.25})
        );
        assert_eq!(run.workorder.trigger, event);
        assert_eq!(run.observed_at, observation.observed_at);
        assert_eq!(
            run.output.as_ref().unwrap().revision(),
            NonZeroU64::new(7).unwrap()
        );
        assert_eq!(
            run.output.as_ref().unwrap().layout_fingerprint(),
            station.output().unwrap().layout_fingerprint()
        );
        assert_eq!(station.capture().config_snapshot["workorder"], json!({}));
        let altered_time = StartObservation {
            level: true,
            observed_at: observation.observed_at + std::time::Duration::from_nanos(1),
            observation: observation.observation,
        };
        assert!(station
            .with_workorder(&reader, &altered_time, &order, generation)
            .is_err());
        let mut altered_order = order.clone();
        altered_order.trigger.id.sequence += 1;
        assert!(station
            .with_workorder(&reader, &observation, &altered_order, generation)
            .is_err());
        assert!(station
            .with_workorder(&reader, &observation, &order, NonZeroU64::new(45).unwrap())
            .is_err());
        assert!(plans.stations()[1]
            .with_workorder(&reader, &observation, &order, generation)
            .is_err());
    }
}
