//! Local identities for CPAL stream lifetimes, shared by fresh and resident
//! sources. Allocation runs before opening the input driver.

use jingchen_backend::stream_generation_registry::{
    GenerationReserveOutcome, StreamGenerationRegistry,
};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::path::Path;
use std::time::Duration;

type Result<T> = std::result::Result<T, (&'static str, String)>;
const APPLICATION_ID: i32 = 0x4A43_5347;
const VERSION: i32 = 1;

pub(crate) fn reserve(data_dir: &Path, request: &str) -> Result<u64> {
    reserve_at(data_dir, "develop_stream_generations.db", request)
}

pub(crate) fn reserve_station(data_dir: &Path, request: &str) -> Result<u64> {
    reserve_at(data_dir, "develop_station_generations.db", request)
}

fn reserve_at(data_dir: &Path, file: &str, request: &str) -> Result<u64> {
    let path = std::path::absolute(data_dir.join(file)).map_err(store_error)?;
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(store_error("输入流发号库不是普通文件"));
        }
    }
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(store_error)?;
    conn.busy_timeout(Duration::from_millis(75))
        .map_err(store_error)?;
    conn.pragma_update(None, "synchronous", "EXTRA")
        .map_err(store_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(store_error)?;
    let identity = (
        tx.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0))
            .map_err(store_error)?,
        tx.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .map_err(store_error)?,
    );
    if identity == (0, 0) {
        let empty: bool = tx
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM main.sqlite_schema)",
                [],
                |row| row.get(0),
            )
            .map_err(store_error)?;
        if !empty {
            return Err(store_error("输入流发号库含有其他数据"));
        }
        tx.pragma_update(None, "application_id", APPLICATION_ID)
            .map_err(store_error)?;
        tx.pragma_update(None, "user_version", VERSION)
            .map_err(store_error)?;
    } else if identity != (APPLICATION_ID, VERSION) {
        return Err(store_error("输入流发号库版本或身份无效"));
    }
    tx.commit().map_err(store_error)?;
    drop(conn);

    let mut registry = StreamGenerationRegistry::open(&path).map_err(store_error)?;
    match registry.reserve(request).map_err(store_error)? {
        GenerationReserveOutcome::New(issued) => Ok(issued.into_generation().get()),
        GenerationReserveOutcome::ExistingNeedsInspection(_) => Err((
            "CAPTURE_GENERATION_USED",
            "该输入流代数已签发，无法为新的设备流再次使用".into(),
        )),
    }
}

fn store_error(error: impl std::fmt::Display) -> (&'static str, String) {
    ("CAPTURE_GENERATION_STORE", error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_streams_get_distinct_generations_when_the_store_reopens() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(reserve(directory.path(), "first"), Ok(1));
        assert_eq!(reserve(directory.path(), "second"), Ok(2));
        assert_eq!(
            reserve(directory.path(), "first").unwrap_err().0,
            "CAPTURE_GENERATION_USED"
        );
        assert_eq!(reserve(directory.path(), "third"), Ok(3));
    }
}
