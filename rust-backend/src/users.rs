//! User administration for the existing `users_table` schema.
//! Passwords retain the legacy SHA-1(MAC + username + password) format.

use crate::auth::{equal_hash, legacy_hash};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::{json, Value};

type Error = (&'static str, String);
type Result<T> = std::result::Result<T, Error>;

fn error(code: &'static str, message: impl Into<String>) -> Error {
    (code, message.into())
}

fn db_error(e: impl std::fmt::Display) -> Error {
    error("DATABASE_ERROR", format!("用户数据库操作失败：{e}"))
}

fn role(value: &str) -> Option<(&'static str, &'static str)> {
    match value {
        "管理员" | "Admin" => Some(("Admin", "管理员")),
        "工程师" | "Engineer" => Some(("Engineer", "工程师")),
        "操作员" | "Operator" => Some(("Operator", "操作员")),
        _ => None,
    }
}

fn text<'a>(params: &'a Value, key: &str, label: &str) -> Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| error("INVALID_ARGUMENT", format!("请输入{label}")))
}

/// Session identity must be provided by the backend, never by the renderer.
/// Each call rechecks it against the database; modifying operations use an
/// immediate transaction so validation and updates cannot race another writer.
pub fn call(
    conn: &mut Connection,
    current_username: &str,
    current_role: &str,
    method: &str,
    params: &Value,
    mac: &str,
) -> Result<Value> {
    match method {
        "users.list" => list(conn, current_username, current_role),
        "users.add" => add(conn, current_username, current_role, params, mac),
        "users.delete" => delete(conn, current_username, current_role, params),
        "auth.change_password" => {
            change_password(conn, current_username, current_role, params, mac)
        }
        _ => Err(error("METHOD_NOT_FOUND", "未知的用户管理操作")),
    }
}

fn authorize(
    tx: &Transaction<'_>,
    username: &str,
    requested_role: &str,
    admin: bool,
) -> Result<()> {
    let expected_role = role(requested_role)
        .ok_or_else(|| error("FORBIDDEN", "当前用户权限无效"))?
        .0;
    let stored: Option<String> = tx
        .query_row(
            "SELECT access_level FROM users_table WHERE user_name = ?1",
            [username],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if stored.as_deref() != Some(expected_role) {
        return Err(error("FORBIDDEN", "当前用户不存在或权限已变更，请重新登录"));
    }
    if admin && expected_role != "Admin" {
        return Err(error("FORBIDDEN", "只有管理员可以管理用户"));
    }
    Ok(())
}

fn list(conn: &mut Connection, username: &str, current_role: &str) -> Result<Value> {
    let tx = conn.transaction().map_err(db_error)?;
    authorize(&tx, username, current_role, true)?;
    let users = {
        // Stop before allocating unbounded data from a malformed legacy DB.
        // JSON escaping can expand bytes up to 6x, so 1 MiB raw stays below
        // the IPC limit even after including the fixed per-user fields.
        const MAX_USERS: usize = 5_000;
        const MAX_TEXT_BYTES: usize = 1024 * 1024;
        let mut stmt = tx.prepare("SELECT user_name, access_level FROM users_table WHERE access_level IN ('Engineer','Operator') ORDER BY user_name").map_err(db_error)?;
        let mut rows = stmt.query([]).map_err(db_error)?;
        let mut users = Vec::new();
        let mut bytes = 0usize;
        while let Some(row) = rows.next().map_err(db_error)? {
            let user = row
                .get_ref(0)
                .map_err(db_error)?
                .as_str()
                .map_err(db_error)?;
            let stored_role = row
                .get_ref(1)
                .map_err(db_error)?
                .as_str()
                .map_err(db_error)?;
            bytes = bytes
                .saturating_add(user.len())
                .saturating_add(stored_role.len());
            if users.len() >= MAX_USERS || bytes > MAX_TEXT_BYTES {
                return Err(error("RESPONSE_TOO_LARGE", "用户列表过大，无法安全加载"));
            }
            users.push(
                json!({"username":user,"role":role(stored_role).expect("SQL restricts roles").1}),
            );
        }
        users
    };
    tx.commit().map_err(db_error)?;
    Ok(json!(users))
}

fn add(
    conn: &mut Connection,
    username: &str,
    current_role: &str,
    params: &Value,
    mac: &str,
) -> Result<Value> {
    let new_username = text(params, "username", "账号")?;
    let password = text(params, "password", "密码")?;
    let (stored_role, display_role) = role(text(params, "role", "权限")?)
        .filter(|(stored, _)| *stored != "Admin")
        .ok_or_else(|| error("INVALID_ARGUMENT", "只能添加工程师或操作员"))?;
    if mac.is_empty() {
        return Err(error("AUTH_DEVICE_ERROR", "无法获取旧版密码所需的网卡地址"));
    }
    let password_hash = legacy_hash(mac, new_username, password);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    authorize(&tx, username, current_role, true)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM users_table WHERE user_name = ?1)",
            [new_username],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if exists {
        return Err(error("USER_EXISTS", "账号已存在"));
    }
    tx.execute("INSERT INTO users_table (user_name,password,access_level,user_created_time,user_updated_time) VALUES (?1,?2,?3,datetime('now','+8 hours'),datetime('now','+8 hours'))", params![new_username,password_hash,stored_role]).map_err(db_error)?;
    tx.commit().map_err(db_error)?;
    Ok(json!({"username":new_username,"role":display_role}))
}

fn delete(
    conn: &mut Connection,
    username: &str,
    current_role: &str,
    params: &Value,
) -> Result<Value> {
    let target = text(params, "username", "账号")?;
    let (stored_role, _) = role(text(params, "role", "权限")?)
        .filter(|(stored, _)| *stored != "Admin")
        .ok_or_else(|| error("INVALID_ARGUMENT", "只能删除工程师或操作员"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    authorize(&tx, username, current_role, true)?;
    let deleted = tx.execute("DELETE FROM users_table WHERE user_name = ?1 AND access_level = ?2 AND access_level IN ('Engineer','Operator')", params![target, stored_role]).map_err(db_error)?;
    if deleted != 1 {
        return Err(error(
            "USER_NOT_FOUND",
            "用户不存在或权限已变更，请刷新列表",
        ));
    }
    tx.commit().map_err(db_error)?;
    Ok(json!({"deleted":true}))
}

fn change_password(
    conn: &mut Connection,
    username: &str,
    current_role: &str,
    params: &Value,
    mac: &str,
) -> Result<Value> {
    if params
        .get("username")
        .is_some_and(|value| value.as_str() != Some(username))
    {
        return Err(error("FORBIDDEN", "只能修改当前用户的密码"));
    }
    let old_password = text(params, "old_password", "旧密码")?;
    let new_password = text(params, "new_password", "新密码")?;
    if old_password == new_password {
        return Err(error("INVALID_ARGUMENT", "新密码不能与旧密码相同"));
    }
    if mac.is_empty() {
        return Err(error("AUTH_DEVICE_ERROR", "无法获取旧版密码所需的网卡地址"));
    }
    let old_hash = legacy_hash(mac, username, old_password);
    let new_hash = legacy_hash(mac, username, new_password);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_error)?;
    authorize(&tx, username, current_role, false)?;
    let actual: String = tx
        .query_row(
            "SELECT password FROM users_table WHERE user_name = ?1",
            [username],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if !equal_hash(&actual, &old_hash) {
        return Err(error("AUTH_FAILED", "旧密码不正确"));
    }
    let updated = tx.execute("UPDATE users_table SET password = ?1, user_updated_time = datetime('now','+8 hours') WHERE user_name = ?2 AND password = ?3 AND access_level = ?4", params![new_hash,username,actual,role(current_role).expect("already authorized").0]).map_err(db_error)?;
    if updated != 1 {
        return Err(error("USER_CHANGED", "用户信息已变更，请重新登录"));
    }
    tx.commit().map_err(db_error)?;
    Ok(json!({"updated":true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    const MAC: &str = "aa:bb:cc:dd:ee:ff";

    fn seed(db: &Connection) {
        db.execute_batch("CREATE TABLE users_table (user_id INTEGER PRIMARY KEY, user_name TEXT NOT NULL UNIQUE, password TEXT NOT NULL, access_level TEXT NOT NULL, user_created_time TEXT, user_updated_time TEXT);").unwrap();
        for (name, access) in [
            ("admin", "Admin"),
            ("engineer", "Engineer"),
            ("operator", "Operator"),
        ] {
            db.execute(
                "INSERT INTO users_table (user_name,password,access_level) VALUES (?1,?2,?3)",
                params![name, legacy_hash(MAC, name, "secret"), access],
            )
            .unwrap();
        }
    }

    fn fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        seed(&db);
        db
    }

    #[test]
    fn only_administrator_lists_and_manages_users_without_exposing_passwords() {
        let mut db = fixture();
        let users = call(&mut db, "admin", "管理员", "users.list", &json!({}), MAC).unwrap();
        assert_eq!(users.as_array().unwrap().len(), 2);
        assert!(!users.to_string().contains("password"));
        assert!(!users
            .to_string()
            .contains(&legacy_hash(MAC, "engineer", "secret")));
        for method in ["users.list", "users.add", "users.delete"] {
            let params = json!({"username":"operator","role":"操作员","password":"password"});
            assert_eq!(
                call(&mut db, "engineer", "工程师", method, &params, MAC)
                    .unwrap_err()
                    .0,
                "FORBIDDEN"
            );
        }
        assert_eq!(
            call(&mut db, "engineer", "管理员", "users.list", &json!({}), MAC)
                .unwrap_err()
                .0,
            "FORBIDDEN"
        );
    }

    #[test]
    fn oversized_user_list_returns_error_instead_of_silent_truncation() {
        let mut db = fixture();
        db.execute("INSERT INTO users_table (user_name,password,access_level) VALUES (?1,'hash','Engineer')", ["x".repeat(1024 * 1024 + 1)]).unwrap();
        assert_eq!(
            call(&mut db, "admin", "管理员", "users.list", &json!({}), MAC)
                .unwrap_err()
                .0,
            "RESPONSE_TOO_LARGE"
        );
    }

    #[test]
    fn add_is_legacy_compatible_and_duplicate_or_admin_creation_fails() {
        let mut db = fixture();
        let params = json!({"username":"  worker  ","role":"工程师","password":"  pass  "});
        let added = call(&mut db, "admin", "Admin", "users.add", &params, MAC).unwrap();
        assert_eq!(added, json!({"username":"worker","role":"工程师"}));
        let stored: (String, String, String) = db.query_row("SELECT password,access_level,user_created_time FROM users_table WHERE user_name='worker'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).unwrap();
        assert_eq!(stored.0, legacy_hash(MAC, "worker", "pass"));
        assert_eq!(stored.1, "Engineer");
        assert_eq!(stored.2.len(), 19);
        assert_eq!(
            call(&mut db, "admin", "Admin", "users.add", &params, MAC)
                .unwrap_err()
                .0,
            "USER_EXISTS"
        );
        assert_eq!(
            call(
                &mut db,
                "admin",
                "Admin",
                "users.add",
                &json!({"username":"root2","role":"Admin","password":"x"}),
                MAC
            )
            .unwrap_err()
            .0,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn deletion_cannot_remove_admin_or_wrong_role() {
        let mut db = fixture();
        assert_eq!(
            call(
                &mut db,
                "admin",
                "Admin",
                "users.delete",
                &json!({"username":"admin","role":"工程师"}),
                MAC
            )
            .unwrap_err()
            .0,
            "USER_NOT_FOUND"
        );
        assert_eq!(
            call(
                &mut db,
                "admin",
                "Admin",
                "users.delete",
                &json!({"username":"engineer","role":"操作员"}),
                MAC
            )
            .unwrap_err()
            .0,
            "USER_NOT_FOUND"
        );
        assert_eq!(
            call(
                &mut db,
                "admin",
                "Admin",
                "users.delete",
                &json!({"username":"operator","role":"Operator"}),
                MAC
            )
            .unwrap(),
            json!({"deleted":true})
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM users_table", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn password_change_requires_own_old_password_and_preserves_legacy_login() {
        let mut db = fixture();
        let wrong = json!({"old_password":"incorrect","new_password":"new"});
        assert_eq!(
            call(
                &mut db,
                "engineer",
                "工程师",
                "auth.change_password",
                &wrong,
                MAC
            )
            .unwrap_err()
            .0,
            "AUTH_FAILED"
        );
        let other = json!({"username":"admin","old_password":"secret","new_password":"new"});
        assert_eq!(
            call(
                &mut db,
                "engineer",
                "工程师",
                "auth.change_password",
                &other,
                MAC
            )
            .unwrap_err()
            .0,
            "FORBIDDEN"
        );
        let correct = json!({"old_password":"secret","new_password":"new"});
        assert_eq!(
            call(
                &mut db,
                "engineer",
                "工程师",
                "auth.change_password",
                &correct,
                MAC
            )
            .unwrap(),
            json!({"updated":true})
        );
        let hash: String = db
            .query_row(
                "SELECT password FROM users_table WHERE user_name='engineer'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hash, legacy_hash(MAC, "engineer", "new"));
        assert_eq!(
            call(
                &mut db,
                "engineer",
                "工程师",
                "auth.change_password",
                &correct,
                MAC
            )
            .unwrap_err()
            .0,
            "AUTH_FAILED"
        );
    }

    #[test]
    fn concurrent_duplicate_add_has_exactly_one_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("users.db");
        seed(&Connection::open(&path).unwrap());
        let barrier = Arc::new(Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let mut db = Connection::open(path).unwrap();
                    db.busy_timeout(Duration::from_secs(3)).unwrap();
                    barrier.wait();
                    call(
                        &mut db,
                        "admin",
                        "管理员",
                        "users.add",
                        &json!({"username":"new","role":"操作员","password":"pw"}),
                        MAC,
                    )
                })
            })
            .collect();
        let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(("USER_EXISTS", _))))
                .count(),
            1
        );
    }
}
