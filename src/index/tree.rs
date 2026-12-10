//! Schema 6: the path tree, distinct metadata versions and archive spans.
//!
//! Consecutive archives repeat almost every entry. Schema 6 stores each
//! distinct entry name once (`names`, searchable through the trigram index
//! `names_fts`), each path once as a node of a tree (`paths`; parent 0 is the
//! archive root), each distinct metadata of a path once (`versions`; modes,
//! owner and group names and health states are interned in `strings`) and,
//! per version, the spans of consecutive archives that hold it (`spans`). A
//! version belongs to every archive whose id lies in
//! `first_archive..=last_archive`.
//!
//! Archive ids grow with import order and are never reused (AUTOINCREMENT),
//! and both ends of every span name an existing archive: removing an archive
//! moves the ends inward. Importing an archive therefore extends exactly the
//! spans that end at the archive imported just before it and opens new spans
//! for everything else.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};

use super::{INDEX_SCHEMA_VERSION, SearchResult, escape_like, parse_time};
use crate::domain::{ArchiveItem, FileType};

/// Parent of top-level archive paths; not a row of `paths`.
pub(super) const ROOT: i64 = 0;
/// Most matching versions one search holds in memory; broader queries fail.
pub(super) const MAX_SEARCH_HITS: usize = 1_000_000;
/// Version ids per span statement, far below SQLite's parameter limit.
const SPAN_CHUNK: usize = 500;
/// Import caches are cleared beyond these sizes to bound memory.
const MAX_CACHED_NAMES: usize = 1_000_000;
const MAX_CACHED_STRINGS: usize = 100_000;

const SCHEMA: &str = "
    CREATE TABLE archives (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        borg_id TEXT NOT NULL,
        name TEXT NOT NULL UNIQUE,
        start TEXT NOT NULL,
        end TEXT,
        hostname TEXT,
        username TEXT,
        complete INTEGER NOT NULL DEFAULT 0 CHECK(complete IN (0, 1))
    );
    CREATE INDEX archives_start ON archives(start DESC);
    CREATE TABLE index_meta (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        schema_version INTEGER NOT NULL,
        repository_id TEXT,
        repository_location TEXT,
        refresh_generation INTEGER NOT NULL,
        refreshed_at TEXT,
        complete INTEGER NOT NULL CHECK(complete IN (0, 1))
    );
    CREATE TABLE jobs (
        id INTEGER PRIMARY KEY,
        kind TEXT NOT NULL,
        state TEXT NOT NULL CHECK(state IN ('running', 'succeeded', 'failed')),
        started_at TEXT NOT NULL,
        finished_at TEXT,
        message TEXT,
        phase TEXT,
        updated_at TEXT,
        files INTEGER NOT NULL DEFAULT 0,
        original_bytes INTEGER NOT NULL DEFAULT 0,
        compressed_bytes INTEGER NOT NULL DEFAULT 0,
        deduplicated_bytes INTEGER NOT NULL DEFAULT 0,
        archive_name TEXT,
        archive_id TEXT,
        stats_recorded INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX jobs_kind_finished ON jobs(kind, finished_at DESC);
    CREATE TABLE names (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE
    );
    CREATE VIRTUAL TABLE names_fts USING fts5(
        name, content='names', content_rowid='id', tokenize='trigram'
    );
    CREATE TRIGGER names_ai AFTER INSERT ON names BEGIN
        INSERT INTO names_fts(rowid, name) VALUES (new.id, new.name);
    END;
    CREATE TRIGGER names_ad AFTER DELETE ON names BEGIN
        INSERT INTO names_fts(names_fts, rowid, name) VALUES ('delete', old.id, old.name);
    END;
    CREATE TABLE paths (
        id INTEGER PRIMARY KEY,
        parent_id INTEGER NOT NULL,
        name_id INTEGER NOT NULL REFERENCES names(id),
        UNIQUE(parent_id, name_id)
    );
    CREATE INDEX paths_name ON paths(name_id);
    CREATE TABLE strings (
        id INTEGER PRIMARY KEY,
        value TEXT NOT NULL UNIQUE
    );
    CREATE TABLE versions (
        id INTEGER PRIMARY KEY,
        path_id INTEGER NOT NULL REFERENCES paths(id),
        type INTEGER NOT NULL,
        size INTEGER NOT NULL,
        mtime,
        mode_id INTEGER,
        uid INTEGER,
        gid INTEGER,
        user_id INTEGER,
        group_id INTEGER,
        link_target TEXT,
        health_id INTEGER
    );
    CREATE INDEX versions_path ON versions(path_id, size, mtime);
    CREATE TABLE spans (
        version_id INTEGER NOT NULL REFERENCES versions(id),
        first_archive INTEGER NOT NULL,
        last_archive INTEGER NOT NULL,
        PRIMARY KEY(version_id, first_archive),
        CHECK(first_archive <= last_archive)
    ) WITHOUT ROWID;
";

const NAME_ID_SQL: &str = "SELECT id FROM names WHERE name = ?1";
const CHILD_ID_SQL: &str = "SELECT id FROM paths WHERE parent_id = ?1 AND name_id = ?2";
const DIRECTORY_JOINS: &str = "FROM paths p JOIN versions v ON v.path_id = p.id
     JOIN spans s ON s.version_id = v.id";
const DIRECTORY_FILTER: &str =
    "WHERE p.parent_id = ?1 AND s.first_archive <= ?2 AND s.last_archive >= ?2";
const PATH_SPANS_SQL: &str =
    "SELECT v.type, v.size, v.mtime, v.mode_id, v.link_target, s.first_archive, s.last_archive
     FROM versions v JOIN spans s ON s.version_id = v.id WHERE v.path_id = ?1";
const VERSION_LOOKUP_SQL: &str =
    "SELECT id, type, mode_id, uid, gid, user_id, group_id, link_target, health_id
     FROM versions WHERE path_id = ?1 AND size = ?2 AND mtime IS ?3";

fn directory_sql() -> String {
    format!(
        "SELECT n.name, {VERSION_COLUMNS} {DIRECTORY_JOINS}
         JOIN names n ON n.id = p.name_id {DIRECTORY_FILTER}
         ORDER BY v.type = {DIRECTORY_TYPE} DESC, n.name LIMIT ?3 OFFSET ?4"
    )
}

fn entry_sql() -> String {
    format!(
        "SELECT {VERSION_COLUMNS} FROM versions v JOIN spans s ON s.version_id = v.id
         WHERE v.path_id = ?1 AND s.first_archive <= ?2 AND s.last_archive >= ?2"
    )
}

/// Extend the spans of `?3..` that end at archive `?2` to archive `?1`.
fn extend_spans_sql(versions: usize) -> String {
    let list = (0..versions)
        .map(|position| format!("?{}", position + 3))
        .collect::<Vec<_>>()
        .join(",");
    format!("UPDATE spans SET last_archive = ?1 WHERE last_archive = ?2 AND version_id IN ({list})")
}

/// Open a span at archive `?1` for each of `?2..` that holds none ending there.
fn open_spans_sql(versions: usize) -> String {
    let rows = (0..versions)
        .map(|position| format!("(?{})", position + 2))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "WITH batch(id) AS (VALUES {rows})
         INSERT INTO spans(version_id, first_archive, last_archive)
         SELECT id, ?1, ?1 FROM batch
         WHERE NOT EXISTS (
             SELECT 1 FROM spans s WHERE s.version_id = batch.id AND s.last_archive = ?1
         )"
    )
}

/// Create schema 6 in an empty database.
pub(super) fn initialize(connection: &Connection) -> Result<()> {
    let transaction = connection.unchecked_transaction()?;
    transaction.execute_batch(SCHEMA)?;
    transaction.execute(
        "INSERT INTO index_meta(
            singleton, schema_version, repository_id, repository_location,
            refresh_generation, refreshed_at, complete
         ) VALUES (1, ?1, NULL, NULL, 0, NULL, 0)",
        [INDEX_SCHEMA_VERSION],
    )?;
    transaction.pragma_update(None, "user_version", INDEX_SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

/// File queries need schema 6; older caches are converted by the next refresh.
pub(super) fn require_current(connection: &Connection) -> Result<()> {
    let version: u32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    ensure!(
        version == INDEX_SCHEMA_VERSION,
        "the browse index uses an older storage format; the next index refresh converts it"
    );
    Ok(())
}

fn type_code(kind: FileType) -> i64 {
    match kind {
        FileType::File => 0,
        FileType::Directory => 1,
        FileType::Symlink => 2,
        FileType::Fifo => 3,
        FileType::BlockDevice => 4,
        FileType::CharDevice => 5,
        FileType::Socket => 6,
        FileType::Other => 7,
    }
}

/// `type` of a directory, for listings that put directories first.
pub(super) const DIRECTORY_TYPE: i64 = 1;

pub(super) fn file_type(code: i64) -> FileType {
    match code {
        0 => FileType::File,
        1 => FileType::Directory,
        2 => FileType::Symlink,
        3 => FileType::Fifo,
        4 => FileType::BlockDevice,
        5 => FileType::CharDevice,
        6 => FileType::Socket,
        _ => FileType::Other,
    }
}

/// Modification times are nanoseconds since the epoch; the rare time outside
/// that range keeps its RFC 3339 text.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mtime {
    Absent,
    Nanos(i64),
    Text(String),
}

impl Mtime {
    fn new(value: Option<DateTime<Utc>>) -> Self {
        match value {
            None => Self::Absent,
            Some(time) => match time.timestamp_nanos_opt() {
                Some(nanos) => Self::Nanos(nanos),
                None => Self::Text(time.to_rfc3339()),
            },
        }
    }

    fn sql(&self) -> SqlValue {
        match self {
            Self::Absent => SqlValue::Null,
            Self::Nanos(nanos) => SqlValue::Integer(*nanos),
            Self::Text(text) => SqlValue::Text(text.clone()),
        }
    }
}

pub(super) fn mtime(value: ValueRef<'_>, column: usize) -> rusqlite::Result<Option<DateTime<Utc>>> {
    match value {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(nanos) => Ok(Some(DateTime::from_timestamp_nanos(nanos))),
        ValueRef::Text(text) => {
            parse_time(String::from_utf8_lossy(text).into_owned(), column).map(Some)
        }
        _ => Err(rusqlite::Error::InvalidColumnType(
            column,
            "mtime".into(),
            rusqlite::types::Type::Blob,
        )),
    }
}

/// Interned strings of one query, by id.
pub(super) struct Strings(HashMap<i64, String>);

impl Strings {
    pub(super) fn load(connection: &Connection) -> Result<Self> {
        let mut statement = connection.prepare_cached("SELECT id, value FROM strings")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Self(rows.collect::<rusqlite::Result<_>>()?))
    }

    fn get(&self, id: Option<i64>) -> Option<String> {
        id.and_then(|id| self.0.get(&id).cloned())
    }
}

/// Columns of `versions v`, in the order `item` reads them.
pub(super) const VERSION_COLUMNS: &str = "v.type, v.size, v.mtime, v.mode_id, v.uid, v.gid, v.user_id, v.group_id, v.link_target, v.health_id";

/// The archive item of `path` from `VERSION_COLUMNS` starting at `first`.
pub(super) fn item(
    path: String,
    row: &rusqlite::Row<'_>,
    first: usize,
    strings: &Strings,
) -> rusqlite::Result<ArchiveItem> {
    let size: i64 = row.get(first + 1)?;
    Ok(ArchiveItem {
        path,
        kind: file_type(row.get(first)?),
        size: size.max(0) as u64,
        mtime: mtime(row.get_ref(first + 2)?, first + 2)?,
        mode: strings.get(row.get(first + 3)?),
        uid: row.get(first + 4)?,
        gid: row.get(first + 5)?,
        user: strings.get(row.get(first + 6)?),
        group: strings.get(row.get(first + 7)?),
        link_target: row.get(first + 8)?,
        health: strings.get(row.get(first + 9)?),
    })
}

/// Node of an archive-relative path, or `None` when no archive holds it.
/// The empty path is the root.
pub(super) fn resolve(connection: &Connection, path: &str) -> Result<Option<i64>> {
    if path.is_empty() {
        return Ok(Some(ROOT));
    }
    let mut name_query = connection.prepare_cached(NAME_ID_SQL)?;
    let mut child_query = connection.prepare_cached(CHILD_ID_SQL)?;
    let mut node = ROOT;
    for part in path.split('/') {
        let Some(name) = name_query
            .query_row([part], |row| row.get::<_, i64>(0))
            .optional()?
        else {
            return Ok(None);
        };
        let Some(child) = child_query
            .query_row(params![node, name], |row| row.get(0))
            .optional()?
        else {
            return Ok(None);
        };
        node = child;
    }
    Ok(Some(node))
}

/// Full paths of tree nodes; directories along the way are remembered.
pub(super) struct PathNames {
    known: HashMap<i64, String>,
}

impl PathNames {
    pub(super) fn new() -> Self {
        Self {
            known: HashMap::new(),
        }
    }

    pub(super) fn path(&mut self, connection: &Connection, node: i64) -> Result<String> {
        if node == ROOT {
            return Ok(String::new());
        }
        if let Some(path) = self.known.get(&node) {
            return Ok(path.clone());
        }
        let mut statement = connection.prepare_cached(
            "SELECT p.parent_id, n.name FROM paths p JOIN names n ON n.id = p.name_id WHERE p.id = ?1",
        )?;
        let mut pending = Vec::new();
        let mut current = node;
        let base = loop {
            if current == ROOT {
                break String::new();
            }
            if let Some(path) = self.known.get(&current) {
                break path.clone();
            }
            let (parent, name): (i64, String) = statement
                .query_row([current], |row| Ok((row.get(0)?, row.get(1)?)))
                .with_context(|| format!("browse index path node {current} is missing"))?;
            ensure!(pending.len() < 4096, "browse index path is too deep");
            pending.push((current, name));
            current = parent;
        };
        let mut path = base;
        for (id, name) in pending.into_iter().rev() {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&name);
            self.known.insert(id, path.clone());
        }
        Ok(path)
    }
}

/// Id of the archive called `name`.
pub(super) fn archive_id(
    connection: &Connection,
    name: &str,
    complete_only: bool,
) -> Result<Option<i64>> {
    connection
        .query_row(
            "SELECT id FROM archives WHERE name = ?1 AND (?2 = 0 OR complete = 1)",
            params![name, complete_only],
            |row| row.get(0),
        )
        .optional()
        .map_err(Into::into)
}

/// Entries directly below `parent` in `archive`, directories first, with the
/// total count. `page` limits the returned entries.
pub(super) fn directory(
    connection: &Connection,
    archive: i64,
    parent: &str,
    page: Option<Range<usize>>,
) -> Result<(Vec<ArchiveItem>, usize)> {
    require_current(connection)?;
    let Some(node) = resolve(connection, parent)? else {
        return Ok((Vec::new(), 0));
    };
    let total: i64 = connection.query_row(
        &format!("SELECT count(*) {DIRECTORY_JOINS} {DIRECTORY_FILTER}"),
        params![node, archive],
        |row| row.get(0),
    )?;
    let (limit, offset) = match page {
        Some(page) => (
            i64::try_from(page.end - page.start).context("browse page is too large")?,
            i64::try_from(page.start).context("browse page is too large")?,
        ),
        None => (-1, 0),
    };
    let strings = Strings::load(connection)?;
    let mut statement = connection.prepare(&directory_sql())?;
    let rows = statement.query_map(params![node, archive, limit, offset], |row| {
        let name: String = row.get(0)?;
        let path = if parent.is_empty() {
            name
        } else {
            format!("{parent}/{name}")
        };
        item(path, row, 1, &strings)
    })?;
    Ok((
        rows.collect::<rusqlite::Result<Vec<_>>>()?,
        usize::try_from(total).context("invalid directory entry count")?,
    ))
}

/// Every entry of `archive` in path order, or the entry `prefix` and its
/// descendants. A trailing slash on `prefix` selects only the descendants.
pub(super) fn visit(
    connection: &Connection,
    archive: i64,
    prefix: Option<&str>,
    mut visit: impl FnMut(ArchiveItem) -> Result<()>,
) -> Result<()> {
    require_current(connection)?;
    let (seed, start, include_start, start_path) = match prefix {
        None => (
            "SELECT p.id, n.name FROM paths p JOIN names n ON n.id = p.name_id WHERE p.parent_id = ?2",
            ROOT,
            true,
            String::new(),
        ),
        Some(prefix) => {
            let trimmed = prefix.trim_end_matches('/');
            if trimmed.is_empty() {
                return Ok(());
            }
            let Some(node) = resolve(connection, trimmed)? else {
                return Ok(());
            };
            (
                "SELECT ?2, ?3",
                node,
                trimmed.len() == prefix.len(),
                trimmed.to_owned(),
            )
        }
    };
    let strings = Strings::load(connection)?;
    let mut statement = connection.prepare(&format!(
        "WITH RECURSIVE tree(id, path) AS (
             {seed}
             UNION ALL
             SELECT c.id, t.path || '/' || n.name FROM tree t
             JOIN paths c ON c.parent_id = t.id JOIN names n ON n.id = c.name_id
         )
         SELECT t.path, {VERSION_COLUMNS} FROM tree t
         JOIN versions v ON v.path_id = t.id JOIN spans s ON s.version_id = v.id
         WHERE s.first_archive <= ?1 AND s.last_archive >= ?1 AND (?4 OR t.id != ?2)
         ORDER BY t.path"
    ))?;
    let mut rows = statement.query(params![archive, start, start_path, include_start])?;
    while let Some(row) = rows.next()? {
        visit(item(row.get(0)?, row, 1, &strings)?)?;
    }
    Ok(())
}

/// Metadata of `path` in `archive`.
pub(super) fn entry(
    connection: &Connection,
    archive: i64,
    path: &str,
) -> Result<Option<ArchiveItem>> {
    require_current(connection)?;
    let Some(node) = resolve(connection, path)?.filter(|node| *node != ROOT) else {
        return Ok(None);
    };
    let strings = Strings::load(connection)?;
    connection
        .query_row(&entry_sql(), params![node, archive], |row| {
            item(path.to_owned(), row, 0, &strings)
        })
        .optional()
        .map_err(Into::into)
}

/// One distinct metadata of a path and the archive span holding it.
pub(super) struct PathSpan {
    pub kind: FileType,
    pub size: u64,
    pub mtime: Option<DateTime<Utc>>,
    pub mode: Option<String>,
    pub link_target: Option<String>,
    pub first_archive: i64,
    pub last_archive: i64,
}

pub(super) fn path_spans(connection: &Connection, path: &str) -> Result<Vec<PathSpan>> {
    require_current(connection)?;
    let Some(node) = resolve(connection, path)?.filter(|node| *node != ROOT) else {
        return Ok(Vec::new());
    };
    let strings = Strings::load(connection)?;
    let mut statement = connection.prepare(PATH_SPANS_SQL)?;
    let rows = statement.query_map([node], |row| {
        let size: i64 = row.get(1)?;
        Ok(PathSpan {
            kind: file_type(row.get(0)?),
            size: size.max(0) as u64,
            mtime: mtime(row.get_ref(2)?, 2)?,
            mode: strings.get(row.get(3)?),
            link_target: row.get(4)?,
            first_archive: row.get(5)?,
            last_archive: row.get(6)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

/// Archive scope of a search, in result order.
pub(super) struct SearchArchive {
    pub id: i64,
    pub name: String,
}

/// Search entry names; a query with a slash also has to occur in the path.
///
/// Results are ordered by `archives` and then by path. Counting stops after
/// `count_bound + 1` results; returns the page and the number counted.
pub(super) fn search(
    connection: &Connection,
    query: &str,
    archives: &[SearchArchive],
    page: Range<usize>,
    count_bound: usize,
) -> Result<(Vec<SearchResult>, usize)> {
    require_current(connection)?;
    let path_filter = query
        .contains('/')
        .then(|| query.trim_matches('/').to_lowercase());
    let needle = query
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("");
    if needle.is_empty() || archives.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let single = (archives.len() == 1).then(|| archives[0].id);
    // Only fixed SQL fragments are concatenated; the query is always bound.
    let (source, pattern) = if needle.chars().count() >= 3 {
        (
            "FROM names_fts JOIN names n ON n.id = names_fts.rowid WHERE names_fts MATCH ?1",
            format!("\"{}\"", needle.replace('"', "\"\"")),
        )
    } else {
        (
            "FROM names n WHERE n.name LIKE ?1 ESCAPE '\\'",
            format!("%{}%", escape_like(needle)),
        )
    };
    let mut statement = connection.prepare(&format!(
        "SELECT p.parent_id, m.name, v.type, v.size, v.mtime, s.first_archive, s.last_archive
         FROM (SELECT n.id, n.name {source}) m
         JOIN paths p ON p.name_id = m.id
         JOIN versions v ON v.path_id = p.id JOIN spans s ON s.version_id = v.id
         WHERE ?2 IS NULL OR (s.first_archive <= ?2 AND s.last_archive >= ?2)"
    ))?;
    /// A matching version; full paths are built only for the page.
    struct Hit {
        parent: Rc<str>,
        name: Rc<str>,
        kind: FileType,
        size: u64,
        mtime: Option<DateTime<Utc>>,
        first: i64,
        last: i64,
    }
    let mut paths = PathNames::new();
    let mut parents: HashMap<i64, Rc<str>> = HashMap::new();
    let mut names: HashMap<String, Rc<str>> = HashMap::new();
    let mut hits = Vec::new();
    let mut rows = statement.query(params![pattern, single])?;
    while let Some(row) = rows.next()? {
        let parent_id: i64 = row.get(0)?;
        let parent = match parents.get(&parent_id) {
            Some(parent) => parent.clone(),
            None => {
                let parent: Rc<str> = paths.path(connection, parent_id)?.into();
                parents.insert(parent_id, parent.clone());
                parent
            }
        };
        let name = row.get_ref(1)?.as_str()?;
        if let Some(filter) = &path_filter {
            if !join_path(&parent, name)
                .to_lowercase()
                .contains(filter.as_str())
            {
                continue;
            }
        }
        let name = match names.get(name) {
            Some(name) => name.clone(),
            None => {
                let shared: Rc<str> = name.into();
                names.insert(name.to_owned(), shared.clone());
                shared
            }
        };
        ensure!(
            hits.len() < MAX_SEARCH_HITS,
            "the search matches too many entries; use a longer query"
        );
        let size: i64 = row.get(3)?;
        hits.push(Hit {
            parent,
            name,
            kind: file_type(row.get(2)?),
            size: size.max(0) as u64,
            mtime: mtime(row.get_ref(4)?, 4)?,
            first: row.get(5)?,
            last: row.get(6)?,
        });
    }
    hits.sort_by(|a, b| path_order(&a.parent, &a.name, &b.parent, &b.name));
    let mut results = Vec::new();
    let mut counted = 0;
    'archives: for archive in archives {
        for hit in hits
            .iter()
            .filter(|hit| hit.first <= archive.id && archive.id <= hit.last)
        {
            if page.contains(&counted) {
                results.push(SearchResult {
                    snapshot: archive.name.clone(),
                    path: join_path(&hit.parent, &hit.name),
                    kind: hit.kind,
                    size: hit.size,
                    mtime: hit.mtime,
                });
            }
            counted += 1;
            if counted > count_bound {
                break 'archives;
            }
        }
    }
    Ok((results, counted))
}

fn join_path(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_owned()
    } else {
        format!("{parent}/{name}")
    }
}

/// Byte order of the joined paths, without joining them.
fn path_order(parent_a: &str, name_a: &str, parent_b: &str, name_b: &str) -> Ordering {
    fn bytes<'a>(parent: &'a str, name: &'a str) -> impl Iterator<Item = u8> + 'a {
        let separator: &[u8] = if parent.is_empty() { b"" } else { b"/" };
        parent
            .bytes()
            .chain(separator.iter().copied())
            .chain(name.bytes())
    }
    bytes(parent_a, name_a).cmp(bytes(parent_b, name_b))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Value {
    kind: i64,
    size: i64,
    mtime: Mtime,
    mode: Option<i64>,
    uid: Option<i64>,
    gid: Option<i64>,
    user: Option<i64>,
    group: Option<i64>,
    link_target: Option<String>,
    health: Option<i64>,
}

/// Writes the entries of one archive at a time, newest archive last.
pub(super) struct Importer {
    names: HashMap<String, i64>,
    strings: HashMap<String, i64>,
    /// Components and nodes of the last parent directory, which the next
    /// entry of a depth-first listing usually shares.
    chain: Vec<(String, i64)>,
    archive: i64,
    previous: Option<i64>,
    seen: HashSet<i64>,
}

impl Importer {
    pub(super) fn new() -> Self {
        Self {
            names: HashMap::new(),
            strings: HashMap::new(),
            chain: Vec::new(),
            archive: 0,
            previous: None,
            seen: HashSet::new(),
        }
    }

    /// Start importing `archive`, which must be the newest archive row.
    pub(super) fn begin_archive(&mut self, connection: &Connection, archive: i64) -> Result<()> {
        let (newest, previous): (Option<i64>, Option<i64>) = connection.query_row(
            "SELECT (SELECT max(id) FROM archives), (SELECT max(id) FROM archives WHERE id < ?1)",
            [archive],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        ensure!(
            newest == Some(archive),
            "an archive can only be imported after the archives before it"
        );
        self.archive = archive;
        self.previous = previous;
        self.seen.clear();
        Ok(())
    }

    /// Insert one batch inside `transaction`. A failed batch rolls back ids
    /// the caches may already hold, so they are dropped and the archive has
    /// to be started again.
    pub(super) fn insert(
        &mut self,
        transaction: &Transaction<'_>,
        items: &[ArchiveItem],
    ) -> Result<()> {
        let result = self.insert_batch(transaction, items);
        if result.is_err() {
            self.names.clear();
            self.strings.clear();
            self.chain.clear();
            self.archive = 0;
        }
        result
    }

    fn insert_batch(&mut self, transaction: &Transaction<'_>, items: &[ArchiveItem]) -> Result<()> {
        ensure!(self.archive != 0, "no archive import was started");
        let mut versions = Vec::with_capacity(items.len());
        for item in items {
            let path = self.path(transaction, &item.path)?;
            ensure!(
                self.seen.insert(path),
                "the archive lists the same path twice"
            );
            let value = Value {
                kind: type_code(item.kind),
                size: i64::try_from(item.size).unwrap_or(i64::MAX),
                mtime: Mtime::new(item.mtime),
                mode: self.string(transaction, item.mode.as_deref())?,
                uid: item.uid.map(i64::from),
                gid: item.gid.map(i64::from),
                user: self.string(transaction, item.user.as_deref())?,
                group: self.string(transaction, item.group.as_deref())?,
                link_target: item.link_target.clone(),
                health: self.string(transaction, item.health.as_deref())?,
            };
            versions.push(version(transaction, path, &value)?);
        }
        add_to_spans(transaction, self.archive, self.previous, &versions)
    }

    fn path(&mut self, transaction: &Transaction<'_>, path: &str) -> Result<i64> {
        let mut parts: Vec<&str> = path.split('/').collect();
        let leaf = parts.pop().unwrap_or_default();
        let shared = self
            .chain
            .iter()
            .zip(&parts)
            .take_while(|((name, _), part)| name == **part)
            .count();
        self.chain.truncate(shared);
        let mut parent = self.chain.last().map_or(ROOT, |(_, node)| *node);
        for part in &parts[shared..] {
            parent = self.child(transaction, parent, part)?;
            self.chain.push(((*part).to_owned(), parent));
        }
        self.child(transaction, parent, leaf)
    }

    fn child(&mut self, transaction: &Transaction<'_>, parent: i64, name: &str) -> Result<i64> {
        let name = self.name(transaction, name)?;
        if let Some(node) = transaction
            .prepare_cached(CHILD_ID_SQL)?
            .query_row(params![parent, name], |row| row.get(0))
            .optional()?
        {
            return Ok(node);
        }
        transaction
            .prepare_cached("INSERT INTO paths(parent_id, name_id) VALUES (?1, ?2)")?
            .execute(params![parent, name])?;
        Ok(transaction.last_insert_rowid())
    }

    fn name(&mut self, transaction: &Transaction<'_>, name: &str) -> Result<i64> {
        if let Some(id) = self.names.get(name) {
            return Ok(*id);
        }
        let id = match transaction
            .prepare_cached(NAME_ID_SQL)?
            .query_row([name], |row| row.get(0))
            .optional()?
        {
            Some(id) => id,
            None => {
                transaction
                    .prepare_cached("INSERT INTO names(name) VALUES (?1)")?
                    .execute([name])?;
                transaction.last_insert_rowid()
            }
        };
        if self.names.len() >= MAX_CACHED_NAMES {
            self.names.clear();
        }
        self.names.insert(name.to_owned(), id);
        Ok(id)
    }

    fn string(
        &mut self,
        transaction: &Transaction<'_>,
        value: Option<&str>,
    ) -> Result<Option<i64>> {
        let Some(value) = value else { return Ok(None) };
        if let Some(id) = self.strings.get(value) {
            return Ok(Some(*id));
        }
        let id = match transaction
            .prepare_cached("SELECT id FROM strings WHERE value = ?1")?
            .query_row([value], |row| row.get(0))
            .optional()?
        {
            Some(id) => id,
            None => {
                transaction
                    .prepare_cached("INSERT INTO strings(value) VALUES (?1)")?
                    .execute([value])?;
                transaction.last_insert_rowid()
            }
        };
        if self.strings.len() >= MAX_CACHED_STRINGS {
            self.strings.clear();
        }
        self.strings.insert(value.to_owned(), id);
        Ok(Some(id))
    }
}

/// The version of `path` with exactly `value`, created when new.
fn version(transaction: &Transaction<'_>, path: i64, value: &Value) -> Result<i64> {
    {
        let mut query = transaction.prepare_cached(VERSION_LOOKUP_SQL)?;
        let mut rows = query.query(params![path, value.size, value.mtime.sql()])?;
        while let Some(row) = rows.next()? {
            let candidate = Value {
                kind: row.get(1)?,
                size: value.size,
                mtime: value.mtime.clone(),
                mode: row.get(2)?,
                uid: row.get(3)?,
                gid: row.get(4)?,
                user: row.get(5)?,
                group: row.get(6)?,
                link_target: row.get(7)?,
                health: row.get(8)?,
            };
            if candidate == *value {
                return Ok(row.get(0)?);
            }
        }
    }
    transaction
        .prepare_cached(
            "INSERT INTO versions(path_id, type, size, mtime, mode_id, uid, gid, user_id,
                                  group_id, link_target, health_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?
        .execute(params![
            path,
            value.kind,
            value.size,
            value.mtime.sql(),
            value.mode,
            value.uid,
            value.gid,
            value.user,
            value.group,
            value.link_target,
            value.health
        ])?;
    Ok(transaction.last_insert_rowid())
}

/// Add `archive` to the spans of `versions`: extend the spans ending at the
/// previous archive, open new ones for the rest.
fn add_to_spans(
    transaction: &Transaction<'_>,
    archive: i64,
    previous: Option<i64>,
    versions: &[i64],
) -> Result<()> {
    for chunk in versions.chunks(SPAN_CHUNK) {
        let mut values = vec![SqlValue::Integer(archive)];
        values.extend(chunk.iter().map(|id| SqlValue::Integer(*id)));
        if let Some(previous) = previous {
            let mut parameters = vec![SqlValue::Integer(archive), SqlValue::Integer(previous)];
            parameters.extend(chunk.iter().map(|id| SqlValue::Integer(*id)));
            transaction
                .prepare_cached(&extend_spans_sql(chunk.len()))?
                .execute(params_from_iter(parameters))?;
        }
        transaction
            .prepare_cached(&open_spans_sql(chunk.len()))?
            .execute(params_from_iter(values))?;
    }
    Ok(())
}

/// Remove `archive` and everything only it held.
pub(super) fn remove_archive(connection: &mut Connection, archive: i64) -> Result<()> {
    let transaction = connection.transaction()?;
    let (previous, next): (Option<i64>, Option<i64>) = transaction.query_row(
        "SELECT (SELECT max(id) FROM archives WHERE id < ?1),
                (SELECT min(id) FROM archives WHERE id > ?1)",
        [archive],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let orphans = {
        let mut statement = transaction.prepare(
            "SELECT version_id FROM spans WHERE first_archive = ?1 AND last_archive = ?1",
        )?;
        statement
            .query_map([archive], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    transaction.execute(
        "DELETE FROM spans WHERE first_archive = ?1 AND last_archive = ?1",
        [archive],
    )?;
    if let Some(previous) = previous {
        transaction.execute(
            "UPDATE spans SET last_archive = ?2 WHERE last_archive = ?1 AND first_archive < ?1",
            params![archive, previous],
        )?;
    }
    if let Some(next) = next {
        transaction.execute(
            "UPDATE spans SET first_archive = ?2 WHERE first_archive = ?1 AND last_archive > ?1",
            params![archive, next],
        )?;
    }
    transaction.execute("DELETE FROM archives WHERE id = ?1", [archive])?;
    remove_orphans(&transaction, orphans)?;
    transaction.commit()?;
    Ok(())
}

/// Delete versions without spans, then paths and names nothing refers to.
fn remove_orphans(transaction: &Transaction<'_>, versions: Vec<i64>) -> Result<()> {
    let mut paths = Vec::new();
    for version in versions {
        let path: Option<i64> = transaction
            .prepare_cached(
                "DELETE FROM versions WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM spans WHERE version_id = ?1)
                 RETURNING path_id",
            )?
            .query_row([version], |row| row.get(0))
            .optional()?;
        paths.extend(path);
    }
    while let Some(path) = paths.pop() {
        if path == ROOT {
            continue;
        }
        let removed: Option<(i64, i64)> = transaction
            .prepare_cached(
                "DELETE FROM paths WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM versions WHERE path_id = ?1)
                 AND NOT EXISTS (SELECT 1 FROM paths WHERE parent_id = ?1)
                 RETURNING parent_id, name_id",
            )?
            .query_row([path], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        if let Some((parent, name)) = removed {
            transaction
                .prepare_cached(
                    "DELETE FROM names WHERE id = ?1
                     AND NOT EXISTS (SELECT 1 FROM paths WHERE name_id = ?1)",
                )?
                .execute([name])?;
            paths.push(parent);
        }
    }
    Ok(())
}

/// Remove every archive and file entry; jobs and metadata remain.
pub(super) fn clear(connection: &mut Connection) -> Result<()> {
    let transaction = connection.transaction()?;
    transaction.execute_batch(
        "DELETE FROM spans;
         DELETE FROM versions;
         DELETE FROM paths;
         DELETE FROM names;
         DELETE FROM archives;",
    )?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use crate::index::test_support;

    fn plan(connection: &Connection, sql: &str) -> Vec<String> {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let parameters = vec![SqlValue::Integer(1); statement.parameter_count()];
        statement
            .query_map(params_from_iter(parameters), |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn lookups_and_imports_use_indexes_instead_of_scanning_entries() {
        let temp = tempfile::tempdir().unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        // Realistic table shapes, so ANALYZE statistics do not favour scans.
        let items: Vec<_> = (0..500)
            .map(|i| test_support::item(&format!("home/example/f-{i}"), FileType::File, i, 0))
            .collect();
        for day in 1..=5 {
            test_support::archive(&index, &format!("a-{day:02}"), day, &items);
        }
        let connection = index.connect().unwrap();
        for analyzed in [false, true] {
            if analyzed {
                connection.execute_batch("ANALYZE").unwrap();
            }
            for sql in [
                NAME_ID_SQL.to_owned(),
                CHILD_ID_SQL.to_owned(),
                directory_sql(),
                entry_sql(),
                PATH_SPANS_SQL.to_owned(),
                VERSION_LOOKUP_SQL.to_owned(),
                extend_spans_sql(3),
                open_spans_sql(3),
            ] {
                let steps = plan(&connection, &sql);
                assert!(
                    steps.iter().all(|step| ![
                        "SCAN p",
                        "SCAN v",
                        "SCAN s",
                        "SCAN n",
                        "SCAN paths",
                        "SCAN versions",
                        "SCAN spans",
                        "SCAN names"
                    ]
                    .iter()
                    .any(|scan| step.starts_with(scan))),
                    "analyzed={analyzed}: {sql}: {steps:?}"
                );
            }
        }
    }
}
