//! Read-only browsing queries: paged search, per-path version history and
//! single-entry lookups.
//!
//! Everything here reads the untrusted local SQLite cache through
//! `with_usable_cache`. Results are for discovery and display only; restore,
//! prune, check and every other decision must revalidate live Borg data.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, ToSql, params};

use super::{
    Index, SearchResult, escape_like, item_from_row, parse_file_type, parse_time, search_from_row,
    storage,
};
use crate::domain::{ArchiveItem, FileType};

/// Largest page any cached listing or search returns at once.
pub const MAX_PAGE_LIMIT: usize = 500;
/// Deepest offset accepted for cached paging.
pub const MAX_PAGE_OFFSET: usize = 1_000_000;
/// Search totals are counted at least up to this bound, then reported as capped.
pub const SEARCH_COUNT_LIMIT: usize = 10_000;
/// Longest search query, in bytes after trimming.
pub const MAX_QUERY_BYTES: usize = 1024;

/// One page of cached search results.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchPage {
    pub results: Vec<SearchResult>,
    /// Exact number of matches, or a lower bound when `total_capped` is set.
    pub total: usize,
    pub total_capped: bool,
}

/// A run of consecutive indexed archives holding identical metadata for a path.
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct PathVersion {
    #[serde(rename = "type")]
    pub kind: FileType,
    pub size: u64,
    pub mtime: Option<DateTime<Utc>>,
    pub mode: Option<String>,
    pub link_target: Option<String>,
    pub first_snapshot: String,
    pub last_snapshot: String,
    /// Start time of `first_snapshot`.
    pub first_seen: DateTime<Utc>,
    /// Start time of `last_snapshot`.
    pub last_seen: DateTime<Utc>,
    /// Number of consecutive archives that contain this version.
    pub snapshots: usize,
    /// First later archive that no longer contains the path, if any.
    pub deleted_after: Option<String>,
    /// Start time of `deleted_after`.
    pub deleted_seen: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VersionKey {
    kind: FileType,
    size: u64,
    mtime: Option<DateTime<Utc>>,
    mode: Option<String>,
    link_target: Option<String>,
}

struct IndexedArchive {
    id: i64,
    name: String,
    start: DateTime<Utc>,
}

impl Index {
    /// Search one snapshot, the newest snapshot, or all snapshots of a usable cache.
    ///
    /// `snapshot` selects one archive; otherwise `all_snapshots` chooses between
    /// every indexed archive and only the newest one. Queries of at least three
    /// characters use the trigram FTS index, shorter ones a bounded LIKE scan.
    pub fn search_page(
        &self,
        repository: &str,
        max_age: Duration,
        query: &str,
        snapshot: Option<&str>,
        all_snapshots: bool,
        page: Range<usize>,
    ) -> Result<SearchPage> {
        let query = query.trim();
        ensure!(!query.is_empty(), "search query cannot be empty");
        ensure!(query.len() <= MAX_QUERY_BYTES, "search query is too long");
        ensure!(
            !query.contains('\0'),
            "search query contains a NUL character"
        );
        ensure!(
            snapshot.is_none() || !all_snapshots,
            "search either one snapshot or all snapshots"
        );
        validate_page(&page)?;
        self.with_usable_cache(repository, max_age, |connection| {
            let latest;
            let snapshot = match (snapshot, all_snapshots) {
                (Some(name), _) => Some(name),
                (None, true) => None,
                (None, false) => {
                    latest = newest_archive(connection)?;
                    match latest.as_deref() {
                        Some(name) => Some(name),
                        None => {
                            return Ok(SearchPage {
                                results: Vec::new(),
                                total: 0,
                                total_capped: false,
                            });
                        }
                    }
                }
            };
            search_rows(connection, query, snapshot, page)
        })
    }

    /// Group the cached metadata of one archive path into distinct versions,
    /// ordered from the oldest to the newest indexed archive.
    pub fn path_versions(
        &self,
        repository: &str,
        max_age: Duration,
        path: &str,
    ) -> Result<Vec<PathVersion>> {
        ensure!(!path.is_empty(), "archive path cannot be empty");
        self.with_usable_cache(repository, max_age, |connection| {
            let archives = complete_archives(connection)?;
            let entries = path_entries(connection, path)?;
            Ok(collapse_versions(&archives, &entries))
        })
    }

    /// Cached metadata of one exact archive path, if the snapshot contains it.
    pub fn cached_entry(
        &self,
        repository: &str,
        max_age: Duration,
        snapshot: &str,
        path: &str,
    ) -> Result<Option<ArchiveItem>> {
        self.with_usable_cache(repository, max_age, |connection| {
            connection
                .query_row(
                    "SELECT f.path, f.type, f.size, f.mtime, f.mode, f.uid, f.gid,
                            f.user_name, f.group_name, f.link_target, f.health
                     FROM archives a JOIN files f ON f.archive_id = a.id
                     WHERE a.name = ?1 AND f.path = ?2 AND a.complete = 1",
                    params![snapshot, path],
                    item_from_row,
                )
                .optional()
                .map_err(Into::into)
        })
    }
}

fn validate_page(page: &Range<usize>) -> Result<()> {
    ensure!(page.start <= page.end, "invalid page");
    ensure!(
        (1..=MAX_PAGE_LIMIT).contains(&(page.end - page.start)),
        "page limit must be between 1 and {MAX_PAGE_LIMIT}"
    );
    ensure!(page.start <= MAX_PAGE_OFFSET, "page offset is too large");
    Ok(())
}

fn newest_archive(connection: &Connection) -> Result<Option<String>> {
    connection
        .query_row(
            "SELECT name FROM archives WHERE complete = 1
             ORDER BY start DESC, name DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

fn search_rows(
    connection: &Connection,
    query: &str,
    snapshot: Option<&str>,
    page: Range<usize>,
) -> Result<SearchPage> {
    // Only fixed SQL fragments are concatenated; user input is always bound.
    let (source, pattern) = if query.chars().count() >= 3 {
        let key = if storage::is_compact(connection)? {
            "path_id"
        } else {
            "id"
        };
        (
            format!(
                "FROM files_fts JOIN files f ON f.{key} = files_fts.rowid
                 JOIN archives a ON a.id = f.archive_id
                 WHERE files_fts MATCH :pattern AND a.complete = 1"
            ),
            format!("\"{}\"", query.replace('"', "\"\"")),
        )
    } else {
        (
            "FROM files f JOIN archives a ON a.id = f.archive_id
             WHERE f.path LIKE :pattern ESCAPE '\\' AND a.complete = 1"
                .to_owned(),
            format!("%{}%", escape_like(query)),
        )
    };
    let filter = if snapshot.is_some() {
        " AND a.name = :snapshot"
    } else {
        ""
    };
    let count_bound = SEARCH_COUNT_LIMIT.max(page.end);
    let probe = sqlite_count(count_bound + 1)?;
    let limit = sqlite_count(page.end - page.start)?;
    let offset = sqlite_count(page.start)?;
    let mut bound: Vec<(&str, &dyn ToSql)> = vec![(":pattern", &pattern)];
    if let Some(name) = &snapshot {
        bound.push((":snapshot", name));
    }

    let mut count_params = bound.clone();
    count_params.push((":bound", &probe));
    let counted: i64 = connection.query_row(
        &format!("SELECT count(*) FROM (SELECT 1 {source}{filter} LIMIT :bound)"),
        count_params.as_slice(),
        |row| row.get(0),
    )?;
    let counted = usize::try_from(counted).context("invalid search result count")?;

    let mut page_params = bound;
    page_params.push((":limit", &limit));
    page_params.push((":offset", &offset));
    let mut statement = connection.prepare(&format!(
        "SELECT a.name, f.path, f.type, f.size, f.mtime {source}{filter}
         ORDER BY a.start DESC, a.name, f.path LIMIT :limit OFFSET :offset"
    ))?;
    let results = statement
        .query_map(page_params.as_slice(), search_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(SearchPage {
        results,
        total: counted.min(count_bound),
        total_capped: counted > count_bound,
    })
}

fn sqlite_count(value: usize) -> Result<i64> {
    i64::try_from(value).context("page bound exceeds SQLite integer range")
}

fn complete_archives(connection: &Connection) -> Result<Vec<IndexedArchive>> {
    let mut statement = connection
        .prepare("SELECT id, name, start FROM archives WHERE complete = 1 ORDER BY start, name")?;
    let rows = statement.query_map([], |row| {
        Ok(IndexedArchive {
            id: row.get(0)?,
            name: row.get(1)?,
            start: parse_time(row.get(2)?, 2)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn path_entries_sql(connection: &Connection) -> Result<&'static str> {
    Ok(if storage::is_compact(connection)? {
        // Resolve the unique path once, then use file_entries(path_id, archive_id).
        "SELECT a.id, f.type, f.size, f.mtime, f.mode, f.link_target
         FROM files f JOIN archives a ON a.id = f.archive_id
         WHERE f.path = ?1 AND a.complete = 1"
    } else {
        // Legacy files(archive_id, path) is probed once per archive; CROSS JOIN
        // keeps SQLite from scanning every file row instead.
        "SELECT a.id, f.type, f.size, f.mtime, f.mode, f.link_target
         FROM archives a CROSS JOIN files f ON f.archive_id = a.id
         WHERE f.path = ?1 AND a.complete = 1"
    })
}

fn path_entries(connection: &Connection, path: &str) -> Result<HashMap<i64, VersionKey>> {
    let mut statement = connection.prepare(path_entries_sql(connection)?)?;
    let rows = statement.query_map([path], |row| {
        let kind: String = row.get(1)?;
        let size: i64 = row.get(2)?;
        Ok((
            row.get::<_, i64>(0)?,
            VersionKey {
                kind: parse_file_type(&kind),
                size: size.max(0) as u64,
                mtime: row
                    .get::<_, Option<String>>(3)?
                    .map(|value| parse_time(value, 3))
                    .transpose()?,
                mode: row.get(4)?,
                link_target: row.get(5)?,
            },
        ))
    })?;
    rows.collect::<rusqlite::Result<HashMap<_, _>>>()
        .map_err(Into::into)
}

fn collapse_versions(
    archives: &[IndexedArchive],
    entries: &HashMap<i64, VersionKey>,
) -> Vec<PathVersion> {
    let mut versions: Vec<PathVersion> = Vec::new();
    let mut current: Option<(&VersionKey, PathVersion)> = None;
    for archive in archives {
        match entries.get(&archive.id) {
            Some(key) => {
                if let Some((current_key, version)) = &mut current {
                    if *current_key == key {
                        version.last_snapshot.clone_from(&archive.name);
                        version.last_seen = archive.start;
                        version.snapshots += 1;
                        continue;
                    }
                }
                versions.extend(current.take().map(|(_, version)| version));
                current = Some((
                    key,
                    PathVersion {
                        kind: key.kind,
                        size: key.size,
                        mtime: key.mtime,
                        mode: key.mode.clone(),
                        link_target: key.link_target.clone(),
                        first_snapshot: archive.name.clone(),
                        last_snapshot: archive.name.clone(),
                        first_seen: archive.start,
                        last_seen: archive.start,
                        snapshots: 1,
                        deleted_after: None,
                        deleted_seen: None,
                    },
                ));
            }
            None => {
                // A gap ends the current run even if identical metadata returns later.
                if let Some((_, mut version)) = current.take() {
                    version.deleted_after = Some(archive.name.clone());
                    version.deleted_seen = Some(archive.start);
                    versions.push(version);
                }
            }
        }
    }
    versions.extend(current.map(|(_, version)| version));
    versions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Snapshot, utc_now};
    use std::path::Path;

    const REPOSITORY: &str = "/temporary-fixture";
    const AGE: Duration = Duration::from_secs(60);

    #[derive(Clone, Copy, Debug)]
    enum Schema {
        V3,
        V4,
        V5,
    }

    const SCHEMAS: [Schema; 3] = [Schema::V3, Schema::V4, Schema::V5];

    fn create(path: &Path, schema: Schema) -> Index {
        match schema {
            Schema::V3 => {
                super::super::initialize_legacy(&Connection::open(path).unwrap()).unwrap();
            }
            Schema::V4 => {
                let connection = Connection::open(path).unwrap();
                super::super::initialize_legacy(&connection).unwrap();
                connection
                    .execute_batch(include_str!("../../tests/fixtures/index-v4.sql"))
                    .unwrap();
            }
            Schema::V5 => {}
        }
        let index = Index::open(path).unwrap();
        let expected = match schema {
            Schema::V3 => super::super::LEGACY_SCHEMA_VERSION,
            Schema::V4 => 4,
            Schema::V5 => super::super::INDEX_SCHEMA_VERSION,
        };
        assert_eq!(index.status().unwrap().schema_version, expected);
        index
    }

    fn mark_complete(index: &Index) {
        index
            .connect()
            .unwrap()
            .execute(
                "UPDATE index_meta SET repository_id=?1, repository_location=?2,
                 refresh_generation=1, refreshed_at=?3, complete=1",
                params!["a".repeat(64), REPOSITORY, utc_now().to_rfc3339()],
            )
            .unwrap();
    }

    fn item(path: &str, kind: FileType, size: u64, mtime: i64) -> ArchiveItem {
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

    /// Insert one complete archive; `day` orders archives chronologically.
    fn add_archive(index: &Index, name: &str, day: i64, items: &[ArchiveItem]) {
        let mut connection = index.connect().unwrap();
        let transaction = connection.transaction().unwrap();
        let snapshot = Snapshot {
            id: format!("{:064x}", day),
            name: name.into(),
            start: DateTime::UNIX_EPOCH + chrono::Duration::days(day),
            end: None,
            hostname: None,
            username: None,
        };
        let archive = super::super::insert_archive(&transaction, &snapshot).unwrap();
        for item in items {
            super::super::insert_item(&transaction, archive, item).unwrap();
        }
        transaction
            .execute("UPDATE archives SET complete = 1 WHERE id = ?1", [archive])
            .unwrap();
        transaction.commit().unwrap();
    }

    fn search_fixture(schema: Schema) -> (tempfile::TempDir, Index) {
        let temp = tempfile::tempdir().unwrap();
        let index = create(&temp.path().join("index.sqlite3"), schema);
        let older: Vec<_> = (0..30)
            .map(|i| {
                item(
                    &format!("home/example/notes-{i:02}.txt"),
                    FileType::File,
                    1,
                    0,
                )
            })
            .collect();
        let mut newer = older.clone();
        newer.push(item("home/example/ab", FileType::File, 2, 0));
        newer.push(item("home/example/x%y_z", FileType::File, 3, 0));
        add_archive(&index, "older", 1, &older);
        add_archive(&index, "newer", 2, &newer);
        mark_complete(&index);
        (temp, index)
    }

    #[test]
    fn paged_search_counts_and_orders_results_on_every_schema() {
        for schema in SCHEMAS {
            let (_temp, index) = search_fixture(schema);
            // Newest snapshot only, FTS path.
            let page = index
                .search_page(REPOSITORY, AGE, "notes", None, false, 0..20)
                .unwrap();
            assert_eq!((page.total, page.total_capped), (30, false), "{schema:?}");
            assert_eq!(page.results.len(), 20);
            assert!(page.results.iter().all(|r| r.snapshot == "newer"));
            assert_eq!(page.results[0].path, "home/example/notes-00.txt");
            let rest = index
                .search_page(REPOSITORY, AGE, "notes", None, false, 20..40)
                .unwrap();
            assert_eq!(rest.results.len(), 10);
            assert_eq!(rest.results[9].path, "home/example/notes-29.txt");

            // All snapshots: newest archive first, then path order.
            let all = index
                .search_page(REPOSITORY, AGE, "NOTES-0", None, true, 0..500)
                .unwrap();
            assert_eq!(all.total, 20, "{schema:?}");
            assert_eq!(all.results[0].snapshot, "newer");
            assert_eq!(all.results[10].snapshot, "older");

            // Explicit snapshot filtering happens before paging.
            let older = index
                .search_page(REPOSITORY, AGE, "notes", Some("older"), false, 25..30)
                .unwrap();
            assert_eq!(older.total, 30);
            assert_eq!(older.results.len(), 5);
            assert!(older.results.iter().all(|r| r.snapshot == "older"));

            // Short queries use LIKE with literal wildcard characters.
            let short = index
                .search_page(REPOSITORY, AGE, "ab", None, false, 0..10)
                .unwrap();
            assert_eq!(short.total, 1, "{schema:?}");
            assert_eq!(short.results[0].path, "home/example/ab");
            assert_eq!(short.results[0].size, 2);
            let literal = index
                .search_page(REPOSITORY, AGE, "%y", None, true, 0..10)
                .unwrap();
            assert_eq!(literal.total, 1);
            assert_eq!(literal.results[0].path, "home/example/x%y_z");
            let fts_literal = index
                .search_page(REPOSITORY, AGE, "x%y_", None, true, 0..10)
                .unwrap();
            assert_eq!(fts_literal.total, 1);

            // Paging beyond the end is empty but reports the total.
            let beyond = index
                .search_page(REPOSITORY, AGE, "notes", None, true, 400..500)
                .unwrap();
            assert!(beyond.results.is_empty());
            assert_eq!(beyond.total, 60);
        }
    }

    #[test]
    fn paged_search_validates_input_and_requires_a_usable_cache() {
        let (_temp, index) = search_fixture(Schema::V5);
        for (query, snapshot, all, page) in [
            ("  ", None, true, 0..10),
            ("notes", Some("older"), true, 0..10),
            ("notes", None, true, 0..0),
            ("notes", None, true, 0..501),
            ("notes", None, true, 1_000_001..1_000_002),
            ("bad\0query", None, true, 0..10),
        ] {
            assert!(
                index
                    .search_page(REPOSITORY, AGE, query, snapshot, all, page)
                    .is_err()
            );
        }
        let too_long = "x".repeat(MAX_QUERY_BYTES + 1);
        assert!(
            index
                .search_page(REPOSITORY, AGE, &too_long, None, true, 0..10)
                .is_err()
        );
        assert!(
            index
                .search_page("/other", AGE, "notes", None, true, 0..10)
                .is_err()
        );
        assert!(index.path_versions("/other", AGE, "home/example").is_err());
        assert!(
            index
                .cached_entry("/other", AGE, "newer", "home/example/ab")
                .is_err()
        );
        index
            .connect()
            .unwrap()
            .execute("UPDATE index_meta SET complete = 0", [])
            .unwrap();
        assert!(
            index
                .search_page(REPOSITORY, AGE, "notes", None, true, 0..10)
                .is_err()
        );
        assert!(
            index
                .path_versions(REPOSITORY, AGE, "home/example")
                .is_err()
        );
        assert!(
            index
                .cached_entry(REPOSITORY, AGE, "newer", "home/example/ab")
                .is_err()
        );
    }

    #[test]
    fn search_total_is_capped_but_paging_continues() {
        let temp = tempfile::tempdir().unwrap();
        let index = create(&temp.path().join("index.sqlite3"), Schema::V5);
        let items: Vec<_> = (0..SEARCH_COUNT_LIMIT + 5)
            .map(|i| item(&format!("data/file-{i:05}"), FileType::File, 1, 0))
            .collect();
        add_archive(&index, "only", 1, &items);
        mark_complete(&index);
        let first = index
            .search_page(REPOSITORY, AGE, "file", None, false, 0..10)
            .unwrap();
        assert_eq!(first.total, SEARCH_COUNT_LIMIT);
        assert!(first.total_capped);
        let deep = index
            .search_page(
                REPOSITORY,
                AGE,
                "file",
                None,
                false,
                SEARCH_COUNT_LIMIT..SEARCH_COUNT_LIMIT + 10,
            )
            .unwrap();
        assert_eq!(deep.results.len(), 5);
        assert_eq!(
            (deep.total, deep.total_capped),
            (SEARCH_COUNT_LIMIT + 5, false)
        );
    }

    #[test]
    fn empty_index_search_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let index = create(&temp.path().join("index.sqlite3"), Schema::V5);
        mark_complete(&index);
        let page = index
            .search_page(REPOSITORY, AGE, "anything", None, false, 0..10)
            .unwrap();
        assert!(page.results.is_empty());
        assert_eq!(page.total, 0);
    }

    #[test]
    fn versions_collapse_identical_runs_and_report_gaps_on_every_schema() {
        for schema in SCHEMAS {
            let temp = tempfile::tempdir().unwrap();
            let index = create(&temp.path().join("index.sqlite3"), schema);
            let path = "home/example/notes.txt";
            let v1 = item(path, FileType::File, 10, 1_000);
            let mut v1_owner = v1.clone();
            // Ownership is not part of the version key.
            v1_owner.user = Some("other".into());
            let v2 = item(path, FileType::File, 12, 2_000);
            let mut v3 = item(path, FileType::Symlink, 0, 2_000);
            v3.link_target = Some("elsewhere".into());
            let unrelated = item("home/example/other", FileType::File, 1, 0);
            // Insert out of chronological order to prove ordering by start.
            add_archive(&index, "a-06", 6, &[v3.clone()]);
            add_archive(&index, "a-01", 1, &[v1.clone(), unrelated.clone()]);
            add_archive(&index, "a-02", 2, &[v1_owner]);
            add_archive(&index, "a-03", 3, std::slice::from_ref(&v2));
            add_archive(&index, "a-04", 4, std::slice::from_ref(&unrelated));
            add_archive(&index, "a-05", 5, std::slice::from_ref(&v2));
            add_archive(&index, "a-07", 7, &[unrelated]);
            mark_complete(&index);

            let versions = index.path_versions(REPOSITORY, AGE, path).unwrap();
            let summary: Vec<_> = versions
                .iter()
                .map(|v| {
                    (
                        v.first_snapshot.as_str(),
                        v.last_snapshot.as_str(),
                        v.snapshots,
                        v.size,
                        v.deleted_after.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                summary,
                [
                    ("a-01", "a-02", 2, 10, None),
                    ("a-03", "a-03", 1, 12, Some("a-04")),
                    ("a-05", "a-05", 1, 12, None),
                    ("a-06", "a-06", 1, 0, Some("a-07")),
                ],
                "{schema:?}"
            );
            let day = |d| DateTime::UNIX_EPOCH + chrono::Duration::days(d);
            assert_eq!(versions[0].first_seen, day(1));
            assert_eq!(versions[0].last_seen, day(2));
            assert_eq!(versions[0].mtime, DateTime::from_timestamp(1_000, 0));
            assert_eq!(versions[0].mode.as_deref(), Some("-rw-r--r--"));
            assert_eq!(versions[1].deleted_seen, Some(day(4)));
            assert_eq!(versions[3].kind, FileType::Symlink);
            assert_eq!(versions[3].link_target.as_deref(), Some("elsewhere"));
            let json = serde_json::to_value(&versions[3]).unwrap();
            assert_eq!(json["type"], "symlink");
            assert_eq!(json["deleted_after"], "a-07");

            assert!(
                index
                    .path_versions(REPOSITORY, AGE, "home/example/absent")
                    .unwrap()
                    .is_empty()
            );
            assert!(index.path_versions(REPOSITORY, AGE, "").is_err());
        }
    }

    #[test]
    fn version_queries_ignore_incomplete_archives() {
        let temp = tempfile::tempdir().unwrap();
        let index = create(&temp.path().join("index.sqlite3"), Schema::V5);
        let path = "home/example/file";
        add_archive(&index, "a-01", 1, &[item(path, FileType::File, 1, 0)]);
        add_archive(&index, "a-02", 2, &[item(path, FileType::File, 2, 0)]);
        index
            .connect()
            .unwrap()
            .execute("UPDATE archives SET complete = 0 WHERE name = 'a-02'", [])
            .unwrap();
        mark_complete(&index);
        let versions = index.path_versions(REPOSITORY, AGE, path).unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].last_snapshot, "a-01");
        assert!(
            index
                .cached_entry(REPOSITORY, AGE, "a-02", path)
                .unwrap()
                .is_none()
        );
        let page = index
            .search_page(REPOSITORY, AGE, "file", None, false, 0..10)
            .unwrap();
        assert_eq!(page.results[0].snapshot, "a-01");
    }

    #[test]
    fn cached_entry_returns_exact_metadata_on_every_schema() {
        for schema in SCHEMAS {
            let temp = tempfile::tempdir().unwrap();
            let index = create(&temp.path().join("index.sqlite3"), schema);
            let mut link = item("home/example/link", FileType::Symlink, 0, 5);
            link.link_target = Some("../target".into());
            link.health = Some("healthy".into());
            add_archive(
                &index,
                "a-01",
                1,
                &[
                    link.clone(),
                    item("home/example", FileType::Directory, 0, 4),
                ],
            );
            mark_complete(&index);
            assert_eq!(
                index
                    .cached_entry(REPOSITORY, AGE, "a-01", "home/example/link")
                    .unwrap(),
                Some(link),
                "{schema:?}"
            );
            for (snapshot, path) in [
                ("a-01", "home/example/lin"),
                ("a-01", "home/example/link/"),
                ("missing", "home/example/link"),
            ] {
                assert!(
                    index
                        .cached_entry(REPOSITORY, AGE, snapshot, path)
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn compacted_index_returns_identical_search_and_versions() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        let index = create(&path, Schema::V3);
        for day in 1..=4 {
            let items: Vec<_> = (0..20)
                .map(|i| {
                    item(
                        &format!("home/example/doc-{i:02}"),
                        FileType::File,
                        if i == 0 { day as u64 } else { 7 },
                        0,
                    )
                })
                .collect();
            add_archive(&index, &format!("a-{day:02}"), day, &items);
        }
        mark_complete(&index);
        let search = |index: &Index| {
            serde_json::to_value(
                index
                    .search_page(REPOSITORY, AGE, "doc-0", None, true, 5..25)
                    .unwrap()
                    .results,
            )
            .unwrap()
        };
        let versions = |index: &Index| {
            (
                index
                    .path_versions(REPOSITORY, AGE, "home/example/doc-00")
                    .unwrap(),
                index
                    .path_versions(REPOSITORY, AGE, "home/example/doc-01")
                    .unwrap(),
            )
        };
        let before = (search(&index), versions(&index));
        drop(index);
        Index::compact(&path).unwrap();
        let compacted = Index::open(&path).unwrap();
        assert_eq!(
            compacted.status().unwrap().schema_version,
            super::super::INDEX_SCHEMA_VERSION
        );
        assert_eq!((search(&compacted), versions(&compacted)), before);
        assert_eq!(before.1.0.len(), 4);
        assert_eq!(before.1.1.len(), 1);
        assert_eq!(before.1.1[0].snapshots, 4);
    }

    fn query_plan(connection: &Connection, sql: &str, parameters: &[&str]) -> Vec<String> {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        statement
            .query_map(rusqlite::params_from_iter(parameters), |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn path_lookups_use_indexes_instead_of_scanning_file_rows() {
        for schema in SCHEMAS {
            let temp = tempfile::tempdir().unwrap();
            let index = create(&temp.path().join("index.sqlite3"), schema);
            // Realistic table shapes, so ANALYZE statistics do not favour scans.
            let items: Vec<_> = (0..500)
                .map(|i| item(&format!("home/example/f-{i}"), FileType::File, i, 0))
                .collect();
            for day in 1..=5 {
                add_archive(&index, &format!("a-{day:02}"), day, &items);
            }
            let connection = index.connect().unwrap();
            for analyzed in [false, true] {
                if analyzed {
                    connection.execute_batch("ANALYZE").unwrap();
                }
                let versions = query_plan(
                    &connection,
                    path_entries_sql(&connection).unwrap(),
                    &["home/example"],
                );
                let entry = query_plan(
                    &connection,
                    "SELECT f.path FROM archives a JOIN files f ON f.archive_id = a.id
                     WHERE a.name = ?1 AND f.path = ?2 AND a.complete = 1",
                    &["a-01", "home/example"],
                );
                // `f` is the legacy table or the compact view's file_entries alias.
                for plan in [&versions, &entry] {
                    assert!(
                        plan.iter().all(|step| !step.starts_with("SCAN f")
                            && !step.starts_with("SCAN p")
                            && !step.starts_with("SCAN file")),
                        "{schema:?} analyzed={analyzed}: {plan:?}"
                    );
                }
            }
        }
    }
}
