//! Develop configuration bindings and *passive* S7 standby observations.
//! This does not arm the factory, read workorders, reset triggers, or write PLC DBs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jingchen_backend::config_id_history::{is_generation, ConfigIdHistory};
use rusqlite::{types::ValueRef, Connection};
use serde_json::{json, Value};

use crate::database;
use crate::plc_link::{Handoff, IdleLinks};
use crate::plc_profile::ConnectionSettings;
use crate::plc_settings::LinkProfile;
use crate::runtime_resources::{BackgroundIo, RuntimeResources};

type RpcError = (&'static str, String);
const REFRESH: Duration = Duration::from_secs(1);
const MAX_AGE: Duration = Duration::from_secs(2);
const QUERY_LIMIT: Duration = Duration::from_millis(250);
// One socket worker per distinct endpoint; never create an unbounded number
// of background network threads from a large configuration selection.
const MAX_SELECTIONS: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    id: i64,
    generation: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    path: PathBuf,
    selections: Vec<Selection>,
}

enum Binding {
    Unbound,
    Invalid,
    ConfigMissing,
    StationMissing(i64),
    Station {
        id: i64,
        name: String,
        settings: ConnectionSettings,
        connect_on_startup: bool,
    },
}

struct Readback {
    bindings: Vec<Binding>,
    catalog: Vec<LinkProfile>,
    observed_at: Instant,
}
struct Pending {
    key: Key,
    session: Arc<AtomicBool>,
    capture_generation: u64,
    thread: JoinHandle<Result<Readback, String>>,
}
struct Cached {
    key: Key,
    // The bindings were read in this even, non-recording epoch.
    capture_generation: u64,
    // Once the immediately following recording is observed, keep exactly
    // this snapshot until that recording epoch ends. The binding is frozen,
    // not a fresh database observation during capture.
    frozen_generation: Option<u64>,
    at: Instant,
    bindings: Vec<Binding>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingObservation {
    Validated,
    Frozen,
}

impl Cached {
    fn observe(
        &mut self,
        key: &Key,
        generation: u64,
        now: Instant,
        capture_started: Option<Instant>,
    ) -> Option<BindingObservation> {
        if self.key != *key {
            return None;
        }
        let fresh = now.saturating_duration_since(self.at) <= MAX_AGE;
        if generation % 2 == 0 {
            return (self.frozen_generation.is_none()
                && self.capture_generation == generation
                && fresh)
                .then_some(BindingObservation::Validated);
        }
        if self.frozen_generation == Some(generation) {
            return Some(BindingObservation::Frozen);
        }
        // Bind freshness to recording admission. Renderer polling may be
        // delayed even though the binding was current when the lease began.
        let fresh_at_capture = capture_started
            .and_then(|start| start.checked_duration_since(self.at))
            .is_some_and(|age| age <= MAX_AGE);
        if self.frozen_generation.is_none()
            && self.capture_generation.checked_add(1) == Some(generation)
            && fresh_at_capture
        {
            self.frozen_generation = Some(generation);
            return Some(BindingObservation::Frozen);
        }
        None
    }
}

pub(crate) struct Standby {
    resources: Arc<RuntimeResources>,
    links: IdleLinks,
    session: Option<Arc<AtomicBool>>,
    key: Option<Key>,
    pending: Option<Pending>,
    cache: Option<Cached>,
    retry_at: Instant,
    read_error: bool,
}

impl Standby {
    pub(crate) fn new(resources: Arc<RuntimeResources>) -> Self {
        Self {
            links: IdleLinks::new_develop_controlled(Arc::clone(&resources)),
            resources,
            session: None,
            key: None,
            pending: None,
            cache: None,
            retry_at: Instant::now(),
            read_error: false,
        }
    }

    pub(crate) fn links(&self) -> &IdleLinks {
        &self.links
    }

    pub(crate) fn links_mut(&mut self) -> &mut IdleLinks {
        &mut self.links
    }

    pub(crate) fn invalidate_catalog(&mut self) {
        // Keep the last requested selection so a committed binding can refresh
        // its standby catalog even if the renderer does not poll again.
        self.cache = None;
        self.pending = None;
        self.read_error = false;
        self.retry_at = Instant::now();
    }

    /// Call only after a successful authenticated login.
    pub(crate) fn start_session(&mut self) {
        self.end_session();
        self.session = Some(Arc::new(AtomicBool::new(true)));
        self.links.start_session(Ok(Vec::new()));
    }

    /// Existing background readers are invalidated, never joined on the dispatcher.
    pub(crate) fn end_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.store(false, Ordering::Release);
        }
        self.links.end_session();
        self.key = None;
        self.cache = None;
        self.read_error = false;
    }

    /// Use only after capture has stopped. Socket workers have bounded connect timeouts.
    pub(crate) fn shutdown(&mut self) {
        self.end_session();
        self.links.shutdown();
    }

    pub(crate) fn handoff<'a>(
        &mut self,
        settings: impl IntoIterator<Item = &'a ConnectionSettings>,
    ) -> Handoff {
        self.links.park_for_develop(settings)
    }

    pub(crate) fn resume_standby(&mut self) {
        self.links.resume();
    }

    pub(crate) fn maintain(&mut self) {
        self.links.reap();
        if self.links.has_deferred_binding_limits() {
            let ready = self
                .key
                .clone()
                .zip(self.session.clone())
                .is_some_and(|(key, session)| {
                    matches!(
                        self.refresh_catalog(&key, session, false),
                        Ok((Some(BindingObservation::Validated), _))
                    )
                });
            self.links.advance_binding_limits(ready);
        }
    }

    /// A nonblocking view; SQLite reads occur on at most one background thread.
    /// Call with a logged-in session, and expose through a distinct standby-only RPC.
    pub(crate) fn snapshot(&mut self, path: &Path, params: &Value) -> Result<Value, RpcError> {
        let session = self
            .session
            .as_ref()
            .cloned()
            .ok_or_else(|| ("UNAUTHENTICATED", "PLC 待机会话尚未启动".into()))?;
        let key = Key {
            path: path.to_path_buf(),
            selections: parse_selections(params)?,
        };
        self.links.reap();
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key.clone());
            self.cache = None;
            self.read_error = false;
            self.retry_at = Instant::now();
            self.links
                .sync_standby_catalog(Vec::new())
                .map_err(internal)?;
        }

        let (binding_observation, generation) = self.refresh_catalog(&key, session, true)?;
        if key.selections.is_empty() {
            return Ok(json!({"observation":"current", "rows":[]}));
        }
        let bindings = self.cache.as_ref().map(|cache| &cache.bindings);
        let rows: Vec<Value> = key
            .selections
            .iter()
            .enumerate()
            .map(|(index, selection)| {
                row(
                    selection.id,
                    bindings.and_then(|bindings| bindings.get(index)),
                    &self.links,
                )
            })
            .collect();
        let observation = if bindings.is_some() {
            "current"
        } else if self.read_error {
            "unavailable"
        } else {
            "pending"
        };
        // `observation` remains compatible with the existing renderer: the
        // TCP phase is live, while this additional evidence records whether
        // the database binding is freshly validated or frozen for capture.
        let binding_evidence = self.cache.as_ref().map(|cache| {
            json!({
                "state": match binding_observation {
                    Some(BindingObservation::Validated) => "validated",
                    Some(BindingObservation::Frozen) => "frozen_during_capture",
                    None => "unavailable",
                },
                "validated_capture_generation": cache.capture_generation.to_string(),
                "capture_generation": generation.to_string(),
                "age_ms": u64::try_from(cache.at.elapsed().as_millis()).unwrap_or(u64::MAX),
                "max_initial_age_ms": MAX_AGE.as_millis() as u64,
            })
        });
        Ok(json!({"observation":observation, "rows":rows, "binding_evidence":binding_evidence}))
    }

    fn refresh_catalog(
        &mut self,
        key: &Key,
        session: Arc<AtomicBool>,
        prefetch: bool,
    ) -> Result<(Option<BindingObservation>, u64), RpcError> {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.thread.is_finished())
        {
            let pending = self.pending.take().expect("finished standby read");
            let result = pending
                .thread
                .join()
                .unwrap_or_else(|_| Err("读取线程异常".into()));
            // Capture may have started while the completed reader was being
            // collected. Do not replace a proven snapshot with a canceled
            // read, or apply a read from a different recording epoch.
            let generation = self.resources.capture_generation();
            if pending.key == *key
                && Arc::ptr_eq(&pending.session, &session)
                && session.load(Ordering::Acquire)
                && pending.capture_generation == generation
                && generation % 2 == 0
            {
                match result {
                    Ok(readback) if readback.observed_at.elapsed() <= MAX_AGE => {
                        self.links
                            .sync_standby_catalog(readback.catalog)
                            .map_err(internal)?;
                        self.cache = Some(Cached {
                            key: key.clone(),
                            capture_generation: generation,
                            frozen_generation: None,
                            at: readback.observed_at,
                            bindings: readback.bindings,
                        });
                        self.read_error = false;
                        // UI polls at one-second intervals. Start the next
                        // read now so the observed transaction stays inside
                        // MAX_AGE even when a poll is slightly delayed.
                        self.retry_at = Instant::now();
                    }
                    Ok(_) | Err(_) => {
                        self.cache = None;
                        self.links
                            .sync_standby_catalog(Vec::new())
                            .map_err(internal)?;
                        self.read_error = true;
                        self.retry_at = Instant::now() + REFRESH;
                    }
                }
            }
        }

        let generation = self.resources.capture_generation();
        let capture_started = (generation % 2 == 1)
            .then(|| self.resources.capture_started_at(generation))
            .flatten();
        let binding_observation = self
            .cache
            .as_mut()
            .and_then(|cache| cache.observe(key, generation, Instant::now(), capture_started));
        if binding_observation.is_none() && self.cache.take().is_some() {
            self.links
                .sync_standby_catalog(Vec::new())
                .map_err(internal)?;
        }
        if !key.selections.is_empty()
            && (prefetch
                || self
                    .cache
                    .as_ref()
                    .is_none_or(|cache| cache.at.elapsed() >= REFRESH))
            && self.pending.is_none()
            && generation % 2 == 0
            && self.resources.capture_generation() == generation
            && Instant::now() >= self.retry_at
        {
            let read_key = key.clone();
            let worker_session = Arc::clone(&session);
            let worker_resources = Arc::clone(&self.resources);
            let worker_key = read_key.clone();
            let thread = thread::Builder::new()
                .name("develop-plc-standby-read".into())
                .spawn(move || {
                    let _background = BackgroundIo::enter();
                    let cancelled = move || {
                        !worker_session.load(Ordering::Acquire)
                            || worker_resources.capture_generation() != generation
                    };
                    read_snapshot(&worker_key, cancelled)
                })
                .map_err(|error| ("PLC_STANDBY_ERROR", format!("无法启动待机核对：{error}")))?;
            self.pending = Some(Pending {
                key: read_key,
                session,
                capture_generation: generation,
                thread,
            });
        }
        Ok((binding_observation, generation))
    }
}

fn internal(message: &'static str) -> RpcError {
    ("PLC_STANDBY_ERROR", message.into())
}

fn parse_selections(params: &Value) -> Result<Vec<Selection>, RpcError> {
    let invalid = || {
        (
            "INVALID_ARGUMENT",
            "待机配置必须为不超过 16 个不同的正整数 ID".into(),
        )
    };
    let values = params
        .get("selections")
        .and_then(Value::as_array)
        .filter(|values| values.len() <= MAX_SELECTIONS)
        .ok_or_else(invalid)?;
    let mut ids = BTreeSet::new();
    let mut selections = Vec::with_capacity(values.len());
    for value in values {
        let object = value.as_object().ok_or_else(invalid)?;
        if object
            .keys()
            .any(|key| key != "config_id" && key != "config_generation")
        {
            return Err(invalid());
        }
        let id = object
            .get("config_id")
            .and_then(Value::as_str)
            .filter(|id| {
                (1..=19).contains(&id.len())
                    && !id.starts_with('0')
                    && id.bytes().all(|b| b.is_ascii_digit())
            })
            .and_then(|id| id.parse::<i64>().ok())
            .filter(|id| *id > 0 && ids.insert(*id))
            .ok_or_else(invalid)?;
        let generation = match object.get("config_generation") {
            None => None,
            Some(Value::String(value)) if is_generation(value) => Some(value.clone()),
            _ => return Err(invalid()),
        };
        selections.push(Selection { id, generation });
    }
    Ok(selections)
}

fn row(id: i64, binding: Option<&Binding>, links: &IdleLinks) -> Value {
    let (plc_id, station, phase, connect_on_startup) = match binding {
        None => (None, None, "unchecked", None),
        Some(Binding::Unbound) => (None, None, "unbound", None),
        Some(Binding::Invalid) => (None, None, "invalid", None),
        Some(Binding::ConfigMissing) => (None, None, "config_missing", None),
        Some(Binding::StationMissing(id)) => (Some(*id), None, "station_missing", None),
        Some(Binding::Station { id, name, settings, connect_on_startup }) => (
            Some(*id),
            Some(name.as_str()),
            links.operator_phase(*id, settings),
            Some(*connect_on_startup),
        ),
    };
    json!({"config_id":id.to_string(), "plc_id":plc_id.map(|id| id.to_string()), "station":station, "phase":phase,
        "connect_on_startup":connect_on_startup})
}

fn read_snapshot(
    key: &Key,
    cancelled: impl Fn() -> bool + Clone + Send + 'static,
) -> Result<Readback, String> {
    if cancelled() {
        return Err("读取已取消".into());
    }
    let conn = database::open_plc_control(&key.path)?;
    let deadline = Instant::now() + QUERY_LIMIT;
    let finished = move || cancelled() || Instant::now() >= deadline;
    conn.progress_handler(500, Some(finished.clone()));
    read_snapshot_on(&conn, &key.selections, finished)
}

fn read_snapshot_on(
    conn: &Connection,
    selections: &[Selection],
    cancelled: impl Fn() -> bool,
) -> Result<Readback, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let history = ConfigIdHistory::read(&tx)?;
    let mut result = Vec::with_capacity(selections.len());
    let mut catalog = BTreeMap::new();
    let mut binding_query = tx
        .prepare("SELECT plc_id FROM main.test_config_table WHERE config_id=?1 LIMIT 2")
        .map_err(|e| e.to_string())?;
    let mut station_query = tx.prepare("SELECT CASE WHEN typeof(plc_name)='text' AND length(CAST(plc_name AS BLOB))<=4096 THEN plc_name END AS plc_name,
        CASE WHEN typeof(plc_ip)='text' AND length(CAST(plc_ip AS BLOB))<=256 THEN plc_ip END AS plc_ip,
        plc_rack,plc_slot,plc_db_number,plc_poll_interval_ms,plc_reconnect_interval_ms,plc_open_state
        FROM main.plc_table WHERE id=?1 LIMIT 2").map_err(|e| e.to_string())?;
    for selection in selections {
        if cancelled() {
            return Err("读取已取消".into());
        }
        if let Some(expected) = &selection.generation {
            if history.generation(selection.id)?.as_ref() != Some(expected) {
                return Err("配置身份已变化".into());
            }
        }
        let mut rows = binding_query
            .query([selection.id])
            .map_err(|e| e.to_string())?;
        let binding = match rows.next().map_err(|e| e.to_string())? {
            None => {
                result.push(Binding::ConfigMissing);
                continue;
            }
            Some(row) => match row.get_ref(0).map_err(|e| e.to_string())? {
                ValueRef::Null => Ok(None),
                ValueRef::Integer(id) if id > 0 => Ok(Some(id)),
                _ => Err(()),
            },
        };
        if rows.next().map_err(|e| e.to_string())?.is_some() {
            return Err("配置身份重复".into());
        }
        let id = match binding {
            Ok(None) => {
                result.push(Binding::Unbound);
                continue;
            }
            Err(()) => {
                result.push(Binding::Invalid);
                continue;
            }
            Ok(Some(id)) => id,
        };
        let mut rows = station_query.query([id]).map_err(|e| e.to_string())?;
        let station = match rows.next().map_err(|e| e.to_string())? {
            None => {
                result.push(Binding::StationMissing(id));
                continue;
            }
            Some(row) => {
                let name = row
                    .get::<_, Option<String>>("plc_name")
                    .map_err(|e| e.to_string())?
                    .filter(|name| !name.trim().is_empty() && !name.contains('\0'))
                    .unwrap_or_else(|| format!("PLC {id}"));
                let settings = crate::plc_settings::read_link_settings(row);
                let startup = matches!(
                    row.get_ref("plc_open_state").map_err(|e| e.to_string())?,
                    ValueRef::Integer(1)
                );
                (name, settings, startup)
            }
        };
        if rows.next().map_err(|e| e.to_string())?.is_some() {
            return Err("PLC 身份重复".into());
        }
        let (name, settings, startup) = station;
        let binding = match &settings {
            Ok(settings) => Binding::Station {
                id,
                name,
                settings: settings.clone(),
                connect_on_startup: startup,
            },
            Err(_) => Binding::Invalid,
        };
        catalog.entry(id).or_insert(LinkProfile {
            plc_id: id,
            connect_on_startup: startup,
            settings,
        });
        result.push(binding);
    }
    drop(binding_query);
    drop(station_query);
    drop(history);
    if cancelled() {
        return Err("读取已取消".into());
    }
    let observed_at = Instant::now();
    tx.commit().map_err(|e| e.to_string())?;
    Ok(Readback {
        bindings: result,
        catalog: catalog.into_values().collect(),
        observed_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_resources::Work;

    fn selections() -> Value {
        json!({"selections":[{"config_id":"1"},{"config_id":"2"}]})
    }

    fn cached_bindings(key: Key, at: Instant) -> Cached {
        Cached {
            key,
            capture_generation: 0,
            frozen_generation: None,
            at,
            bindings: vec![
                Binding::Station {
                    id: 11,
                    name: "工位 A".into(),
                    settings: ConnectionSettings::parse("127.0.0.1:1102", 0, 1, 1, 200, 500)
                        .unwrap(),
                    connect_on_startup: true,
                },
                Binding::Station {
                    id: 12,
                    name: "工位 B".into(),
                    settings: ConnectionSettings::parse("127.0.0.1:1103", 0, 1, 1, 200, 500)
                        .unwrap(),
                    connect_on_startup: false,
                },
            ],
        }
    }

    #[test]
    fn capture_freezes_only_fresh_bindings_from_the_immediately_previous_epoch() {
        let now = Instant::now();
        let key = Key {
            path: PathBuf::from("standby-test.db"),
            selections: parse_selections(&selections()).unwrap(),
        };
        let mut cache = cached_bindings(key.clone(), now);
        assert_eq!(
            cache.observe(&key, 0, now, None),
            Some(BindingObservation::Validated)
        );
        assert_eq!(
            cache.observe(&key, 1, now + Duration::from_secs(5), Some(now)),
            Some(BindingObservation::Frozen)
        );
        // Long recordings retain their original frozen identity; the age is
        // still reported to callers and does not imply a fresh DB read.
        assert_eq!(
            cache.observe(&key, 1, now + Duration::from_secs(30), Some(now)),
            Some(BindingObservation::Frozen)
        );
        assert_eq!(cache.observe(&key, 2, now, None), None);
        assert_eq!(cache.observe(&key, 3, now, Some(now)), None);
        let mut changed = key.clone();
        changed.selections.reverse();
        assert_eq!(cache.observe(&changed, 1, now, Some(now)), None);
        let mut stale = cached_bindings(key.clone(), now);
        assert_eq!(
            stale.observe(
                &key,
                1,
                now + MAX_AGE + Duration::from_millis(1),
                Some(now + MAX_AGE + Duration::from_millis(1))
            ),
            None
        );
        let mut skipped = cached_bindings(key.clone(), now);
        assert_eq!(skipped.observe(&key, 3, now, Some(now)), None);
    }

    #[test]
    fn same_selection_during_capture_reuses_bindings_without_starting_a_reader() {
        let resources = Arc::new(RuntimeResources::default());
        let mut standby = Standby::new(Arc::clone(&resources));
        standby.start_session();
        let path = Path::new("standby-test-do-not-open.db");
        let key = Key {
            path: path.to_path_buf(),
            selections: parse_selections(&selections()).unwrap(),
        };
        standby.key = Some(key.clone());
        standby.cache = Some(cached_bindings(key, Instant::now()));
        let lease = resources.begin(Work::ResidentCapture).unwrap();
        let first = standby.snapshot(path, &selections()).unwrap();
        assert_eq!(first["observation"], "current");
        assert_eq!(first["binding_evidence"]["state"], "frozen_during_capture");
        assert_eq!(
            first["binding_evidence"]["validated_capture_generation"],
            "0"
        );
        assert_eq!(first["binding_evidence"]["capture_generation"], "1");
        assert_eq!(first["rows"][0]["plc_id"], "11");
        assert_eq!(first["rows"][1]["plc_id"], "12");
        assert_eq!(first["rows"][0]["connect_on_startup"], true);
        assert_eq!(first["rows"][1]["connect_on_startup"], false);
        assert!(standby.pending.is_none());

        // No database refresh starts as the capture and snapshot age grow.
        standby.cache.as_mut().unwrap().at = Instant::now() - Duration::from_secs(10);
        let later = standby.snapshot(path, &selections()).unwrap();
        assert_eq!(later["binding_evidence"]["state"], "frozen_during_capture");
        assert!(standby.pending.is_none());

        // A changed selection cannot inherit either cached binding or links.
        let changed = json!({"selections":[{"config_id":"2"},{"config_id":"1"}]});
        let result = standby.snapshot(path, &changed).unwrap();
        assert_eq!(result["observation"], "pending");
        assert!(standby.cache.is_none());
        assert!(standby.pending.is_none());

        // A new login cannot inherit the previous session's frozen snapshot.
        standby.end_session();
        standby.start_session();
        let after_login = standby.snapshot(path, &selections()).unwrap();
        assert_eq!(after_login["observation"], "pending");
        assert!(standby.cache.is_none());
        assert!(standby.pending.is_none());
        drop(lease);
    }

    #[test]
    fn selected_profiles_are_bound_in_order_without_db_writes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER, plc_id INTEGER);
            CREATE TABLE plc_table(id INTEGER, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER, plc_slot INTEGER,
                plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER, plc_open_state INTEGER);
            INSERT INTO test_config_table VALUES(1,11),(2,12);
            INSERT INTO plc_table VALUES(11,'工位 A','127.0.0.1:1102',0,1,7,200,500,1),
                (12,'工位 B','127.0.0.1:1103',0,1,7,200,500,1);").unwrap();
        let selection =
            parse_selections(&json!({"selections":[{"config_id":"2"},{"config_id":"1"}]})).unwrap();
        let before = conn.total_changes();
        let result = read_snapshot_on(&conn, &selection, || false).unwrap();
        assert_eq!(conn.total_changes(), before);
        assert!(
            matches!(&result.bindings[0], Binding::Station { id:12, name, .. } if name == "工位 B")
        );
        assert!(
            matches!(&result.bindings[1], Binding::Station { id:11, name, .. } if name == "工位 A")
        );
        assert_eq!(result.catalog.len(), 2);
        assert!(result
            .catalog
            .iter()
            .all(|profile| profile.connect_on_startup));
    }

    #[test]
    fn invalid_and_duplicate_selections_are_rejected() {
        for value in [
            json!({"selections":[{"config_id":"1"},{"config_id":"1"}]}),
            json!({"selections":[{"config_id":"01"}]}),
            json!({"selections":[{"config_id":"1","config_generation":null}]}),
        ] {
            assert!(parse_selections(&value).is_err());
        }
    }

    #[test]
    fn stale_generation_and_cancellation_refuse_observation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE test_config_table(config_id INTEGER, plc_id INTEGER);
            CREATE TABLE plc_table(id INTEGER, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER, plc_slot INTEGER,
                plc_db_number INTEGER, plc_poll_interval_ms INTEGER, plc_reconnect_interval_ms INTEGER, plc_open_state INTEGER);
            INSERT INTO test_config_table VALUES(1,NULL);").unwrap();
        let selected = [Selection {
            id: 1,
            generation: Some("a".repeat(32)),
        }];
        assert!(read_snapshot_on(&conn, &selected, || false).is_err());
        let selected = [Selection {
            id: 1,
            generation: None,
        }];
        assert!(read_snapshot_on(&conn, &selected, || true).is_err());
        assert!(matches!(
            read_snapshot_on(&conn, &selected, || false)
                .unwrap()
                .bindings[0],
            Binding::Unbound
        ));
    }
}
