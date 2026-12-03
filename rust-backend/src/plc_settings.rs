//! Edit the saved PLC station and offset rows together. Arming and network
//! validation belong to the factory worker, after the user's separate request.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{
    params_from_iter,
    types::{Value as SqlValue, ValueRef},
    Connection, Params, Row, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::database;
use crate::plc_profile::{
    self, ConnectionSettings, DEFAULT_DB, DEFAULT_POLL_MS, DEFAULT_RACK, DEFAULT_RECONNECT_MS,
    DEFAULT_SLOT,
};

type RpcError = (&'static str, String);
type Result<T> = std::result::Result<T, RpcError>;
type Offsets = BTreeMap<String, Option<String>>;

#[derive(Serialize)]
pub(crate) struct PlcProfileSummary {
    pub(crate) plc_id: String,
    pub(crate) name: String,
    pub(crate) ip: String,
}

#[derive(Debug)]
pub(crate) struct LinkProfile {
    pub(crate) plc_id: i64,
    pub(crate) connect_on_startup: bool,
    pub(crate) settings: std::result::Result<ConnectionSettings, String>,
}

#[derive(Debug)]
pub(crate) struct PlcReply {
    pub(crate) value: Value,
    pub(crate) link_change: Option<LinkChange>,
}

#[derive(Debug)]
pub(crate) enum LinkChange {
    Saved(LinkProfile),
    Removed(i64),
}

const PROFILE_TABLE: &str = "plc_table";
const OFFSET_TABLE: &str = "plc_field_offset_table";
const PROCESS_TABLE: &str = "plc_process_param_offset_table";
const CONFIG_TABLE: &str = "test_config_table";
const STARTUP_COLUMN: &str = "plc_open_state";
const CONNECTION_COLUMNS: [&str; 7] = [
    "plc_name",
    "plc_ip",
    "plc_rack",
    "plc_slot",
    "plc_db_number",
    "plc_poll_interval_ms",
    "plc_reconnect_interval_ms",
];
const MAX_SAFE_JSON_INTEGER: i64 = (1i64 << 53) - 1;
// Leave room for the containing RPC, including config status and revision.
const MAX_CATALOG_JSON_BYTES: usize = 8 * 1024 * 1024;

const LEGACY_SCORE_OFFSET: &str = "res_score_offset";

/// The develop schema adds the observed speed and testing handshake fields.
/// The legacy protocol does not consume them, but they must participate in
/// the editor snapshot and CAS even when an older UI omits them on save.
fn profile_offset_names() -> impl Iterator<Item = &'static str> {
    plc_profile::develop_offset_names().filter(|&name| name != LEGACY_SCORE_OFFSET)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    ip: String,
    rack: i64,
    slot: i64,
    db_number: i64,
    poll_interval_ms: i64,
    reconnect_interval_ms: i64,
    offsets: Offsets,
    #[serde(default)]
    connect_on_startup: Option<bool>,
}

impl Profile {
    fn normalized(mut self) -> Result<Self> {
        self.name = self.name.trim().to_owned();
        self.ip = self.ip.trim().to_owned();
        if self.name.is_empty() || self.name.len() > 4096 || self.name.contains('\0') {
            return Err(invalid("PLC 名称为空、过长或含有无效字符"));
        }
        if self.poll_interval_ms > MAX_SAFE_JSON_INTEGER
            || self.reconnect_interval_ms > MAX_SAFE_JSON_INTEGER
        {
            return Err(invalid("PLC 间隔超出精确整数范围"));
        }
        ConnectionSettings::parse(
            &self.ip,
            self.rack,
            self.slot,
            self.db_number,
            self.poll_interval_ms,
            self.reconnect_interval_ms,
        )
        .map_err(invalid)?;
        self.offsets.remove(LEGACY_SCORE_OFFSET);
        if self
            .offsets
            .keys()
            .any(|key| !profile_offset_names().any(|name| name == key))
        {
            return Err(invalid("PLC 地址映射包含未知字段"));
        }
        for offset in self.offsets.values_mut() {
            *offset = nonempty(offset.as_deref());
        }
        Ok(self)
    }

    fn connection_values(&self) -> [SqlValue; CONNECTION_COLUMNS.len()] {
        [
            self.name.clone().into(),
            self.ip.clone().into(),
            self.rack.into(),
            self.slot.into(),
            self.db_number.into(),
            self.poll_interval_ms.into(),
            self.reconnect_interval_ms.into(),
        ]
    }
}

#[derive(Serialize)]
struct StoredProfile {
    id: i64,
    name: Option<String>,
    ip: Option<String>,
    rack: Option<i64>,
    slot: Option<i64>,
    db_number: Option<i64>,
    poll_interval_ms: Option<i64>,
    reconnect_interval_ms: Option<i64>,
    startup: Value,
    offsets: Option<Offsets>,
}

impl StoredProfile {
    fn startup_enabled(&self) -> bool {
        self.startup.as_i64() == Some(1)
    }

    fn view(&self, has_startup: bool) -> Profile {
        Profile {
            name: nonempty(self.name.as_deref()).unwrap_or_default(),
            ip: nonempty(self.ip.as_deref()).unwrap_or_default(),
            rack: self.rack.unwrap_or(DEFAULT_RACK),
            slot: self.slot.unwrap_or(DEFAULT_SLOT),
            db_number: self.db_number.unwrap_or(DEFAULT_DB),
            poll_interval_ms: self.poll_interval_ms.unwrap_or(DEFAULT_POLL_MS),
            reconnect_interval_ms: self.reconnect_interval_ms.unwrap_or(DEFAULT_RECONNECT_MS),
            offsets: profile_offset_names()
                .map(|name| {
                    let value = self
                        .offsets
                        .as_ref()
                        .and_then(|offsets| offsets.get(name))
                        .and_then(Option::as_deref);
                    (name.into(), nonempty(value))
                })
                .collect(),
            connect_on_startup: has_startup.then(|| self.startup_enabled()),
        }
    }

    fn link(&self) -> LinkProfile {
        LinkProfile {
            plc_id: self.id,
            connect_on_startup: self.startup_enabled(),
            settings: parse_saved_connection(
                self.ip.as_deref(),
                self.rack,
                self.slot,
                self.db_number,
                self.poll_interval_ms,
                self.reconnect_interval_ms,
            ),
        }
    }

    fn revision(&self) -> Result<String> {
        let mut hash = Sha256::new();
        hash.update(b"jingchen-plc-profile-v1\0");
        hash.update(serde_json::to_vec(self).map_err(db_error)?);
        Ok(format!("{:x}", hash.finalize()))
    }
}

struct Schema {
    startup: bool,
    offsets: Vec<&'static str>,
    config_binding: bool,
    process_binding: bool,
    station_query: String,
    offset_query: String,
}

impl Schema {
    fn read(conn: &Connection) -> Result<Self> {
        let startup = startup_column(conn)?;
        let offset = columns(conn, OFFSET_TABLE)?;
        if !offset.contains("plc_id") {
            return Err(("INVALID_SCHEMA", "PLC 配置表缺少必需字段".into()));
        }
        let offsets: Vec<_> = plc_profile::develop_offset_names()
            .filter(|name| offset.contains(*name))
            .collect();
        let station_projection = CONNECTION_COLUMNS
            .into_iter()
            .chain(startup.then_some(STARTUP_COLUMN))
            .collect::<Vec<_>>()
            .join(",");
        let offset_projection = std::iter::once("plc_id")
            .chain(offsets.iter().copied())
            .collect::<Vec<_>>()
            .join(",");
        Ok(Self {
            startup,
            offsets,
            config_binding: columns(conn, CONFIG_TABLE)?.contains("plc_id"),
            // The legacy process table is global. A schema that explicitly
            // links a process row to a station has a live dependency instead.
            process_binding: columns(conn, PROCESS_TABLE)?.contains("plc_id"),
            station_query: format!("SELECT {station_projection} FROM main.plc_table WHERE id=?1"),
            offset_query: format!(
                "SELECT {offset_projection} FROM main.plc_field_offset_table WHERE plc_id=?1"
            ),
        })
    }

    fn bindings(&self, conn: &Connection, id: i64) -> Result<i64> {
        let bound = |table| {
            conn.query_row(
                &format!("SELECT count(*) FROM main.{table} WHERE plc_id=?1"),
                [id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(db_error)
        };
        let config = if self.config_binding {
            bound(CONFIG_TABLE)?
        } else {
            0
        };
        let process = if self.process_binding {
            bound(PROCESS_TABLE)?
        } else {
            0
        };
        config
            .checked_add(process)
            .ok_or_else(|| db_error("PLC 关联数量超出范围"))
    }

    fn profile(&self, conn: &Connection, id: i64) -> Result<StoredProfile> {
        let mut remaining = MAX_CATALOG_JSON_BYTES;
        self.read_profile(conn, id, &mut remaining)
    }

    fn read_profile(
        &self,
        conn: &Connection,
        id: i64,
        remaining: &mut usize,
    ) -> Result<StoredProfile> {
        let mut statement = conn.prepare_cached(&self.station_query).map_err(db_error)?;
        let mut rows = statement.query([id]).map_err(db_error)?;
        let row = rows.next().map_err(db_error)?.ok_or_else(not_found)?;
        // Include fixed keys, integer fields, delimiters and the digest in the budget.
        charge(remaining, 384)?;
        let name = read_text(row, "plc_name", remaining)?;
        let ip = read_text(row, "plc_ip", remaining)?;
        let startup = if self.startup {
            read_startup(row, remaining)?
        } else {
            Value::Null
        };
        let mut profile = (|| -> rusqlite::Result<_> {
            Ok(StoredProfile {
                id,
                name,
                ip,
                rack: row.get("plc_rack")?,
                slot: row.get("plc_slot")?,
                db_number: row.get("plc_db_number")?,
                poll_interval_ms: row.get("plc_poll_interval_ms")?,
                reconnect_interval_ms: row.get("plc_reconnect_interval_ms")?,
                startup,
                offsets: None,
            })
        })()
        .map_err(db_error)?;
        if rows.next().map_err(db_error)?.is_some() {
            return Err(("INVALID_SCHEMA", "PLC 配置编号不唯一".into()));
        }
        let mut statement = conn.prepare_cached(&self.offset_query).map_err(db_error)?;
        let mut rows = statement.query([id]).map_err(db_error)?;
        if let Some(row) = rows.next().map_err(db_error)? {
            let offsets = self
                .offsets
                .iter()
                .map(|&name| {
                    charge(remaining, name.len() + 8)?;
                    Ok((name.into(), read_text(row, name, remaining)?))
                })
                .collect::<Result<_>>()?;
            if rows.next().map_err(db_error)?.is_some() {
                return Err(("INVALID_SCHEMA", "PLC 地址映射编号不唯一".into()));
            }
            profile.offsets = Some(offsets);
        }
        Ok(profile)
    }
}

pub(crate) fn call(method: &str, db_path: &Path, params: &Value) -> Result<PlcReply> {
    match method {
        "plc.profiles" => profile_list(&database::open(db_path).map_err(db_error)?),
        "plc.profile_status" => {
            let id = id(&params["plc_id"])?;
            Ok(PlcReply {
                value: status(&database::open(db_path).map_err(db_error)?, id)?,
                link_change: None,
            })
        }
        "plc.save_profile" => {
            let current = match (params.get("plc_id"), params.get("revision")) {
                (Some(Value::Null), Some(Value::Null)) => None,
                (Some(plc_id), Some(token)) => Some((id(plc_id)?, revision(token)?)),
                _ => return Err(invalid("需要 PLC 编号和对应版本")),
            };
            let profile: Profile = serde_json::from_value(params["profile"].clone())
                .map_err(|error| invalid(format!("PLC 配置格式无效：{error}")))?;
            let mut conn = database::open_writable(db_path).map_err(db_error)?;
            save(&mut conn, current, profile.normalized()?)
        }
        "plc.delete_profile" => {
            let id = id(&params["plc_id"])?;
            let revision = revision(&params["revision"])?;
            delete(
                &mut database::open_writable(db_path).map_err(db_error)?,
                id,
                revision,
            )
        }
        _ => Err(("METHOD_NOT_FOUND", "未知的 PLC 配置操作".into())),
    }
}

/// Develop configuration is a separate store from its run archive. This
/// variant intentionally returns only editor data: callers must not route a
/// resulting legacy `LinkChange` to the old PLC connection manager.
pub(crate) fn call_develop(
    method: &str,
    db_path: &Path,
    params: &Value,
    protocol_dir: Option<&Path>,
) -> Result<Value> {
    let read_only = match method {
        "plc.profiles" | "plc.profile_status" => true,
        "plc.save_profile" | "plc.delete_profile" => false,
        _ => return Err(("METHOD_NOT_FOUND", "未知的 PLC 配置操作".into())),
    };
    let mut conn = database::open_configuration(db_path, read_only).map_err(db_error)?;
    if !database::uses_managed_audio_input(&conn).map_err(db_error)? {
        return Err(("INVALID_SCHEMA", "此操作需要 develop 配置库".into()));
    }
    let reply = match method {
        "plc.profiles" => profile_list(&conn)?,
        "plc.profile_status" => PlcReply {
            value: status(&conn, id(&params["plc_id"])?)?,
            link_change: None,
        },
        "plc.save_profile" => {
            let current = match (params.get("plc_id"), params.get("revision")) {
                (Some(Value::Null), Some(Value::Null)) => None,
                (Some(plc_id), Some(token)) => Some((id(plc_id)?, revision(token)?)),
                _ => return Err(invalid("需要 PLC 编号和对应版本")),
            };
            let profile: Profile = serde_json::from_value(params["profile"].clone())
                .map_err(|error| invalid(format!("PLC 配置格式无效：{error}")))?;
            save_with_protocol(&mut conn, current, profile.normalized()?, protocol_dir)?
        }
        "plc.delete_profile" => delete(
            &mut conn,
            id(&params["plc_id"])?,
            revision(&params["revision"])?,
        )?,
        _ => unreachable!(),
    };
    Ok(reply.value)
}

fn profile_list(conn: &Connection) -> Result<PlcReply> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let profiles = list_profiles(&tx)?;
    let startup_supported = columns(&tx, PROFILE_TABLE)?.contains(STARTUP_COLUMN);
    tx.commit().map_err(db_error)?;
    Ok(PlcReply {
        value: json!({"profiles":profiles,"startup_supported":startup_supported}),
        link_change: None,
    })
}

pub(crate) fn list_profiles(conn: &Connection) -> Result<Vec<PlcProfileSummary>> {
    let mut statement = conn
        .prepare(
            "SELECT id, plc_name, plc_ip FROM main.plc_table
        WHERE typeof(id)='integer' AND id>0 GROUP BY id HAVING count(*)=1 ORDER BY id",
        )
        .map_err(db_error)?;
    let mut rows = statement.query([]).map_err(db_error)?;
    let mut profiles = Vec::new();
    let mut remaining = MAX_CATALOG_JSON_BYTES;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id = row.get::<_, i64>(0).map_err(db_error)?;
        let name = row
            .get_ref(1)
            .map_err(db_error)?
            .as_str_or_null()
            .map_err(db_error)?;
        let ip = row
            .get_ref(2)
            .map_err(db_error)?
            .as_str_or_null()
            .map_err(db_error)?;
        let label_bytes = name
            .map_or(0, str::len)
            .saturating_add(ip.map_or(0, str::len));
        // JSON escapes are at most six bytes per input byte, plus keys and ID.
        charge(
            &mut remaining,
            80usize.saturating_add(label_bytes.saturating_mul(6)),
        )?;
        profiles.push(PlcProfileSummary {
            plc_id: id.to_string(),
            name: nonempty(name).unwrap_or_default(),
            ip: nonempty(ip).unwrap_or_default(),
        });
    }
    Ok(profiles)
}

/// Freeze the visible choices and their exact profile revisions in the
/// caller's SQLite transaction. Revisions follow catalog ID order.
pub(crate) fn binding_catalog(conn: &Connection) -> Result<(Vec<PlcProfileSummary>, Vec<String>)> {
    let profiles = list_profiles(conn)?;
    let schema = Schema::read(conn)?;
    let mut remaining = MAX_CATALOG_JSON_BYTES;
    let revisions = profiles
        .iter()
        .map(|summary| {
            // list_profiles constructs this decimal string from a positive i64.
            let id = summary.plc_id.parse().map_err(db_error)?;
            schema.read_profile(conn, id, &mut remaining)?.revision()
        })
        .collect::<Result<_>>()?;
    Ok((profiles, revisions))
}

/// Read all unique station identities and passive connection settings in one snapshot.
pub(crate) fn link_catalog(db_path: &Path) -> Result<Vec<LinkProfile>> {
    read_link_catalog(&database::open_plc_control(db_path).map_err(db_error)?)
}

fn read_link_catalog(conn: &Connection) -> Result<Vec<LinkProfile>> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let startup = if startup_column(&tx)? {
        STARTUP_COLUMN
    } else {
        "NULL AS plc_open_state"
    };
    let settings = CONNECTION_COLUMNS[1..].join(",");
    let mut catalog = Vec::new();
    {
        let mut statement = tx
            .prepare(&format!(
                "SELECT id, {startup}, {settings} FROM main.plc_table
                 WHERE typeof(id)='integer' AND id>0 GROUP BY id HAVING count(*)=1 ORDER BY id"
            ))
            .map_err(db_error)?;
        let mut rows = statement.query([]).map_err(db_error)?;
        let mut remaining = MAX_CATALOG_JSON_BYTES;
        while let Some(row) = rows.next().map_err(db_error)? {
            charge(&mut remaining, 256)?;
            catalog.push(LinkProfile {
                plc_id: row.get("id").map_err(db_error)?,
                connect_on_startup: matches!(
                    row.get_ref(STARTUP_COLUMN).map_err(db_error)?,
                    ValueRef::Integer(1)
                ),
                settings: read_link_settings(row),
            });
        }
    }
    tx.commit().map_err(db_error)?;
    Ok(catalog)
}

/// Check the exact editor revision before using a station's connection settings.
pub(crate) fn link_profile(
    db_path: &Path,
    plc_id: i64,
    expected_revision: &str,
) -> Result<LinkProfile> {
    read_link_profile(
        &database::open_plc_control(db_path).map_err(db_error)?,
        plc_id,
        expected_revision,
    )
}

fn read_link_profile(
    conn: &Connection,
    plc_id: i64,
    expected_revision: &str,
) -> Result<LinkProfile> {
    if plc_id <= 0 {
        return Err(invalid("PLC 编号必须为正整数"));
    }
    revision_text(expected_revision)?;
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let schema = Schema::read(&tx)?;
    let profile = checked_profile(&tx, &schema, plc_id, expected_revision)?;
    tx.commit().map_err(db_error)?;
    Ok(profile.link())
}

pub(crate) fn read_link_settings(row: &Row<'_>) -> std::result::Result<ConnectionSettings, String> {
    let column_error = |error: rusqlite::Error| format!("PLC 连接参数无效：{error}");
    let ip = row
        .get_ref("plc_ip")
        .map_err(column_error)?
        .as_str_or_null()
        .map_err(|_| "PLC 地址必须为文本".to_owned())?;
    parse_saved_connection(
        ip,
        row.get("plc_rack").map_err(column_error)?,
        row.get("plc_slot").map_err(column_error)?,
        row.get("plc_db_number").map_err(column_error)?,
        row.get("plc_poll_interval_ms").map_err(column_error)?,
        row.get("plc_reconnect_interval_ms").map_err(column_error)?,
    )
}

fn parse_saved_connection(
    ip: Option<&str>,
    rack: Option<i64>,
    slot: Option<i64>,
    db: Option<i64>,
    poll: Option<i64>,
    reconnect: Option<i64>,
) -> std::result::Result<ConnectionSettings, String> {
    ConnectionSettings::parse(
        ip.unwrap_or_default(),
        rack.unwrap_or(DEFAULT_RACK),
        slot.unwrap_or(DEFAULT_SLOT),
        db.unwrap_or(DEFAULT_DB),
        poll.unwrap_or(DEFAULT_POLL_MS),
        reconnect.unwrap_or(DEFAULT_RECONNECT_MS),
    )
}

fn status(conn: &Connection, id: i64) -> Result<Value> {
    let tx = conn.unchecked_transaction().map_err(db_error)?;
    let schema = Schema::read(&tx)?;
    let profile = schema.profile(&tx, id)?;
    Ok(json!({
        "plc_id":id.to_string(), "revision":profile.revision()?,
        "binding_count":schema.bindings(&tx, id)?, "profile":profile.view(schema.startup),
    }))
}

fn save(conn: &mut Connection, current: Option<(i64, &str)>, desired: Profile) -> Result<PlcReply> {
    save_with_protocol(conn, current, desired, None)
}

fn save_with_protocol(
    conn: &mut Connection,
    current: Option<(i64, &str)>,
    mut desired: Profile,
    protocol_dir: Option<&Path>,
) -> Result<PlcReply> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let schema = Schema::read(&tx)?;
    let previous = current
        .map(|(id, expected)| checked_profile(&tx, &schema, id, expected))
        .transpose()?;
    let startup_requested = desired.connect_on_startup;
    if !schema.startup && startup_requested == Some(true) {
        return Err(("INVALID_SCHEMA", "旧数据库缺少 PLC 开机连接字段".into()));
    }
    let startup_write = if schema.startup {
        match &previous {
            Some(profile) => startup_requested
                .filter(|&enabled| enabled != profile.startup_enabled())
                .map(i64::from),
            None => Some(i64::from(startup_requested.unwrap_or(false))),
        }
    } else {
        None
    };
    let expected_startup = startup_write.map_or_else(
        || {
            previous
                .as_ref()
                .map(|profile| profile.startup.clone())
                .unwrap_or_default()
        },
        Value::from,
    );
    desired.connect_on_startup = schema.startup.then(|| expected_startup.as_i64() == Some(1));
    let existing_view = previous
        .as_ref()
        .map(|profile| profile.view(schema.startup));
    for name in profile_offset_names() {
        if !desired.offsets.contains_key(name) {
            let stored = existing_view
                .as_ref()
                .and_then(|profile| profile.offsets[name].clone());
            desired.offsets.insert(name.into(), stored);
        }
        if desired.offsets[name].is_some() && !schema.offsets.contains(&name) {
            return Err(("INVALID_SCHEMA", format!("旧数据库缺少 PLC 字段 {name}")));
        }
    }
    let value_at = |name: &'static str| {
        if name == LEGACY_SCORE_OFFSET {
            None
        } else {
            desired.offsets[name].as_deref()
        }
    };
    let plc_id = previous.as_ref().map(|profile| profile.id);
    let torque = plc_id
        .map(|id| crate::develop_torque::enabled_offset(&tx, id))
        .transpose()
        .map_err(invalid)?
        .flatten();
    let develop = database::uses_managed_audio_input(&tx).map_err(db_error)?;
    plc_profile::EditorLayout::load(
        &tx,
        develop,
        plc_id.filter(|_| torque.is_some()),
        protocol_dir,
    )
    .and_then(|layout| layout.validate_profile(value_at, torque))
    .map_err(invalid)?;

    let original_values = existing_view.as_ref().map(Profile::connection_values);
    let mut station_patch: Vec<_> = CONNECTION_COLUMNS
        .into_iter()
        .zip(desired.connection_values())
        .enumerate()
        .filter_map(|(index, (name, value))| {
            original_values
                .as_ref()
                .is_none_or(|old| old[index] != value)
                .then_some((name, value))
        })
        .collect();
    if let Some(value) = startup_write {
        station_patch.push((STARTUP_COLUMN, value.into()));
    }
    let mut offset_patch: Vec<_> = schema
        .offsets
        .iter()
        .copied()
        .filter_map(|name| {
            if name == LEGACY_SCORE_OFFSET {
                return previous
                    .as_ref()
                    .and_then(|profile| profile.offsets.as_ref())
                    .and_then(|offsets| offsets.get(name))
                    .and_then(Option::as_deref)
                    .map(|_| (name, SqlValue::Null));
            }
            let value = &desired.offsets[name];
            let old = existing_view
                .as_ref()
                .and_then(|profile| profile.offsets[name].as_ref());
            (old != value.as_ref())
                .then(|| (name, value.clone().map_or(SqlValue::Null, SqlValue::Text)))
        })
        .collect();
    let changed = previous.is_none() || !station_patch.is_empty() || !offset_patch.is_empty();
    let id = if let Some(previous) = &previous {
        if !station_patch.is_empty() {
            update(&tx, PROFILE_TABLE, "id", previous.id, &station_patch)?;
        }
        if !offset_patch.is_empty() && previous.offsets.is_some() {
            update(&tx, OFFSET_TABLE, "plc_id", previous.id, &offset_patch)?;
        } else if !offset_patch.is_empty() {
            offset_patch.push(("plc_id", previous.id.into()));
            insert(&tx, OFFSET_TABLE, &offset_patch)?;
        }
        previous.id
    } else {
        insert(&tx, PROFILE_TABLE, &station_patch)?;
        let id = tx.last_insert_rowid();
        if id <= 0 || schema.bindings(&tx, id)? != 0 {
            return Err((
                "INVALID_SCHEMA",
                "新 PLC 编号无效或已存在孤立关联，保存已回滚".into(),
            ));
        }
        offset_patch.push(("plc_id", id.into()));
        insert(&tx, OFFSET_TABLE, &offset_patch)?;
        id
    };
    let saved = schema.profile(&tx, id)?;
    if saved.view(schema.startup) != desired || saved.startup != expected_startup {
        return Err(unexpected_change());
    }
    let revision = saved.revision()?;
    commit(tx)?;
    Ok(PlcReply {
        value: json!({"plc_id":id.to_string(),"revision":revision,"changed":changed}),
        link_change: Some(LinkChange::Saved(saved.link())),
    })
}

fn delete(conn: &mut Connection, id: i64, revision: &str) -> Result<PlcReply> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    let schema = Schema::read(&tx)?;
    let profile = checked_profile(&tx, &schema, id, revision)?;
    if schema.bindings(&tx, id)? != 0 {
        return Err((
            "PLC_PROFILE_IN_USE",
            "此 PLC 仍关联检测配置或工艺映射，请先解除关联".into(),
        ));
    }
    if profile.offsets.is_some() {
        write_one(
            &tx,
            "DELETE FROM main.plc_field_offset_table WHERE plc_id=?1",
            [id],
        )?;
    }
    crate::develop_torque::delete_for_plc(&tx, id).map_err(db_error)?;
    write_one(&tx, "DELETE FROM main.plc_table WHERE id=?1", [id])?;
    commit(tx)?;
    Ok(PlcReply {
        value: json!({"deleted":true}),
        link_change: Some(LinkChange::Removed(id)),
    })
}

fn checked_profile(
    tx: &Transaction<'_>,
    schema: &Schema,
    id: i64,
    token: &str,
) -> Result<StoredProfile> {
    let profile = schema.profile(tx, id)?;
    if profile.revision()? != token {
        return Err(("STALE_PLC_PROFILE", "PLC 配置已被更改，请刷新后重试".into()));
    }
    Ok(profile)
}

fn startup_column(conn: &Connection) -> Result<bool> {
    let station = columns(conn, PROFILE_TABLE)?;
    if !station.contains("id")
        || !CONNECTION_COLUMNS
            .iter()
            .all(|name| station.contains(*name))
    {
        return Err(("INVALID_SCHEMA", "PLC 配置表缺少必需字段".into()));
    }
    Ok(station.contains(STARTUP_COLUMN))
}

// SQL identifiers are compiled table and column names. Only data enters the bind parameters.
fn columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>> {
    let mut statement = conn
        .prepare(&format!("PRAGMA main.table_info({table})"))
        .map_err(db_error)?;
    let rows = statement
        .query_map([], |row| row.get(1))
        .map_err(db_error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(db_error)
}

fn insert(tx: &Transaction<'_>, table: &str, fields: &[(&str, SqlValue)]) -> Result<()> {
    let names = fields
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; fields.len()].join(",");
    write_one(
        tx,
        &format!("INSERT INTO main.{table} ({names}) VALUES ({placeholders})"),
        params_from_iter(fields.iter().map(|(_, value)| value)),
    )
}

fn update(
    tx: &Transaction<'_>,
    table: &str,
    key: &str,
    id: i64,
    fields: &[(&str, SqlValue)],
) -> Result<()> {
    let setters = fields
        .iter()
        .map(|(name, _)| format!("{name}=?"))
        .collect::<Vec<_>>()
        .join(",");
    let id = SqlValue::Integer(id);
    let values = fields
        .iter()
        .map(|(_, value)| value)
        .chain(std::iter::once(&id));
    write_one(
        tx,
        &format!("UPDATE main.{table} SET {setters} WHERE {key}=?"),
        params_from_iter(values),
    )
}

fn write_one(tx: &Transaction<'_>, sql: &str, params: impl Params) -> Result<()> {
    let before = tx.total_changes();
    if tx.execute(sql, params).map_err(db_error)? != 1
        || tx.total_changes().checked_sub(before) != Some(1)
    {
        return Err(unexpected_change());
    }
    Ok(())
}

fn commit(tx: Transaction<'_>) -> Result<()> {
    tx.commit().map_err(|error| {
        (
            "COMMIT_UNCERTAIN",
            format!("PLC 配置提交结果待核对：{error}"),
        )
    })
}

fn charge(remaining: &mut usize, bytes: usize) -> Result<()> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| ("PLC_CATALOG_TOO_LARGE", "PLC 配置数据超出处理容量".into()))?;
    Ok(())
}

fn read_text(row: &Row<'_>, column: &str, remaining: &mut usize) -> Result<Option<String>> {
    let value = row
        .get_ref(column)
        .map_err(db_error)?
        .as_str_or_null()
        .map_err(db_error)?;
    charge(
        remaining,
        value.map_or(0, |text| text.len().saturating_mul(6)),
    )?;
    Ok(value.map(str::to_owned))
}

fn read_startup(row: &Row<'_>, remaining: &mut usize) -> Result<Value> {
    let value = row.get_ref(STARTUP_COLUMN).map_err(db_error)?;
    let result = match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::from(value),
        ValueRef::Real(value) => json!({"real_bits": value.to_bits()}),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            charge(remaining, bytes.len())?;
            // Include legacy invalid values in revision checks without rewriting them.
            let kind = if matches!(value, ValueRef::Text(_)) {
                "text"
            } else {
                "blob"
            };
            json!({"kind":kind,"sha256":format!("{:x}",Sha256::digest(bytes))})
        }
    };
    Ok(result)
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn id(value: &Value) -> Result<i64> {
    value
        .as_str()
        .and_then(|text| {
            text.parse::<i64>()
                .ok()
                .filter(|id| *id > 0 && id.to_string() == text)
        })
        .ok_or_else(|| invalid("PLC 编号必须为正整数的十进制字符串"))
}

pub(crate) fn revision(value: &Value) -> Result<&str> {
    revision_text(value.as_str().unwrap_or_default())
}

fn revision_text(text: &str) -> Result<&str> {
    if text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(text)
    } else {
        Err(invalid("PLC 配置版本无效"))
    }
}

fn invalid(detail: impl Into<String>) -> RpcError {
    ("INVALID_ARGUMENT", detail.into())
}
fn db_error(error: impl std::fmt::Display) -> RpcError {
    ("DATABASE_ERROR", format!("PLC 配置数据库操作失败：{error}"))
}
fn not_found() -> RpcError {
    ("PLC_PROFILE_NOT_FOUND", "PLC 配置不存在或已删除".into())
}
fn unexpected_change() -> RpcError {
    (
        "UNEXPECTED_SIDE_EFFECT",
        "PLC 配置数据库发生额外变更，操作已回滚".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let conn = Connection::open(directory.path().join("plc-settings.db")).unwrap();
        let offsets = plc_profile::offset_names()
            .map(|name| format!("{name} TEXT"))
            .collect::<Vec<_>>()
            .join(",");
        conn.execute_batch(&format!(r#"
            PRAGMA foreign_keys=ON;
            CREATE TABLE plc_table (
                id INTEGER PRIMARY KEY, plc_name TEXT, plc_ip TEXT, plc_rack INTEGER,
                plc_slot INTEGER, plc_db_number INTEGER, plc_poll_interval_ms INTEGER,
                plc_reconnect_interval_ms INTEGER, plc_open_state INTEGER DEFAULT 1,
                retained TEXT DEFAULT 'station-default'
            );
            CREATE TABLE plc_field_offset_table (
                plc_id INTEGER PRIMARY KEY, {offsets}, retained TEXT DEFAULT 'offset-default'
            );
            CREATE TABLE test_config_table (
                config_id INTEGER PRIMARY KEY,
                plc_id INTEGER REFERENCES plc_table(id) ON DELETE SET NULL
            );
            CREATE TABLE plc_process_param_offset_table (process_ip TEXT, process_db_number TEXT);
            INSERT INTO plc_process_param_offset_table VALUES('127.0.0.1', 'unrelated');
            CREATE TABLE audio_data_table (analyse_config TEXT);
            INSERT INTO audio_data_table VALUES('{{"plc_id":9007199254740993,"plc_alias":"archived"}}');
        "#)).unwrap();
        (directory, conn)
    }

    fn draft() -> Profile {
        serde_json::from_value(json!({
            "name":"  工位  ", "ip":"127.0.0.1:1102", "rack":0, "slot":1, "db_number":1,
            "poll_interval_ms":200, "reconnect_interval_ms":3000, "offsets":{},
        }))
        .unwrap()
    }

    fn token(status: &Value) -> &str {
        status["revision"].as_str().unwrap()
    }

    fn view(status: &Value) -> Profile {
        serde_json::from_value(status["profile"].clone()).unwrap()
    }

    #[test]
    fn saving_profile_clears_legacy_score_but_preserves_ai_mapping() {
        let (_directory, mut conn) = fixture();
        let created = save(&mut conn, None, draft().normalized().unwrap()).unwrap().value;
        let plc_id = id(&created["plc_id"]).unwrap();
        for supplied in [false, true] {
            conn.execute("UPDATE plc_field_offset_table SET res_finish_signal_offset='0.2', res_score_offset='132.0', res_ai_score_offset='136.0' WHERE plc_id=?1", [plc_id]).unwrap();
            let before = status(&conn, plc_id).unwrap();
            assert!(!before["profile"]["offsets"].as_object().unwrap().contains_key("res_score_offset"));
            let mut input = view(&before);
            if supplied {
                input.offsets.insert("res_score_offset".into(), Some("132.0".into()));
            }
            save(&mut conn, Some((plc_id, token(&before))), input.normalized().unwrap()).unwrap();
            assert_eq!(conn.query_row("SELECT res_score_offset,res_ai_score_offset FROM plc_field_offset_table WHERE plc_id=?1", [plc_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))).unwrap(),
                (None, "136.0".into()));
        }
    }

    #[test]
    fn plc_save_rejects_torque_overlap_without_changing_the_profile() {
        let (_directory, mut conn) = fixture();
        conn.execute_batch("CREATE TABLE managed_audio_input_table(hardware_id INTEGER);
            CREATE TABLE plc_torque_config_table(plc_id INTEGER, torque_offset TEXT, enabled INTEGER);").unwrap();
        let created = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        conn.execute(
            "INSERT INTO plc_torque_config_table VALUES(?1,'120',1)",
            [plc_id],
        )
        .unwrap();
        let before = status(&conn, plc_id).unwrap();
        for (field, address) in [("sn_code_offset", "106.0"), ("res_ai_score_offset", "118.0")] {
            let mut input = view(&before);
            input
                .offsets
                .insert("res_finish_signal_offset".into(), Some("0.2".into()));
            input.offsets.insert(field.into(), Some(address.into()));
            let error = save(&mut conn, Some((plc_id, token(&before))), input).unwrap_err();
            assert_eq!(error.0, "INVALID_ARGUMENT");
            assert!(
                error.1.contains(field) && error.1.contains("重叠"),
                "{error:?}"
            );
            assert_eq!(status(&conn, plc_id).unwrap(), before);
        }
        let mut input = view(&before);
        input
            .offsets
            .insert("res_finish_signal_offset".into(), Some("0.2".into()));
        input
            .offsets
            .insert("res_sn_code_offset".into(), Some("150".into()));
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&before))), input)
                .unwrap_err()
                .1,
            "已配置 PLC 返回 SN，必须同时配置输入 SN 地址"
        );
    }

    fn assert_torque_editor_order(develop: bool, torque_first: bool) {
        let (directory, conn) = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN config_name TEXT;
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;
             ALTER TABLE plc_field_offset_table ADD COLUMN res_testing_signal_offset TEXT;",
        )
        .unwrap();
        if develop {
            conn.execute_batch(
                "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY)",
            )
            .unwrap();
        } else {
            conn.execute_batch("CREATE TABLE ai_toolchain_table(id INTEGER);
                CREATE TABLE ai_execution_table(id INTEGER);
                CREATE TABLE device_table(id INTEGER);
                CREATE TABLE system_info_table(id INTEGER);
                CREATE TABLE training_model_table(id INTEGER);
                CREATE TABLE input_hardware_table(hardware_id INTEGER,alias TEXT,device_name TEXT,hostapi TEXT,
                    samplerate REAL,channel_count INTEGER,mic_cal TEXT,created_time TEXT,updated_time TEXT);
                CREATE TABLE historical_metric_cache_table(cache_id INTEGER NOT NULL PRIMARY KEY,
                    audio_data_id TEXT NOT NULL,file_path TEXT NOT NULL,file_size INTEGER NOT NULL,
                    file_mtime_ns INTEGER NOT NULL,record_date TEXT NOT NULL,product_model TEXT NOT NULL,
                    barcode TEXT,label TEXT,label_source TEXT,analyse_config TEXT,config_hash TEXT NOT NULL,
                    calibration_hash TEXT NOT NULL,algorithm_version TEXT NOT NULL,channel_index INTEGER NOT NULL,
                    channel_label TEXT NOT NULL,metric_key TEXT NOT NULL,metric_label TEXT NOT NULL,
                    metric_value REAL,metric_unit TEXT NOT NULL,status TEXT NOT NULL,error_message TEXT,computed_at TEXT NOT NULL);
                CREATE UNIQUE INDEX cache_key ON historical_metric_cache_table(audio_data_id,config_hash,algorithm_version,channel_index,metric_key);
                CREATE INDEX cache_audio ON historical_metric_cache_table(audio_data_id);
                CREATE INDEX cache_model ON historical_metric_cache_table(product_model,record_date);
                CREATE INDEX cache_metric ON historical_metric_cache_table(metric_key,status);").unwrap();
            for (table, fields) in [
                ("channel_config_table", "fft_weighting fft_x_axis_scale stft_color_scale_enabled stft_color_scale_min_db
                    stft_color_scale_max_db stft_score_enabled stft_score_summary_mode stft_score_percentile
                    stft_score_loudness_reference_sone stft_score_modulation_reference stft_score_harmonic_ratio_reference
                    stft_score_frequency_instability_reference stft_score_harmonic_start_order stft_score_harmonic_end_order"),
                ("test_config_table", "vibration_view_channel_index input_hardware_device_id result_dashboard_layout
                    current_meter_enabled current_meter_source current_meter_host current_meter_port current_meter_unit_id
                    current_meter_register_type current_meter_register_address current_meter_register_count current_meter_data_type
                    current_meter_byte_order current_meter_word_order current_meter_scale current_meter_offset
                    current_meter_poll_interval_ms current_meter_timeout_ms"),
            ] {
                for field in fields.split_whitespace() {
                    conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {field} TEXT")).unwrap();
                }
            }
        }
        let dir = directory.path();
        let path = dir.join("plc-settings.db");
        let save_profile = |current: Option<(i64, &str)>, profile: Profile| {
            let (plc_id, revision) = current.unzip();
            let params = json!({"plc_id":plc_id.map(|id| id.to_string()), "revision":revision, "profile":profile});
            if develop {
                call_develop("plc.save_profile", &path, &params, Some(dir))
            } else {
                call("plc.save_profile", &path, &params).map(|reply| reply.value)
            }
        };
        let mut cases = vec![
            ("rotation_speed_offset", "119.0"),
            ("rotation_speed_offset", "118.0"),
            ("rotation_speed_offset", "117.0"),
            ("res_testing_signal_offset", "123.7"),
            ("sn_code_offset", "106.0"),
            ("product_model_offset", "84.0"),
        ];
        if develop {
            cases.push(("res_error_code_offset", "110.0"));
        }
        for (field, address) in cases {
            let mut profile = draft();
            let created = save_profile(None, profile.clone()).unwrap();
            let plc_id = &created["plc_id"];
            let config_id = id(plc_id).unwrap();
            conn.execute(
                "INSERT INTO test_config_table(config_id,plc_id) VALUES(?1,?1)",
                [config_id],
            )
            .unwrap();
            let protocol_path = dir.join(crate::develop_plc_layout::FILE_NAME);
            if develop && field == "res_error_code_offset" {
                std::fs::write(&protocol_path, json!({"schema":"develop-plc-protocols/v1","stations":[{
                    "config_id":plc_id,"config_generation":null,"plc_id":plc_id,"revision":"1",
                    "layout_sha256":"0".repeat(64),"protocol_reference":"test",
                    "handshake":"held_request_until_reset_and_finish","timing_authority":"host_observed_cursor",
                    "error_encoding":{"kind":"s7_string","capacity":16},
                    "capacities":{"input_sn":null,"input_model":null,"output_sn":null,"output_model":null}
                }]}).to_string()).unwrap();
            }
            profile
                .offsets
                .insert("res_finish_signal_offset".into(), Some("0.2".into()));
            profile.offsets.insert(field.into(), Some(address.into()));
            let current = Some((config_id, token(&created)));
            let torque_params = json!({"plc_id":plc_id,"enabled":true,"torque_offset":"120"});
            let save_torque =
                || crate::develop_torque::config_save(&path, config_id, &torque_params, Some(dir));
            let error = if torque_first {
                save_torque().unwrap();
                let error = save_profile(current, profile).unwrap_err();
                assert_eq!(
                    status(&conn, config_id).unwrap()["revision"],
                    created["revision"]
                );
                error
            } else {
                save_profile(current, profile).unwrap();
                let error = save_torque().unwrap_err();
                assert_eq!(
                    crate::develop_torque::config_get(&path, &json!({"plc_id":plc_id})).unwrap()
                        ["enabled"],
                    false
                );
                error
            };
            assert_eq!(error.0, "INVALID_ARGUMENT");
            assert!(
                error.1.contains(field) && error.1.contains("重叠"),
                "{error:?}"
            );
        }
        if !develop {
            // A develop registry is not authoritative for a legacy database.
            std::fs::write(dir.join(crate::develop_plc_layout::FILE_NAME), b"{").unwrap();
            crate::develop_torque::config_save(
                &path,
                1,
                &json!({"plc_id":"1","enabled":true,"torque_offset":"200"}),
                Some(dir),
            )
            .unwrap();
        }
    }

    #[test]
    fn plc_torque_editor_ranges_match_in_both_legacy_save_orders() {
        assert_torque_editor_order(false, true);
        assert_torque_editor_order(false, false);
    }

    #[test]
    fn plc_torque_editor_ranges_match_in_both_develop_save_orders() {
        assert_torque_editor_order(true, true);
        assert_torque_editor_order(true, false);
    }

    #[test]
    fn develop_extra_offsets_participate_in_cas_and_survive_legacy_editor_payload() {
        let (_directory, mut conn) = fixture();
        conn.execute_batch(
            "CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
            ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN res_testing_signal_offset TEXT;",
        )
        .unwrap();
        let mut input = draft();
        input
            .offsets
            .insert("start_signal_offset".into(), Some("0.0".into()));
        input
            .offsets
            .insert("res_finish_signal_offset".into(), Some("0.2".into()));
        input
            .offsets
            .insert("res_testing_signal_offset".into(), Some("0.1".into()));
        input
            .offsets
            .insert("rotation_speed_offset".into(), Some("20.0".into()));
        let created = save(&mut conn, None, input.normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        let before = status(&conn, plc_id).unwrap();
        assert_eq!(
            before["profile"]["offsets"]["rotation_speed_offset"],
            "20.0"
        );
        assert_eq!(
            before["profile"]["offsets"]["res_testing_signal_offset"],
            "0.1"
        );
        conn.execute(
            "UPDATE plc_field_offset_table SET rotation_speed_offset='22.0' WHERE plc_id=?1",
            [plc_id],
        )
        .unwrap();
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&before))), view(&before))
                .unwrap_err()
                .0,
            "STALE_PLC_PROFILE"
        );
        let current = status(&conn, plc_id).unwrap();
        let mut old_ui = view(&current);
        old_ui.name = "更新名称".into();
        old_ui.offsets.remove("rotation_speed_offset");
        old_ui.offsets.remove("res_testing_signal_offset");
        save(&mut conn, Some((plc_id, token(&current))), old_ui).unwrap();
        let saved = status(&conn, plc_id).unwrap();
        assert_eq!(saved["profile"]["offsets"]["rotation_speed_offset"], "22.0");
        assert_eq!(
            saved["profile"]["offsets"]["res_testing_signal_offset"],
            "0.1"
        );
        for (address, field) in [
            ("0.0", "start_signal_offset"),
            ("24.0", "rotation_speed_offset"),
            ("25.0", "rotation_speed_offset"),
        ] {
            let mut overlap = view(&saved);
            overlap
                .offsets
                .insert("res_testing_signal_offset".into(), Some(address.into()));
            let error = save(&mut conn, Some((plc_id, token(&saved))), overlap).unwrap_err();
            assert_eq!(error.0, "INVALID_ARGUMENT");
            assert!(
                error.1.contains(field) && error.1.contains("重叠"),
                "{error:?}"
            );
            assert_eq!(status(&conn, plc_id).unwrap(), saved);
        }
    }

    #[test]
    fn develop_save_reserves_all_four_speed_bytes_against_read_only_fields() {
        let (directory, conn) = fixture();
        conn.execute_batch(
            "ALTER TABLE test_config_table ADD COLUMN config_name TEXT;
             CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
             CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
             CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
             CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
             ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;",
        )
        .unwrap();
        let path = directory.path().join("plc-settings.db");
        let mut profile = draft();
        for (field, address) in [("rotation_speed_offset", "2.0"), ("sn_code_offset", "6.0")] {
            profile.offsets.insert(field.into(), Some(address.into()));
        }
        let saved = call_develop(
            "plc.save_profile",
            &path,
            &json!({"plc_id":null,"revision":null,"profile":profile}),
            None,
        )
        .unwrap();
        let plc_id = id(&saved["plc_id"]).unwrap();
        let before = status(&conn, plc_id).unwrap();
        assert_eq!(before["profile"]["offsets"]["sn_code_offset"], "6.0");
        for (field, address) in [
            ("sn_code_offset", "4.0"),
            ("sn_code_offset", "5.0"),
            ("current_value_offset", "5.0"),
            ("product_model_offset", "4.0"),
        ] {
            let mut overlap = view(&before);
            overlap.offsets.insert(field.into(), Some(address.into()));
            let error = call_develop(
                "plc.save_profile",
                &path,
                &json!({"plc_id":saved["plc_id"],"revision":saved["revision"],"profile":overlap}),
                None,
            )
            .unwrap_err();
            assert_eq!(error.0, "INVALID_ARGUMENT");
            assert!(
                error.1.contains("rotation_speed_offset")
                    && error.1.contains(field)
                    && error.1.contains("重叠"),
                "{address}: {error:?}"
            );
            assert_eq!(status(&conn, plc_id).unwrap(), before);
        }
    }

    #[test]
    fn develop_entrypoint_uses_configuration_schema_without_starting_a_link() {
        let (directory, conn) = fixture();
        conn.execute_batch("ALTER TABLE test_config_table ADD COLUMN config_name TEXT;
            CREATE TABLE channel_config_table(channel_config_id INTEGER PRIMARY KEY,config_id INTEGER,channel_index INTEGER);
            CREATE TABLE test_config_ai_binding_table(config_id INTEGER);
            CREATE TABLE users_table(user_name TEXT,access_level TEXT,password TEXT);
            CREATE TABLE managed_audio_input_table(hardware_id INTEGER PRIMARY KEY);
            ALTER TABLE plc_field_offset_table ADD COLUMN rotation_speed_offset TEXT;
            ALTER TABLE plc_field_offset_table ADD COLUMN res_testing_signal_offset TEXT;").unwrap();
        drop(conn);
        let path = directory.path().join("plc-settings.db");
        let created = call_develop(
            "plc.save_profile",
            &path,
            &json!({
                "plc_id":null,"revision":null,"profile":{
                    "name":"测试工位", "ip":"127.0.0.1:1102", "rack":0,"slot":1,"db_number":1,
                    "poll_interval_ms":200,"reconnect_interval_ms":3000,"connect_on_startup":false,
                    "offsets":{"start_signal_offset":"0.0","res_finish_signal_offset":"0.2",
                        "res_testing_signal_offset":"0.1","rotation_speed_offset":"20.0"}}
            }),
            None,
        )
        .unwrap();
        let status = call_develop(
            "plc.profile_status",
            &path,
            &json!({"plc_id":created["plc_id"]}),
            None,
        )
        .unwrap();
        assert_eq!(
            status["profile"]["offsets"]["res_testing_signal_offset"],
            "0.1"
        );
        let listed = call_develop("plc.profiles", &path, &json!({}), None).unwrap();
        assert_eq!(listed["profiles"].as_array().unwrap().len(), 1);
        assert!(call_develop("plc.set_connected", &path, &json!({}), None).is_err());
    }

    #[test]
    fn legacy_nulls_and_exact_ids_round_trip_without_creating_missing_offset_rows() {
        let (_directory, mut conn) = fixture();
        let plc_id = 9_007_199_254_740_993;
        conn.execute(
            "INSERT INTO plc_table(id, plc_name, plc_ip, plc_open_state) VALUES(?1, '站', '127.0.0.1', NULL)",
            [plc_id],
        ).unwrap();

        let profiles = list_profiles(&conn).unwrap();
        assert_eq!(profiles[0].plc_id, "9007199254740993");
        assert_eq!(id(&json!("9007199254740993")).unwrap(), plc_id);
        assert_eq!(id(&json!(plc_id)).unwrap_err().0, "INVALID_ARGUMENT");
        let before = status(&conn, plc_id).unwrap();
        assert_eq!(before["profile"]["connect_on_startup"], false);
        let unchanged = save(&mut conn, Some((plc_id, token(&before))), view(&before)).unwrap();
        assert_eq!(
            unchanged.value,
            json!({"plc_id":plc_id.to_string(), "revision":token(&before), "changed":false})
        );
        assert!(
            matches!(unchanged.link_change, Some(LinkChange::Saved(link)) if link.plc_id == plc_id)
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM plc_field_offset_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let mut settings = view(&before);
        assert_eq!(
            (
                settings.rack,
                settings.slot,
                settings.db_number,
                settings.poll_interval_ms,
                settings.reconnect_interval_ms
            ),
            (0, 1, 1, 200, 3000)
        );
        settings.name = "新工位".into();
        settings
            .offsets
            .insert("start_signal_offset".into(), Some("12.5".into()));
        let changed = save(&mut conn, Some((plc_id, token(&before))), settings)
            .unwrap()
            .value;
        assert_eq!(changed["changed"], true);
        assert_ne!(token(&changed), token(&before));
        let unchanged_columns: (Option<i64>, Option<i64>, Option<i64>, String) = conn.query_row(
            "SELECT plc_rack, plc_poll_interval_ms, plc_open_state, retained FROM plc_table WHERE id=?1",
            [plc_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(
            unchanged_columns,
            (None, None, None, "station-default".into())
        );
    }

    #[test]
    fn explicit_draft_creation_preserves_defaults_and_runtime_uses_the_saved_endpoint() {
        let (_directory, mut conn) = fixture();
        assert!(list_profiles(&conn).unwrap().is_empty());
        let created = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        assert_eq!(created["changed"], true);
        assert_eq!(
            conn.query_row(
                "SELECT plc_open_state FROM plc_table WHERE id=?1",
                [plc_id],
                |row| row.get::<_, Option<i64>>(0)
            )
            .unwrap(),
            Some(0)
        );
        assert_eq!(
            conn.query_row(
                "SELECT retained FROM plc_field_offset_table WHERE plc_id=?1",
                [plc_id],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "offset-default"
        );
        conn.execute("INSERT INTO test_config_table VALUES(19, ?1)", [plc_id])
            .unwrap();
        assert!(plc_profile::Profile::load(&conn, 19)
            .err()
            .unwrap()
            .contains("开始位"));

        let before = status(&conn, plc_id).unwrap();
        assert_eq!(before["profile"]["connect_on_startup"], false);
        let mut input = view(&before);
        input
            .offsets
            .insert("start_signal_offset".into(), Some("0.0".into()));
        input
            .offsets
            .insert("res_finish_signal_offset".into(), Some("0.1".into()));
        let saved = save(&mut conn, Some((plc_id, token(&before))), input)
            .unwrap()
            .value;
        assert_ne!(token(&saved), token(&before));
        let bound = plc_profile::Profile::load(&conn, 19).unwrap();
        assert_eq!(bound.endpoint.to_string(), "127.0.0.1:1102");
        assert_eq!(bound.station, "工位");
    }

    #[test]
    fn startup_changes_are_versioned_and_ordinary_saves_preserve_an_enabled_profile() {
        let (_directory, mut conn) = fixture();
        let created = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        let mut settings = view(&status(&conn, plc_id).unwrap());
        settings.connect_on_startup = Some(true);
        let enabled = save(&mut conn, Some((plc_id, token(&created))), settings.clone())
            .unwrap()
            .value;
        assert_eq!(enabled["changed"], true);
        assert_ne!(token(&enabled), token(&created));
        assert_eq!(
            status(&conn, plc_id).unwrap()["profile"]["connect_on_startup"],
            true
        );

        settings.connect_on_startup = Some(false);
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&created))), settings.clone())
                .unwrap_err()
                .0,
            "STALE_PLC_PROFILE"
        );
        settings.connect_on_startup = None;
        settings.name = "保留开机连接".into();
        let renamed = save(&mut conn, Some((plc_id, token(&enabled))), settings.clone())
            .unwrap()
            .value;
        assert_eq!(
            status(&conn, plc_id).unwrap()["profile"]["connect_on_startup"],
            true
        );
        settings.connect_on_startup = Some(false);
        let disabled = save(&mut conn, Some((plc_id, token(&renamed))), settings)
            .unwrap()
            .value;
        assert_eq!(disabled["changed"], true);
        assert_eq!(
            status(&conn, plc_id).unwrap()["profile"]["connect_on_startup"],
            false
        );
        let stored: i64 = conn
            .query_row(
                "SELECT plc_open_state FROM plc_table WHERE id=?1",
                [plc_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, 0);
    }

    #[test]
    fn malformed_legacy_startup_values_stay_disabled_and_keep_their_raw_values() {
        let (_directory, mut conn) = fixture();
        conn.execute_batch(
            "INSERT INTO plc_table(id,plc_name,plc_ip,plc_open_state) VALUES
            (7,'旧工位','127.0.0.1',X'80FF'),(8,'非一状态','127.0.0.1',2),
            (9,'旧小数','127.0.0.1',1.5),(10,'旧文字','127.0.0.1','enabled');",
        )
        .unwrap();
        let baseline = status(&conn, 7).unwrap();
        for plc_id in 7..=10 {
            assert_eq!(
                status(&conn, plc_id).unwrap()["profile"]["connect_on_startup"],
                false
            );
        }
        assert!(read_link_catalog(&conn)
            .unwrap()
            .iter()
            .all(|link| !link.connect_on_startup));
        let mut settings = view(&baseline);
        settings.name = "只修改名称".into();
        save(&mut conn, Some((7, token(&baseline))), settings).unwrap();
        let stored: (String, String) = conn
            .query_row(
                "SELECT typeof(plc_open_state), hex(plc_open_state) FROM plc_table WHERE id=7",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, ("blob".into(), "80FF".into()));
        let before = status(&conn, 7).unwrap();
        conn.execute(
            "UPDATE plc_table SET plc_open_state = X'80FE' WHERE id=7",
            [],
        )
        .unwrap();
        assert_ne!(token(&before), token(&status(&conn, 7).unwrap()));
    }

    #[test]
    fn absent_startup_column_is_readable_and_cannot_enable_auto_connection() {
        let (_directory, mut conn) = fixture();
        let empty = profile_list(&conn).unwrap();
        assert_eq!(empty.value, json!({"profiles":[],"startup_supported":true}));
        assert!(empty.link_change.is_none());
        conn.execute_batch("ALTER TABLE plc_table DROP COLUMN plc_open_state")
            .unwrap();
        let empty = profile_list(&conn).unwrap();
        assert_eq!(
            empty.value,
            json!({"profiles":[],"startup_supported":false})
        );
        assert!(empty.link_change.is_none());
        let created = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        let profiles = profile_list(&conn).unwrap();
        assert_eq!(
            profiles.value,
            json!({"profiles":[{"plc_id":plc_id.to_string(),"name":"工位","ip":"127.0.0.1:1102"}],"startup_supported":false})
        );
        let before = status(&conn, plc_id).unwrap();
        assert!(before["profile"]
            .as_object()
            .unwrap()
            .contains_key("connect_on_startup"));
        assert!(before["profile"]["connect_on_startup"].is_null());
        assert!(!read_link_catalog(&conn).unwrap()[0].connect_on_startup);

        let mut settings = view(&before);
        settings.connect_on_startup = Some(true);
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&before))), settings.clone())
                .unwrap_err()
                .0,
            "INVALID_SCHEMA"
        );
        settings.connect_on_startup = Some(false);
        let unchanged = save(&mut conn, Some((plc_id, token(&before))), settings)
            .unwrap()
            .value;
        assert_eq!(unchanged["changed"], false);
        assert_eq!(token(&unchanged), token(&before));
    }

    #[test]
    fn passive_catalog_isolates_bad_addresses_without_reading_offset_mappings() {
        let (_directory, conn) = fixture();
        conn.execute_batch(
            "DROP TABLE plc_field_offset_table;
            INSERT INTO plc_table (id,plc_ip,plc_open_state,plc_rack,plc_slot,plc_reconnect_interval_ms) VALUES
                (9007199254740995,'unknown',1,0,1,200),
                (9007199254740994,' 192.0.2.1 ',NULL,NULL,NULL,NULL),
                (9007199254740993,'192.0.2.2:1102',1,2,3,400),
                (9007199254740996,X'80FF',0,0,1,200);"
        ).unwrap();
        let catalog = read_link_catalog(&conn).unwrap();
        let stations: Vec<_> = catalog
            .iter()
            .map(|station| {
                (
                    station.plc_id,
                    station.connect_on_startup,
                    station.settings.is_ok(),
                )
            })
            .collect();
        assert_eq!(
            stations,
            [
                (9_007_199_254_740_993, true, true),
                (9_007_199_254_740_994, false, true),
                (9_007_199_254_740_995, true, false),
                (9_007_199_254_740_996, false, false),
            ]
        );
        let first = catalog[0].settings.as_ref().unwrap();
        assert_eq!(first.endpoint.to_string(), "192.0.2.2:1102");
        assert_eq!(
            (first.rack, first.slot, first.reconnect.as_millis()),
            (2, 3, 400)
        );
        let defaults = catalog[1].settings.as_ref().unwrap();
        assert_eq!(defaults.endpoint.to_string(), "192.0.2.1:102");
        assert_eq!(
            (defaults.rack, defaults.slot, defaults.reconnect.as_millis()),
            (0, 1, 3000)
        );
        assert!(conn.is_autocommit());
    }

    #[test]
    fn exact_link_lookup_requires_a_current_profile_revision_even_for_a_bad_address() {
        let (directory, conn) = fixture();
        let plc_id = 9_007_199_254_740_993;
        conn.execute(
            "INSERT INTO plc_table (id,plc_name,plc_ip,plc_open_state) VALUES (?1,'站','bad-address',0)",
            [plc_id],
        ).unwrap();
        let before = status(&conn, plc_id).unwrap();
        let link = read_link_profile(&conn, plc_id, token(&before)).unwrap();
        assert_eq!(link.plc_id, plc_id);
        assert!(link.settings.is_err());
        assert_eq!(
            read_link_profile(&conn, plc_id, "bad-token").unwrap_err().0,
            "INVALID_ARGUMENT"
        );

        let other = Connection::open(directory.path().join("plc-settings.db")).unwrap();
        other
            .execute(
                "UPDATE plc_table SET plc_ip='192.0.2.8' WHERE id=?1",
                [plc_id],
            )
            .unwrap();
        assert_eq!(
            read_link_profile(&conn, plc_id, token(&before))
                .unwrap_err()
                .0,
            "STALE_PLC_PROFILE"
        );
        let current = status(&conn, plc_id).unwrap();
        let settings = read_link_profile(&conn, plc_id, token(&current))
            .unwrap()
            .settings
            .unwrap();
        assert_eq!(settings.endpoint.to_string(), "192.0.2.8:102");
        assert!(conn.is_autocommit());
    }

    #[test]
    fn saved_link_is_available_even_when_sqlite_blocks_a_followup_read() {
        let (directory, mut conn) = fixture();
        conn.execute_batch("PRAGMA journal_mode=DELETE").unwrap();
        let initial = save(&mut conn, None, draft().normalized().unwrap()).unwrap();
        let plc_id = id(&initial.value["plc_id"]).unwrap();
        let mut settings = view(&status(&conn, plc_id).unwrap());
        settings.name = "只更改名称".into();
        settings.connect_on_startup = Some(true);
        let saved = save(&mut conn, Some((plc_id, token(&initial.value))), settings).unwrap();
        assert!(conn.is_autocommit());

        let mut locker = Connection::open(directory.path().join("plc-settings.db")).unwrap();
        let lock = locker
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        assert_eq!(
            read_link_profile(&conn, plc_id, token(&saved.value))
                .unwrap_err()
                .0,
            "DATABASE_ERROR"
        );

        let Some(LinkChange::Saved(link)) = saved.link_change else {
            panic!("verified configuration should carry connection settings");
        };
        assert_eq!(link.plc_id, plc_id);
        assert!(link.connect_on_startup);
        let Some(LinkChange::Saved(initial_link)) = initial.link_change else {
            panic!("new configuration should carry connection settings");
        };
        assert_eq!(link.settings, initial_link.settings);
        lock.rollback().unwrap();
        let status = status(&conn, plc_id).unwrap();
        assert_eq!(status["profile"]["name"], "只更改名称");
        assert_eq!(token(&status), token(&saved.value));
    }

    #[test]
    fn deleted_profile_cannot_unlink_consumers_and_archived_data_is_unchanged() {
        let (_directory, mut conn) = fixture();
        let plc_id = 9_007_199_254_740_993;
        conn.execute(
            "INSERT INTO plc_table (id,plc_name,plc_ip) VALUES (?1,'工位','127.0.0.1')",
            [plc_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO plc_field_offset_table (plc_id,start_signal_offset) VALUES (?1,'0.0')",
            [plc_id],
        )
        .unwrap();
        let created = status(&conn, plc_id).unwrap();
        conn.execute("INSERT INTO test_config_table VALUES(19, ?1)", [plc_id])
            .unwrap();
        assert_eq!(status(&conn, plc_id).unwrap()["binding_count"], 1);
        assert_eq!(
            delete(&mut conn, plc_id, token(&created)).unwrap_err().0,
            "PLC_PROFILE_IN_USE"
        );
        assert_eq!(
            conn.query_row(
                "SELECT plc_id FROM test_config_table WHERE config_id=19",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            plc_id
        );
        conn.execute("DELETE FROM test_config_table WHERE config_id=19", [])
            .unwrap();
        conn.execute_batch("ALTER TABLE plc_process_param_offset_table ADD COLUMN plc_id INTEGER")
            .unwrap();
        conn.execute(
            "INSERT INTO plc_process_param_offset_table VALUES('127.0.0.2', 'binding', ?1)",
            [plc_id],
        )
        .unwrap();
        assert_eq!(
            delete(&mut conn, plc_id, token(&created)).unwrap_err().0,
            "PLC_PROFILE_IN_USE"
        );
        conn.execute(
            "DELETE FROM plc_process_param_offset_table WHERE plc_id=?1",
            [plc_id],
        )
        .unwrap();

        let deleted = delete(&mut conn, plc_id, token(&created)).unwrap();
        assert_eq!(deleted.value, json!({"deleted":true}));
        assert!(matches!(deleted.link_change, Some(LinkChange::Removed(id)) if id == plc_id));
        assert!(list_profiles(&conn).unwrap().is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM plc_field_offset_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row(
                "SELECT process_db_number FROM plc_process_param_offset_table",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "unrelated"
        );
        assert_eq!(
            conn.query_row("SELECT analyse_config FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            r#"{"plc_id":9007199254740993,"plc_alias":"archived"}"#
        );
    }

    #[test]
    fn stale_profile_tokens_fail_after_another_connection_changes_the_mapping() {
        let (directory, mut conn) = fixture();
        let created = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&created["plc_id"]).unwrap();
        let before = status(&conn, plc_id).unwrap();
        let other = Connection::open(directory.path().join("plc-settings.db")).unwrap();
        other
            .execute(
                "UPDATE plc_field_offset_table SET start_signal_offset='09.7' WHERE plc_id=?1",
                [plc_id],
            )
            .unwrap();
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&before))), view(&before))
                .unwrap_err()
                .0,
            "STALE_PLC_PROFILE"
        );
        assert_eq!(
            delete(&mut conn, plc_id, token(&before)).unwrap_err().0,
            "STALE_PLC_PROFILE"
        );
        let latest = status(&conn, plc_id).unwrap();
        assert_eq!(latest["profile"]["offsets"]["start_signal_offset"], "09.7");
        let mut input = view(&latest);
        input.name = "仅更改名称".into();
        input.offsets.clear();
        save(&mut conn, Some((plc_id, token(&latest))), input).unwrap();
        assert_eq!(
            status(&conn, plc_id).unwrap()["profile"]["offsets"]["start_signal_offset"],
            "09.7"
        );
    }

    #[test]
    fn validation_and_trigger_failures_leave_neither_new_profile_nor_offset_row() {
        let (_directory, mut conn) = fixture();
        let mut invalid = draft().normalized().unwrap();
        invalid
            .offsets
            .insert("start_signal_offset".into(), Some("12.1".into()));
        invalid
            .offsets
            .insert("res_finish_signal_offset".into(), Some("12.1".into()));
        assert_eq!(
            save(&mut conn, None, invalid).unwrap_err().0,
            "INVALID_ARGUMENT"
        );
        conn.execute_batch(
            "ALTER TABLE plc_field_offset_table DROP COLUMN current_value_offset;
            CREATE TRIGGER unexpected_offset_write AFTER INSERT ON plc_field_offset_table
            BEGIN UPDATE audio_data_table SET analyse_config='unexpected'; END;",
        )
        .unwrap();
        let error = save(&mut conn, None, draft().normalized().unwrap()).unwrap_err();
        assert_eq!(error.0, "UNEXPECTED_SIDE_EFFECT");
        assert!(list_profiles(&conn).unwrap().is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM plc_field_offset_table", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(
            conn.query_row("SELECT analyse_config FROM audio_data_table", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            r#"{"plc_id":9007199254740993,"plc_alias":"archived"}"#
        );
        conn.execute_batch("DROP TRIGGER unexpected_offset_write")
            .unwrap();
        let saved = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let plc_id = id(&saved["plc_id"]).unwrap();
        let status = status(&conn, plc_id).unwrap();
        assert!(status["profile"]["offsets"]["current_value_offset"].is_null());
        let mut input = view(&status);
        input
            .offsets
            .insert("current_value_offset".into(), Some("14.0".into()));
        assert_eq!(
            save(&mut conn, Some((plc_id, token(&status))), input)
                .unwrap_err()
                .0,
            "INVALID_SCHEMA"
        );
    }

    #[test]
    fn catalog_excludes_ambiguous_ids_and_bounds_the_rpc_payload() {
        let (_directory, conn) = fixture();
        conn.execute_batch(
            "DROP TABLE plc_table;
             CREATE TABLE plc_table (id INTEGER, plc_name TEXT, plc_ip TEXT);
             INSERT INTO plc_table VALUES (0, 'invalid', '127.0.0.1');
             INSERT INTO plc_table VALUES (7, 'ambiguous one', '127.0.0.1');
             INSERT INTO plc_table VALUES (7, 'ambiguous two', '127.0.0.2');
             INSERT INTO plc_table VALUES (9, NULL, NULL);",
        )
        .unwrap();
        let profiles = list_profiles(&conn).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].plc_id, "9");
        assert!(profiles[0].name.is_empty() && profiles[0].ip.is_empty());
        conn.execute(
            "UPDATE plc_table SET plc_name=?1 WHERE id=9",
            ["x".repeat(MAX_CATALOG_JSON_BYTES / 6)],
        )
        .unwrap();
        assert_eq!(
            list_profiles(&conn).err().unwrap().0,
            "PLC_CATALOG_TOO_LARGE"
        );
    }

    #[test]
    fn binding_catalog_reuses_profile_revisions_when_a_layout_changes() {
        let (_directory, mut conn) = fixture();
        let first = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let second = save(&mut conn, None, draft().normalized().unwrap())
            .unwrap()
            .value;
        let second_id = id(&second["plc_id"]).unwrap();
        let (before, revisions) = {
            let tx = conn.unchecked_transaction().unwrap();
            binding_catalog(&tx).unwrap()
        };
        assert_eq!(revisions, [token(&first), token(&second)]);
        conn.execute(
            "UPDATE plc_table SET plc_db_number=7 WHERE id=?1",
            [second_id],
        )
        .unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        let (after, updated) = binding_catalog(&tx).unwrap();
        assert_eq!(
            serde_json::to_value(after).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert_eq!(updated[0], revisions[0]);
        assert_ne!(updated[1], revisions[1]);
    }
}
