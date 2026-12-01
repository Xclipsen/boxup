//! Read-only browsing queries: paged search, per-path version history and
//! single-entry lookups.
//!
//! Everything here reads the untrusted local SQLite cache through
//! `with_usable_cache`. Results are for discovery and display only; restore,
//! prune, check and every other decision must revalidate live Borg data.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::Connection;

use super::{Index, SearchResult, newest_archive, parse_time, search_archives, tree};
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
    /// every indexed archive and only the newest one. Entry names of at least
    /// three characters are found through the trigram index, shorter ones by a
    /// bounded scan of the distinct names. A query with a slash must also
    /// occur in the path.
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
            let newest;
            let snapshot = match (snapshot, all_snapshots) {
                (None, false) => {
                    newest = newest_archive(connection)?;
                    match &newest {
                        Some(name) => Some(name.as_str()),
                        None => {
                            return Ok(SearchPage {
                                results: Vec::new(),
                                total: 0,
                                total_capped: false,
                            });
                        }
                    }
                }
                (snapshot, _) => snapshot,
            };
            let archives = search_archives(connection, snapshot)?;
            let count_bound = SEARCH_COUNT_LIMIT.max(page.end);
            let (results, counted) = tree::search(connection, query, &archives, page, count_bound)?;
            Ok(SearchPage {
                results,
                total: counted.min(count_bound),
                total_capped: counted > count_bound,
            })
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
            let mut entries = HashMap::new();
            for span in tree::path_spans(connection, path)? {
                let key = VersionKey {
                    kind: span.kind,
                    size: span.size,
                    mtime: span.mtime,
                    mode: span.mode,
                    link_target: span.link_target,
                };
                for archive in archives.iter().filter(|archive| {
                    (span.first_archive..=span.last_archive).contains(&archive.id)
                }) {
                    entries.insert(archive.id, key.clone());
                }
            }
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
            match tree::archive_id(connection, snapshot, true)? {
                Some(archive) => tree::entry(connection, archive, path),
                None => Ok(None),
            }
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
    use crate::index::test_support::{self, Legacy, item};

    const REPOSITORY: &str = "/temporary-fixture";
    const AGE: Duration = Duration::from_secs(60);

    /// An index built directly, or converted from an older format.
    #[derive(Clone, Copy, Debug)]
    enum Fixture {
        Current,
        Converted(Legacy),
    }

    const FIXTURES: [Fixture; 4] = [
        Fixture::Current,
        Fixture::Converted(Legacy::V3),
        Fixture::Converted(Legacy::V4),
        Fixture::Converted(Legacy::V5),
    ];

    type Archive<'a> = (&'a str, i64, Vec<ArchiveItem>);

    /// A complete index holding `archives` in the given order.
    fn build(fixture: Fixture, archives: &[Archive<'_>]) -> (tempfile::TempDir, Index) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("index.sqlite3");
        match fixture {
            Fixture::Current => {
                let index = Index::open(&path).unwrap();
                for (name, day, items) in archives {
                    test_support::archive(&index, name, *day, items);
                }
                test_support::mark_complete(&index.connect().unwrap(), REPOSITORY);
            }
            Fixture::Converted(schema) => {
                let connection = test_support::legacy_index(&path, schema);
                for (name, day, items) in archives {
                    test_support::legacy_archive(&connection, name, *day, items);
                }
                test_support::mark_complete(&connection, REPOSITORY);
                drop(connection);
                Index::compact(&path).unwrap();
            }
        }
        let index = Index::open(&path).unwrap();
        assert_eq!(
            index.status().unwrap().schema_version,
            super::super::INDEX_SCHEMA_VERSION
        );
        assert!(index.is_complete().unwrap(), "{fixture:?}");
        (temp, index)
    }

    fn search_fixture(fixture: Fixture) -> (tempfile::TempDir, Index) {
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
        build(fixture, &[("older", 1, older), ("newer", 2, newer)])
    }

    #[test]
    fn paged_search_counts_and_orders_results_on_every_fixture() {
        for fixture in FIXTURES {
            let (_temp, index) = search_fixture(fixture);
            // Newest snapshot only, trigram index.
            let page = index
                .search_page(REPOSITORY, AGE, "notes", None, false, 0..20)
                .unwrap();
            assert_eq!((page.total, page.total_capped), (30, false), "{fixture:?}");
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
            assert_eq!(all.total, 20, "{fixture:?}");
            assert_eq!(all.results[0].snapshot, "newer");
            assert_eq!(all.results[10].snapshot, "older");

            // Explicit snapshot filtering happens before paging.
            let older = index
                .search_page(REPOSITORY, AGE, "notes", Some("older"), false, 25..30)
                .unwrap();
            assert_eq!(older.total, 30);
            assert_eq!(older.results.len(), 5);
            assert!(older.results.iter().all(|r| r.snapshot == "older"));

            // Short queries scan the names with literal wildcard characters.
            let short = index
                .search_page(REPOSITORY, AGE, "ab", None, false, 0..10)
                .unwrap();
            assert_eq!(short.total, 1, "{fixture:?}");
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
    fn search_matches_names_and_a_slash_matches_the_path() {
        let (_temp, index) = build(
            Fixture::Current,
            &[(
                "only",
                1,
                vec![
                    item("home/example/project", FileType::Directory, 0, 0),
                    item("home/example/project/notes.txt", FileType::File, 1, 0),
                    item("home/example/other/notes.txt", FileType::File, 1, 0),
                ],
            )],
        );
        let paths = |query: &str| {
            index
                .search_page(REPOSITORY, AGE, query, None, false, 0..10)
                .unwrap()
                .results
                .into_iter()
                .map(|result| result.path)
                .collect::<Vec<_>>()
        };
        // A name match; files below a matching directory are not matches.
        assert_eq!(paths("project"), ["home/example/project"]);
        assert_eq!(
            paths("notes"),
            [
                "home/example/other/notes.txt",
                "home/example/project/notes.txt"
            ]
        );
        assert_eq!(paths("Project/NOTES"), ["home/example/project/notes.txt"]);
        assert_eq!(paths("/example/project/"), ["home/example/project"]);
        assert!(paths("/").is_empty());
    }

    #[test]
    fn paged_search_validates_input_and_requires_a_usable_cache() {
        let (_temp, index) = search_fixture(Fixture::Current);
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
        let items: Vec<_> = (0..SEARCH_COUNT_LIMIT + 5)
            .map(|i| item(&format!("data/file-{i:05}"), FileType::File, 1, 0))
            .collect();
        let (_temp, index) = build(Fixture::Current, &[("only", 1, items)]);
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
        let (_temp, index) = build(Fixture::Current, &[]);
        let page = index
            .search_page(REPOSITORY, AGE, "anything", None, false, 0..10)
            .unwrap();
        assert!(page.results.is_empty());
        assert_eq!(page.total, 0);
    }

    #[test]
    fn versions_collapse_identical_runs_and_report_gaps_on_every_fixture() {
        let path = "home/example/notes.txt";
        let v1 = item(path, FileType::File, 10, 1_000);
        let mut v1_owner = v1.clone();
        // Ownership is not part of the version key.
        v1_owner.user = Some("other".into());
        let v2 = item(path, FileType::File, 12, 2_000);
        let mut v3 = item(path, FileType::Symlink, 0, 2_000);
        v3.link_target = Some("elsewhere".into());
        let unrelated = item("home/example/other", FileType::File, 1, 0);
        // Inserted out of chronological order to prove ordering by start.
        let archives = [
            ("a-06", 6, vec![v3.clone()]),
            ("a-01", 1, vec![v1.clone(), unrelated.clone()]),
            ("a-02", 2, vec![v1_owner]),
            ("a-03", 3, vec![v2.clone()]),
            ("a-04", 4, vec![unrelated.clone()]),
            ("a-05", 5, vec![v2]),
            ("a-07", 7, vec![unrelated]),
        ];
        for fixture in FIXTURES {
            let (_temp, index) = build(fixture, &archives);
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
                "{fixture:?}"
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
        let path = "home/example/file";
        let (_temp, index) = build(
            Fixture::Current,
            &[
                ("a-01", 1, vec![item(path, FileType::File, 1, 0)]),
                ("a-02", 2, vec![item(path, FileType::File, 2, 0)]),
            ],
        );
        index
            .connect()
            .unwrap()
            .execute("UPDATE archives SET complete = 0 WHERE name = 'a-02'", [])
            .unwrap();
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
    fn cached_entry_returns_exact_metadata_on_every_fixture() {
        let mut link = item("home/example/link", FileType::Symlink, 0, 5);
        link.link_target = Some("../target".into());
        link.health = Some("healthy".into());
        let archives = [(
            "a-01",
            1,
            vec![
                link.clone(),
                item("home/example", FileType::Directory, 0, 4),
            ],
        )];
        for fixture in FIXTURES {
            let (_temp, index) = build(fixture, &archives);
            assert_eq!(
                index
                    .cached_entry(REPOSITORY, AGE, "a-01", "home/example/link")
                    .unwrap(),
                Some(link.clone()),
                "{fixture:?}"
            );
            for (snapshot, path) in [
                ("a-01", "home/example/lin"),
                ("a-01", "home/example/link/"),
                ("a-01", "home"),
                ("a-01", ""),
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
    fn converted_index_returns_the_same_search_and_versions() {
        let archives: Vec<_> = (1..=4)
            .map(|day| {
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
                (
                    ["a-01", "a-02", "a-03", "a-04"][day as usize - 1],
                    day,
                    items,
                )
            })
            .collect();
        let observe = |index: &Index| {
            (
                serde_json::to_value(
                    index
                        .search_page(REPOSITORY, AGE, "doc-0", None, true, 5..25)
                        .unwrap()
                        .results,
                )
                .unwrap(),
                index
                    .path_versions(REPOSITORY, AGE, "home/example/doc-00")
                    .unwrap(),
                index
                    .path_versions(REPOSITORY, AGE, "home/example/doc-01")
                    .unwrap(),
            )
        };
        let (_temp, current) = build(Fixture::Current, &archives);
        let expected = observe(&current);
        assert_eq!(expected.1.len(), 4);
        assert_eq!(expected.2.len(), 1);
        assert_eq!(expected.2[0].snapshots, 4);
        for schema in test_support::LEGACY {
            let (_temp, converted) = build(Fixture::Converted(schema), &archives);
            assert_eq!(observe(&converted), expected, "{schema:?}");
        }
    }
}
