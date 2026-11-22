//! A committed configuration snapshot and the receipt for one PLC write.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::plc_profile::{LimitWriteOutcome, LimitWritePlan, LimitWriteStatus};

type Error = (&'static str, String);
pub(crate) type Prepared = Result<Option<LimitWritePlan>, Error>;

pub(crate) fn prepare(
    resources: &Arc<crate::runtime_resources::RuntimeResources>,
    db_path: &Path,
    config_id: i64,
    revision: Option<&str>,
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
    let plan = crate::plc_limit_values::load(&tx, config_id)
        .and_then(|values| {
            values
                .map(|values| LimitWritePlan::load(&tx, values))
                .transpose()
        })
        .map_err(|detail| ("PLC_LIMIT_CONFIG", detail))?;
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
