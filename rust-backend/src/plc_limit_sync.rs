//! A committed configuration snapshot and the receipt for one PLC write.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::develop_plc_layout::{installed_declarations, validate_config_binding};
use crate::plc_profile::{LimitWriteOutcome, LimitWritePlan, LimitWriteStatus};

type Error = (&'static str, String);
pub(crate) type Prepared = Result<Option<LimitWritePlan>, Error>;

pub(crate) fn prepare(
    resources: &Arc<crate::runtime_resources::RuntimeResources>,
    db_path: &Path,
    config_id: i64,
    revision: Option<&str>,
    protocol_dir: Option<&Path>,
) -> Prepared {
    if resources.capture_active() {
        return Err(("CAPTURE_BUSY", "请在录音保存后下发限值".into()));
    }
    // This optional read owns no audio admission. Use the short lock deadline
    // for PLC control and interrupt longer query work if capture begins.
    let conn =
        crate::database::open_plc_control(db_path).map_err(|detail| ("DATABASE_ERROR", detail))?;
    let capture = Arc::clone(resources);
    conn.progress_handler(1_000, Some(move || capture.capture_active()));
    let db_error = |error: rusqlite::Error| ("DATABASE_ERROR", error.to_string());
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    if let Some(revision) = revision {
        crate::config_plc::check_revision(&tx, config_id, revision)?;
    }
    let invalid = |detail| ("PLC_LIMIT_CONFIG", detail);
    let develop = crate::database::uses_managed_audio_input(&tx).map_err(invalid)?;
    let values = crate::plc_limit_values::load(&tx, config_id).map_err(invalid)?;
    let declarations = if develop {
        let declarations = installed_declarations(protocol_dir).map_err(invalid)?;
        // A declaration naming this config is stale even when the new binding is NULL.
        validate_config_binding(
            &tx,
            &declarations,
            config_id,
            values.as_ref().map(|v| v.plc_id),
        )
        .map_err(invalid)?;
        Some(declarations)
    } else {
        None
    };
    let plan = values
        .map(|values| match &declarations {
            Some(declarations) => LimitWritePlan::load_develop(&tx, values, declarations),
            None => LimitWritePlan::load(&tx, values),
        })
        .transpose()
        .map_err(invalid)?;
    tx.commit().map_err(db_error)?;
    Ok(plan)
}

#[derive(Default)]
pub(crate) struct Requests {
    latest: BTreeMap<i64, Arc<Attempt>>,
    manual: BTreeMap<String, Arc<Attempt>>,
}

impl Requests {
    pub(crate) fn status(&self, config_id: i64, request: Option<&str>) -> Value {
        let latest = self.latest.get(&config_id);
        let attempt = match request {
            Some(request) => self
                .manual
                .get(request)
                .filter(|attempt| attempt.config_id == config_id)
                .or_else(|| latest.filter(|attempt| attempt.id == request)),
            None => latest,
        };
        json!({"config_id":config_id.to_string(), "job":attempt.map(|attempt| attempt.snapshot())})
    }

    pub(crate) fn manual(
        &mut self,
        config_id: i64,
        id: &str,
    ) -> Result<(Arc<Attempt>, bool), (&'static str, String)> {
        if let Some(existing) = self.manual.get(id) {
            return if existing.config_id == config_id {
                Ok((Arc::clone(existing), false))
            } else {
                Err(("INVALID_ARGUMENT", "下发编号已用于另一配置".into()))
            };
        }
        let attempt = Arc::new(Attempt::new(config_id, id.to_owned()));
        self.manual.insert(id.to_owned(), Arc::clone(&attempt));
        self.install(Arc::clone(&attempt));
        Ok((attempt, true))
    }

    pub(crate) fn automatic(&mut self, config_id: i64) -> Result<Arc<Attempt>, String> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|error| format!("无法创建 PLC 下发编号：{error}"))?;
        let attempt = Arc::new(Attempt::new(
            config_id,
            format!("{:032x}", u128::from_le_bytes(bytes)),
        ));
        self.install(Arc::clone(&attempt));
        Ok(attempt)
    }

    fn install(&mut self, attempt: Arc<Attempt>) {
        if let Some(previous) = self.latest.insert(attempt.config_id, attempt) {
            previous.cancel("已保存较新的限值下发请求");
        }
    }

    pub(crate) fn unbound(&mut self, config_id: i64) {
        if let Some(attempt) = self.latest.remove(&config_id) {
            attempt.cancel("配置已解除 PLC 绑定");
        }
    }

    pub(crate) fn has_pending(&self, matches: impl Fn(i64, Option<i64>) -> bool) -> bool {
        self.latest.iter().any(|(&config_id, attempt)| {
            let view = attempt.state();
            matches!(view.phase, "queued" | "writing") && matches(config_id, view.plc_id)
        })
    }

    pub(crate) fn cancel_all(&self) {
        for attempt in self.latest.values() {
            attempt.cancel("PLC 设置或连接状态已变化");
        }
    }

    pub(crate) fn cancel_profile(&self, plc_id: i64) {
        for attempt in self.latest.values() {
            let planned_profile = attempt.state().plc_id;
            if planned_profile == Some(plc_id) {
                attempt.cancel("PLC 设置或连接状态已变化");
            }
        }
    }

    pub(crate) fn end_session(&mut self) {
        for attempt in std::mem::take(&mut self.latest).into_values() {
            attempt.cancel("登录会话已结束");
        }
        self.manual.clear();
    }
}

pub(crate) struct Attempt {
    config_id: i64,
    id: String,
    view: Mutex<AttemptView>,
}

struct AttemptView {
    plc_id: Option<i64>,
    phase: &'static str,
    confirmed: Vec<&'static str>,
    detail: Option<String>,
    error_code: Option<&'static str>,
    cancellation: Option<&'static str>,
}

impl Attempt {
    fn new(config_id: i64, id: String) -> Self {
        Self {
            config_id,
            id,
            view: Mutex::new(AttemptView {
                plc_id: None,
                phase: "queued",
                confirmed: Vec::new(),
                detail: None,
                error_code: None,
                cancellation: None,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, AttemptView> {
        self.view.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn set_profile(&self, plc_id: i64) {
        self.state().plc_id = Some(plc_id);
    }

    pub(crate) fn config_id(&self) -> i64 {
        self.config_id
    }

    pub(crate) fn queued(&self) -> bool {
        self.state().phase == "queued"
    }

    pub(crate) fn begin(&self) -> bool {
        let mut state = self.state();
        if state.phase != "queued" {
            return false;
        }
        state.phase = "writing";
        true
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.state().cancellation.is_some()
    }

    pub(crate) fn cancel(&self, detail: &'static str) {
        let mut state = self.state();
        if state.phase == "queued" {
            state.phase = "cancelled";
            state.detail = Some(detail.into());
        }
        if matches!(state.phase, "writing" | "cancelled") {
            state.cancellation.get_or_insert(detail);
        }
    }

    pub(crate) fn finish(&self, phase: &'static str, detail: impl Into<String>) {
        self.complete(phase, Vec::new(), Some(detail.into()), None);
    }

    pub(crate) fn finish_error(&self, code: &'static str, detail: String) {
        self.complete("failed", Vec::new(), Some(detail), Some(code));
    }

    fn complete(
        &self,
        phase: &'static str,
        confirmed: Vec<&'static str>,
        detail: Option<String>,
        error_code: Option<&'static str>,
    ) {
        let mut state = self.state();
        if matches!(state.phase, "queued" | "writing") {
            state.phase = phase;
            state.confirmed = confirmed;
            state.detail = detail;
            state.error_code = error_code;
        }
    }

    pub(crate) fn settle(&self, outcome: LimitWriteOutcome) {
        let acknowledged = outcome.confirmed.len();
        let interrupted = if acknowledged == 0 {
            "cancelled"
        } else {
            "partial"
        };
        let (phase, detail) = match outcome.status {
            LimitWriteStatus::Written => ("published", None),
            LimitWriteStatus::NoWritableFields => {
                ("no_offsets", Some("工位尚未配置可下发的地址".into()))
            }
            LimitWriteStatus::Cancelled => (
                interrupted,
                Some(
                    self.state()
                        .cancellation
                        .unwrap_or("工位连接正在交接")
                        .into(),
                ),
            ),
            LimitWriteStatus::Refused { field, error } => (
                if acknowledged == 0 {
                    "failed"
                } else {
                    "partial"
                },
                Some(format_field_error(field, error)),
            ),
            LimitWriteStatus::Uncertain { field, error } => {
                ("uncertain", Some(format_field_error(Some(field), error)))
            }
        };
        self.complete(phase, outcome.confirmed, detail, None);
    }

    fn snapshot(&self) -> Value {
        let state = self.state();
        json!({"request_id":self.id,"plc_id":state.plc_id.map(|id| id.to_string()),
            "phase":state.phase,"acknowledged":state.confirmed.len(),"confirmed_fields":state.confirmed,
            "detail":state.detail,"error_code":state.error_code})
    }
}

fn format_field_error(field: Option<&str>, error: String) -> String {
    match field {
        Some(field) => format!("{field}（{error}）"),
        None => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plc_transport::{PlcTransport, PlcWriteError};

    fn plc_fixture(dir: &Path) -> (std::path::PathBuf, rusqlite::Connection) {
        let path = dir.join("config.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE plc_table(id INTEGER PRIMARY KEY, plc_ip TEXT, plc_db_number INTEGER);
            CREATE TABLE plc_field_offset_table(plc_id INTEGER PRIMARY KEY, res_error_code_offset TEXT,
                res_spl_limit_up_offset TEXT, res_product_model_offset TEXT, product_model_offset TEXT,
                rotation_speed_offset TEXT, res_testing_signal_offset TEXT);
            CREATE TABLE test_config_table(config_id INTEGER PRIMARY KEY, plc_id INTEGER, config_name TEXT);
            CREATE TABLE channel_config_table(config_id INTEGER, channel_index INTEGER);
            CREATE TABLE plc_torque_config_table(plc_id INTEGER, torque_offset TEXT, enabled INTEGER);
            INSERT INTO plc_table VALUES(1,'127.0.0.1',7),(2,'127.0.0.1:102',7);
            INSERT INTO test_config_table VALUES(10,1,'Model'),(20,2,'Peer');
            INSERT INTO plc_field_offset_table(plc_id,res_error_code_offset,res_spl_limit_up_offset)
                VALUES(1,'10.0','34.0'),(2,NULL,NULL);").unwrap();
        (path, db)
    }

    #[derive(Default)]
    struct Io {
        headers: BTreeMap<u32, u8>,
        writes: Vec<u32>,
    }

    impl PlcTransport for Io {
        fn read_bytes(&mut self, db: u16, byte: u32, size: usize) -> Result<Vec<u8>, String> {
            assert_eq!((db, size), (7, 2));
            let capacity = self
                .headers
                .get(&byte)
                .unwrap_or_else(|| panic!("unexpected STRING header read at {byte}"));
            Ok(vec![*capacity, 0])
        }
        fn write_bytes(&mut self, _: u16, _: u32, _: &[u8]) -> Result<(), String> {
            unreachable!()
        }
        fn write_bit(&mut self, _: u16, _: u32, _: u8, _: bool) -> Result<(), String> {
            unreachable!()
        }
        fn write_bytes_confirmed(
            &mut self,
            db: u16,
            byte: u32,
            _: &[u8],
        ) -> Result<(), PlcWriteError> {
            assert_eq!(db, 7);
            self.writes.push(byte);
            Ok(())
        }
    }

    #[test]
    fn plc_develop_default_int16_is_published_without_reading_a_string_header() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        let plan = prepare(&Arc::default(), &path, 10, None, Some(dir.path()))
            .unwrap()
            .unwrap();
        let mut jobs = Requests::default();
        let attempt = jobs.automatic(10).unwrap();
        assert!(attempt.begin());
        let mut io = Io::default();
        attempt.settle(plan.publish(&mut io, || false));
        assert_eq!(jobs.status(10, None)["job"]["phase"], "published");
        assert_eq!(io.writes, [34]);
        assert!(plan.protects_plc(1) && plan.protects_plc(2) && !plan.protects_plc(3));

        db.execute("DROP TABLE managed_audio_input_table", [])
            .unwrap();
        let legacy = prepare(&Arc::default(), &path, 10, None, Some(dir.path()))
            .unwrap()
            .unwrap();
        io.headers.insert(10, 0);
        assert!(matches!(
            legacy.publish(&mut io, || false).status,
            LimitWriteStatus::Refused { .. }
        ));
        assert_eq!(io.writes, [34]);
    }

    fn declaration(config_id: &str, plc_id: &str) -> Value {
        json!({"config_id":config_id,"config_generation":null,"plc_id":plc_id,"revision":"1",
            "layout_sha256":"0".repeat(64),"protocol_reference":"test",
            "handshake":"held_request_until_reset_and_finish","timing_authority":"host_observed_cursor",
            "error_encoding":{"kind":"int16"},
            "capacities":{"input_sn":null,"input_model":null,"output_sn":null,"output_model":null}})
    }

    fn install(dir: &Path, stations: &[Value]) {
        std::fs::write(
            dir.join(crate::develop_plc_layout::FILE_NAME),
            json!({"schema":"develop-plc-protocols/v1","stations":stations}).to_string(),
        )
        .unwrap();
    }

    fn config_error(prepared: Prepared) -> String {
        let Err((code, message)) = prepared else {
            panic!("unsafe plan was prepared");
        };
        assert_eq!(code, "PLC_LIMIT_CONFIG");
        message
    }

    #[test]
    fn plc_declarations_pin_string_ranges_and_preflight_the_live_write_header() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        let prepare = || prepare(&Arc::default(), &path, 10, None, Some(dir.path()));
        let mut target = declaration("10", "1");
        target["error_encoding"] = json!({"kind":"s7_string","capacity":24});
        install(dir.path(), &[target.clone()]);
        assert!(config_error(prepare()).contains("重叠"));

        target["error_encoding"]["capacity"] = json!(16);
        target["capacities"]["output_model"] = json!(12);
        db.execute(
            "UPDATE plc_field_offset_table SET res_product_model_offset='100' WHERE plc_id=1",
            [],
        )
        .unwrap();
        install(dir.path(), &[target]);
        let plan = prepare().unwrap().unwrap();
        let mut io = Io::default();
        io.headers.insert(100, 13);
        assert_eq!(
            plan.publish(&mut io, || false).status,
            LimitWriteStatus::Refused {
                field: Some("res_product_model_offset"),
                error: "PLC res_product_model_offset STRING 容量与现场协议声明不符".into(),
            }
        );
        assert!(io.writes.is_empty());
        io.headers.insert(100, 12);
        assert_eq!(
            plan.publish(&mut io, || false).status,
            LimitWriteStatus::Written
        );
        assert_eq!(io.writes, [34, 101]);
    }

    #[test]
    fn plc_declarations_require_address_capacity_parity_for_target_and_peers() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        let prepare = || prepare(&Arc::default(), &path, 10, None, Some(dir.path()));
        let mut peer = declaration("20", "2");
        peer["capacities"]["input_model"] = json!(36);
        install(dir.path(), &[peer]);
        assert_eq!(
            config_error(prepare()),
            "PLC product_model_offset 地址与显式 STRING 容量未一一对应"
        );
        db.execute(
            "UPDATE plc_field_offset_table SET product_model_offset='1' WHERE plc_id=2",
            [],
        )
        .unwrap();
        assert!(config_error(prepare()).contains("重叠"));
        install(dir.path(), &[declaration("20", "2")]);
        assert_eq!(
            config_error(prepare()),
            "PLC product_model_offset 地址与显式 STRING 容量未一一对应"
        );

        let mut target = declaration("10", "1");
        target["capacities"]["output_model"] = json!(15);
        install(dir.path(), &[target]);
        assert_eq!(
            config_error(prepare()),
            "PLC res_product_model_offset 地址与显式 STRING 容量未一一对应"
        );
        db.execute(
            "UPDATE plc_field_offset_table SET res_product_model_offset='100' WHERE plc_id=1",
            [],
        )
        .unwrap();
        install(dir.path(), &[declaration("10", "1")]);
        assert_eq!(
            config_error(prepare()),
            "PLC res_product_model_offset 地址与显式 STRING 容量未一一对应"
        );
    }

    #[test]
    fn plc_declarations_fail_closed_on_stale_bindings_conflicts_and_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        let prepare = || prepare(&Arc::default(), &path, 10, None, Some(dir.path()));
        for (config, plc) in [("10", "1"), ("20", "2")] {
            let mut stale = declaration(config, plc);
            stale["config_generation"] = json!("0123456789abcdef0123456789abcdef");
            install(dir.path(), &[stale]);
            assert!(config_error(prepare()).contains("不一致"));
        }
        for (config, plc) in [("10", "99"), ("99", "2")] {
            install(dir.path(), &[declaration(config, plc)]);
            assert!(config_error(prepare()).contains("不一致"));
        }
        db.execute(
            "INSERT INTO test_config_table VALUES(11,1,'Other config')",
            [],
        )
        .unwrap();
        let mut other = declaration("11", "1");
        other["error_encoding"] = json!({"kind":"s7_string","capacity":16});
        install(dir.path(), &[declaration("10", "1"), other]);
        assert!(config_error(prepare()).contains("不一致"));

        std::fs::write(dir.path().join(crate::develop_plc_layout::FILE_NAME), b"{").unwrap();
        let mut links = crate::plc_link::IdleLinks::default();
        let (attempt, _) = links.limits.manual(10, "corrupt").unwrap();
        links.offer_limits(attempt, prepare());
        let job = &links.limits.status(10, Some("corrupt"))["job"];
        assert_eq!(job["phase"], "failed");
        assert_eq!(job["error_code"], "PLC_LIMIT_CONFIG");
    }

    #[test]
    fn plc_unbinding_with_an_installed_declaration_settles_manual_and_automatic_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        install(dir.path(), &[declaration("10", "1")]);
        let prepare = || prepare(&Arc::default(), &path, 10, None, Some(dir.path()));
        assert!(matches!(prepare(), Ok(Some(_))));
        db.execute(
            "UPDATE test_config_table SET plc_id=NULL WHERE config_id=10",
            [],
        )
        .unwrap();

        let mut links = crate::plc_link::IdleLinks::new_develop_controlled(Arc::default());
        let (attempt, _) = links.limits.manual(10, "unbound").unwrap();
        links.offer_limits(attempt, prepare());
        links.apply_automatic_limits(10, prepare());
        for request in [Some("unbound"), None] {
            let job = &links.limits.status(10, request)["job"];
            assert_eq!(job["phase"], "failed", "receipt for {request:?}: {job}");
            assert_eq!(
                job["error_code"], "PLC_LIMIT_CONFIG",
                "receipt for {request:?}: {job}"
            );
            assert!(job["detail"].as_str().unwrap().contains("不一致"));
            assert_eq!(job["acknowledged"], 0);
        }
        install(dir.path(), &[declaration("20", "2")]);
        links.apply_automatic_limits(10, prepare());
        assert!(links.limits.status(10, None)["job"].is_null());
    }

    #[test]
    fn plc_develop_limits_protect_torque_speed_and_testing_on_either_station() {
        let dir = tempfile::tempdir().unwrap();
        let (path, db) = plc_fixture(dir.path());
        let prepare = || prepare(&Arc::default(), &path, 10, None, Some(dir.path()));
        for plc_id in [1, 2] {
            db.execute(
                "INSERT INTO plc_torque_config_table VALUES(?1,'33',1)",
                [plc_id],
            )
            .unwrap();
            assert!(config_error(prepare()).contains(&format!("PLC {plc_id} 字段 torque_offset")));
            db.execute("UPDATE plc_torque_config_table SET enabled=0", [])
                .unwrap();
            for (column, address) in [
                ("rotation_speed_offset", "33.0"),
                ("res_testing_signal_offset", "37.7"),
            ] {
                let set = |value| {
                    db.execute(
                        &format!("UPDATE plc_field_offset_table SET {column}=?1 WHERE plc_id=?2"),
                        (value, plc_id),
                    )
                    .unwrap()
                };
                set(Some(address));
                assert!(config_error(prepare()).contains(column));
                set(None);
            }
        }
        assert!(prepare().is_ok());
    }

    #[test]
    fn committed_replacement_keeps_exact_manual_receipt_and_cancels_old_scope() {
        let mut jobs = Requests::default();
        let (old, fresh) = jobs.manual(4, "a").unwrap();
        assert!(fresh && old.begin());
        let (same, fresh) = jobs.manual(4, "a").unwrap();
        assert!(!fresh && Arc::ptr_eq(&old, &same));
        assert!(jobs.manual(5, "a").is_err());
        let (new, _) = jobs.manual(4, "b").unwrap();
        assert!(old.cancelled() && new.queued());
        old.settle(LimitWriteOutcome {
            confirmed: vec!["res_spl_limit_up_offset"],
            status: LimitWriteStatus::Cancelled,
        });
        assert_eq!(jobs.status(4, Some("a"))["job"]["phase"], "partial");
        assert_eq!(jobs.status(4, None)["job"]["request_id"], "b");
        jobs.end_session();
        assert!(!new.begin());
        assert!(jobs.status(4, Some("a"))["job"].is_null());
    }
}
