//! Index fixtures for tests: caches in older formats and archives in the
//! current one.

use std::path::Path;

use chrono::DateTime;
use rusqlite::{Connection, params};

use super::{Index, initialize_legacy, insert_archive, tree};
use crate::domain::{ArchiveItem, FileType, Snapshot, utc_now};

/// Older storage formats that a refresh or compaction converts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Legacy {
    V3,
    V4,
    V5,
}

pub(crate) const LEGACY: [Legacy; 3] = [Legacy::V3, Legacy::V4, Legacy::V5];

/// Create a cache of an older format at `path`.
pub(crate) fn legacy_index(path: &Path, schema: Legacy) -> Connection {
    let connection = Connection::open(path).unwrap();
    initialize_legacy(&connection).unwrap();
    match schema {
        Legacy::V3 => {}
        Legacy::V4 => connection
            .execute_batch(include_str!("../../tests/fixtures/index-v4.sql"))
            .unwrap(),
        Legacy::V5 => connection
            .execute_batch(include_str!("../../tests/fixtures/index-v5.sql"))
            .unwrap(),
    }
    connection
}

/// Add a complete archive to a cache of an older format, as those versions
/// stored it.
pub(crate) fn legacy_archive(connection: &Connection, name: &str, day: i64, items: &[ArchiveItem]) {
    let snapshot = snapshot(name, day);
    let transaction = connection.unchecked_transaction().unwrap();
    transaction
        .execute(
            "INSERT INTO archives(borg_id, name, start, complete) VALUES (?1, ?2, ?3, 1)",
            params![snapshot.id, snapshot.name, snapshot.start.to_rfc3339()],
        )
        .unwrap();
    let archive = transaction.last_insert_rowid();
    let mut insert = transaction
        .prepare(
            "INSERT INTO files(archive_id, path, parent, name, type, size, mtime, mode, uid, gid,
                               user_name, group_name, link_target, health)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )
        .unwrap();
    for item in items {
        let (parent, name) = item.path.rsplit_once('/').unwrap_or(("", &item.path));
        insert
            .execute(params![
                archive,
                item.path,
                parent,
                name,
                legacy_type(item.kind),
                i64::try_from(item.size).unwrap(),
                item.mtime.map(|time| time.to_rfc3339()),
                item.mode,
                item.uid,
                item.gid,
                item.user,
                item.group,
                item.link_target,
                item.health
            ])
            .unwrap();
    }
    drop(insert);
    transaction.commit().unwrap();
}

fn legacy_type(kind: FileType) -> &'static str {
    match kind {
        FileType::File => "file",
        FileType::Directory => "directory",
        FileType::Symlink => "symlink",
        FileType::Fifo => "fifo",
        FileType::BlockDevice => "block_device",
        FileType::CharDevice => "char_device",
        FileType::Socket => "socket",
        FileType::Other => "other",
    }
}

/// Add a complete archive to a current index.
pub(crate) fn archive(index: &Index, name: &str, day: i64, items: &[ArchiveItem]) -> i64 {
    let mut connection = index.connect().unwrap();
    let archive = insert_archive(&connection, &snapshot(name, day)).unwrap();
    let mut importer = tree::Importer::new();
    importer.begin_archive(&connection, archive).unwrap();
    let transaction = connection.transaction().unwrap();
    importer.insert(&transaction, items).unwrap();
    transaction
        .execute("UPDATE archives SET complete = 1 WHERE id = ?1", [archive])
        .unwrap();
    transaction.commit().unwrap();
    archive
}

/// Mark the cache as completely refreshed from `repository`.
pub(crate) fn mark_complete(connection: &Connection, repository: &str) {
    connection
        .execute(
            "UPDATE index_meta SET repository_id = ?1, repository_location = ?2,
             refresh_generation = 1, refreshed_at = ?3, complete = 1",
            params!["a".repeat(64), repository, utc_now().to_rfc3339()],
        )
        .unwrap();
}

/// Snapshot `name`; `day` orders archives chronologically.
pub(crate) fn snapshot(name: &str, day: i64) -> Snapshot {
    Snapshot {
        id: format!("{day:064x}"),
        name: name.into(),
        start: DateTime::UNIX_EPOCH + chrono::Duration::days(day),
        end: None,
        hostname: None,
        username: None,
    }
}

pub(crate) fn item(path: &str, kind: FileType, size: u64, mtime: i64) -> ArchiveItem {
    ArchiveItem {
        path: path.into(),
        kind,
        size,
        mtime: DateTime::from_timestamp(mtime, 0),
        mode: Some("-rw-r--r--".into()),
        uid: Some(1000),
        gid: Some(1000),
        user: Some("example".into()),
        group: Some("example".into()),
        link_target: None,
        health: None,
    }
}
