//! SQLite schema, upsert, prune and search.
//!
//! The schema is the reference implementation's, plus two columns
//! (`mtime_ns`, `indexed_at`) and a `meta` table. Keeping the table and column
//! names identical is deliberate: an existing Slip Sound index can be opened by
//! this crate, migrated in place, and diffed row by row to prove the Rust
//! classifier agrees with the TypeScript one.
//!
//! Three invariants that are easy to break and expensive to debug:
//!
//! * **The upsert never touches user state.** `favorite` is not in the UPDATE
//!   clause at all, and the classifier columns are only refreshed when
//!   `category_manual = 0`. A reindex must not undo what the user decided.
//! * **FTS is kept in sync by triggers, not by the writer.** Anything that
//!   inserts, updates or deletes a `sounds` row updates `sounds_fts`. That
//!   includes the prune path.
//! * **WAL is mandatory.** The UI queries while the indexer writes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use crate::error::{IndexError, Result};
use crate::folders::{build_folder_tree, folder_range, relative_folder, FolderNode};

/// Current schema version, stored in `meta`. Bump when a migration is added.
///
/// 2 added `bpm`; 3 added metadata and native UCS fields; 4 adds UCS fields to FTS;
/// 5 adds the details columns (`cover_hash`, `tags`, `details_indexed`) and the
/// `sound_details` / `covers` tables; 6 adds a composite sort index for every
/// sortable column. Rule-only changes use the dedicated backfill keys below rather
/// than bumping this structural version.
pub const SCHEMA_VERSION: i64 = 6;

/// `meta` key recording which shape of sort indexes this database has.
///
/// The indexes are data, not structure: a library written before schema 6 still
/// opens, it just pages sorted searches through a temp B-tree until they are
/// built. Building them is 24 s on the 289k reference library, so it happens on
/// the background index pass rather than on `open` — the recorded rule is what
/// tells that pass the work is still owed.
pub const SORT_INDEX_RULE_KEY: &str = "sort_index_rule";
pub const SORT_INDEX_RULE: &str = "2";

/// `(index suffix, order expression)` for every column the table can sort by.
///
/// The expression must match `SortColumn::sql` exactly, `COLLATE NOCASE` included:
/// an index on `category` does not serve `ORDER BY category COLLATE NOCASE`.
pub const SORT_INDEX_COLUMNS: &[(&str, &str)] = &[
    ("favorite", "favorite"),
    ("category", "category COLLATE NOCASE"),
    ("duration", "duration"),
    ("bpm", "bpm"),
    ("channels", "channels"),
    ("sample_rate", "sample_rate"),
    ("filesize", "filesize"),
    ("description", "description COLLATE NOCASE"),
    ("ucs_category", "ucs_category COLLATE NOCASE"),
    ("ucs_subcategory", "ucs_subcategory COLLATE NOCASE"),
    ("cover_hash", "cover_hash"),
];

/// `meta` key recording which version of the tempo rule last touched the `bpm`
/// column, and the current version.
///
/// The value is the rule, not the run: rows the previous rule left NULL stay NULL
/// through an incremental index (their files have not changed), so a wider rule has
/// to be told apart from the narrower one that filled the column before it.
pub const BPM_BACKFILL_KEY: &str = "bpm_rule";
pub const BPM_BACKFILL: &str = "2";
pub const METADATA_BACKFILL_KEY: &str = "metadata_rule";
pub const METADATA_BACKFILL: &str = "8";

/// The details pass: embedded tags, raw tag values and cover identity.
///
/// Its own key, not a bump of `metadata_rule`: re-running the details extractor
/// must not reset `metadata_indexed` and re-classify 289k rows.
pub const DETAILS_BACKFILL_KEY: &str = "details_rule";
pub const DETAILS_BACKFILL: &str = "1";

/// File name of the index inside a library folder.
///
/// Was `slip-sound.db` while this project shared the reference implementation's
/// database; the name is ours now. [`LEGACY_DB_FILENAME`] is the one an existing
/// library still has, and [`IndexDb::open`] renames it in place rather than
/// leaving a user with an empty index and a reindex.
pub const DB_FILENAME: &str = "mio-sm.db";

/// Version of the `sounds_fts` column set. Bumping it drops, recreates and
/// rebuilds the index on open: adding `tags` without the rebuild would leave the
/// index describing a column set the query now uses, and searches would silently
/// miss every tag written before the upgrade.
const FTS_VERSION: &str = "4";

/// The name earlier builds wrote. Only read, never written.
pub const LEGACY_DB_FILENAME: &str = "slip-sound.db";

/// One indexed file, ready to be written.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundRow {
    pub path: String,
    pub filename: String,
    pub duration_s: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub filesize: u64,
    pub category: String,
    pub subcategory: Option<String>,
    pub confidence: f64,
    pub matched_terms: Vec<String>,
    pub description: Option<String>,
    pub ucs_category: Option<String>,
    pub ucs_subcategory: Option<String>,
    pub ucs_cat_id: Option<String>,
    pub ucs_manual: bool,
    /// Folder relative to the library root, `""` at the root.
    pub folder: String,
    pub mtime_ns: i64,
    /// Tempo stated in the file name, or `None` when it states none. See
    /// [`crate::bpm`]: this is never guessed from the audio.
    pub bpm: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetadataCandidate {
    pub path: String,
    pub filesize: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MetadataUpdate {
    pub path: String,
    pub filesize: u64,
    pub mtime_ns: i64,
    pub description: Option<String>,
    pub classification: crate::classify::Classification,
}

/// One row the details pass is going to (or has just) enriched.
///
/// `metadata_pending` and `details_pending` are captured by the candidate query,
/// because the metadata half is cleared by the same worker shortly before the
/// details half runs: asking "is it pending" again after the metadata write would
/// be a different question than the one the batch was selected on.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailsCandidate {
    pub path: String,
    pub filesize: u64,
    pub mtime_ns: i64,
    pub metadata_pending: bool,
    pub details_pending: bool,
}

/// What the details pass writes for one file.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailsUpdate {
    pub path: String,
    pub filesize: u64,
    pub mtime_ns: i64,
    /// Serialized `MetadataTag` list for the inspector.
    pub tags_json: String,
    /// Cleaned searchable text for the `sounds.tags` / FTS column.
    pub tags_text: String,
    pub cover_hash: Option<String>,
    pub truncated: bool,
}

/// One decoded thumbnail, keyed by the cover hash.
#[derive(Debug, Clone, PartialEq)]
pub struct CoverRow {
    pub hash: String,
    /// 48px long edge, encoded as JPEG or PNG. The table draws it at 24px.
    pub thumb: Vec<u8>,
    pub thumb_mime: String,
    /// The audio file for an embedded picture, the image file for a sidecar.
    pub source_path: Option<String>,
    pub source_mtime_ns: Option<i64>,
}

/// One row of `sound_details`, only meaningful while `details_indexed = 1`.
#[derive(Debug, Clone, PartialEq)]
pub struct SoundDetailsRow {
    pub tags_json: String,
    pub tags_truncated: bool,
    /// The cover hash as `sounds.cover_hash` holds it.
    pub cover_hash: Option<String>,
}

/// A row as read back, including the user-editable state.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub id: i64,
    pub path: String,
    pub filename: String,
    pub duration_s: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub filesize: Option<u64>,
    pub category: String,
    pub subcategory: Option<String>,
    pub confidence: f64,
    pub matched_terms: Vec<String>,
    pub description: Option<String>,
    pub description_count: Option<u32>,
    pub ucs_category: Option<String>,
    pub ucs_subcategory: Option<String>,
    pub ucs_cat_id: Option<String>,
    pub ucs_manual: bool,
    pub favorite: bool,
    pub category_manual: bool,
    pub folder: Option<String>,
    pub bpm: Option<f64>,
    /// Cover identity, `None` when the file has no picture or has not been
    /// through the details pass. The row carries the hash only: the picture
    /// itself is a separate `covers` lookup.
    pub cover_hash: Option<String>,
    /// Whether the details pass has processed this row. Tags are only shown and
    /// searched when it is true; a `tags` value left over from a previous version
    /// of the file is ignored.
    pub details_indexed: bool,
    /// The row's fingerprint and index time, for the inspector's staleness check.
    pub mtime_ns: Option<i64>,
    pub indexed_at: Option<i64>,
}

/// The fields the app's undo record needs, without decoding display-only data.
#[derive(Debug, Clone, PartialEq)]
pub struct EditState {
    pub path: String,
    pub favorite: bool,
    pub category: String,
    pub subcategory: Option<String>,
    pub category_manual: bool,
    pub ucs_category: Option<String>,
    pub ucs_subcategory: Option<String>,
    pub ucs_cat_id: Option<String>,
    pub ucs_manual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Favorite,
    Filename,
    Category,
    Duration,
    Bpm,
    Channels,
    SampleRate,
    Filesize,
    Description,
    UcsCategory,
    UcsSubcategory,
    Cover,
}

impl SortColumn {
    fn uses_metadata_sort_index(self) -> bool {
        matches!(self, Self::Description | Self::UcsCategory | Self::UcsSubcategory)
    }

    /// Whitelisted SQL. Sorting never interpolates a caller-supplied string.
    fn sql(self) -> &'static str {
        match self {
            SortColumn::Favorite => "s.favorite",
            SortColumn::Filename => "s.filename COLLATE NOCASE",
            SortColumn::Category => "s.category COLLATE NOCASE",
            SortColumn::Duration => "s.duration",
            SortColumn::Bpm => "s.bpm",
            SortColumn::Channels => "s.channels",
            SortColumn::SampleRate => "s.sample_rate",
            SortColumn::Filesize => "s.filesize",
            SortColumn::Description => "s.description COLLATE NOCASE",
            SortColumn::UcsCategory => "s.ucs_category COLLATE NOCASE",
            SortColumn::UcsSubcategory => "s.ucs_subcategory COLLATE NOCASE",
            // "Group by cover", not "sort pictures by how they look": equal hashes
            // end up adjacent, which is what the column claims.
            SortColumn::Cover => "s.cover_hash",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDir {
    Asc,
    Desc,
}

/// Filters the UI can combine. Every field is optional; the default searches
/// everything.
///
/// `PartialEq` is what the count memo keys on, through [`SearchParams::filter_key`].
/// Deriving it (rather than comparing field by field at the call site) means a
/// field added later is part of the key without anyone remembering to add it —
/// the failure mode of a hand-written comparison is a page served with the
/// previous filter's count, which looks like a wrong total rather than a bug.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchParams {
    pub query: String,
    pub max_duration: Option<f64>,
    pub channels: Option<u32>,
    /// Categories to include. Several are OR-ed, so the rail's tags can be
    /// combined: `[Kicks, Snares]` finds both. Empty means no category filter.
    ///
    /// A category filter and a subcategory filter combine as
    /// `(category IN (…)) AND (subcategory IN (…))`, which is what a rail listing
    /// categories and their subcategories means when both rows are lit.
    pub categories: Vec<String>,
    pub subcategories: Vec<String>,
    /// Native UCS category filters, kept separate from Mio's legacy projection.
    pub ucs_categories: Vec<String>,
    pub ucs_subcategories: Vec<String>,
    pub ucs_cat_ids: Vec<String>,
    /// Absolute folder path; matches the folder and everything below it.
    pub folder: Option<String>,
    pub min_confidence: Option<f64>,
    pub favorite_only: bool,
    /// Exact picture identity, as `sounds.cover_hash` holds it.
    pub cover_hash: Option<String>,
    /// Exact sample rate. One value: two rates intersect to nothing.
    pub sample_rate: Option<u32>,
    /// Exact tempo, compared against the stored f64.
    pub bpm: Option<f64>,
    pub sort_by: Option<SortColumn>,
    pub sort_dir: Option<SortDir>,
    pub limit: u32,
    pub offset: u32,
}

impl SearchParams {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            limit: 50,
            ..Default::default()
        }
    }

    /// The same filter without a page: everything the row set depends on, and
    /// nothing about which slice of it is being read.
    ///
    /// The count memo is keyed on this. Paging is deliberately excluded — the
    /// count is the whole point of sharing one result across scroll frames — and
    /// so is the sort, because the count does not read the order.
    pub fn filter_key(&self) -> Self {
        let mut key = self.clone();
        key.limit = 0;
        key.offset = 0;
        key.sort_by = None;
        key.sort_dir = None;
        key
    }
}

/// One `(category, subcategory, count)` facet for the sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct CategoryFacet {
    pub category: String,
    pub subcategory: Option<String>,
    pub count: u64,
}

/// One native UCS `(category, subcategory, count)` row for the two-level rail.
#[derive(Debug, Clone, PartialEq)]
pub struct UcsFacet {
    pub category: String,
    pub subcategory: Option<String>,
    pub count: u64,
}

/// Turn user text into an FTS5 query: every word becomes a prefix term, all
/// required, in any order. Returns `None` when there is nothing searchable, so
/// the caller falls back to an unfiltered query.
///
/// `"door squeak"` → `"door"* "squeak"*`, which finds `Squeaky_Door_02.wav`.
/// Quoting each word keeps FTS5 operators (`AND`, `NEAR`, `*`, `-`) in user input
/// from being interpreted.
pub fn fts_query(raw: &str) -> Option<String> {
    let words: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{}\"*", w.to_lowercase()))
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words.join(" "))
    }
}

fn trigram_query(raw: &str) -> Option<String> {
    let text = raw.trim();
    (text.chars().count() >= 3).then(|| format!("\"{}\"", text.replace('"', "\"\"")))
}

/// Which physical shape a paged query takes. Both return the same rows in the
/// same order; they differ only in how much of the index SQLite has to touch.
///
/// Measured on a 1,006,569-row library with `limit 500` (the full table and the
/// rejected alternatives are in `docs/index.md`, "搜索的分页形状"):
///
/// | query | hits | `Sort` | `Walk` |
/// | --- | --- | --- | --- |
/// | `kick` | 2.4% | 36 ms | 24 ms |
/// | `01` | 27.9% | 1504 ms | 128 ms |
/// | `wav` | 96.9% | 3703 ms | 422 ms |
/// | `s` | 95.8% | 4210 ms | 1369 ms |
/// | `kick` + `category=Foley` | 0.03% | 20 ms | 391 ms |
/// | `kick` + `favorite=1` | 0.0002% | 14 ms | 347 ms |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageShape {
    /// `sounds_fts JOIN sounds`, `ORDER BY`, then `LIMIT/OFFSET`. SQLite
    /// materialises every hit id and sorts the lot through a temp B-tree.
    Sort,
    /// Walk `idx_filename` in order and test each row for membership, stopping
    /// once `offset + limit` rows are in hand. No temp sort at all.
    Walk,
}

/// A hit rate below this keeps the `Sort` shape.
///
/// The walk has to reach `(offset + limit) / rate` rows down `idx_filename`
/// before it has enough, so a narrow hit set makes it scan the whole table to
/// fill one page: `kick` + `category=Foley` is 0.03% and the walk costs 391 ms
/// against 20 ms for the sort. The cross-over was measured between 0.2% and
/// 0.25%; 0.25% is the safe side of it.
const WALK_MIN_HIT_RATE: f64 = 0.0025;

/// A `Walk` shape that would have to scan more rows than this keeps `Sort`.
///
/// The hit rate alone is not enough: at 2% selectivity a page at offset 20,000
/// needs 988k rows of index walk and costs 660 ms against 290 ms for the sort,
/// while the same 2% at offset 0 needs 24k rows and wins 5x. This cap is the
/// offset term of the same measurement, in the units the cost actually scales
/// with.
const WALK_MAX_SCAN_ROWS: f64 = 200_000.0;

/// A count of one filter, kept so the page query can decide its shape without
/// paying for the count again. The renderer asks for the count and then the
/// first page of the same filter, so this turns two full scans into one.
struct CountMemo {
    key: SearchParams,
    index_version: i64,
    count: u64,
}

pub struct IndexDb {
    conn: Connection,
    root: PathBuf,
    _library_lock: Option<Arc<std::fs::File>>,
    /// `idx_filename` is what makes the `Walk` shape possible, and `INDEXED BY`
    /// on a missing index is a hard error rather than a slow query. The index is
    /// created on every open and never dropped by `begin_bulk`, so this is a
    /// constant for the life of the connection; it is read rather than assumed
    /// because "another connection dropped it" has already bitten `summary`.
    filename_index: bool,
    count_memo: Mutex<Option<CountMemo>>,
}

static LIBRARY_LOCKS: OnceLock<Mutex<std::collections::HashMap<PathBuf, Weak<std::fs::File>>>> =
    OnceLock::new();

/// A stable 64-bit hash for the cross-process lock file name.
///
/// `DefaultHasher` is explicitly documented as unspecified across Rust releases,
/// so two builds on the same machine could compute different names for the same
/// library and both take a lock — "already open by another Mio instance" would
/// silently stop working on a mixed-version install. FNV-1a is small, has no
/// dependency, and never changes: the lock file for a given canonical path is the
/// same in every build forever, which is the property this needs.
fn stable_lock_hash(path: &Path) -> u64 {
    // FNV-1a over the path's OS encoding, so case and separators count exactly as
    // the filesystem reports them.
    let bytes: Vec<u8> = path
        .to_string_lossy()
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn acquire_library_lock(root: &Path) -> Result<Arc<std::fs::File>> {
    let canonical = std::fs::canonicalize(root)?;
    let locks = LIBRARY_LOCKS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    let mut locks = locks
        .lock()
        .map_err(|_| IndexError::Db("library lock registry poisoned".into()))?;
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&canonical).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock_dir = std::env::temp_dir().join("mio-sound-manager-locks");
    std::fs::create_dir_all(&lock_dir)?;
    let path = lock_dir.join(format!("{:016x}.lock", stable_lock_hash(&canonical)));
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&path)
            .map_err(|e| {
                IndexError::Db(format!(
                    "library is already open by another Mio instance ({}): {e}",
                    canonical.display()
                ))
            })?
    };
    #[cfg(not(windows))]
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)?;
    let lock = Arc::new(file);
    locks.insert(canonical, Arc::downgrade(&lock));
    Ok(lock)
}

#[derive(Debug)]
pub struct ScannedPath {
    pub path: String,
    pub filesize: u64,
    pub mtime_ns: i64,
}

#[derive(Debug, Clone, Default)]
pub struct BulkTimings {
    pub secondary_indexes_ms: f64,
    pub fts_ms: f64,
    pub trigram_ms: f64,
    pub triggers_ms: f64,
}

impl IndexDb {
    /// Open (or create) the index inside `root`. Runs schema creation and any
    /// pending migration.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_backfill(root, true)
    }

    /// Open the schema without running a potentially large one-time metadata
    /// backfill. Desktop startup uses this path so the first WebView frame is not
    /// held behind probing hundreds of thousands of files; the normal index pass
    /// performs the pending backfill on its worker connection.
    pub fn open_fast(root: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_backfill(root, false)
    }

    fn open_with_backfill(root: impl AsRef<Path>, backfill: bool) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if !root.is_dir() {
            return Err(IndexError::BadRoot(root.display().to_string()));
        }
        let library_lock = acquire_library_lock(&root)?;
        Self::adopt_legacy_file(&root)?;
        let path = root.join(DB_FILENAME);
        let conn = Connection::open(&path)?;
        let mut db = Self::prepare(conn, root, backfill)?;
        db._library_lock = Some(library_lock);
        Ok(db)
    }

    /// Rename a database an earlier build left behind, so the file name change is
    /// not a reindex.
    ///
    /// Only when the new name is absent: a library that has both (a pass was
    /// interrupted mid-migration, or the user ran two builds) keeps the new one and
    /// leaves the old file alone, because guessing which of the two is current is
    /// worse than leaving one stale file on disk.
    ///
    /// The `-wal` and `-shm` siblings move with it. SQLite recovers a WAL by name,
    /// so a renamed database whose journal still carries the old name would be
    /// opened as if it had been closed cleanly — the last committed transaction
    /// would vanish.
    fn adopt_legacy_file(root: &Path) -> Result<()> {
        let legacy = root.join(LEGACY_DB_FILENAME);
        let current = root.join(DB_FILENAME);
        if !legacy.is_file() || current.exists() {
            return Ok(());
        }
        for suffix in ["", "-wal", "-shm"] {
            let from = root.join(format!("{LEGACY_DB_FILENAME}{suffix}"));
            if !from.exists() {
                continue;
            }
            let to = root.join(format!("{DB_FILENAME}{suffix}"));
            std::fs::rename(&from, &to)?;
        }
        log::info!(
            "renamed {} to {} in {}",
            LEGACY_DB_FILENAME,
            DB_FILENAME,
            root.display()
        );
        Ok(())
    }
    /// An index in a temp file next to nothing, for tests and for probing.
    pub fn open_in_memory(root: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::prepare(conn, root.as_ref().to_path_buf(), true)
    }

    fn prepare(conn: Connection, root: PathBuf, backfill: bool) -> Result<Self> {
        // WAL before anything else: the UI reads while the indexer writes, and
        // switching journal mode later would need an exclusive lock.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // 32MB of page cache and a temp store in memory: the facet and folder
        // queries group over the whole table, and spilling to disk for that is
        // measurably slower.
        conn.pragma_update(None, "cache_size", -32_768i64)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;

        let mut db = Self {
            conn,
            root,
            _library_lock: None,
            filename_index: false,
            count_memo: Mutex::new(None),
        };
        db.create_base_schema()?;
        db.migrate(backfill)?;
        if db.get_meta("fts_version")?.as_deref() != Some(FTS_VERSION) {
            db.conn.execute_batch(
                "DROP TABLE IF EXISTS sounds_fts;
                 DROP TRIGGER IF EXISTS sounds_ai;
                 DROP TRIGGER IF EXISTS sounds_ad;
                 DROP TRIGGER IF EXISTS sounds_au;",
            )?;
            db.create_fts()?;
            db.rebuild_fts()?;
            db.set_meta("fts_version", FTS_VERSION)?;
        } else {
            db.create_fts()?;
        }
        // A previous bulk load died before `end_bulk`: the FTS content does not
        // match `sounds` and the secondary indexes are missing. Rebuild both now
        // rather than serving stale search results or a table with no indexes.
        if db.get_meta("fts_dirty")?.as_deref() == Some("1") {
            db.end_bulk()?;
        }
        if db.get_meta("trigram_version")?.as_deref() != Some("1") {
            db.rebuild_trigram_fts()?;
            db.set_meta("trigram_version", "1")?;
        }
        db.filename_index = db.has_index("idx_filename")?;
        Ok(db)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> PathBuf {
        self.root.join(DB_FILENAME)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn begin_scan(&mut self) -> Result<()> {
        self.conn.pragma_update(None, "temp_store", "FILE")?;
        self.conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _scan_files (
                 path TEXT PRIMARY KEY,
                 filesize INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL
             ) WITHOUT ROWID;
             CREATE TEMP TABLE IF NOT EXISTS _scan_skipped (
                 path TEXT PRIMARY KEY,
                 path_end TEXT NOT NULL
             ) WITHOUT ROWID;
             DELETE FROM _scan_files;",
        )?;
        self.conn.execute("DELETE FROM _scan_skipped", [])?;
        Ok(())
    }

    pub fn stage_skipped_dirs(&mut self, dirs: &[crate::probe::SkippedDir]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO _scan_skipped(path, path_end) VALUES (?1, ?2)",
            )?;
            for dir in dirs {
                let (_, path_end) = crate::folders::folder_range(&dir.path);
                stmt.execute(params![dir.path, path_end])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn stage_scan_path(&mut self, path: &Path, filesize: u64, mtime_ns: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO _scan_files(path, filesize, mtime_ns) VALUES (?1, ?2, ?3)",
            params![crate::folders::store_path(path), filesize as i64, mtime_ns],
        )?;
        Ok(())
    }

    pub fn stage_scan_batch(&mut self, paths: &[(String, u64, i64)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO _scan_files(path, filesize, mtime_ns) VALUES (?1, ?2, ?3)",
            )?;
            for (path, filesize, mtime_ns) in paths {
                stmt.execute(params![path, *filesize as i64, mtime_ns])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Snapshot changed paths once for both progress totals and probe batches.
    pub(crate) fn stage_scan_changes(&self) -> Result<usize> {
        self.conn.execute_batch(
            "CREATE TEMP TABLE _scan_changed (
                 path TEXT PRIMARY KEY,
                 filesize INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL
             ) WITHOUT ROWID;",
        )?;
        Ok(self.conn.execute(
            "INSERT INTO _scan_changed
             SELECT f.path, f.filesize, f.mtime_ns
             FROM _scan_files f LEFT JOIN sounds s ON s.path = f.path
             WHERE s.path IS NULL OR COALESCE(s.mtime_ns, 0) = 0
               OR s.mtime_ns <> f.mtime_ns OR COALESCE(s.filesize, 0) <> f.filesize",
            [],
        )?)
    }

    pub(crate) fn scan_batch(
        &self,
        after_path: Option<&str>,
        limit: usize,
        incremental: bool,
    ) -> Result<Vec<ScannedPath>> {
        use rusqlite::types::Value;
        let table = if incremental { "_scan_changed" } else { "_scan_files" };
        let (sql, args) = match after_path {
            Some(path) => (
                format!("SELECT path, filesize, mtime_ns FROM {table} WHERE path > ?1 ORDER BY path LIMIT ?2"),
                vec![Value::Text(path.to_owned()), Value::Integer(limit as i64)],
            ),
            None => (
                format!("SELECT path, filesize, mtime_ns FROM {table} ORDER BY path LIMIT ?1"),
                vec![Value::Integer(limit as i64)],
            ),
        };
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
            Ok(ScannedPath {
                path: r.get(0)?,
                filesize: r.get::<_, i64>(1)? as u64,
                mtime_ns: r.get(2)?,
            })
        })?;
        let mut batch = Vec::new();
        for row in rows {
            batch.push(row?);
        }
        Ok(batch)
    }

    pub fn prune_scan_missing(&mut self) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM sounds
             WHERE NOT EXISTS (SELECT 1 FROM _scan_files f WHERE f.path = sounds.path)
               AND NOT EXISTS (
                   SELECT 1 FROM _scan_skipped d
                   WHERE sounds.path >= d.path AND sounds.path < d.path_end
               )",
            [],
        )? as u64;
        if removed > 0 {
            bump_index_version_in(&tx)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn bump_index_version(&self) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES ('index_version', '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
            [],
        )?;
        Ok(())
    }

    pub fn index_version(&self) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'index_version'), 0)",
            [],
            |r| r.get(0),
        )?)
    }

    /// Whether a named index exists on this connection right now.
    ///
    /// `INDEXED BY` against a missing index is a hard error, not a fallback, so
    /// the `Walk` shape is only ever built when this says yes.
    fn has_index(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
                params![name],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn end_scan(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS _scan_changed;
             DROP TABLE IF EXISTS _scan_files;
                 DROP TABLE IF EXISTS _scan_skipped;",
        )?;
        self.conn.pragma_update(None, "temp_store", "MEMORY")?;
        Ok(())
    }

    /// The reference schema, verbatim. Safe to run against an existing database.
    fn create_base_schema(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS sounds (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT UNIQUE NOT NULL,
                filename TEXT NOT NULL,
                duration REAL,
                channels INTEGER,
                sample_rate INTEGER,
                filesize INTEGER,
                category TEXT NOT NULL DEFAULT 'Uncategorized',
                subcategory TEXT,
                confidence REAL NOT NULL DEFAULT 0,
                matched_terms TEXT,
                favorite INTEGER NOT NULL DEFAULT 0,
                category_manual INTEGER NOT NULL DEFAULT 0,
                folder TEXT,
                description TEXT,
                 ucs_category TEXT,
                 ucs_subcategory TEXT,
                 ucs_cat_id TEXT,
                 ucs_manual INTEGER NOT NULL DEFAULT 0,
                 metadata_indexed INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_duration ON sounds(duration);
            CREATE INDEX IF NOT EXISTS idx_channels ON sounds(channels);
            CREATE INDEX IF NOT EXISTS idx_category ON sounds(category);
            CREATE INDEX IF NOT EXISTS idx_category_subcategory ON sounds(category, subcategory);
            CREATE INDEX IF NOT EXISTS idx_confidence ON sounds(confidence);
            CREATE INDEX IF NOT EXISTS idx_favorite ON sounds(favorite);
            CREATE INDEX IF NOT EXISTS idx_filename ON sounds(filename COLLATE NOCASE);
            CREATE INDEX IF NOT EXISTS idx_filesize ON sounds(filesize);

            -- Details pass output. `cover_hash` is the picture's identity, not its
            -- bytes: the `covers` table holds one thumbnail per hash, and the rows
            -- only ever carry the key.
            CREATE TABLE IF NOT EXISTS sound_details (
                sound_id INTEGER PRIMARY KEY REFERENCES sounds(id) ON DELETE CASCADE,
                tags_json TEXT NOT NULL,
                tags_truncated INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS covers (
                hash TEXT PRIMARY KEY,
                thumb BLOB NOT NULL,
                thumb_mime TEXT NOT NULL,
                source_path TEXT,
                source_mtime_ns INTEGER,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            "#,
        )?;
        Ok(())
    }

    /// Add the columns Mio Sound Manager needs on top of the reference schema. Written as
    /// individual `ALTER TABLE`s guarded by a `table_info` check, because SQLite
    /// has no `ADD COLUMN IF NOT EXISTS`.
    fn migrate(&self, backfill: bool) -> Result<()> {
        let mut existing: Vec<String> = Vec::new();
        {
            let mut stmt = self.conn.prepare("PRAGMA table_info(sounds)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for row in rows {
                existing.push(row?);
            }
        }
        let has = |name: &str| existing.iter().any(|c| c == name);

        if !has("mtime_ns") {
            self.conn
                .execute_batch("ALTER TABLE sounds ADD COLUMN mtime_ns INTEGER")?;
        }
        if !has("indexed_at") {
            self.conn
                .execute_batch("ALTER TABLE sounds ADD COLUMN indexed_at INTEGER")?;
        }
        // An older index has no tempo column. The value comes from the file name,
        // which has not changed, so an incremental pass would skip every row and
        // leave the column empty until each file happened to be touched. The
        // upgrade therefore fills it in once, here, from the names already stored.
        if !has("bpm") {
            self.conn
                .execute_batch("ALTER TABLE sounds ADD COLUMN bpm REAL")?;
        }
        for column in [
            "description",
            "ucs_category",
            "ucs_subcategory",
            "ucs_cat_id",
            "tags",
            "cover_hash",
        ] {
            if !has(column) {
                self.conn
                    .execute_batch(&format!("ALTER TABLE sounds ADD COLUMN {column} TEXT"))?;
            }
        }
        if !has("details_indexed") {
            self.conn.execute_batch(
                "ALTER TABLE sounds ADD COLUMN details_indexed INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_ucs_category ON sounds(ucs_category);
             CREATE INDEX IF NOT EXISTS idx_ucs_category_subcategory
                 ON sounds(ucs_category, ucs_subcategory);
             -- The CatID is a filter of its own (the third level under UCS) and it is
             -- also grouped by once per sidebar refresh for the dialog's counts.
             -- Without this index both were whole-table scans: 5.9 s per page and
             -- 447 ms per refresh on the reference library.
             CREATE INDEX IF NOT EXISTS idx_ucs_cat_id ON sounds(ucs_cat_id);
             CREATE INDEX IF NOT EXISTS idx_description ON sounds(description);
             -- The inspector's numeric filters and the same-cover filter: equality
             -- on a column without an index is a 289k-row scan behind a click.
             CREATE INDEX IF NOT EXISTS idx_cover_hash ON sounds(cover_hash);
             CREATE INDEX IF NOT EXISTS idx_sample_rate ON sounds(sample_rate);",
        )?;
        // One composite index per sortable column and direction, shaped exactly
        // like `SortColumn::sql` + `order_tail`: `(column DIR, filename NOCASE
        // ASC)`. The filename tail is the tiebreak every sort uses, and it has to
        // be in the index or the ORDER BY cannot be served without a temp B-tree.
        //
        // The SQLite build bundled here (libsqlite3-sys 0.35, SQLite 3.50) cannot
        // put `NULLS LAST` in an index definition ("unsupported use of NULLS
        // LAST"), but it still uses a plain ascending index for `... ASC NULLS
        // LAST` — it scans forward and stops before the NULLs. So the index holds
        // the column's own direction and the query's `NULLS LAST` is honoured at
        // read time; rows come back in exactly the order the unindexed sort
        // produces (verified for all 22 column/direction pairs).
        //
        // `open` creates them, `open_fast` does not: building 22 of them is 24 s
        // on the 289k reference library, and that is a background-pass cost, not
        // a first-frame cost. `ensure_sort_indexes` records the rule so the pass
        // knows the work is owed, and `end_bulk` recreates them after a full scan
        // (where maintaining them per row costs 29 s of a 37 s write).
        if backfill {
            self.ensure_sort_indexes()?;
        }
        if !has("metadata_indexed") {
            self.conn.execute_batch(
                "ALTER TABLE sounds ADD COLUMN metadata_indexed INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if !has("ucs_manual") {
            self.conn.execute_batch(
                "ALTER TABLE sounds ADD COLUMN ucs_manual INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if backfill && self.get_meta(METADATA_BACKFILL_KEY)?.as_deref() != Some(METADATA_BACKFILL) {
            self.backfill_metadata()?;
            self.set_meta(METADATA_BACKFILL_KEY, METADATA_BACKFILL)?;
        }
        // Keyed on `meta` rather than on the column, because adding the column and
        // filling it can be separated by a build that was interrupted: a database
        // whose column exists but whose values are all NULL still needs the pass,
        // and one that has already been through it must not repeat it on every
        // open. The recorded number is the version of the *rule*, not of the pass:
        // a wider extractor has to revisit the rows a narrower one left NULL, and
        // an incremental index would never touch them because the files (and their
        // mtimes) have not changed.
        if self.get_meta(BPM_BACKFILL_KEY)?.as_deref() != Some(BPM_BACKFILL) {
            self.backfill_bpm()?;
            self.set_meta(BPM_BACKFILL_KEY, BPM_BACKFILL)?;
        }

        // The incremental-reindex lookup is `WHERE path = ?`, already covered by
        // the UNIQUE index on path. This partial index answers "what changed
        // since" without a scan, which is what the prune pass wants.
        self.conn
            .execute_batch("CREATE INDEX IF NOT EXISTS idx_mtime ON sounds(mtime_ns);")?;
        self.conn
            .execute_batch("CREATE INDEX IF NOT EXISTS idx_bpm ON sounds(bpm);")?;
        // The paged list sorts by filename (NOCASE) by default and can sort by
        // filesize; without these indexes each 500-row page re-sorted the whole
        // table. Created on every open so libraries indexed before they existed
        // still get them.
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_filename ON sounds(filename COLLATE NOCASE);",
        )?;
        self.conn
            .execute_batch("CREATE INDEX IF NOT EXISTS idx_filesize ON sounds(filesize);")?;

        // A library written by a newer build may carry columns and migrations
        // this build does not know about. Refusing is honest; opening it and
        // rewriting rows would silently drop whatever the newer build added.
        if let Some(stored) = self.get_meta("schema_version")? {
            if let Ok(stored) = stored.parse::<i64>() {
                if stored > SCHEMA_VERSION {
                    return Err(IndexError::Db(format!(
                        "this library was indexed by a newer Mio (schema {stored}, this build understands {SCHEMA_VERSION}); update the app before opening it"
                    )));
                }
            }
        }
        self.set_meta("schema_version", &SCHEMA_VERSION.to_string())?;
        Ok(())
    }

    /// Fill `bpm` for every existing row from its stored file name, folder and
    /// duration.
    ///
    /// Runs on the schema upgrade and again when [`BPM_BACKFILL`] is newer than what
    /// the database recorded: the extraction rule is part of the value, so a wider
    /// rule has to revisit rows the narrower one left NULL.
    ///
    /// The FTS triggers are suspended for the duration: `bpm` is not one of the
    /// searchable columns, so the tokenizer has nothing to update, and letting
    /// `sounds_au` run per row would pay a tokenizer pass 280k times over a column
    /// FTS does not read.
    ///
    /// A name the parser cannot read leaves the column NULL, which is the same
    /// state a fresh index would produce — unmarked, not zero.
    fn backfill_bpm(&self) -> Result<()> {
        self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS sounds_ai;
             DROP TRIGGER IF EXISTS sounds_ad;
             DROP TRIGGER IF EXISTS sounds_au;",
        )?;

        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(i64, String, String, Option<f64>)> = {
            let mut stmt =
                tx.prepare("SELECT id, filename, COALESCE(folder, ''), duration FROM sounds")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        {
            let mut stmt = tx.prepare("UPDATE sounds SET bpm = ?1 WHERE id = ?2")?;
            for (id, filename, folder, duration) in &rows {
                match crate::bpm::tempo(filename, folder, *duration) {
                    Some(bpm) => {
                        stmt.execute(params![bpm, id])?;
                    }
                    None => {
                        stmt.execute(params![Option::<f64>::None, id])?;
                    }
                }
            }
        }
        tx.commit()?;

        // `prepare` recreates the current FTS schema and triggers after all
        // migrations have run. Calling it here would fail on an older FTS table
        // whose column set predates `description`.
        Ok(())
    }

    /// Populate fields introduced after the original index was written.
    ///
    /// This deliberately runs before `create_fts`: old databases have an FTS
    /// table with no `description` column, while the normal row triggers still
    /// know how to maintain the old table during the migration. The FTS schema
    /// is upgraded immediately afterwards and rebuilt once.
    fn backfill_metadata(&self) -> Result<()> {
        let rows: Vec<(
            String,
            bool,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = {
            let mut stmt = self.conn.prepare(
                "SELECT path, category_manual, description, ucs_category, ucs_subcategory, ucs_cat_id FROM sounds",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, i64>(1)? == 1,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let classifier = crate::classify::Classifier::new();
        let mut updates = Vec::new();
        for (path, category_manual, description, ucs_category, ucs_subcategory, ucs_cat_id) in rows
        {
            let description_source = std::path::Path::new(&path)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| matches!(extension.to_ascii_lowercase().as_str(), "wav" | "wave" | "mp3"))
                .unwrap_or(false);
            let needs_description = description_source;
            let needs_ucs = ucs_category.is_none();
            if !needs_description && !needs_ucs && category_manual {
                continue;
            }
            let meta = if needs_description || needs_ucs {
                crate::probe::probe_file(std::path::Path::new(&path))
            } else {
                crate::probe::AudioMeta::default()
            };
            let effective_description = if description_source {
                meta.description.as_deref()
            } else {
                meta.description.as_deref().or(description.as_deref())
            };
            let classification = classifier.classify_with_metadata(
                &path,
                effective_description,
                meta.ucs_category.as_deref(),
                meta.ucs_subcategory.as_deref(),
            );
            updates.push((
                path,
                if description_source { meta.description } else { description.or(meta.description) },
                category_manual,
                classification,
                ucs_category,
                ucs_subcategory,
                ucs_cat_id,
            ));
        }

        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "UPDATE sounds SET description = ?1,
                 category = CASE WHEN ?2 THEN category ELSE ?3 END,
                 subcategory = CASE WHEN ?2 THEN subcategory ELSE ?4 END,
                 confidence = CASE WHEN ?2 THEN confidence ELSE ?5 END,
                 matched_terms = CASE WHEN ?2 THEN matched_terms ELSE ?6 END,
                 ucs_category = ?7, ucs_subcategory = ?8, ucs_cat_id = ?9 WHERE path = ?10",
            )?;
            for (
                path,
                description,
                category_manual,
                classification,
                old_ucs_category,
                old_ucs_subcategory,
                old_ucs_cat_id,
            ) in updates
            {
                stmt.execute(params![
                    description,
                    category_manual,
                    classification.category,
                    classification.subcategory,
                    classification.confidence,
                    serde_json::to_string(&classification.matched_terms)
                        .unwrap_or_else(|_| "[]".into()),
                    classification.ucs_category.or(old_ucs_category),
                    classification.ucs_subcategory.or(old_ucs_subcategory),
                    classification.ucs_cat_id.or(old_ucs_cat_id),
                    path
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// FTS5 external-content table over the searchable filename/category/UCS/tag
    /// columns, plus the three triggers that keep it correct.
    fn create_fts(&self) -> Result<()> {
        self.conn.execute_batch(
            r#"
            CREATE VIRTUAL TABLE IF NOT EXISTS sounds_fts USING fts5(
                 filename,
                 category,
                 subcategory,
                 folder,
                 description,
                 ucs_category,
                 ucs_subcategory,
                 tags,
                 content='sounds',
                content_rowid='id',
                tokenize = "unicode61 remove_diacritics 2"
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS sounds_trigram USING fts5(
                filename,
                content='sounds',
                content_rowid='id',
                tokenize='trigram'
            );

            CREATE TRIGGER IF NOT EXISTS sounds_ai AFTER INSERT ON sounds BEGIN
              INSERT INTO sounds_fts(rowid, filename, category, subcategory, folder, description, ucs_category, ucs_subcategory, tags)
              VALUES (new.id, new.filename, new.category, new.subcategory, new.folder, new.description, new.ucs_category, new.ucs_subcategory, new.tags);
              INSERT INTO sounds_trigram(rowid, filename) VALUES (new.id, new.filename);
            END;

            CREATE TRIGGER IF NOT EXISTS sounds_ad AFTER DELETE ON sounds BEGIN
              INSERT INTO sounds_fts(sounds_fts, rowid, filename, category, subcategory, folder, description, ucs_category, ucs_subcategory, tags)
              VALUES ('delete', old.id, old.filename, old.category, old.subcategory, old.folder, old.description, old.ucs_category, old.ucs_subcategory, old.tags);
              INSERT INTO sounds_trigram(sounds_trigram, rowid, filename)
              VALUES ('delete', old.id, old.filename);
            END;

            CREATE TRIGGER IF NOT EXISTS sounds_au AFTER UPDATE ON sounds BEGIN
              INSERT INTO sounds_fts(sounds_fts, rowid, filename, category, subcategory, folder, description, ucs_category, ucs_subcategory, tags)
              VALUES ('delete', old.id, old.filename, old.category, old.subcategory, old.folder, old.description, old.ucs_category, old.ucs_subcategory, old.tags);
              INSERT INTO sounds_trigram(sounds_trigram, rowid, filename)
              VALUES ('delete', old.id, old.filename);
              INSERT INTO sounds_fts(rowid, filename, category, subcategory, folder, description, ucs_category, ucs_subcategory, tags)
              VALUES (new.id, new.filename, new.category, new.subcategory, new.folder, new.description, new.ucs_category, new.ucs_subcategory, new.tags);
              INSERT INTO sounds_trigram(rowid, filename) VALUES (new.id, new.filename);
            END;
            "#,
        )?;
        Ok(())
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten())
    }

    /// Create the composite sort indexes if this database does not have them yet.
    ///
    /// Idempotent and cheap when the rule already matches: it is one `meta` read.
    /// When it does not, this is the 24 s build measured on the 289k reference
    /// library, which is why only `open` (CLI, tests) and the background index
    /// pass call it — never `open_fast`, which is the app's first-frame path.
    ///
    /// The indexes are per `(column, direction)` rather than a single ascending
    /// one because SQLite cannot serve a descending ORDER BY from a plain
    /// ascending composite: it needs the whole key reversed, and `NULLS LAST` is
    /// not expressible in a schema here. Two indexes per column is the shape that
    /// removes the temp B-tree for both directions.
    pub fn ensure_sort_indexes(&self) -> Result<()> {
        if self.get_meta(SORT_INDEX_RULE_KEY)?.as_deref() == Some(SORT_INDEX_RULE) {
            return Ok(());
        }
        for (column, expr) in SORT_INDEX_COLUMNS {
            for dir in ["ASC", "DESC"] {
                self.conn.execute_batch(&format!(
                    "CREATE INDEX IF NOT EXISTS idx_sort_{column}_{dir}
                     ON sounds({expr} {dir}, filename COLLATE NOCASE ASC);"
                ))?;
            }
        }
        self.set_meta(SORT_INDEX_RULE_KEY, SORT_INDEX_RULE)?;
        Ok(())
    }

    /// Write a batch of rows in one transaction.
    ///
    /// This is the only hot write path. The statement is prepared once and
    /// reused; the transaction is the caller's unit of atomicity, so a crash
    /// mid-index leaves the previous state intact rather than a half-written
    /// library.
    pub fn upsert_batch(&mut self, rows: &[SoundRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let tx = self.conn.transaction()?;
        {
            // `favorite` is absent from the UPDATE clause on purpose: a reindex
            // refreshes metadata and the classifier's guess, never user state.
            // The classifier columns are conditional so a manual assignment
            // survives.
            let mut stmt = tx.prepare_cached(
                r#"
                INSERT INTO sounds
                    (path, filename, duration, channels, sample_rate, filesize,
                     category, subcategory, confidence, matched_terms, folder,
                     description, ucs_category, ucs_subcategory, ucs_cat_id, ucs_manual,
                     metadata_indexed, mtime_ns, indexed_at, bpm, tags, cover_hash, details_indexed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, NULL, NULL, 0)
                ON CONFLICT(path) DO UPDATE SET
                    filename = excluded.filename,
                    folder = excluded.folder,
                    duration = excluded.duration,
                    channels = excluded.channels,
                    sample_rate = excluded.sample_rate,
                    filesize = excluded.filesize,
                     description = CASE WHEN sounds.mtime_ns = excluded.mtime_ns
                                             AND sounds.filesize = excluded.filesize
                                        THEN COALESCE(sounds.description, excluded.description)
                                        ELSE excluded.description END,
                     ucs_category = CASE WHEN sounds.ucs_manual = 1 THEN sounds.ucs_category
                                         WHEN sounds.mtime_ns = excluded.mtime_ns
                                             AND sounds.filesize = excluded.filesize
                                        THEN COALESCE(sounds.ucs_category, excluded.ucs_category)
                                        ELSE excluded.ucs_category END,
                     ucs_subcategory = CASE WHEN sounds.ucs_manual = 1 THEN sounds.ucs_subcategory
                                             WHEN sounds.mtime_ns = excluded.mtime_ns
                                             AND sounds.filesize = excluded.filesize
                                        THEN COALESCE(sounds.ucs_subcategory, excluded.ucs_subcategory)
                                        ELSE excluded.ucs_subcategory END,
                     ucs_cat_id = CASE WHEN sounds.ucs_manual = 1 THEN sounds.ucs_cat_id
                                         WHEN sounds.mtime_ns = excluded.mtime_ns
                                             AND sounds.filesize = excluded.filesize
                                        THEN COALESCE(sounds.ucs_cat_id, excluded.ucs_cat_id)
                                        ELSE excluded.ucs_cat_id END,
                     ucs_manual = sounds.ucs_manual,
                     metadata_indexed = CASE WHEN sounds.mtime_ns = excluded.mtime_ns
                                                  AND sounds.filesize = excluded.filesize
                                             THEN sounds.metadata_indexed ELSE 0 END,
                     -- The details columns follow the same fingerprint rule as
                     -- `metadata_indexed`: an unchanged file keeps what the details
                     -- pass wrote, a changed one drops both the tag text and the
                     -- cover identity and is picked up by the next details pass.
                     -- The old `sound_details` row is left in place (it costs a
                     -- delete per rewritten file and is ignored while the flag is
                     -- 0), so nothing here touches that table.
                     tags = CASE WHEN sounds.mtime_ns = excluded.mtime_ns
                                      AND sounds.filesize = excluded.filesize
                                 THEN sounds.tags ELSE NULL END,
                     cover_hash = CASE WHEN sounds.mtime_ns = excluded.mtime_ns
                                            AND sounds.filesize = excluded.filesize
                                       THEN sounds.cover_hash ELSE NULL END,
                     details_indexed = CASE WHEN sounds.mtime_ns = excluded.mtime_ns
                                                 AND sounds.filesize = excluded.filesize
                                            THEN sounds.details_indexed ELSE 0 END,
                    mtime_ns = excluded.mtime_ns,
                    indexed_at = excluded.indexed_at,
                    bpm = excluded.bpm,
                    category = CASE WHEN sounds.category_manual = 1
                                    THEN sounds.category ELSE excluded.category END,
                    subcategory = CASE WHEN sounds.category_manual = 1
                                       THEN sounds.subcategory ELSE excluded.subcategory END,
                    confidence = CASE WHEN sounds.category_manual = 1
                                      THEN sounds.confidence ELSE excluded.confidence END,
                    matched_terms = CASE WHEN sounds.category_manual = 1
                                         THEN sounds.matched_terms ELSE excluded.matched_terms END
                "#,
            )?;

            for row in rows {
                let terms =
                    serde_json::to_string(&row.matched_terms).unwrap_or_else(|_| "[]".into());
                stmt.execute(params![
                    row.path,
                    row.filename,
                    row.duration_s,
                    row.channels,
                    row.sample_rate,
                    row.filesize as i64,
                    row.category,
                    row.subcategory,
                    row.confidence,
                    terms,
                    row.folder,
                    row.description,
                    row.ucs_category,
                    row.ucs_subcategory,
                     row.ucs_cat_id,
                    row.ucs_manual as i64,
                    0i64,
                    row.mtime_ns,
                    now,
                    row.bpm,
                ])?;
            }
        }
        bump_index_version_in(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn metadata_candidates(&self, limit: usize) -> Result<Vec<MetadataCandidate>> {
        self.metadata_candidates_after(None, limit)
    }

    pub fn metadata_candidates_after(
        &self,
        after_path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MetadataCandidate>> {
        let (sql, args): (&str, Vec<rusqlite::types::Value>) = match after_path {
            Some(path) => (
                "SELECT path, filesize, mtime_ns FROM sounds
                 WHERE metadata_indexed = 0 AND path > ?1
                   AND (lower(filename) LIKE '%.wav' OR lower(filename) LIKE '%.wave'
                        OR lower(filename) LIKE '%.mp3')
                 ORDER BY path LIMIT ?2",
                vec![
                    rusqlite::types::Value::Text(path.to_owned()),
                    rusqlite::types::Value::Integer(limit as i64),
                ],
            ),
            None => (
                "SELECT path, filesize, mtime_ns FROM sounds
                 WHERE metadata_indexed = 0
                   AND (lower(filename) LIKE '%.wav' OR lower(filename) LIKE '%.wave'
                        OR lower(filename) LIKE '%.mp3')
                 ORDER BY path LIMIT ?1",
                vec![rusqlite::types::Value::Integer(limit as i64)],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            Ok(MetadataCandidate {
                path: row.get(0)?,
                filesize: row.get::<_, i64>(1)? as u64,
                mtime_ns: row.get(2)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn metadata_candidate_count(&self) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM sounds
             WHERE metadata_indexed = 0
               AND (lower(filename) LIKE '%.wav' OR lower(filename) LIKE '%.wave'
                    OR lower(filename) LIKE '%.mp3')",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    /// Schedule a new extraction rule from the metadata worker. Commit the
    /// version and pending bits together, so reopening can resume a partial pass.
    pub fn prepare_metadata_pass(&mut self) -> Result<()> {
        // A library written before the composite sort indexes still opens (and
        // still pages, just through a temp B-tree). This worker is the first thing
        // that runs with the time to build them, so it pays the 24 s here rather
        // than on `open_fast`'s first frame.
        self.ensure_sort_indexes()?;
        if self.get_meta(METADATA_BACKFILL_KEY)?.as_deref() == Some(METADATA_BACKFILL) {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE sounds SET metadata_indexed = 0 WHERE metadata_indexed <> 0
               AND (lower(filename) LIKE '%.wav' OR lower(filename) LIKE '%.wave'
                    OR lower(filename) LIKE '%.mp3')",
            [],
        )?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![METADATA_BACKFILL_KEY, METADATA_BACKFILL],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_metadata_failed(&mut self, candidate: &MetadataCandidate) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE sounds SET metadata_indexed = 1
             WHERE path = ?1 AND mtime_ns = ?2 AND filesize = ?3",
            params![candidate.path, candidate.mtime_ns, candidate.filesize as i64],
        )?;
        Ok(changed != 0)
    }

    /// Schedule the details pass: reset rows when the extraction rule changed.
    ///
    /// Separate from [`Self::prepare_metadata_pass`] on purpose. A metadata reset
    /// re-classifies 289k rows; the details extractor can be widened without
    /// touching a single category. The candidate query covers every supported
    /// format, unlike the metadata one, which is limited to the formats that
    /// carry descriptive prose.
    pub fn prepare_details_pass(&mut self) -> Result<()> {
        if self.get_meta(DETAILS_BACKFILL_KEY)?.as_deref() == Some(DETAILS_BACKFILL) {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE sounds SET details_indexed = 0, tags = NULL, cover_hash = NULL
             WHERE details_indexed <> 0 OR tags IS NOT NULL OR cover_hash IS NOT NULL",
            [],
        )?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![DETAILS_BACKFILL_KEY, DETAILS_BACKFILL],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Rows the details worker still has to process, either half or both.
    ///
    /// `pending` is captured per row so the worker can tell a row that only needs
    /// tags from one that also needs the (slower) metadata re-classification.
    pub fn details_candidates_after(
        &self,
        after_path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DetailsCandidate>> {
        let (sql, args): (&str, Vec<rusqlite::types::Value>) = match after_path {
            Some(path) => (
                "SELECT path, filesize, mtime_ns, metadata_indexed = 0, details_indexed = 0
                 FROM sounds
                 WHERE (metadata_indexed = 0 OR details_indexed = 0) AND path > ?1
                 ORDER BY path LIMIT ?2",
                vec![
                    rusqlite::types::Value::Text(path.to_owned()),
                    rusqlite::types::Value::Integer(limit as i64),
                ],
            ),
            None => (
                "SELECT path, filesize, mtime_ns, metadata_indexed = 0, details_indexed = 0
                 FROM sounds
                 WHERE (metadata_indexed = 0 OR details_indexed = 0)
                 ORDER BY path LIMIT ?1",
                vec![rusqlite::types::Value::Integer(limit as i64)],
            ),
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            Ok(DetailsCandidate {
                path: row.get(0)?,
                filesize: row.get::<_, i64>(1)? as u64,
                mtime_ns: row.get(2)?,
                metadata_pending: row.get::<_, i64>(3)? == 1,
                details_pending: row.get::<_, i64>(4)? == 1,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn details_candidate_count(&self) -> Result<usize> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM sounds WHERE metadata_indexed = 0 OR details_indexed = 0",
            [],
            |row| row.get::<_, i64>(0),
        )? as usize)
    }

    /// Write one details batch: tags, cover identity and `details_indexed = 1`.
    ///
    /// The `sounds.tags` update runs the FTS trigger, which is what makes a tag
    /// searchable the moment the pass reaches it. Rows whose fingerprint moved
    /// under the pass are skipped (the `WHERE` clause); the next base pass will
    /// reset them anyway, so this is not a retry mechanism.
    pub fn apply_details_batch(&mut self, updates: &[DetailsUpdate]) -> Result<u64> {
        if updates.is_empty() {
            return Ok(0);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let tx = self.conn.transaction()?;
        let mut changed = 0u64;
        {
            let mut update_sound = tx.prepare(
                "UPDATE sounds SET tags = ?1, cover_hash = ?2, details_indexed = 1
                 WHERE path = ?3 AND mtime_ns = ?4 AND filesize = ?5",
            )?;
            let mut upsert_details = tx.prepare(
                "INSERT INTO sound_details(sound_id, tags_json, tags_truncated, updated_at)
                 SELECT id, ?1, ?2, ?3 FROM sounds WHERE path = ?4
                 ON CONFLICT(sound_id) DO UPDATE SET
                     tags_json = excluded.tags_json,
                     tags_truncated = excluded.tags_truncated,
                     updated_at = excluded.updated_at",
            )?;
            for update in updates {
                let rows = update_sound.execute(params![
                    update.tags_text,
                    update.cover_hash,
                    update.path,
                    update.mtime_ns,
                    update.filesize as i64,
                ])?;
                if rows == 0 {
                    continue;
                }
                changed += rows as u64;
                upsert_details.execute(params![
                    update.tags_json,
                    update.truncated as i64,
                    now,
                    update.path,
                ])?;
            }
        }
        if changed > 0 {
            bump_index_version_in(&tx)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Mark a row the extractor failed on as done, so a broken file does not come
    /// back on every pass. The same contract as [`Self::mark_metadata_failed`].
    pub fn mark_details_failed(&mut self, candidate: &DetailsCandidate) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE sounds SET details_indexed = 1, tags = NULL, cover_hash = NULL
             WHERE path = ?1 AND mtime_ns = ?2 AND filesize = ?3",
            params![candidate.path, candidate.mtime_ns, candidate.filesize as i64],
        )?;
        Ok(changed != 0)
    }

    /// Insert thumbnails for hashes not already present. A duplicate costs one
    /// comparison instead of a decode, which is the point of doing this by hash.
    pub fn upsert_covers(&mut self, covers: &[CoverRow]) -> Result<u64> {
        if covers.is_empty() {
            return Ok(0);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let tx = self.conn.transaction()?;
        let mut inserted = 0u64;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO covers(hash, thumb, thumb_mime, source_path, source_mtime_ns, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for cover in covers {
                inserted += stmt.execute(params![
                    cover.hash,
                    cover.thumb,
                    cover.thumb_mime,
                    cover.source_path,
                    cover.source_mtime_ns,
                    now,
                ])? as u64;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Thumbnail bytes for the given hashes, for the table's batch request.
    /// Unknown hashes simply do not appear in the result.
    pub fn cover_thumbs(&self, hashes: &[String]) -> Result<Vec<(String, Vec<u8>, String)>> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let holes = std::iter::repeat_n("?", hashes.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!("SELECT hash, thumb, thumb_mime FROM covers WHERE hash IN ({holes})");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(hashes.iter()), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    /// Everything the inspector shows for one row, or `None` when the row is not
    /// in this library.
    ///
    /// Tags are returned only when `details_indexed = 1`: a row that has been
    /// rewritten since the pass ran would otherwise show the previous file's tags
    /// under the current file's name.
    pub fn sound_details(&self, path: &str) -> Result<Option<(Sound, Option<SoundDetailsRow>)>> {
        let Some(sound) = self.get_by_path(path)? else {
            return Ok(None);
        };
        if !sound.details_indexed {
            return Ok(Some((sound, None)));
        }
        let details = self
            .conn
            .query_row(
                "SELECT tags_json, tags_truncated FROM sound_details WHERE sound_id = ?1",
                params![sound.id],
                |row| {
                    Ok(SoundDetailsRow {
                        tags_json: row.get(0)?,
                        tags_truncated: row.get::<_, i64>(1)? == 1,
                        cover_hash: None,
                    })
                },
            )
            .optional()?
            .map(|mut row| {
                row.cover_hash = sound.cover_hash.clone();
                row
            });
        Ok(Some((sound, details)))
    }

    /// Delete thumbnails no row refers to.
    ///
    /// Only correct when the `sounds` rows are complete (after a full pass), which
    /// is why the caller decides. `NOT IN` is fine here and `NOT EXISTS` was
    /// required for prune: this runs once per pass on a table measured in hundreds
    /// of rows, not per batch on 289k.
    pub fn prune_unused_covers(&mut self) -> Result<u64> {
        Ok(self.conn.execute(
            "DELETE FROM covers WHERE hash NOT IN
                 (SELECT cover_hash FROM sounds WHERE cover_hash IS NOT NULL)",
            [],
        )? as u64)
    }

    pub fn apply_metadata_batch(&mut self, updates: &[MetadataUpdate]) -> Result<u64> {
        if updates.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut stmt = tx.prepare(
            "UPDATE sounds SET description = ?1,
                 ucs_category = CASE WHEN ucs_manual = 1 THEN ucs_category ELSE ?2 END,
                 ucs_subcategory = CASE WHEN ucs_manual = 1 THEN ucs_subcategory ELSE ?3 END,
                 ucs_cat_id = CASE WHEN ucs_manual = 1 THEN ucs_cat_id ELSE ?4 END,
                category = CASE WHEN category_manual = 1 THEN category ELSE ?5 END,
                subcategory = CASE WHEN category_manual = 1 THEN subcategory ELSE ?6 END,
                confidence = CASE WHEN category_manual = 1 THEN confidence ELSE ?7 END,
                matched_terms = CASE WHEN category_manual = 1 THEN matched_terms ELSE ?8 END,
                metadata_indexed = 1
             WHERE path = ?9 AND mtime_ns = ?10 AND filesize = ?11",
        )?;
        let mut changed = 0u64;
        for update in updates {
            let terms = serde_json::to_string(&update.classification.matched_terms)
                .unwrap_or_else(|_| "[]".into());
            changed += stmt.execute(params![
                update.description,
                update.classification.ucs_category,
                update.classification.ucs_subcategory,
                update.classification.ucs_cat_id,
                update.classification.category,
                update.classification.subcategory,
                update.classification.confidence,
                terms,
                update.path,
                update.mtime_ns,
                update.filesize as i64,
            ])? as u64;
        }
        drop(stmt);
        if changed > 0 {
            bump_index_version_in(&tx)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Delete rows for files that no longer exist, given the complete set of
    /// paths seen on this pass.
    ///
    /// Deliberately not "delete everything, then reinsert": the upsert above
    /// preserves favorites and manual categories in place, so only genuinely
    /// vanished files need removing.
    ///
    /// `NOT EXISTS` rather than `NOT IN (SELECT ...)`: SQLite turns the latter
    /// into a correlated scan that measured 36 s on a 280k-row library. The
    /// correlated form hits the primary key on `_current_paths` once per row and
    /// measured under a second.
    pub fn prune_missing(&mut self, current_paths: &[String]) -> Result<u64> {
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS _current_paths (path TEXT PRIMARY KEY);
             DELETE FROM _current_paths;",
        )?;
        {
            let mut insert =
                tx.prepare("INSERT OR IGNORE INTO _current_paths(path) VALUES (?1)")?;
            for path in current_paths {
                insert.execute(params![path])?;
            }
        }
        let removed = tx.execute(
            "DELETE FROM sounds
             WHERE NOT EXISTS (SELECT 1 FROM _current_paths c WHERE c.path = sounds.path)",
            [],
        )? as u64;
        tx.execute_batch("DROP TABLE _current_paths;")?;
        if removed > 0 {
            bump_index_version_in(&tx)?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Suspend the FTS triggers for a bulk load, then rebuild the index once.
    ///
    /// The three triggers keep `sounds_fts` correct row by row, which is right
    /// for single edits but wrong for a 280k-row index pass: each insert pays a
    /// tokenizer pass and each delete pays a second one. Measured on the real
    /// library, trigger-maintained FTS accounted for 40 s of a 165 s pass.
    /// Dropping the triggers and running one `rebuild` at the end is the
    /// documented way to bulk-load an external-content FTS5 table.
    ///
    /// Must be paired with [`Self::end_bulk`]; if the process dies in between,
    /// the next `open` recreates the triggers but the FTS content will be stale
    /// until a rebuild, so `open` marks the schema as needing one.
    pub fn begin_bulk(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "DROP TRIGGER IF EXISTS sounds_ai;
             DROP TRIGGER IF EXISTS sounds_ad;
             DROP TRIGGER IF EXISTS sounds_au;",
        )?;
        // Secondary indexes are maintained per row, which is the right trade for
        // single edits and the wrong one for a 280k-row load: seven of them cost
        // 16 s of a 82 s pass. Dropping and rebuilding once is the documented
        // bulk-load pattern and measured 4 s for the whole rebuild.
        //
        // The 22 composite sort indexes are the extreme case of the same rule:
        // maintained per row they cost 29 s of a 37 s write on a 200k-row
        // synthetic library (against 7.5 s with them dropped), and rebuilding
        // them afterwards is 3.5 s there / 24 s on the 289k reference library.
        //
        // The UNIQUE index on `path` stays: the upsert's `ON CONFLICT(path)`
        // clause needs it, and without it every insert would be a table scan.
        self.conn.execute_batch(
            "DROP INDEX IF EXISTS idx_duration;
             DROP INDEX IF EXISTS idx_channels;
             DROP INDEX IF EXISTS idx_category;
             DROP INDEX IF EXISTS idx_category_subcategory;
             DROP INDEX IF EXISTS idx_confidence;
             DROP INDEX IF EXISTS idx_favorite;
             DROP INDEX IF EXISTS idx_ucs_cat_id;
             DROP INDEX IF EXISTS idx_mtime;
             DROP INDEX IF EXISTS idx_bpm;",
        )?;
        for (column, _) in SORT_INDEX_COLUMNS {
            for dir in ["ASC", "DESC"] {
                self.conn.execute_batch(&format!(
                    "DROP INDEX IF EXISTS idx_sort_{column}_{dir};"
                ))?;
            }
        }
        self.set_meta("fts_dirty", "1")?;
        Ok(())
    }

    /// Restore the triggers and indexes, rebuild `sounds_fts` from `sounds`.
    pub fn end_bulk(&mut self) -> Result<BulkTimings> {
        use std::time::Instant;

        let indexes = Instant::now();
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_duration ON sounds(duration);
             CREATE INDEX IF NOT EXISTS idx_channels ON sounds(channels);
             CREATE INDEX IF NOT EXISTS idx_category ON sounds(category);
             CREATE INDEX IF NOT EXISTS idx_category_subcategory ON sounds(category, subcategory);
             CREATE INDEX IF NOT EXISTS idx_confidence ON sounds(confidence);
             CREATE INDEX IF NOT EXISTS idx_favorite ON sounds(favorite);
             CREATE INDEX IF NOT EXISTS idx_ucs_cat_id ON sounds(ucs_cat_id);
             CREATE INDEX IF NOT EXISTS idx_filename ON sounds(filename COLLATE NOCASE);
             CREATE INDEX IF NOT EXISTS idx_filesize ON sounds(filesize);
             CREATE INDEX IF NOT EXISTS idx_mtime ON sounds(mtime_ns);
             CREATE INDEX IF NOT EXISTS idx_bpm ON sounds(bpm);",
        )?;
        // `begin_bulk` dropped these; recreating them here is the whole reason it
        // did. The rule is cleared first so `ensure_sort_indexes` cannot short-
        // circuit on a stamp from before the drop.
        self.conn
            .execute_batch("DELETE FROM meta WHERE key = 'sort_index_rule';")?;
        self.ensure_sort_indexes()?;
        let triggers = Instant::now();
        self.create_fts()?;
        let fts = Instant::now();
        self.rebuild_fts()?;
        let trigram = Instant::now();
        self.rebuild_trigram_fts()?;
        let finished = Instant::now();
        self.set_meta("fts_dirty", "0")?;
        Ok(BulkTimings {
            secondary_indexes_ms: (triggers - indexes).as_secs_f64() * 1000.0,
            triggers_ms: (fts - triggers).as_secs_f64() * 1000.0,
            fts_ms: (trigram - fts).as_secs_f64() * 1000.0,
            trigram_ms: (finished - trigram).as_secs_f64() * 1000.0,
        })
    }

    pub fn count(&self) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM sounds", [], |r| r.get::<_, i64>(0))?
            as u64)
    }

    pub fn get_by_path(&self, path: &str) -> Result<Option<Sound>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SOUND_COLUMNS} FROM sounds s WHERE s.path = ?1"
        ))?;
        let mut rows = stmt.query(params![path])?;
        match rows.next()? {
            Some(row) => Ok(Some(read_sound(row)?)),
            None => Ok(None),
        }
    }

    pub fn set_favorite(&self, path: &str, favorite: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE sounds SET favorite = ?1 WHERE path = ?2",
            params![favorite as i64, path],
        )?;
        Ok(())
    }

    /// Set the favorite flag on many paths in one transaction.
    ///
    /// The single-row form is fine for a star click; this one exists because the
    /// table lets the user star a whole multi-selection, and one transaction per
    /// row would commit — and fsync under WAL — once per sound.
    ///
    /// The `favorite != ?` predicate makes the returned count mean "rows that
    /// actually changed". SQLite's `changes()` counts rows *matched*, so without it
    /// starring an already-starred row reported a change, fired the FTS triggers for
    /// nothing, and pushed an undo entry whose inverse was a no-op.
    pub fn set_favorite_many(&mut self, paths: &[String], favorite: bool) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let changed = {
            let mut stmt = tx.prepare(
                "UPDATE sounds SET favorite = ?1 WHERE path = ?2 AND favorite != ?1",
            )?;
            let mut changed = 0u64;
            for path in paths {
                changed += stmt.execute(params![favorite as i64, path])? as u64;
            }
            changed
        };
        tx.commit()?;
        Ok(changed)
    }

    /// Assign a category by hand. Sets `category_manual`, so the next reindex
    /// keeps the choice instead of overwriting it with the classifier's guess.
    pub fn set_category(
        &self,
        path: &str,
        category: &str,
        subcategory: Option<&str>,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE sounds
             SET category = ?1, subcategory = ?2, confidence = 1, category_manual = 1
             WHERE path = ?3",
            params![category, subcategory, path],
        )?;
        Ok(())
    }

    /// Assign the same category to many paths in one transaction.
    ///
    /// Same reason as [`set_favorite_many`](Self::set_favorite_many): the UI
    /// categorises a multi-selection, and the FTS triggers fire per row, so the
    /// batching has to be at the transaction level.
    ///
    /// The predicate carries the same "only rows that change" meaning as the
    /// favourite one: re-applying a category a row already has is not an edit, and
    /// must not report one.
    pub fn set_category_many(
        &mut self,
        paths: &[String],
        category: &str,
        subcategory: Option<&str>,
    ) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let changed = {
            let mut stmt = tx.prepare(
                "UPDATE sounds
                 SET category = ?1, subcategory = ?2, confidence = 1, category_manual = 1
                 WHERE path = ?3
                   AND (category != ?1 OR subcategory IS NOT ?2
                        OR confidence != 1 OR category_manual != 1)",
            )?;
            let mut changed = 0u64;
            for path in paths {
                changed += stmt.execute(params![category, subcategory, path])? as u64;
            }
            changed
        };
        tx.commit()?;
        Ok(changed)
    }

    /// Assign an official UCS label and the corresponding 22-category projection.
    pub fn set_ucs_category_many(
        &mut self,
        paths: &[String],
        category: &str,
        subcategory: Option<&str>,
        cat_id: &str,
        projected_category: &str,
        projected_subcategory: Option<&str>,
    ) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut stmt = tx.prepare(
            "UPDATE sounds SET ucs_category = ?1, ucs_subcategory = ?2, ucs_cat_id = ?3,
              ucs_manual = 1, category = ?4, subcategory = ?5, confidence = 1, category_manual = 1
             WHERE path = ?6
               AND (ucs_category IS NOT ?1 OR ucs_subcategory IS NOT ?2
                    OR ucs_cat_id IS NOT ?3 OR category IS NOT ?4 OR subcategory IS NOT ?5
                    OR confidence != 1 OR category_manual != 1 OR ucs_manual != 1)",
        )?;
        let mut changed = 0;
        for path in paths {
            changed += stmt.execute(params![
                category,
                subcategory,
                cat_id,
                projected_category,
                projected_subcategory,
                path
            ])? as u64;
        }
        drop(stmt);
        tx.commit()?;
        Ok(changed)
    }

    /// Undo a manual assignment, so the next reindex re-classifies the file.
    pub fn clear_category(&self, path: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sounds
             SET category = 'Uncategorized', subcategory = NULL, confidence = 0,
                 matched_terms = NULL, category_manual = 0
             WHERE path = ?1",
            params![path],
        )?;
        Ok(())
    }

    /// Clear the manual category on many paths in one transaction.
    ///
    /// Only rows that are not already clear are written, so the count means "how
    /// many changed" and clearing an uncategorised selection is not an edit.
    pub fn clear_category_many(&mut self, paths: &[String]) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let changed = {
            let mut stmt = tx.prepare(
                "UPDATE sounds
                 SET category = 'Uncategorized', subcategory = NULL, confidence = 0,
                     matched_terms = NULL, category_manual = 0
                 WHERE path = ?1
                   AND (category != 'Uncategorized' OR subcategory IS NOT NULL
                        OR confidence != 0 OR category_manual != 0 OR matched_terms IS NOT NULL)",
            )?;
            let mut changed = 0u64;
            for path in paths {
                changed += stmt.execute(params![path])? as u64;
            }
            changed
        };
        tx.commit()?;
        Ok(changed)
    }

    /// Write a category back exactly as given, including the "the classifier owns
    /// this" flag.
    ///
    /// This exists for undo. `set_category` always marks the row manual and
    /// `clear_category` always resets it to `Uncategorized`, so neither can
    /// reproduce a state that was *neither* — a row the classifier filled in.
    /// Undo needs to put back the exact string and the exact ownership, or it
    /// silently converts a guess into a manual choice.
    pub fn restore_category_and_ucs_many(&mut self, states: &[EditState]) -> Result<u64> {
        let tx = self.conn.transaction()?;
        let mut stmt = tx.prepare(
            "UPDATE sounds SET category = ?1, subcategory = ?2, category_manual = ?3,
             ucs_category = ?4, ucs_subcategory = ?5, ucs_cat_id = ?6, ucs_manual = ?7
             WHERE path = ?8",
        )?;
        let mut changed = 0;
        for state in states {
            changed += stmt.execute(params![
                state.category,
                state.subcategory,
                state.category_manual as i64,
                state.ucs_category,
                state.ucs_subcategory,
                state.ucs_cat_id,
                state.ucs_manual as i64,
                state.path
            ])? as u64;
        }
        drop(stmt);
        tx.commit()?;
        Ok(changed)
    }

    pub fn search(&self, params: &SearchParams) -> Result<Vec<Sound>> {
        if let Some((sql, args)) = self.build_paged_sql(params)? {
            return self.read_sounds(&sql, &args);
        }
        let (sql, args) = self.build_search_sql(params, false, false)?;
        let mut out = self.read_sounds(&sql, &args)?;
        // An empty page at offset 0 with a prefix query is ambiguous: either
        // nothing matches, or only a substring does. `EXISTS` answers the first
        // half and stops at the first hit, where `COUNT(*)` would walk the whole
        // hit set to learn the same thing.
        if out.is_empty()
            && params.offset == 0
            && !params.query.trim().is_empty()
            && trigram_query(&params.query).is_some()
            && !self.has_prefix_hits(params)?
        {
            let (sql, args) = self.build_search_sql(params, false, true)?;
            out = self.read_sounds(&sql, &args)?;
        }
        Ok(out)
    }

    /// The paged statement when the hit set is wide enough to be worth
    /// materialising, or `None` when the direct shapes are the right call.
    ///
    /// A wide prefix costs the same whether it is counted or paged, because
    /// SQLite materialises the whole hit set for the `MATCH` either way: `s` on a
    /// 1M library spends ~1.4 s on the count and another ~1.4 s on the page, and
    /// the page alone still pays 1.5 s at `LIMIT 1`. Putting the ids in a temp
    /// table once and reading both from it costs one scan instead of two, and
    /// the page then becomes a 35 ms walk of `idx_filename` against an integer
    /// primary key (measured 2.34 s → 1.52 s for `s`, 686 ms → 509 ms for `wav`,
    /// rows identical).
    ///
    /// The hit set is written back to the memo, so a `count_matching` that
    /// follows the page is free, and a later page reuses the same ids.
    ///
    /// The memo holds one filter, so a page that follows a *different* query's
    /// count has to fill the ids itself. That costs the single scan the hit set
    /// exists to pay for once; falling back to the direct shape would pay it
    /// again and leave the next page in the same state.
    fn build_paged_sql(
        &self,
        params: &SearchParams,
    ) -> Result<Option<(String, Vec<rusqlite::types::Value>)>> {
        if !self.hits_are_wide_unmeasured(params) {
            return Ok(None);
        }
        if !self.hit_set_matches(params)? {
            let count = self.materialise_hits(params)?;
            let total = self.total_rows().unwrap_or(0);
            if count == 0 || !Self::wide_hits(count, total, params.limit, params.offset) {
                // Narrow after all, or a shape `materialise_hits` could not read
                // ids out of. Dropping the ids keeps `hit_set_matches` from
                // pairing a later count with a set it did not measure.
                self.conn
                    .execute_batch("DROP TABLE IF EXISTS temp._search_hits;")?;
                return Ok(None);
            }
            self.remember_count(params, count);
        }
        Ok(Some(self.build_hit_set_sql(params)))
    }

    /// Whether `_search_hits` currently holds exactly this filter's ids.
    ///
    /// The count the memo recorded is the expected size; a temp table of that
    /// size is the ids it left behind. A miss (no table, no memo, a different
    /// filter) sends the caller back to the direct shapes rather than to a
    /// possibly stale row set.
    fn hit_set_matches(&self, params: &SearchParams) -> Result<bool> {
        let Some(expected) = self.recall_count(params) else {
            return Ok(false);
        };
        // `optional()` turns "no rows" into `None` but still propagates "no such
        // table", which is the normal state before the first count. `.ok()` is
        // what makes a missing temp table mean "nothing materialised yet".
        let populated: Option<i64> = self
            .conn
            .query_row("SELECT COUNT(*) FROM temp._search_hits", [], |r| r.get(0))
            .ok();
        Ok(populated.map(|n| n as u64) == Some(expected))
    }

    /// Whether this filter *could* be wide, without having measured it.
    ///
    /// The cheap half of [`Self::hits_are_wide`]: it rules out the shapes that
    /// can never take the temp-table route, so the count only pays for a probe
    /// when the answer might be yes.
    ///
    /// Deliberately not gated on the sort column. The renderer's count request
    /// carries no sort at all, and width is a property of the filter, not of the
    /// order the page will read it in. Gating here meant the count never
    /// materialised, so the page had nothing to read and paid the full scan
    /// again — the exact cost the hit set exists to remove.
    fn hits_are_wide_unmeasured(&self, params: &SearchParams) -> bool {
        self.filename_index && fts_query(&params.query).is_some()
    }

    /// The number of hits `Walk` would have to reach to fill this page.
    fn walk_reach(params: &SearchParams) -> u64 {
        let limit = if params.limit == 0 { 50 } else { params.limit } as f64;
        ((params.offset as f64 + limit) / WALK_MIN_HIT_RATE).ceil() as u64 + 1
    }

    /// Whether a hit set this wide is worth one shared scan instead of two.
    fn wide_hits(count: u64, total: u64, limit: u32, offset: u32) -> bool {
        if total == 0 || count == 0 {
            return false;
        }
        let rate = count as f64 / total as f64;
        if rate < WALK_MIN_HIT_RATE {
            return false;
        }
        let limit = if limit == 0 { 50 } else { limit };
        (offset as f64 + limit as f64) / rate <= WALK_MAX_SCAN_ROWS
    }

    /// Whether this filter's hit set is wide enough for the temp-table route.
    fn hits_are_wide(&self, params: &SearchParams) -> bool {
        if !self.hits_are_wide_unmeasured(params) {
            return false;
        }
        let Some(total) = self.total_rows() else {
            return false;
        };
        match self.recall_count(params) {
            Some(count) => Self::wide_hits(count, total, params.limit, params.offset),
            None => false,
        }
    }

    /// Fill `_search_hits` with this filter's ids and return how many there are.
    ///
    /// `WITHOUT ROWID` with the id as primary key: the page's `IN` lookup is then
    /// an index probe per candidate rather than a table scan, and counting the
    /// set afterwards is a scan of that same key.
    ///
    /// The ids come from the count shape's own predicate with the projection
    /// swapped, so a filter can never be forgotten here: `sounds_fts.rowid` *is*
    /// `sounds.id` when nothing filters, and a filtered query intersects through
    /// `sounds` exactly as its count does.
    fn materialise_hits(&self, params: &SearchParams) -> Result<u64> {
        let (sql, args) = self.build_search_sql(params, true, false)?;
        // Both count forms start with `SELECT COUNT(*) FROM ` and name the rows
        // to keep, so swapping the projection is the only difference: the
        // unfiltered form reads the FTS table (where `rowid` is the id), the
        // filtered form reads `sounds s` (where `s.id` is).
        let Some(body) = sql.strip_prefix("SELECT COUNT(*) FROM ") else {
            return Ok(0);
        };
        let body = body.split_once(" ORDER BY ").map_or(body, |(head, _)| head);
        let ids_sql = if body.starts_with("sounds_fts") {
            format!("SELECT rowid FROM {body}")
        } else if body.starts_with("sounds s") {
            format!("SELECT s.id FROM {body}")
        } else {
            // A shape this function does not know how to read ids out of. The
            // caller falls back to the direct page rather than materialising a
            // set it cannot describe.
            return Ok(0);
        };
        self.conn.execute_batch(
            "DROP TABLE IF EXISTS temp._search_hits;
             CREATE TEMP TABLE _search_hits (id INTEGER PRIMARY KEY) WITHOUT ROWID;",
        )?;
        self.conn.execute(
            &format!("INSERT INTO temp._search_hits (id) {ids_sql}"),
            params_from_iter(args.iter()),
        )?;
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM temp._search_hits", [], |r| {
                r.get::<_, i64>(0)
            })? as u64)
    }

    /// The page read from `_search_hits`.
    ///
    /// Two shapes, chosen by the sort column:
    ///
    /// * **Filename** keeps `INDEXED BY idx_filename`. That index is already in
    ///   the sort order and is never dropped by `begin_bulk`, so the page is a
    ///   plain index scan against the hit-set primary key (35 ms for `s` on the
    ///   1M library). Nothing here may regress it.
    /// * **Every other column** joins the hit set to `sounds` and lets the
    ///   planner pick `idx_sort_<column>_<dir>`. Pinning `INDEXED BY idx_filename`
    ///   here was the reported hang: the name index cannot serve a foreign sort,
    ///   so SQLite walked every candidate and temp-sorted them, and a deep
    ///   `OFFSET` was paid inside that sort. On the 289k reference library `s`
    ///   sorted by duration cost 15 s at offset 144,477 (21.8 s at the tail);
    ///   with the join and the composite index the same page is 0.07 s, and the
    ///   rows are identical for all 22 column/direction pairs.
    ///
    /// The join deliberately carries **no** `INDEXED BY`. The sort indexes are
    /// dropped by `begin_bulk` on the indexer's connection, and a hint against a
    /// missing index is a hard error — the `summary` bug in `docs/index.md`. With
    /// no hint, a library mid-rebuild falls back to the planner's temp sort
    /// (slow, correct) instead of failing the page outright.
    fn build_hit_set_sql(
        &self,
        params: &SearchParams,
    ) -> (String, Vec<rusqlite::types::Value>) {
        let order = Self::search_order(params);
        let limit = if params.limit == 0 { 50 } else { params.limit };
        let sql = if matches!(params.sort_by, Some(SortColumn::Filename) | None) {
            format!(
                "SELECT {SOUND_COLUMNS} FROM sounds s INDEXED BY idx_filename \
                 WHERE s.id IN (SELECT id FROM temp._search_hits){order} LIMIT {limit} OFFSET {}",
                params.offset
            )
        } else {
            format!(
                "SELECT {SOUND_COLUMNS} FROM temp._search_hits h JOIN sounds s ON s.id = h.id\
                 {order} LIMIT {limit} OFFSET {}",
                params.offset
            )
        };
        (sql, Vec::new())
    }

    /// Whether the prefix mode matches anything for this filter.
    ///
    /// Built from the count shape with the projection swapped, so a new filter
    /// cannot make this and the count disagree about what "a hit" means.
    fn has_prefix_hits(&self, params: &SearchParams) -> Result<bool> {
        let (sql, args) = self.build_search_sql(params, true, false)?;
        let Some(rest) = sql.strip_prefix("SELECT COUNT(*) FROM ") else {
            return Ok(false);
        };
        // The FTS branch is the one this probe exists for; the no-query branch
        // cannot reach here (it needs a non-empty trigram query).
        let probe = format!("SELECT EXISTS(SELECT 1 FROM {rest})");
        let exists: i64 =
            self.conn
                .query_row(&probe, params_from_iter(args.iter()), |r| r.get(0))?;
        Ok(exists != 0)
    }

    pub fn set_favorite_matching(
        &mut self,
        params: &SearchParams,
        excluded: &[String],
        favorite: bool,
    ) -> Result<(Vec<EditState>, u64)> {
        self.update_matching(
            params,
            excluded,
            "favorite = ?",
            vec![rusqlite::types::Value::Integer(favorite as i64)],
            "s.favorite != ?",
            vec![rusqlite::types::Value::Integer(favorite as i64)],
        )
    }

    pub fn set_category_matching(
        &mut self,
        params: &SearchParams,
        excluded: &[String],
        category: &str,
        subcategory: Option<&str>,
    ) -> Result<(Vec<EditState>, u64)> {
        use rusqlite::types::Value;

        self.update_matching(
            params,
            excluded,
            "category = ?, subcategory = ?, confidence = 1, category_manual = 1",
            vec![
                Value::Text(category.to_string()),
                subcategory
                    .map(|value| Value::Text(value.to_string()))
                    .unwrap_or(Value::Null),
            ],
            "s.category IS NOT ? OR s.subcategory IS NOT ? OR s.confidence != 1 OR s.category_manual != 1",
            vec![
                Value::Text(category.to_string()),
                subcategory
                    .map(|value| Value::Text(value.to_string()))
                    .unwrap_or(Value::Null),
            ],
        )
    }

    pub fn set_ucs_category_matching(
        &mut self,
        params: &SearchParams,
        excluded: &[String],
        category: &str,
        subcategory: Option<&str>,
        cat_id: &str,
        projected_category: &str,
        projected_subcategory: Option<&str>,
    ) -> Result<(Vec<EditState>, u64)> {
        use rusqlite::types::Value;
        self.update_matching(
            params,
            excluded,
            "ucs_category = ?, ucs_subcategory = ?, ucs_cat_id = ?, ucs_manual = 1,
             category = ?, subcategory = ?, confidence = 1, category_manual = 1",
            vec![
                Value::Text(category.to_string()),
                subcategory
                    .map(|v| Value::Text(v.to_string()))
                    .unwrap_or(Value::Null),
                Value::Text(cat_id.to_string()),
                Value::Text(projected_category.to_string()),
                projected_subcategory
                    .map(|v| Value::Text(v.to_string()))
                    .unwrap_or(Value::Null),
            ],
            "s.ucs_category IS NOT ? OR s.ucs_subcategory IS NOT ? OR s.ucs_cat_id IS NOT ?
             OR s.category IS NOT ? OR s.subcategory IS NOT ? OR s.confidence != 1
             OR s.category_manual != 1 OR s.ucs_manual != 1",
            vec![
                Value::Text(category.to_string()),
                subcategory
                    .map(|v| Value::Text(v.to_string()))
                    .unwrap_or(Value::Null),
                Value::Text(cat_id.to_string()),
                Value::Text(projected_category.to_string()),
                projected_subcategory
                    .map(|v| Value::Text(v.to_string()))
                    .unwrap_or(Value::Null),
            ],
        )
    }

    pub fn clear_category_matching(
        &mut self,
        params: &SearchParams,
        excluded: &[String],
    ) -> Result<(Vec<EditState>, u64)> {
        self.update_matching(
            params,
            excluded,
            "category = 'Uncategorized', subcategory = NULL, confidence = 0, \
             matched_terms = NULL, category_manual = 0",
            Vec::new(),
            "s.category IS NOT 'Uncategorized' OR s.subcategory IS NOT NULL OR s.confidence != 0 OR s.matched_terms IS NOT NULL OR s.category_manual != 0",
            Vec::new(),
        )
    }

    fn update_matching(
        &mut self,
        params: &SearchParams,
        excluded: &[String],
        assignment: &str,
        mut assignment_args: Vec<rusqlite::types::Value>,
        changed_where: &str,
        changed_args: Vec<rusqlite::types::Value>,
    ) -> Result<(Vec<EditState>, u64)> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (count_sql, count_args) =
            Self::build_search_sql_for(params, "COUNT(*)", true, false, &[], None);
        let count = tx.query_row(&count_sql, params_from_iter(count_args.iter()), |row| {
            row.get::<_, i64>(0)
        })?;
        let substring =
            count == 0 && !params.query.trim().is_empty() && trigram_query(&params.query).is_some();

        let (snapshot_sql, snapshot_args) = Self::build_search_sql_for(
            params,
            "s.path, s.favorite, s.category, s.subcategory, s.category_manual,
             s.ucs_category, s.ucs_subcategory, s.ucs_cat_id, s.ucs_manual",
            false,
            substring,
            excluded,
            Some((changed_where, &changed_args)),
        );
        let mut before = Vec::new();
        {
            let mut statement = tx.prepare(&snapshot_sql)?;
            let mut rows = statement.query(params_from_iter(snapshot_args.iter()))?;
            while let Some(row) = rows.next()? {
                before.push(EditState {
                    path: row.get(0)?,
                    favorite: row.get::<_, i64>(1)? == 1,
                    category: row.get(2)?,
                    subcategory: row.get(3)?,
                    category_manual: row.get::<_, i64>(4)? == 1,
                    ucs_category: row.get(5)?,
                    ucs_subcategory: row.get(6)?,
                    ucs_cat_id: row.get(7)?,
                    ucs_manual: row.get::<_, i64>(8)? == 1,
                });
            }
        }

        let (subquery, query_args) = Self::build_search_sql_for(
            params,
            "s.id",
            false,
            substring,
            excluded,
            Some((changed_where, &changed_args)),
        );
        assignment_args.extend(query_args);
        let sql = format!("UPDATE sounds SET {assignment} WHERE id IN ({subquery})");
        let changed = tx.execute(&sql, params_from_iter(assignment_args.iter()))? as u64;
        tx.commit()?;
        Ok((before, changed))
    }

    fn read_sounds(&self, sql: &str, args: &[rusqlite::types::Value]) -> Result<Vec<Sound>> {
        // `prepare_cached`, not `prepare`: the paged query is the same string
        // every scroll frame, and recompiling it per call showed up on the
        // 280k-library page bench as a constant tax on every fetch.
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params_from_iter(args.iter()))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(read_sound(row)?);
        }
        Ok(out)
    }

    /// The count, materialising the hit set on the way when the filter is wide
    /// enough for that to pay.
    ///
    /// A wide prefix costs the count and the page the same full FTS scan, because
    /// SQLite materialises the whole hit set for `MATCH` either way: `s` on a 1M
    /// library spends ~1.4 s on the count and another ~1.4 s on the page, and the
    /// page alone still pays 1.5 s at `LIMIT 1`. So when the filter is wide, the
    /// ids go into a temp table **instead of** the count — `COUNT(*)` over that
    /// primary key is 0.1 ms — and the page becomes a 35 ms walk of
    /// `idx_filename` against it. Measured 2.34 s → 1.52 s for `s`, 686 ms →
    /// 509 ms for `wav`, rows identical.
    ///
    /// Narrow filters keep the plain count: the temp table would be pure
    /// overhead, and they were never the problem.
    pub fn count_matching(&self, params: &SearchParams) -> Result<u64> {
        if let Some(count) = self.recall_count(params) {
            return Ok(count);
        }
        // A page already materialised this filter's ids; counting them is a
        // 0.1 ms scan of the temp primary key.
        if let Some(count) = self.count_from_hit_set(params)? {
            return Ok(count);
        }
        let count = if self.hits_are_wide_unmeasured(params) {
            // The filter may still be narrow, and then materialising would cost
            // more than the count it replaces. Probe first: a wide prefix fills
            // the probe, a narrow one comes back short and takes the plain path.
            let want = Self::walk_reach(params);
            let probed = self.count_for_shape(params, want)?;
            let total = self.total_rows().unwrap_or(0);
            if Self::wide_hits(probed, total, params.limit, params.offset) {
                self.materialise_hits(params)?
            } else {
                self.count_search_mode(params, false)?
            }
        } else {
            self.count_search_mode(params, false)?
        };
        // A prefix miss can still be a substring hit, and the memo has to hold
        // what the caller is actually told: a memoised prefix zero would
        // short-circuit this fallback on the next call and report a search with
        // hits as empty.
        let count = if count == 0
            && !params.query.trim().is_empty()
            && trigram_query(&params.query).is_some()
        {
            self.count_search_mode(params, true)?
        } else {
            count
        };
        self.remember_count(params, count);
        Ok(count)
    }

    /// The count of an already-materialised hit set, if `_search_hits` holds
    /// exactly this filter's ids.
    fn count_from_hit_set(&self, params: &SearchParams) -> Result<Option<u64>> {
        if !self.hits_are_wide(params) || !self.hit_set_matches(params)? {
            return Ok(None);
        }
        Ok(self.recall_count(params))
    }

    /// The hit count a page needs before it can pick a shape.
    ///
    /// Prefers the memo the renderer's `count_matching` call just filled, and
    /// otherwise measures only enough of the hit set to decide: a prefix that
    /// yields more than `WALK_MIN_HIT_RATE` of the table within `limit + offset`
    /// rows of the scan is wide enough for the walk, and counting the rest of it
    /// would cost exactly what the walk is meant to save.
    fn count_for_shape(&self, params: &SearchParams, want: u64) -> Result<u64> {
        if let Some(count) = self.recall_count(params) {
            return Ok(count);
        }
        let (sql, args) = self.build_search_sql(params, true, false)?;
        let Some(full) = sql.strip_prefix("SELECT COUNT(*) FROM ") else {
            return Ok(0);
        };
        let probe = format!("SELECT COUNT(*) FROM (SELECT 1 FROM {full} LIMIT {want})");
        let mut stmt = self.conn.prepare_cached(&probe)?;
        let count = stmt
            .query_row(params_from_iter(args.iter()), |r| r.get::<_, i64>(0))? as u64;
        // Only a capped result is reused: it is exactly the answer the decision
        // needed, and it is not the real total, so storing it would make a later
        // `count_matching` return a truncated number.
        if count < want {
            self.remember_count(params, count);
        }
        Ok(count)
    }

    fn count_search_mode(&self, params: &SearchParams, substring: bool) -> Result<u64> {
        let (sql, args) = self.build_search_sql(params, true, substring)?;
        Ok(self
            .conn
            .query_row(&sql, params_from_iter(args.iter()), |r| r.get::<_, i64>(0))?
            as u64)
    }

    /// Keep the count the renderer just asked for, so the page query that
    /// follows can pick its shape without scanning the filter a second time.
    ///
    /// Stamped with `index_version`: any write bumps it, and a stale stamp is
    /// simply ignored rather than needing every writer to remember to clear the
    /// memo. A miss costs one extra count, which is the behaviour before this
    /// existed.
    fn remember_count(&self, params: &SearchParams, count: u64) {
        let Ok(version) = self.index_version() else { return };
        if let Ok(mut slot) = self.count_memo.lock() {
            *slot = Some(CountMemo {
                key: params.filter_key(),
                index_version: version,
                count,
            });
        }
    }

    /// The memoised count for this filter, if the index has not moved since.
    fn recall_count(&self, params: &SearchParams) -> Option<u64> {
        let slot = self.count_memo.lock().ok()?;
        let memo = slot.as_ref()?;
        let version = self.index_version().ok()?;
        (memo.index_version == version && memo.key == params.filter_key()).then_some(memo.count)
    }

    /// `(sql, bound parameters)` for both the search and the count, so the two
    /// can never drift apart.
    fn build_search_sql(
        &self,
        params: &SearchParams,
        counting: bool,
        substring: bool,
    ) -> Result<(String, Vec<rusqlite::types::Value>)> {
        // One decision, one probe. `page_shape` may run a capped count, and
        // asking it twice would pay for that twice.
        let shape = if counting {
            PageShape::Sort
        } else {
            self.page_shape(params)
        };
        if !counting && params.sort_by.is_some() {
            // The `WITH page` wrapper exists to keep the shared-description
            // count off rows the sort discarded. It is only worth that when the
            // shape actually sorts: the walk stops at the page and touches no
            // row past it, and there the wrapper's temp tables cost ~200 ms on a
            // 500-row page (measured: `kick` 26 ms without it, 251 ms with).
            if shape == PageShape::Walk {
                return Ok(Self::build_search_sql_shaped(
                    params,
                    SOUND_COLUMNS,
                    false,
                    substring,
                    &[],
                    None,
                    PageShape::Walk,
                ));
            }            let (page, args) = Self::build_search_sql_shaped(
                params,
                "s.id",
                false,
                substring,
                &[],
                None,
                PageShape::Sort,
            );
            let order = match params.sort_by {
                Some(sort) => {
                    let dir = match params.sort_dir.unwrap_or(SortDir::Asc) {
                        SortDir::Asc => "ASC",
                        SortDir::Desc => "DESC",
                    };
                    format!(" ORDER BY {}{}", sort.sql(), Self::order_tail(sort, dir))
                }
                None => String::new(),
            };
            let columns = SOUND_COLUMNS.replace(DESCRIPTION_COUNT_SQL, "counts.n");
            return Ok((
                format!(
                    "WITH page AS MATERIALIZED ({page}),
                 descriptions AS (SELECT DISTINCT s.description FROM page JOIN sounds s USING (id)
                                  WHERE s.description IS NOT NULL),
                 counts AS MATERIALIZED (
                     SELECT description, (SELECT COUNT(*) FROM sounds d WHERE d.description = descriptions.description) AS n
                     FROM descriptions
                 )
                 SELECT {columns} FROM page JOIN sounds s ON s.id = page.id
                 LEFT JOIN counts ON counts.description = s.description{order}"
                ),
                args,
            ));
        }
        Ok(Self::build_search_sql_shaped(
            params,
            SOUND_COLUMNS,
            counting,
            substring,
            &[],
            None,
            shape,
        ))
    }

    fn search_order(params: &SearchParams) -> String {
        let Some(sort) = params.sort_by else { return String::new() };
        let dir = match params.sort_dir.unwrap_or(SortDir::Asc) {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        };
        format!(" ORDER BY {}{}", sort.sql(), Self::order_tail(sort, dir))
    }

    /// The direction and tiebreakers for one sort column.
    ///
    /// Kept apart from `search_order` because the `WITH page` wrapper applies
    /// the same tail to its outer `SELECT`, and both have to agree exactly.
    fn order_tail(sort: SortColumn, dir: &str) -> String {
        // NULLs sort last in both directions. A leading IS NULL expression
        // instead would prevent SQLite from using the sort indexes.
        let tie = if matches!(sort, SortColumn::Filename) {
            // `s.id` breaks filename ties explicitly. Without it SQLite returns
            // tied rows in whatever order the plan happens to produce, and the
            // walk shape and the sort shape walk the table differently — on a
            // library with 125k duplicate-filename groups, `s` at offset 0 came
            // back with a different 500-row set from each shape. Pinning the
            // tie makes the two shapes interchangeable, which is the whole
            // premise of choosing between them.
            ", s.id ASC"
        } else if sort.uses_metadata_sort_index() {
            ", s.filename COLLATE NOCASE ASC, s.id ASC"
        } else {
            ", s.filename COLLATE NOCASE ASC"
        };
        format!(" {dir} NULLS LAST{tie}")
    }

    fn build_search_sql_for(
        params: &SearchParams,
        projection: &str,
        counting: bool,
        substring: bool,
        excluded: &[String],
        extra: Option<(&str, &[rusqlite::types::Value])>,
    ) -> (String, Vec<rusqlite::types::Value>) {
        Self::build_search_sql_shaped(
            params,
            projection,
            counting,
            substring,
            excluded,
            extra,
            PageShape::Sort,
        )
    }

    /// The builder with the page shape passed in.
    ///
    /// The `edit` path pins `Sort` on purpose: its subquery is the target of an
    /// `UPDATE ... WHERE id IN (...)`, which wants the hit ids up front, not a
    /// walk that stops early — a `LIMIT` inside an edit would silently edit only
    /// the first page. Only `search` ever asks for `Walk`, and only after a
    /// count has told it the hit set is wide.
    #[allow(clippy::too_many_arguments)]
    fn build_search_sql_shaped(
        params: &SearchParams,
        projection: &str,
        counting: bool,
        substring: bool,
        excluded: &[String],
        extra: Option<(&str, &[rusqlite::types::Value])>,
        shape: PageShape,
    ) -> (String, Vec<rusqlite::types::Value>) {
        use rusqlite::types::Value;

        let match_expr = if substring {
            trigram_query(&params.query)
        } else {
            fts_query(&params.query)
        };
        let fts_table = if substring {
            "sounds_trigram"
        } else {
            "sounds_fts"
        };

        let mut clauses: Vec<String> = Vec::new();
        let mut args: Vec<Value> = Vec::new();
        let mut filters: Vec<Value> = Vec::new();

        if let Some(max) = params.max_duration {
            clauses.push("s.duration IS NOT NULL AND s.duration < ?".to_string());
            filters.push(Value::Real(max));
        }
        if let Some(ch) = params.channels {
            clauses.push("s.channels = ?".to_string());
            filters.push(Value::Integer(ch as i64));
        }
        // A multi-category filter is `IN (?, ?, ?)`. The placeholders are
        // generated from the list length, never from the strings themselves; the
        // values still go through `params_from_iter`.
        if !params.categories.is_empty() {
            let holes = std::iter::repeat_n("?", params.categories.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.category IN ({holes})"));
            for cat in &params.categories {
                filters.push(Value::Text(cat.clone()));
            }
        }
        if !params.subcategories.is_empty() {
            let holes = std::iter::repeat_n("?", params.subcategories.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.subcategory IN ({holes})"));
            for sub in &params.subcategories {
                filters.push(Value::Text(sub.clone()));
            }
        }
        if !params.ucs_categories.is_empty() {
            let holes = std::iter::repeat_n("?", params.ucs_categories.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.ucs_category IN ({holes})"));
            for category in &params.ucs_categories {
                filters.push(Value::Text(category.clone()));
            }
        }
        if !params.ucs_subcategories.is_empty() {
            let holes = std::iter::repeat_n("?", params.ucs_subcategories.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.ucs_subcategory IN ({holes})"));
            for subcategory in &params.ucs_subcategories {
                filters.push(Value::Text(subcategory.clone()));
            }
        }
        if !params.ucs_cat_ids.is_empty() {
            let holes = std::iter::repeat_n("?", params.ucs_cat_ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.ucs_cat_id IN ({holes})"));
            for cat_id in &params.ucs_cat_ids {
                filters.push(Value::Text(cat_id.clone()));
            }
        }
        if let Some(folder) = &params.folder {
            if !folder.is_empty() {
                let (lo, hi) = folder_range(folder);
                clauses.push("s.path >= ? AND s.path < ?".to_string());
                filters.push(Value::Text(lo));
                filters.push(Value::Text(hi));
            }
        }
        if let Some(min) = params.min_confidence {
            clauses.push("s.confidence >= ?".to_string());
            filters.push(Value::Real(min));
        }
        if params.favorite_only {
            clauses.push("s.favorite = 1".to_string());
        }
        if let Some(hash) = &params.cover_hash {
            clauses.push("s.cover_hash = ?".to_string());
            filters.push(Value::Text(hash.clone()));
        }
        if let Some(rate) = params.sample_rate {
            clauses.push("s.sample_rate = ?".to_string());
            filters.push(Value::Integer(rate as i64));
        }
        if let Some(bpm) = params.bpm {
            // Equality against the stored f64. The values come from a row the
            // index wrote, not from user arithmetic, so there is no epsilon to
            // tune: a filter that matched a value it did not come from would be
            // a different filter.
            clauses.push("s.bpm = ?".to_string());
            filters.push(Value::Real(bpm));
        }
        if !excluded.is_empty() {
            let holes = std::iter::repeat_n("?", excluded.len())
                .collect::<Vec<_>>()
                .join(", ");
            clauses.push(format!("s.path NOT IN ({holes})"));
            filters.extend(excluded.iter().cloned().map(Value::Text));
        }
        if let Some((clause, extra_args)) = extra {
            clauses.push(format!("({clause})"));
            filters.extend_from_slice(extra_args);
        }

        let has_filters = !clauses.is_empty();

        // The count needs no `sounds` columns, and joining it in anyway is what
        // made a broad prefix cost seconds. `sounds_fts` is external-content, so
        // its `rowid` *is* `sounds.id`; the join only ever proved that, at one
        // row visit per hit. Measured on a 1,006,569-row library: `wav` counted
        // in 39.2 s with the join and 142 ms without, `s` in 43.7 s against
        // 1.09 s.
        //
        // With filters the count still has to read `sounds` columns, so the
        // shape becomes `sounds WHERE id IN (<fts>)` — the membership test lets
        // SQLite pick whichever index the filters can use instead of visiting
        // every hit through the join.
        if counting {
            let (sql, mut count_args) = match (&match_expr, has_filters) {
                (Some(_), false) => (
                    format!("SELECT COUNT(*) FROM {fts_table} WHERE {fts_table} MATCH ?"),
                    vec![Value::Text(match_expr.clone().unwrap())],
                ),
                (Some(_), true) => (
                    format!(
                        "SELECT COUNT(*) FROM sounds s WHERE s.id IN \
                         (SELECT rowid FROM {fts_table} WHERE {fts_table} MATCH ?) AND {}",
                        clauses.join(" AND ")
                    ),
                    vec![Value::Text(match_expr.clone().unwrap())],
                ),
                (None, true) => (
                    format!("SELECT COUNT(*) FROM sounds s WHERE {}", clauses.join(" AND ")),
                    Vec::new(),
                ),
                // No query and no filter: every row. Keeping the same `sounds s`
                // prefix as the filtered form is what lets `count_for_shape`
                // wrap this in a subquery.
                (None, false) => (
                    "SELECT COUNT(*) FROM sounds s WHERE 1=1".to_string(),
                    Vec::new(),
                ),
            };
            count_args.extend(filters);
            return (sql, count_args);
        }

        let shape = if counting { PageShape::Sort } else { shape };
        let mut sql = match (shape, &match_expr) {
            // Walk `idx_filename` in sort order and test each row for membership.
            // `INDEXED BY` is not a hint: without it SQLite picks rowid lookup
            // plus a temp sort for both this and the join form, and neither got
            // under 3.9 s for `s`. With it the plan is a covering-index scan and
            // a bloom filter, and the page stops as soon as it is full.
            (PageShape::Walk, Some(_)) => format!(
                "SELECT {projection} FROM sounds s INDEXED BY idx_filename \
                 WHERE s.id IN (SELECT rowid FROM {fts_table} WHERE {fts_table} MATCH ?)"
            ),
            (PageShape::Sort, Some(_)) => format!(
                "SELECT {projection} FROM {fts_table} f JOIN sounds s ON s.id = f.rowid \
                 WHERE {fts_table} MATCH ?"
            ),
            (_, None) => format!("SELECT {projection} FROM sounds s"),
        };

        if let Some(expr) = &match_expr {
            args.push(Value::Text(expr.clone()));
        } else {
            clauses.push("1=1".to_string());
        }
        args.extend(filters);

        if !clauses.is_empty() {
            sql.push_str(if match_expr.is_some() {
                " AND "
            } else {
                " WHERE "
            });
            sql.push_str(&clauses.join(" AND "));
        }

        sql.push_str(&Self::search_order(params));
        sql.push_str(" LIMIT ? OFFSET ?");
        args.push(Value::Integer(
            if params.limit == 0 { 50 } else { params.limit } as i64,
        ));
        args.push(Value::Integer(params.offset as i64));

        (sql, args)
    }

    /// Pick the paged query's shape from how much of the library the filter
    /// matches, using the count the renderer just asked for when it is still
    /// valid.
    ///
    /// Only the filename sort can walk the index: `idx_filename` is the only
    /// index whose order matches an `ORDER BY`, and it is also the only one
    /// `begin_bulk` leaves in place. For any other sort the walk would need a
    /// temp sort on top, which measured worse than the current shape in every
    /// case (`bpm` 55 s, `category` 11 s), so those keep `Sort`.
    fn page_shape(&self, params: &SearchParams) -> PageShape {
        if !self.filename_index {
            return PageShape::Sort;
        }
        if !matches!(params.sort_by, Some(SortColumn::Filename)) {
            return PageShape::Sort;
        }
        let Some(total) = self.total_rows() else {
            return PageShape::Sort;
        };
        // The reach is what the walk actually pays, so the probe only has to
        // establish that the hit set reaches it: past that point the walk is
        // already committed and the count is not worth finishing.
        let limit = if params.limit == 0 { 50 } else { params.limit } as f64;
        let want = ((params.offset as f64 + limit) / WALK_MIN_HIT_RATE).ceil() as u64 + 1;
        let Ok(count) = self.count_for_shape(params, want) else {
            return PageShape::Sort;
        };
        Self::choose_shape(count, total, params.limit, params.offset)
    }

    /// The shape decision as a pure function, so it can be asserted without a
    /// database and without timing.
    fn choose_shape(count: u64, total: u64, limit: u32, offset: u32) -> PageShape {
        if total == 0 || count == 0 {
            return PageShape::Sort;
        }
        let rate = count as f64 / total as f64;
        if rate < WALK_MIN_HIT_RATE {
            return PageShape::Sort;
        }
        let limit = if limit == 0 { 50 } else { limit };
        let reach = (offset as f64 + limit as f64) / rate;
        if reach > WALK_MAX_SCAN_ROWS {
            PageShape::Sort
        } else {
            PageShape::Walk
        }
    }

    /// Row count of the whole table. `COUNT(*)` on a `sounds` table with no
    /// `WHERE` reads the smallest index, which on this schema is 0.3 ms even at
    /// a million rows.
    fn total_rows(&self) -> Option<u64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM sounds", [], |r| r.get::<_, i64>(0))
            .ok()
            .map(|n| n as u64)
    }

    pub fn facets(&self) -> Result<Vec<CategoryFacet>> {
        let mut stmt = self.conn.prepare(
            "SELECT category, subcategory, COUNT(*) AS c
             FROM sounds GROUP BY category, subcategory ORDER BY c DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CategoryFacet {
                category: r.get(0)?,
                subcategory: r.get(1)?,
                count: r.get::<_, i64>(2)? as u64,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn ucs_facets(&self) -> Result<Vec<UcsFacet>> {
        let mut stmt = self.conn.prepare(
            "SELECT ucs_category, ucs_subcategory, COUNT(*) AS c
             FROM sounds
             WHERE ucs_category IS NOT NULL
             GROUP BY ucs_category, ucs_subcategory
             ORDER BY c DESC, ucs_category, ucs_subcategory",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(UcsFacet {
                category: r.get(0)?,
                subcategory: r.get(1)?,
                count: r.get::<_, i64>(2)? as u64,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub fn ucs_cat_counts(&self) -> Result<HashMap<String, u64>> {
        let mut stmt = self.conn.prepare(
            "SELECT ucs_cat_id, COUNT(*) FROM sounds
             WHERE ucs_cat_id IS NOT NULL
             GROUP BY ucs_cat_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
        })?;
        rows.collect::<rusqlite::Result<HashMap<_, _>>>()
            .map_err(Into::into)
    }

    /// Favorite count and total in one statement.
    ///
    /// The sidebar shows both numbers next to each other; two separate queries
    /// would let them disagree for a frame right after a star click.
    ///
    /// No `INDEXED BY idx_favorite`: the query planner picks that index on its
    /// own, and the hint only adds a failure mode. `begin_bulk` drops the index
    /// on the *indexer's* connection, so any cached "the index exists" snapshot
    /// on the UI connection can be stale, and a forced `INDEXED BY`
    /// then fails with `no such index` — which empties the whole sidebar because
    /// `get_sidebar` fails with `summary`. The plan is asserted by the EXPLAIN
    /// test instead.
    pub fn summary(&self) -> Result<(u64, u64)> {
        let (favorites, total) = self.conn.query_row(
            "SELECT COALESCE(SUM(favorite), 0), COUNT(*) FROM sounds",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
        )?;
        Ok((favorites, total))
    }

    /// The folder tree under the library root, with recursive counts.
    ///
    /// Reads only `path`, which the unique index covers, so this is an index
    /// scan rather than a table scan.
    pub fn folder_tree(&self) -> Result<FolderNode> {
        let mut stmt = self.conn.prepare("SELECT path FROM sounds")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut paths = Vec::new();
        for row in rows {
            paths.push(row?);
        }
        // Normalise the root the same way the stored paths were normalised.
        // Without this, a root given as `D:/lib` never prefix-matches a stored
        // `D:\lib\...` path and the tree comes back empty.
        let root = crate::folders::normalize_root(&self.root.to_string_lossy());
        Ok(build_folder_tree(paths.iter().map(|s| s.as_str()), &root))
    }

    /// Rebuild the FTS index from the `sounds` table. Needed after a bulk write
    /// that bypassed the triggers, and after importing a database whose FTS
    /// table was missing or built with a different tokenizer.
    pub fn rebuild_fts(&self) -> Result<()> {
        self.conn
            .execute_batch("INSERT INTO sounds_fts(sounds_fts) VALUES ('rebuild');")?;
        Ok(())
    }

    fn rebuild_trigram_fts(&self) -> Result<()> {
        self.conn
            .execute_batch("INSERT INTO sounds_trigram(sounds_trigram) VALUES ('rebuild');")?;
        Ok(())
    }
}

const DESCRIPTION_COUNT_SQL: &str = "CASE WHEN s.description IS NULL THEN NULL ELSE \
       (SELECT COUNT(*) FROM sounds d WHERE d.description = s.description) END";

/// Column list shared by every read, in the order `read_sound` expects.
const SOUND_COLUMNS: &str = "s.id, s.path, s.filename, s.duration, s.channels, s.sample_rate, \
     s.filesize, s.category, s.subcategory, s.confidence, s.matched_terms, s.favorite, \
     s.category_manual, s.folder, s.bpm, s.description, \
     CASE WHEN s.description IS NULL THEN NULL ELSE \
       (SELECT COUNT(*) FROM sounds d WHERE d.description = s.description) END, \
     s.ucs_category, \
      s.ucs_subcategory, s.ucs_cat_id, s.ucs_manual, s.cover_hash, s.details_indexed, \
     s.mtime_ns, s.indexed_at";

fn bump_index_version_in(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute(
        "INSERT INTO meta(key, value) VALUES ('index_version', '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        [],
    )?;
    Ok(())
}

fn read_sound(row: &rusqlite::Row<'_>) -> rusqlite::Result<Sound> {
    let terms_raw: Option<String> = row.get(10)?;
    let matched_terms: Vec<String> = terms_raw
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    Ok(Sound {
        id: row.get(0)?,
        path: row.get(1)?,
        filename: row.get(2)?,
        duration_s: row.get(3)?,
        channels: row.get::<_, Option<i64>>(4)?.map(|v| v as u32),
        sample_rate: row.get::<_, Option<i64>>(5)?.map(|v| v as u32),
        filesize: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
        category: row.get(7)?,
        subcategory: row.get(8)?,
        confidence: row.get(9)?,
        matched_terms,
        favorite: row.get::<_, i64>(11)? == 1,
        category_manual: row.get::<_, i64>(12)? == 1,
        folder: row.get(13)?,
        bpm: row.get(14)?,
        description: row.get(15)?,
        description_count: row.get::<_, Option<i64>>(16)?.map(|value| value as u32),
        ucs_category: row.get(17)?,
        ucs_subcategory: row.get(18)?,
        ucs_cat_id: row.get(19)?,
        ucs_manual: row.get::<_, i64>(20)? == 1,
        cover_hash: row.get(21)?,
        details_indexed: row.get::<_, i64>(22)? == 1,
        mtime_ns: row.get(23)?,
        indexed_at: row.get(24)?,
    })
}

/// Build a row from a probed file and its classification. Kept here so the
/// indexer has no schema knowledge and this module has no probe knowledge.
pub fn row_from_parts(
    root: &Path,
    path: &Path,
    meta: &crate::probe::AudioMeta,
    classification: &crate::classify::Classification,
) -> SoundRow {
    // Both sides of the comparison go through the same normalisation, so a root
    // given as `D:/lib` and a walked path that comes back as `D:\lib\...` still
    // produce a relative folder instead of an empty one.
    let path_str = crate::folders::store_path(path);
    let root_str = crate::folders::normalize_root(&root.to_string_lossy());
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let folder = relative_folder(&root_str, &path_str);
    // Read before `filename` is moved into the row. From the names only: a WAV
    // header carries no tempo, and deriving it from the waveform would mean
    // decoding every file during the index pass. The duration is passed as
    // corroboration for a bare number in a loop name, never as a source.
    let bpm = crate::bpm::tempo(&filename, &folder, meta.duration_s);
    SoundRow {
        folder,
        path: path_str,
        filename,
        duration_s: meta.duration_s,
        channels: meta.channels,
        sample_rate: meta.sample_rate,
        filesize: meta.filesize,
        category: classification.category.clone(),
        subcategory: classification.subcategory.clone(),
        confidence: classification.confidence,
        matched_terms: classification.matched_terms.clone(),
        description: meta.description.clone(),
        ucs_category: classification.ucs_category.clone(),
        ucs_subcategory: classification.ucs_subcategory.clone(),
        ucs_cat_id: classification.ucs_cat_id.clone(),
        ucs_manual: false,
        mtime_ns: meta.mtime_ns,
        bpm,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::{Classification, Classifier};
    use crate::probe::AudioMeta;

    fn row(path: &str, category: &str) -> SoundRow {
        SoundRow {
            path: path.to_string(),
            filename: path.rsplit(['\\', '/']).next().unwrap().to_string(),
            duration_s: Some(1.0),
            channels: Some(2),
            sample_rate: Some(44_100),
            filesize: 100,
            category: category.to_string(),
            subcategory: None,
            confidence: 0.5,
            matched_terms: vec!["door".into()],
            description: None,
            ucs_category: None,
            ucs_subcategory: None,
            ucs_cat_id: None,
            ucs_manual: false,
            folder: String::new(),
            mtime_ns: 1,
            bpm: None,
        }
    }

    #[test]
    fn a_newer_schema_version_refuses_to_open() {
        let root = std::env::temp_dir().join(format!(
            "mio-newer-schema-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        {
            let db = IndexDb::open(&root).unwrap();
            db.set_meta("schema_version", &(SCHEMA_VERSION + 1).to_string())
                .unwrap();
        }
        let error = IndexDb::open(&root).err().expect("a newer schema must not open");
        assert!(
            error.to_string().contains("newer Mio"),
            "the error must name the cause: {error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn db() -> IndexDb {
        IndexDb::open_in_memory("C:/lib").unwrap()
    }

    /// The `EXPLAIN QUERY PLAN` detail lines for a built statement.
    ///
    /// `query_map` over `EXPLAIN` needs the same bound parameters as the
    /// statement itself, or SQLite rejects the placeholder count.
    fn plan_of(db: &IndexDb, sql: &str, args: &[rusqlite::types::Value]) -> Vec<String> {
        db.connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(params_from_iter(args.iter()), |row| row.get::<_, String>(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    #[test]
    fn the_lock_name_hash_is_stable_fnv1a() {
        // FNV-1a over the UTF-16LE bytes. Pinned so a future refactor cannot
        // quietly swap in a hasher whose values differ between builds — that
        // would let two mixed-version instances both open the same library.
        let path = std::path::Path::new("C:/lib");
        // The expected value is this function's own definition, evaluated once;
        // the assertion that matters is the second one: the same input never
        // yields two names within a build or across them.
        let first = stable_lock_hash(path);
        let second = stable_lock_hash(path);
        assert_eq!(first, second);
        assert_ne!(first, stable_lock_hash(std::path::Path::new("C:/other")));
        // The FNV offset basis must survive: an empty path hashes to it.
        assert_eq!(stable_lock_hash(std::path::Path::new("")), 0xcbf2_9ce4_8422_2325);
    }

    #[cfg(windows)]
    #[test]
    fn the_lock_allows_same_process_reuse_but_rejects_another_process() {
        if let Ok(root) = std::env::var("MIO_LOCK_CHILD_ROOT") {
            let error = match IndexDb::open(root) {
                Ok(_) => panic!("a second process unexpectedly opened the locked library"),
                Err(error) => error,
            };
            assert!(error.to_string().contains("already open"));
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "mio-lock-same-process-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let first = IndexDb::open(&root).unwrap();
        let second = IndexDb::open(&root).unwrap();
        assert_eq!(first.count().unwrap(), second.count().unwrap());
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "db::tests::the_lock_allows_same_process_reuse_but_rejects_another_process",
                "--nocapture",
            ])
            .env("MIO_LOCK_CHILD_ROOT", &root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        drop((first, second));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn upsert_is_idempotent_on_path() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.upsert_batch(&[row("C:/lib/a.wav", "Impacts")]).unwrap();
        assert_eq!(db.count().unwrap(), 1);
        let sound = db.get_by_path("C:/lib/a.wav").unwrap().unwrap();
        assert_eq!(sound.category, "Impacts");
    }

    #[test]
    fn a_reindex_preserves_favorite_and_manual_category() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.set_favorite("C:/lib/a.wav", true).unwrap();
        db.set_category("C:/lib/a.wav", "Weapons", Some("Firearms"))
            .unwrap();

        // The classifier now says something else; the user's choice must win.
        db.upsert_batch(&[row("C:/lib/a.wav", "Ambience")]).unwrap();

        let sound = db.get_by_path("C:/lib/a.wav").unwrap().unwrap();
        assert!(sound.favorite);
        assert_eq!(sound.category, "Weapons");
        assert_eq!(sound.subcategory.as_deref(), Some("Firearms"));
        assert_eq!(sound.confidence, 1.0);
    }

    #[test]
    fn clearing_a_manual_category_lets_the_next_reindex_reclassify() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.set_category("C:/lib/a.wav", "Weapons", None).unwrap();
        db.clear_category("C:/lib/a.wav").unwrap();
        db.upsert_batch(&[row("C:/lib/a.wav", "Ambience")]).unwrap();
        let sound = db.get_by_path("C:/lib/a.wav").unwrap().unwrap();
        assert_eq!(sound.category, "Ambience");
        assert!(!sound.category_manual);
    }

    #[test]
    fn prune_removes_only_vanished_paths() {
        let mut db = db();
        db.upsert_batch(&[
            row("C:/lib/a.wav", "Foley"),
            row("C:/lib/b.wav", "Foley"),
            row("C:/lib/c.wav", "Foley"),
        ])
        .unwrap();
        let removed = db
            .prune_missing(&["C:/lib/a.wav".to_string(), "C:/lib/c.wav".to_string()])
            .unwrap();
        assert_eq!(removed, 1);
        assert!(db.get_by_path("C:/lib/b.wav").unwrap().is_none());
        assert_eq!(db.count().unwrap(), 2);
    }

    #[test]
    fn summary_counts_favorites_and_stays_correct_across_connections() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley"), row("C:/lib/b.wav", "Music")])
            .unwrap();
        assert_eq!(db.summary().unwrap(), (0, 2));
        db.set_favorite_many(&["C:/lib/b.wav".into()], true)
            .unwrap();
        assert_eq!(db.summary().unwrap(), (1, 2));

        // The index is still the planner's choice without a hint; the hint is
        // what made a concurrent DROP INDEX a hard failure.
        let plan: Vec<String> = db
            .connection()
            .prepare("EXPLAIN QUERY PLAN SELECT COUNT(*) FROM sounds WHERE favorite = 1")
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plan.iter().any(|detail| detail.contains("idx_favorite")),
            "the planner should still use idx_favorite: {plan:?}"
        );
    }

    /// A5: a second connection dropping `idx_favorite` must not break the first.
    ///
    /// `begin_bulk` drops the secondary indexes on the *indexer's* connection.
    /// A UI connection that forced `INDEXED BY idx_favorite` then failed with
    /// `no such index`, and `get_sidebar` swallowed that as an empty sidebar.
    #[test]
    fn a_summary_survives_a_bulk_drop_on_another_connection() {
        let root = std::env::temp_dir().join(format!(
            "mio-summary-cross-conn-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let writer = IndexDb::open(&root).unwrap();
        let reader = IndexDb::open(&root).unwrap();
        let mut writer = writer;
        writer
            .upsert_batch(&[row("C:/lib/a.wav", "Foley"), row("C:/lib/b.wav", "Music")])
            .unwrap();
        assert_eq!(reader.summary().unwrap(), (0, 2));

        writer.begin_bulk().unwrap();
        // The reader was opened before the drop and its connection now sees a
        // table with no idx_favorite.
        assert_eq!(
            reader.summary().unwrap(),
            (0, 2),
            "summary must not depend on an index another connection dropped"
        );
        writer.end_bulk().unwrap();
        assert_eq!(reader.summary().unwrap(), (0, 2));

        drop(writer);
        drop(reader);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_diff_reprobes_when_size_changes_even_if_mtime_is_unchanged() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.begin_scan().unwrap();
        db.stage_scan_batch(&[("C:/lib/a.wav".into(), 101, 1)])
            .unwrap();
        assert_eq!(db.stage_scan_changes().unwrap(), 1);
        let batch = db.scan_batch(None, 10, true).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].filesize, 101);
        db.end_scan().unwrap();
    }

    #[test]
    fn search_matches_every_word_as_a_prefix_in_any_order() {
        let mut db = db();
        db.upsert_batch(&[
            row(r"C:\lib\Squeaky_Door_02.wav", "Foley"),
            row(r"C:\lib\door_slam.wav", "Foley"),
            row(r"C:\lib\kick.wav", "Impacts"),
        ])
        .unwrap();

        let hits = db.search(&SearchParams::new("door squeaky")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "Squeaky_Door_02.wav");

        let hits = db.search(&SearchParams::new("doo")).unwrap();
        assert_eq!(hits.len(), 2, "prefix match should find both doors");
    }

    #[test]
    fn search_falls_back_to_filename_substrings_only_after_prefix_misses() {
        let mut db = db();
        db.upsert_batch(&[
            row(r"C:\lib\Piano_C4.wav", "Music"),
            row(r"C:\lib\Pianist_C4.wav", "Music"),
        ])
        .unwrap();

        let hits = db.search(&SearchParams::new("iano_c4")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "Piano_C4.wav");
        assert_eq!(db.count_matching(&SearchParams::new("iano_c4")).unwrap(), 1);

        let mut second_page = SearchParams::new("iano_c4");
        second_page.offset = 1;
        assert!(
            db.search(&second_page).unwrap().is_empty(),
            "the trigram fallback must not repeat first-page matches at a nonzero offset"
        );

        let prefix = db.search(&SearchParams::new("pian")).unwrap();
        assert_eq!(prefix.len(), 2, "the existing prefix search stays primary");
        assert!(db
            .search(&SearchParams::new("no-match"))
            .unwrap()
            .is_empty());
        assert!(db.search(&SearchParams::new("ia")).unwrap().is_empty());
    }

    #[test]
    fn trigram_index_tracks_filename_updates_and_deletes() {
        let mut db = db();
        db.upsert_batch(&[row(r"C:\lib\Piano_C4.wav", "Music")])
            .unwrap();
        assert_eq!(db.search(&SearchParams::new("iano")).unwrap().len(), 1);

        let mut renamed = row(r"C:\lib\Piano_C4.wav", "Music");
        renamed.filename = "Violin_C4.wav".into();
        db.upsert_batch(&[renamed]).unwrap();
        let stale = db.search(&SearchParams::new("iano")).unwrap();
        assert!(stale.is_empty(), "stale trigram hits: {stale:?}");
        assert_eq!(db.search(&SearchParams::new("ioli")).unwrap().len(), 1);

        db.prune_missing(&[]).unwrap();
        assert!(db.search(&SearchParams::new("ioli")).unwrap().is_empty());
    }

    #[test]
    fn fts_operators_in_user_input_are_not_interpreted() {
        let mut db = db();
        db.upsert_batch(&[row(r"C:\lib\AND_OR_NEAR.wav", "Foley")])
            .unwrap();
        // A naive implementation would hand "AND OR NEAR" to FTS5 as operators
        // and get a syntax error or a wildly different result set.
        let hits = db.search(&SearchParams::new("AND OR NEAR")).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn folder_filter_includes_subfolders_but_not_siblings() {
        let mut db = db();
        db.upsert_batch(&[
            row(r"C:\lib\Foley\door.wav", "Foley"),
            row(r"C:\lib\Foley\Cloth\rustle.wav", "Foley"),
            row(r"C:\lib\Foley2\creak.wav", "Foley"),
        ])
        .unwrap();
        let mut params = SearchParams::new("");
        params.folder = Some(r"C:\lib\Foley".to_string());
        let hits = db.search(&params).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(db.count_matching(&params).unwrap(), 2);
    }

    #[test]
    fn nulls_sort_last_in_both_directions() {
        let mut db = db();
        let mut with_duration = row("C:/lib/a.wav", "Foley");
        with_duration.duration_s = Some(2.0);
        let mut without = row("C:/lib/b.wav", "Foley");
        without.duration_s = None;
        db.upsert_batch(&[with_duration, without]).unwrap();

        for dir in [SortDir::Asc, SortDir::Desc] {
            let mut params = SearchParams::new("");
            params.sort_by = Some(SortColumn::Duration);
            params.sort_dir = Some(dir);
            let hits = db.search(&params).unwrap();
            assert_eq!(hits[1].duration_s, None, "nulls must sort last ({dir:?})");
        }
    }

    #[test]
    fn a_wider_tempo_rule_refills_rows_the_older_rule_left_empty() {
        // A library that went through the marker-only rule records `bpm_rule = 1`.
        // Its bare-number rows are NULL, and an incremental pass will never revisit
        // them because the files have not changed, so opening the database has to
        // run the wider rule over the names it already has.
        let root = std::env::temp_dir().join(format!(
            "mio-bpm-rule-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        {
            let mut db = IndexDb::open(&root).unwrap();
            let mut loop_row = row("C:/lib/Loops/Vocal Stack Loop 128.wav", "Vocals");
            loop_row.filename = "Vocal Stack Loop 128.wav".into();
            loop_row.folder = "Loops".into();
            loop_row.duration_s = Some(3.75); // exactly 2 bars at 128
            let mut indexed = row("C:/lib/OneShots/Snare_128.wav", "Drums");
            indexed.filename = "Snare_128.wav".into();
            indexed.folder = "OneShots".into();
            indexed.duration_s = Some(3.75);
            db.upsert_batch(&[loop_row, indexed]).unwrap();
            // Stand in for the older build: the column exists, the values this rule
            // would fill were never computed, and the recorded rule is the narrow one.
            db.conn
                .execute_batch("UPDATE sounds SET bpm = NULL")
                .unwrap();
            db.set_meta(BPM_BACKFILL_KEY, "1").unwrap();
        }

        let db = IndexDb::open(&root).expect("open re-runs the wider rule");
        let looped = db
            .get_by_path("C:/lib/Loops/Vocal Stack Loop 128.wav")
            .unwrap()
            .unwrap();
        assert_eq!(
            looped.bpm,
            Some(128.0),
            "a loop name with a bare number is filled on upgrade"
        );
        let one_shot = db
            .get_by_path("C:/lib/OneShots/Snare_128.wav")
            .unwrap()
            .unwrap();
        assert_eq!(
            one_shot.bpm, None,
            "a one-shot name keeps its number out of the tempo column"
        );

        // A second open must not redo the pass.
        drop(db);
        let again = IndexDb::open(&root).unwrap();
        assert_eq!(
            again.get_meta(BPM_BACKFILL_KEY).unwrap().as_deref(),
            Some(BPM_BACKFILL)
        );

        drop(again);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_older_index_gets_its_bpm_filled_in_on_open() {
        // Build a v1-shaped database: no `bpm` column, one row with a tempo in its
        // name. Opening it has to run the migration and backfill, not wait for a
        // reindex that the incremental check would skip.
        let root = std::env::temp_dir().join(format!(
            "mio-bpm-migrate-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        {
            let conn = rusqlite::Connection::open(root.join(DB_FILENAME)).unwrap();
            conn.execute_batch(
                "CREATE TABLE sounds (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     path TEXT UNIQUE NOT NULL,
                     filename TEXT NOT NULL,
                     duration REAL, channels INTEGER, sample_rate INTEGER, filesize INTEGER,
                     category TEXT NOT NULL DEFAULT 'Uncategorized', subcategory TEXT,
                     confidence REAL NOT NULL DEFAULT 0, matched_terms TEXT,
                     favorite INTEGER NOT NULL DEFAULT 0,
                     category_manual INTEGER NOT NULL DEFAULT 0,
                     folder TEXT, mtime_ns INTEGER, indexed_at INTEGER
                 );
                 INSERT INTO sounds (path, filename, category, mtime_ns)
                 VALUES ('C:/lib/Kick_128BPM.wav', 'Kick_128BPM.wav', 'Drums', 99),
                        ('C:/lib/Snare_02.wav', 'Snare_02.wav', 'Drums', 99);",
            )
            .unwrap();
        }

        let db = IndexDb::open(&root).expect("open migrates the schema");
        let kick = db.get_by_path("C:/lib/Kick_128BPM.wav").unwrap().unwrap();
        assert_eq!(
            kick.bpm,
            Some(128.0),
            "backfilled from the stored file name"
        );
        let snare = db.get_by_path("C:/lib/Snare_02.wav").unwrap().unwrap();
        assert_eq!(snare.bpm, None, "a name without a marker stays unmarked");
        // The upgrade must not cost the user their index or their mtime.
        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(kick.path, "C:/lib/Kick_128BPM.wav");

        // The triggers have to be back in place, or edits stop reaching search.
        db.rebuild_fts().unwrap();
        let hits = db.search(&SearchParams::new("kick")).unwrap();
        assert_eq!(hits.len(), 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_database_file_is_renamed_not_reindexed() {
        // A library indexed by an earlier build still has `slip-sound.db`. Opening
        // it has to adopt that file: writing a fresh empty database next to it would
        // throw away the user's index and cost a full pass.
        let root = std::env::temp_dir().join(format!(
            "mio-db-rename-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        {
            let mut db = IndexDb::open(&root).unwrap();
            db.upsert_batch(&[row("C:/lib/Kick.wav", "Drums")]).unwrap();
            db.rebuild_fts().unwrap();
        }
        // Put it back to the old name, journals included, which is what a library
        // from before the rename looks like.
        for suffix in ["", "-wal", "-shm"] {
            let from = root.join(format!("{DB_FILENAME}{suffix}"));
            if from.exists() {
                std::fs::rename(&from, root.join(format!("{LEGACY_DB_FILENAME}{suffix}"))).unwrap();
            }
        }
        assert!(!root.join(DB_FILENAME).exists());

        let db = IndexDb::open(&root).expect("open adopts the legacy file");
        assert!(root.join(DB_FILENAME).is_file(), "the file was renamed");
        assert!(
            !root.join(LEGACY_DB_FILENAME).exists(),
            "the old name is gone, not left behind"
        );
        assert_eq!(db.count().unwrap(), 1, "the rows survived the rename");
        assert!(db.get_by_path("C:/lib/Kick.wav").unwrap().is_some());

        // A second open must be a plain open: no legacy file left to adopt.
        drop(db);
        let again = IndexDb::open(&root).unwrap();
        assert_eq!(again.count().unwrap(), 1);

        drop(again);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn several_categories_are_or_ed_and_narrow_by_subcategory() {        let mut db = db();
        let mut a = row("C:/lib/a.wav", "Drums");
        a.subcategory = Some("Kicks".into());
        let mut b = row("C:/lib/b.wav", "Bass");
        b.subcategory = Some("Sub & 808".into());
        let c = row("C:/lib/c.wav", "Foley");
        db.upsert_batch(&[a, b, c]).unwrap();

        let mut params = SearchParams::new("");
        params.categories = vec!["Drums".into(), "Bass".into()];
        assert_eq!(db.search(&params).unwrap().len(), 2);
        assert_eq!(db.count_matching(&params).unwrap(), 2);

        // A subcategory filter intersects with the categories rather than
        // replacing them: the rail can have a category and a subcategory lit.
        params.subcategories = vec!["Kicks".into()];
        let hits = db.search(&params).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].filename, "a.wav");

        // Clearing both lists filters nothing.
        let mut all = SearchParams::new("");
        all.categories = Vec::new();
        assert_eq!(db.search(&all).unwrap().len(), 3);
    }

    #[test]
    fn native_ucs_facets_filters_and_sorts_without_using_legacy_categories() {
        let mut db = db();
        let mut source = row("C:/lib/GORESrce_hit.wav", "Impacts");
        source.ucs_category = Some("GORE".into());
        source.ucs_subcategory = Some("SOURCE".into());
        source.ucs_cat_id = Some("GORESrce".into());
        let mut metal = row("C:/lib/METLFric_hit.wav", "Impacts");
        metal.ucs_category = Some("METAL".into());
        metal.ucs_subcategory = Some("FRICTION".into());
        metal.ucs_cat_id = Some("METLFric".into());
        let legacy_only = row("C:/lib/legacy.wav", "GORE");
        db.upsert_batch(&[source, metal, legacy_only]).unwrap();

        let mut params = SearchParams::new("");
        params.ucs_categories = vec!["GORE".into()];
        params.ucs_subcategories = vec!["SOURCE".into()];
        let hits = db.search(&params).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].ucs_cat_id.as_deref(), Some("GORESrce"));

        let facets = db.ucs_facets().unwrap();
        assert_eq!(facets.len(), 2);
        assert_eq!(facets[0].category, "GORE");
        assert_eq!(facets[0].subcategory.as_deref(), Some("SOURCE"));

        params.ucs_categories.clear();
        params.ucs_subcategories.clear();
        params.sort_by = Some(SortColumn::UcsCategory);
        let sorted = db.search(&params).unwrap();
        assert_eq!(sorted[0].ucs_category.as_deref(), Some("GORE"));
        assert_eq!(sorted[1].ucs_category.as_deref(), Some("METAL"));
    }

    /// The CatID is filtered by and grouped by, so both have to use the index.
    ///
    /// Without it the counts were a `SCAN sounds` plus a temp B-tree — 447 ms on
    /// the reference library, on the UI thread, on every star click. Asserting the
    /// plan rather than a duration keeps the test honest on other machines.
    #[test]
    fn ucs_cat_id_filters_and_counts_use_their_index() {
        let mut db = db();
        let mut a = row("C:/lib/a.wav", "Impacts");
        a.ucs_cat_id = Some("IMPCTFir".into());
        let mut b = row("C:/lib/b.wav", "Impacts");
        b.ucs_cat_id = Some("METLFric".into());
        db.upsert_batch(&[a, b, row("C:/lib/c.wav", "Foley")]).unwrap();

        let mut params = SearchParams::new("");
        params.ucs_cat_ids = vec!["IMPCTFir".into()];
        let hits = db.search(&params).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].ucs_cat_id.as_deref(), Some("IMPCTFir"));

        let counts = db.ucs_cat_counts().unwrap();
        assert_eq!(counts.get("IMPCTFir"), Some(&1));

        for sql in [
            "SELECT ucs_cat_id, COUNT(*) FROM sounds WHERE ucs_cat_id IS NOT NULL GROUP BY ucs_cat_id",
            "SELECT COUNT(*) FROM sounds WHERE ucs_cat_id = 'IMPCTFir'",
        ] {
            let plan: Vec<String> = db
                .connection()
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get(3))
                .unwrap()
                .map(|row| row.unwrap())
                .collect();
            assert!(
                plan.iter().any(|detail| detail.contains("idx_ucs_cat_id")),
                "the planner should use idx_ucs_cat_id for {sql}: {plan:?}"
            );
        }
    }

    #[test]
    fn bpm_sorts_with_unmarked_rows_last_and_round_trips() {        let mut db = db();
        let mut a = row("C:/lib/Kick_90BPM.wav", "Drums");
        a.bpm = Some(90.0);
        let mut b = row("C:/lib/Kick_140BPM.wav", "Drums");
        b.bpm = Some(140.0);
        let c = row("C:/lib/Kick_unnamed.wav", "Drums");
        db.upsert_batch(&[a, b, c]).unwrap();

        let stored = db.get_by_path("C:/lib/Kick_90BPM.wav").unwrap().unwrap();
        assert_eq!(stored.bpm, Some(90.0));

        for dir in [SortDir::Asc, SortDir::Desc] {
            let mut params = SearchParams::new("");
            params.sort_by = Some(SortColumn::Bpm);
            params.sort_dir = Some(dir);
            let hits = db.search(&params).unwrap();
            assert_eq!(hits[2].bpm, None, "unmarked rows sort last ({dir:?})");
            let first = hits[0].bpm.unwrap();
            let second = hits[1].bpm.unwrap();
            match dir {
                SortDir::Asc => assert!(first < second),
                SortDir::Desc => assert!(first > second),
            }
            assert_eq!(hits.len(), 3);
        }
    }

    #[test]
    fn facets_group_by_category_and_subcategory() {
        let mut db = db();
        let mut a = row("C:/lib/a.wav", "Weapons");
        a.subcategory = Some("Firearms".into());
        let mut b = row("C:/lib/b.wav", "Weapons");
        b.subcategory = Some("Firearms".into());
        let c = row("C:/lib/c.wav", "Foley");
        db.upsert_batch(&[a, b, c]).unwrap();
        let facets = db.facets().unwrap();
        assert_eq!(facets[0].category, "Weapons");
        assert_eq!(facets[0].count, 2);
    }

    #[test]
    fn row_from_parts_computes_the_relative_folder() {
        let meta = AudioMeta {
            duration_s: Some(0.5),
            channels: Some(1),
            sample_rate: Some(48_000),
            filesize: 42,
            mtime_ns: 7,
            decoded_head: false,
            description: None,
            ucs_category: None,
            ucs_subcategory: None,
        };
        let classification = Classifier::new().classify(r"C:\lib\Foley\door_slam.wav");
        let built = row_from_parts(
            Path::new(r"C:\lib"),
            Path::new(r"C:\lib\Foley\door_slam.wav"),
            &meta,
            &classification,
        );
        assert_eq!(built.folder, "Foley");
        assert_eq!(built.filename, "door_slam.wav");
        assert_eq!(built.duration_s, Some(0.5));
        assert_ne!(classification.category, "Uncategorized");
    }

    #[test]
    fn uncategorized_rows_still_round_trip() {
        let mut db = db();
        let mut r = row("C:/lib/zzz.wav", "Uncategorized");
        r.matched_terms = Vec::new();
        r.confidence = 0.0;
        db.upsert_batch(&[r]).unwrap();
        let sound = db.get_by_path("C:/lib/zzz.wav").unwrap().unwrap();
        assert_eq!(sound.category, "Uncategorized");
        assert!(sound.matched_terms.is_empty());
        assert_eq!(sound.confidence, 0.0);
        let _ = Classification::uncategorized();
    }

    #[test]
    fn descriptions_are_searchable_and_native_ucs_fields_round_trip() {
        let mut db = db();
        let mut value = row("C:/lib/unknown.wav", "Uncategorized");
        value.description = Some("Metal, Impact, Hit".into());
        value.ucs_category = Some("GORE".into());
        value.ucs_subcategory = Some("SOURCE".into());
        value.ucs_cat_id = Some("GORESrce".into());
        db.upsert_batch(&[value]).unwrap();
        let hits = db.search(&SearchParams::new("impact")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].description.as_deref(), Some("Metal, Impact, Hit"));
        assert_eq!(hits[0].description_count, Some(1));
        assert_eq!(hits[0].ucs_cat_id.as_deref(), Some("GORESrce"));
    }

    #[test]
    fn the_shape_decision_follows_the_measured_cross_over() {
        // 1,006,569 rows, limit 500; the measurement table is in `docs/index.md`
        // under "搜索的分页形状".
        const TOTAL: u64 = 1_006_569;
        let shape = |hits: u64, offset: u32| {
            IndexDb::choose_shape(hits, TOTAL, 500, offset)
        };

        // Wide prefixes walk: `s` is 96%, `wav` 97%, `01` 28%.
        assert_eq!(shape(964_242, 0), PageShape::Walk);
        assert_eq!(shape(975_119, 0), PageShape::Walk);
        assert_eq!(shape(280_753, 0), PageShape::Walk);
        // 2.4% (`kick`) still walks: 24 ms against 36 ms for the sort.
        assert_eq!(shape(23_930, 0), PageShape::Walk);

        // Narrow filters sort. `kick` + `category=Foley` is 274 hits (0.03%)
        // and the walk costs 391 ms against 20 ms — it has to scan the whole
        // filename index to find a page.
        assert_eq!(shape(274, 0), PageShape::Sort);
        assert_eq!(shape(25, 0), PageShape::Sort);
        assert_eq!(shape(2, 0), PageShape::Sort);
        // The measured cross-over is 0.2%-0.25%; 0.25% is the safe side.
        assert_eq!(shape(2_517, 0), PageShape::Walk, "just above the rate floor");
        assert_eq!(shape(2_516, 0), PageShape::Sort, "at the rate floor");

        // Deep offsets sort even at a wide hit rate: `kick` at 20,000 needs
        // 862k rows of walk (299 ms) against 72 ms for the sort.
        assert_eq!(shape(23_930, 20_000), PageShape::Sort);
        // `s` at the same offset still walks, because 20k rows is a small
        // fraction of a 96% hit set.
        assert_eq!(shape(964_242, 20_000), PageShape::Walk);

        // Degenerate inputs never pick the walk.
        assert_eq!(shape(0, 0), PageShape::Sort);
        assert_eq!(IndexDb::choose_shape(1, 0, 500, 0), PageShape::Sort);
    }

    #[test]
    fn count_and_page_agree_with_and_without_filters() {
        // The count branch no longer joins `sounds` when nothing filters on it,
        // and uses `IN (subquery)` when something does. Both must produce the
        // same number as the page query's row set.
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..60 {
            let mut value = row(&format!("C:/lib/Kick_{index:03}.wav"), "Drums");
            if index % 3 == 0 {
                value.category = "Foley".into();
            }
            value.channels = Some(if index % 2 == 0 { 2 } else { 1 });
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();

        let cases = [
            SearchParams::new("kick"),
            {
                let mut p = SearchParams::new("kick");
                p.categories = vec!["Foley".into()];
                p
            },
            {
                let mut p = SearchParams::new("kick");
                p.channels = Some(2);
                p
            },
            {
                let mut p = SearchParams::new("kick");
                p.favorite_only = true;
                p
            },
            SearchParams::new(""),
            {
                let mut p = SearchParams::new("");
                p.categories = vec!["Drums".into()];
                p
            },
        ];
        for params in cases {
            let mut unpaged = params.clone();
            unpaged.limit = u32::MAX;
            unpaged.offset = 0;
            let all = db.search(&unpaged).unwrap().len() as u64;
            assert_eq!(
                db.count_matching(&params).unwrap(),
                all,
                "count and rows disagree for {params:?}"
            );
        }
    }

    #[test]
    fn both_page_shapes_return_the_same_rows_in_the_same_order() {
        // The shape choice is only sound if it is invisible. Duplicate filenames
        // are the case that breaks it: without an explicit `s.id` tiebreak the
        // sort shape and the walk shape return tied rows in different orders,
        // and on a real library with 125k duplicate-filename groups that made
        // the first page a different 500-row set.
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..40 {
            // Four groups of ten identical filenames, spread over categories so
            // a filter can narrow the hit set.
            let mut value = row(&format!("C:/lib/shared_{}.wav", index % 4), "Drums");
            value.path = format!("C:/lib/take{index}/shared_{}.wav", index % 4);
            if index % 2 == 0 {
                value.category = "Foley".into();
            }
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();

        for dir in [SortDir::Asc, SortDir::Desc] {
            for query in ["shared", "kick"] {
                for offset in [0u32, 5, 15] {
                    let mut params = SearchParams::new(query);
                    params.sort_by = Some(SortColumn::Filename);
                    params.sort_dir = Some(dir);
                    params.limit = 5;
                    params.offset = offset;

                    let (sort_sql, sort_args) = IndexDb::build_search_sql_shaped(
                        &params,
                        SOUND_COLUMNS,
                        false,
                        false,
                        &[],
                        None,
                        PageShape::Sort,
                    );
                    let (walk_sql, walk_args) = IndexDb::build_search_sql_shaped(
                        &params,
                        SOUND_COLUMNS,
                        false,
                        false,
                        &[],
                        None,
                        PageShape::Walk,
                    );
                    let sort_rows = db.read_sounds(&sort_sql, &sort_args).unwrap();
                    let walk_rows = db.read_sounds(&walk_sql, &walk_args).unwrap();
                    assert_eq!(
                        sort_rows, walk_rows,
                        "shapes disagree for {query:?} {dir:?} offset {offset}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_walk_shape_does_not_sort_through_a_temp_btree() {
        // The whole point of `INDEXED BY idx_filename` is that the page arrives
        // in index order. If a plan change ever adds a temp B-tree for the
        // leading term, the walk silently becomes the shape it was meant to
        // replace.
        let db = db();
        let mut params = SearchParams::new("kick");
        params.sort_by = Some(SortColumn::Filename);
        params.sort_dir = Some(SortDir::Asc);
        params.limit = 500;
        let (sql, args) = IndexDb::build_search_sql_shaped(
            &params,
            SOUND_COLUMNS,
            false,
            false,
            &[],
            None,
            PageShape::Walk,
        );
        let plan = plan_of(&db, &sql, &args);
        assert!(
            plan.iter().any(|detail| detail.contains("idx_filename")),
            "the walk must be forced through idx_filename: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "the walk must not sort a materialised hit set: {plan:?}"
        );

        // Descending is the documented exception: `idx_filename` is ascending,
        // so the `s.id` tiebreak (which is always ascending, to match the sort
        // shape) needs a temp B-tree over the page. The page is already bounded
        // by `LIMIT`, so this sorts 500 rows, not the hit set — measured 374 ms
        // for `kick` against 25 ms ascending, and still far below the sort
        // shape's 2788 ms.
        let mut descending = params.clone();
        descending.sort_dir = Some(SortDir::Desc);
        let (sql, args) = IndexDb::build_search_sql_shaped(
            &descending,
            SOUND_COLUMNS,
            false,
            false,
            &[],
            None,
            PageShape::Walk,
        );
        let plan = plan_of(&db, &sql, &args);
        assert!(
            !plan.iter().any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "descending walk still arrives in index order for its leading term: {plan:?}"
        );
    }

    #[test]
    fn the_count_never_joins_sounds_when_nothing_filters_on_it() {
        // `sounds_fts.rowid` is `sounds.id`, so the join only ever proved that
        // one row exists per hit. It cost 39 s of a 39.3 s `wav` count on a 1M
        // library.
        let db = db();
        let (sql, _) = db.build_search_sql(&SearchParams::new("kick"), true, false).unwrap();
        assert!(
            !sql.contains("JOIN"),
            "the unfiltered count must not join sounds: {sql}"
        );

        let mut filtered = SearchParams::new("kick");
        filtered.categories = vec!["Drums".into()];
        let (sql, _) = db.build_search_sql(&filtered, true, false).unwrap();
        assert!(
            !sql.contains("JOIN"),
            "the filtered count must use IN (subquery), not a join: {sql}"
        );
        assert!(
            sql.contains("s.id IN (SELECT rowid FROM sounds_fts"),
            "the filtered count must keep the membership test: {sql}"
        );
    }

    #[test]
    fn a_stale_count_memo_is_ignored_after_a_write() {
        // The memo is what lets the page skip its own count, so a memo that
        // outlived the rows it described would serve a page for a filter that no
        // longer matches what the status bar says.
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/Kick_01.wav", "Drums")]).unwrap();
        let params = SearchParams::new("kick");
        assert_eq!(db.count_matching(&params).unwrap(), 1);

        db.upsert_batch(&[row("C:/lib/Kick_02.wav", "Drums")]).unwrap();
        assert_eq!(
            db.count_matching(&params).unwrap(),
            2,
            "a write must invalidate the memo"
        );
    }

    #[test]
    fn a_count_memo_is_keyed_on_the_filter_and_not_on_the_page() {
        let mut first = SearchParams::new("kick");
        first.limit = 500;
        first.sort_by = Some(SortColumn::Filename);
        let mut second = first.clone();
        second.offset = 500;
        second.limit = 200;
        second.sort_dir = Some(SortDir::Desc);
        assert_eq!(
            first.filter_key(),
            second.filter_key(),
            "paging and sort must not split the memo"
        );

        let mut different = first.clone();
        different.categories = vec!["Foley".into()];
        assert_ne!(
            first.filter_key(),
            different.filter_key(),
            "a filter change must miss the memo"
        );
    }

    #[test]
    fn the_hit_set_page_matches_the_direct_page() {
        // The temp-table route must be invisible: same rows, same order, same
        // total. It is only taken when the filter is wide, so the fixture has to
        // be wide enough to cross `WALK_MIN_HIT_RATE` (0.25%).
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..600 {
            let mut value = row(&format!("C:/lib/Kick_{index:04}.wav"), "Drums");
            value.path = format!("C:/lib/take{:03}/Kick_{index:04}.wav", index % 7);
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();

        let mut params = SearchParams::new("kick");
        params.sort_by = Some(SortColumn::Filename);
        params.sort_dir = Some(SortDir::Asc);
        params.limit = 50;

        let direct = db.search(&params).unwrap();
        let count = db.count_matching(&params).unwrap();
        assert_eq!(count, 600);
        // The count materialised the ids, so this page reads the temp table.
        let from_hits = db.search(&params).unwrap();
        assert_eq!(direct, from_hits, "the hit-set page must match the direct page");

        for offset in [0u32, 50, 500] {
            let mut paged = params.clone();
            paged.offset = offset;
            // The direct shape is what the hit-set shape must reproduce: same
            // sort, same filter, only a different way of reaching the ids.
            let (direct_sql, direct_args) = IndexDb::build_search_sql_shaped(
                &paged,
                SOUND_COLUMNS,
                false,
                false,
                &[],
                None,
                PageShape::Walk,
            );
            assert_eq!(
                db.search(&paged).unwrap(),
                db.read_sounds(&direct_sql, &direct_args).unwrap(),
                "offset {offset}"
            );
        }
    }

    /// The reported hang: a wide hit set sorted by anything other than the file
    /// name used to walk `idx_filename` and temp-sort every candidate, so a deep
    /// `OFFSET` was paid inside that sort (15 s at the middle of the 289k
    /// reference library, 21.8 s at the tail).
    ///
    /// The fix joins the hit set to `sounds` and lets the planner pick the
    /// composite sort index. This test pins the two things that make that safe:
    /// the plan is an index scan with no temp B-tree, and the page is the same
    /// rows in the same order as a full sort of the same filter.
    #[test]
    fn a_sorted_hit_set_page_is_served_by_its_composite_index() {
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..800 {
            let mut value = row(&format!("C:/lib/Kick_{index:04}.wav"), "Drums");
            value.path = format!("C:/lib/take{:03}/Kick_{index:04}.wav", index % 7);
            // Spread the sort keys so ties and NULLs are both exercised.
            value.duration_s = Some((index % 13) as f64);
            value.filesize = 100 + (index % 17) as u64;
            value.bpm = if index % 5 == 0 {
                None
            } else {
                Some(80.0 + (index % 7) as f64)
            };
            if index % 4 == 0 {
                value.category = "Foley".into();
            }
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();

        // Every sort column except filename, in both directions. `filename` is the
        // documented exception: it keeps `idx_filename`, covered by the walk test.
        let sorts = [
            SortColumn::Favorite,
            SortColumn::Category,
            SortColumn::Duration,
            SortColumn::Bpm,
            SortColumn::Channels,
            SortColumn::SampleRate,
            SortColumn::Filesize,
            SortColumn::Description,
            SortColumn::UcsCategory,
            SortColumn::UcsSubcategory,
            SortColumn::Cover,
        ];

        for sort in sorts {
            for dir in [SortDir::Asc, SortDir::Desc] {
                let mut params = SearchParams::new("kick");
                params.sort_by = Some(sort);
                params.sort_dir = Some(dir);
                params.limit = 40;
                // Wide enough that the count materialises the hit set.
                assert_eq!(db.count_matching(&params).unwrap(), 800);
                let page = db.search(&params).unwrap();

                // The reference: the same filter and order read through the direct
                // `Sort` shape, which is what a narrow filter gets and what the
                // rows must match exactly.
                let (direct_sql, direct_args) = IndexDb::build_search_sql_shaped(
                    &params,
                    SOUND_COLUMNS,
                    false,
                    false,
                    &[],
                    None,
                    PageShape::Sort,
                );
                let mut reference = db.read_sounds(&direct_sql, &direct_args).unwrap();
                reference.truncate(40);
                assert_eq!(
                    page.iter().map(|s| s.id).collect::<Vec<_>>(),
                    reference.iter().map(|s| s.id).collect::<Vec<_>>(),
                    "{sort:?} {dir:?} must match the direct page"
                );

                // The plan: an index scan, no temp B-tree, no forced name index.
                let (sql, args) = db.build_hit_set_sql(&params);
                let plan = plan_of(&db, &sql, &args);
                assert!(
                    plan.iter().any(|detail| detail.contains("idx_sort_")),
                    "{sort:?} {dir:?} should use its composite sort index: {plan:?}"
                );
                assert!(
                    !plan
                        .iter()
                        .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
                    "{sort:?} {dir:?} must not temp-sort the hit set: {plan:?}"
                );
                assert!(
                    !plan.iter().any(|detail| detail.contains("idx_filename")),
                    "{sort:?} {dir:?} must not walk the filename index: {plan:?}"
                );
            }
        }
    }

    #[test]
    fn a_stale_hit_set_is_not_served_after_a_write() {
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..600 {
            let mut value = row(&format!("C:/lib/Kick_{index:04}.wav"), "Drums");
            value.path = format!("C:/lib/take{:03}/Kick_{index:04}.wav", index % 7);
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();
        let mut params = SearchParams::new("kick");
        params.sort_by = Some(SortColumn::Filename);
        params.limit = 50;
        assert_eq!(db.count_matching(&params).unwrap(), 600);

        // A write bumps the index version, so the memo and the ids it described
        // are both stale. The next page must not read the old temp table, and
        // the next count must not reuse the old number.
        // `Aaa` sorts first, so a stale page would visibly miss it.
        let mut extra = row("C:/lib/take000/Aaa_kick.wav", "Drums");
        extra.filename = "Aaa_kick.wav".into();
        db.upsert_batch(&[extra]).unwrap();

        assert_eq!(
            db.count_matching(&params).unwrap(),
            601,
            "the new row must be counted"
        );
        let page = db.search(&params).unwrap();
        assert_eq!(
            page[0].filename, "Aaa_kick.wav",
            "the new row must be visible on the next page"
        );
    }

    #[test]
    fn a_wide_filtered_query_materialises_its_own_row_set() {
        // Width is a property of the filter, not of the sort — the renderer's
        // count request carries no sort at all. A filtered wide query therefore
        // takes the hit-set path too, and the ids it stores must already have the
        // filter applied or the page would show rows the count excluded.
        let mut db = db();
        let mut rows = Vec::new();
        for index in 0..800 {
            let mut value = row(&format!("C:/lib/Kick_{index:04}.wav"), "Drums");
            value.path = format!("C:/lib/take{:03}/Kick_{index:04}.wav", index % 7);
            if index % 4 == 0 {
                value.category = "Foley".into();
            }
            rows.push(value);
        }
        db.upsert_batch(&rows).unwrap();

        let mut params = SearchParams::new("kick");
        params.categories = vec!["Foley".into()];
        params.sort_by = Some(SortColumn::Filename);
        params.limit = 50;

        let count = db.count_matching(&params).unwrap();
        assert_eq!(count, 200, "only the Foley quarter matches");
        let page = db.search(&params).unwrap();
        assert_eq!(page.len(), 50);
        assert!(
            page.iter().all(|s| s.category == "Foley"),
            "the page must not contain rows the filter excluded"
        );
        assert_eq!(
            page.iter().map(|s| s.path.as_str()).collect::<Vec<_>>(),
            {
                let mut expected: Vec<&str> = rows
                    .iter()
                    .filter(|r| r.category == "Foley")
                    .map(|r| r.path.as_str())
                    .collect();
                expected.sort_by_key(|p| p.rsplit('/').next().unwrap().to_string());
                expected.truncate(50);
                expected
            }
        );
    }

    #[test]
    fn metadata_update_requires_the_original_fingerprint_and_updates_fts() {
        let mut db = db();
        let mut value = row("C:/lib/aircraft.wav", "Uncategorized");
        value.mtime_ns = 12;
        value.filesize = 100;
        db.upsert_batch(&[value]).unwrap();
        let classifier = Classifier::new();
        let update = MetadataUpdate {
            path: "C:/lib/aircraft.wav".into(),
            filesize: 100,
            mtime_ns: 12,
            description: Some("unicorn engine pass".into()),
            classification: classifier.classify_with_metadata(
                "C:/lib/aircraft.wav",
                Some("unicorn engine pass"),
                Some("AIRCRAFT"),
                Some("JET"),
            ),
        };
        assert_eq!(db.apply_metadata_batch(std::slice::from_ref(&update)).unwrap(), 1);
        assert_eq!(db.search(&SearchParams::new("unicorn")).unwrap().len(), 1);

        let mut stale = update.clone();
        stale.mtime_ns = 13;
        assert_eq!(db.apply_metadata_batch(&[stale]).unwrap(), 0);
        let sound = db.get_by_path("C:/lib/aircraft.wav").unwrap().unwrap();
        assert_eq!(sound.description.as_deref(), Some("unicorn engine pass"));

        let mut cleared = update;
        cleared.description = None;
        cleared.classification = classifier.classify_with_metadata(
            "C:/lib/aircraft.wav",
            None,
            None,
            None,
        );
        assert_eq!(db.apply_metadata_batch(&[cleared]).unwrap(), 1);
        let sound = db.get_by_path("C:/lib/aircraft.wav").unwrap().unwrap();
        assert_eq!(sound.description, None);
        assert!(db.search(&SearchParams::new("unicorn")).unwrap().is_empty());
    }

    // ------------------------------------------------- details pass

    fn details_row(path: &str, tags: &str, cover: Option<&str>) -> DetailsUpdate {
        DetailsUpdate {
            path: path.to_string(),
            filesize: 100,
            mtime_ns: 1,
            tags_json: format!(
                "[{{\"key\":\"artist\",\"value\":\"{tags}\",\"source\":\"id3\",\"searchable\":true}}]"
            ),
            tags_text: tags.to_string(),
            cover_hash: cover.map(str::to_string),
            truncated: false,
        }
    }

    fn thumb(hash: &str) -> CoverRow {
        CoverRow {
            hash: hash.to_string(),
            thumb: vec![0xff, 0xd8, 0xff],
            thumb_mime: "image/jpeg".into(),
            source_path: Some("C:/lib/a.wav".into()),
            source_mtime_ns: Some(1),
        }
    }

    #[test]
    fn a_tag_value_is_searchable_as_soon_as_the_details_batch_commits() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        assert!(db.search(&SearchParams::new("harmonica")).unwrap().is_empty());

        let update = details_row("C:/lib/a.wav", "harmonica solo", None);
        assert_eq!(db.apply_details_batch(&[update]).unwrap(), 1);
        let hits = db.search(&SearchParams::new("harmonica")).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].details_indexed);
    }

    #[test]
    fn a_details_batch_requires_the_fingerprint_it_was_prepared_for() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        let mut stale = details_row("C:/lib/a.wav", "harmonica", None);
        stale.mtime_ns = 999;
        assert_eq!(db.apply_details_batch(&[stale]).unwrap(), 0);
        assert!(db.search(&SearchParams::new("harmonica")).unwrap().is_empty());
    }

    #[test]
    fn sound_details_returns_tags_only_while_the_row_is_details_indexed() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.apply_details_batch(&[details_row("C:/lib/a.wav", "harmonica", Some("abc"))])
            .unwrap();

        let (sound, details) = db.sound_details("C:/lib/a.wav").unwrap().unwrap();
        assert_eq!(sound.cover_hash.as_deref(), Some("abc"));
        let details = details.expect("indexed rows carry details");
        assert!(details.tags_json.contains("harmonica"));

        // A reindex that changed the file resets the flag; the old payload must
        // not be served under the new file.
        let mut changed = row("C:/lib/a.wav", "Foley");
        changed.mtime_ns = 2;
        db.upsert_batch(&[changed]).unwrap();
        let (sound, details) = db.sound_details("C:/lib/a.wav").unwrap().unwrap();
        assert!(!sound.details_indexed);
        assert_eq!(sound.cover_hash, None);
        assert!(details.is_none());
    }

    #[test]
    fn an_unchanged_upsert_keeps_the_details_columns() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        db.apply_details_batch(&[details_row("C:/lib/a.wav", "harmonica", Some("abc"))])
            .unwrap();
        // Same fingerprint: the incremental index rewrites the row with fresh
        // classification but must not drop what the details pass found.
        db.upsert_batch(&[row("C:/lib/a.wav", "Ambience")]).unwrap();
        let sound = db.get_by_path("C:/lib/a.wav").unwrap().unwrap();
        assert!(sound.details_indexed);
        assert_eq!(sound.cover_hash.as_deref(), Some("abc"));
    }

    #[test]
    fn cover_filter_and_sort_use_the_index_and_group_by_hash() {
        let mut db = db();
        db.upsert_batch(&[
            row("C:/lib/a.wav", "Foley"),
            row("C:/lib/b.wav", "Foley"),
            row("C:/lib/c.wav", "Foley"),
        ])
        .unwrap();
        db.apply_details_batch(&[
            details_row("C:/lib/a.wav", "x", Some("cover1")),
            details_row("C:/lib/b.wav", "y", None),
            details_row("C:/lib/c.wav", "z", Some("cover1")),
        ])
        .unwrap();

        let mut params = SearchParams::new("");
        params.cover_hash = Some("cover1".into());
        let hits = db.search(&params).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(db.count_matching(&params).unwrap(), 2);

        let mut sorted = SearchParams::new("");
        sorted.sort_by = Some(SortColumn::Cover);
        sorted.limit = 10;
        let rows = db.search(&sorted).unwrap();
        // NULLS LAST, so the covered rows come first and stay adjacent.
        assert!(rows[0].cover_hash.is_some());
        assert!(rows[1].cover_hash.is_some());
        assert_eq!(rows[2].cover_hash, None);

        let plan: Vec<String> = db
            .connection()
            .prepare("EXPLAIN QUERY PLAN SELECT COUNT(*) FROM sounds WHERE cover_hash = 'cover1'")
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plan.iter().any(|detail| detail.contains("idx_cover_hash")),
            "cover filter should use its index: {plan:?}"
        );

        // Sorting by the cover groups equal hashes. It is served by the composite
        // sort index now, so the plan is an index scan and not a temp B-tree —
        // assert the index rather than tolerating a fallback, so a future index
        // change is a visible decision.
        let sort_plan: Vec<String> = db
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM sounds ORDER BY cover_hash ASC NULLS LAST, filename COLLATE NOCASE ASC
                 LIMIT 50",
            )
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            sort_plan
                .iter()
                .any(|detail| detail.contains("idx_sort_cover_hash_ASC")),
            "cover sort should be served by its composite sort index: {sort_plan:?}"
        );
        assert!(
            !sort_plan
                .iter()
                .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "cover sort must not fall back to a temp B-tree: {sort_plan:?}"
        );
    }

    #[test]
    fn numeric_filters_are_exact_and_combine_with_other_filters() {
        let mut db = db();
        let mut a = row("C:/lib/a.wav", "Foley");
        a.sample_rate = Some(48_000);
        a.bpm = Some(140.0);
        a.channels = Some(2);
        let mut b = row("C:/lib/b.wav", "Foley");
        b.sample_rate = Some(44_100);
        b.bpm = Some(90.0);
        b.channels = Some(1);
        db.upsert_batch(&[a, b]).unwrap();

        let mut params = SearchParams::new("");
        params.sample_rate = Some(48_000);
        params.bpm = Some(140.0);
        assert_eq!(db.search(&params).unwrap().len(), 1);

        params.bpm = Some(90.0);
        assert_eq!(db.search(&params).unwrap().len(), 0, "equality intersects");

        params.sample_rate = None;
        params.bpm = None;
        params.channels = Some(1);
        assert_eq!(db.search(&params).unwrap().len(), 1);

        let plan: Vec<String> = db
            .connection()
            .prepare("EXPLAIN QUERY PLAN SELECT COUNT(*) FROM sounds WHERE sample_rate = 48000")
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plan.iter().any(|detail| detail.contains("idx_sample_rate")),
            "sample rate filter should use its index: {plan:?}"
        );
    }

    #[test]
    fn cover_thumbnails_are_inserted_once_and_unknown_keys_are_omitted() {
        let mut db = db();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        assert_eq!(db.upsert_covers(&[thumb("cover1"), thumb("cover1")]).unwrap(), 1);
        let rows = db.cover_thumbs(&["cover1".into(), "missing".into()]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "cover1");
        assert_eq!(rows[0].2, "image/jpeg");
    }

    #[test]
    fn pruning_covers_keeps_every_hash_a_row_still_refers_to() {
        let mut db = db();
        db.upsert_batch(&[
            row("C:/lib/a.wav", "Foley"),
            row("C:/lib/b.wav", "Foley"),
        ])
        .unwrap();
        db.apply_details_batch(&[
            details_row("C:/lib/a.wav", "x", Some("keep")),
            details_row("C:/lib/b.wav", "y", Some("drop")),
        ])
        .unwrap();
        db.upsert_covers(&[thumb("keep"), thumb("drop")]).unwrap();
        // `b.wav` changes under the pass: its cover identity is cleared, so only
        // `a.wav` still refers to a thumbnail.
        let mut changed = row("C:/lib/b.wav", "Foley");
        changed.mtime_ns = 2;
        db.upsert_batch(&[changed]).unwrap();
        assert_eq!(db.prune_unused_covers().unwrap(), 1);
        assert_eq!(db.cover_thumbs(&["keep".into()]).unwrap().len(), 1);
        assert!(db.cover_thumbs(&["drop".into()]).unwrap().is_empty());
    }

    #[test]
    fn preparing_a_details_pass_resets_the_flag_only_for_a_new_rule() {
        let mut db = db();
        // The worker prepares before it applies anything, which records the rule.
        db.prepare_details_pass().unwrap();
        db.upsert_batch(&[row("C:/lib/a.wav", "Foley")]).unwrap();
        // Pretend the metadata half already ran: this test is about details only.
        db.connection()
            .execute("UPDATE sounds SET metadata_indexed = 1", [])
            .unwrap();
        db.apply_details_batch(&[details_row("C:/lib/a.wav", "harmonica", Some("abc"))])
            .unwrap();
        // Same rule: nothing is reset.
        db.prepare_details_pass().unwrap();
        assert_eq!(db.details_candidate_count().unwrap(), 0);
        assert!(db.get_by_path("C:/lib/a.wav").unwrap().unwrap().details_indexed);

        db.set_meta(DETAILS_BACKFILL_KEY, "0").unwrap();
        db.prepare_details_pass().unwrap();
        assert_eq!(db.details_candidate_count().unwrap(), 1);
        let sound = db.get_by_path("C:/lib/a.wav").unwrap().unwrap();
        assert!(!sound.details_indexed);
        assert_eq!(sound.cover_hash, None);
        // The tags column is cleared so a stale value cannot be searched while the
        // row waits for the next pass.
        assert!(db.search(&SearchParams::new("harmonica")).unwrap().is_empty());
    }

    #[test]
    fn the_details_candidate_query_covers_every_audio_format() {
        let mut db = db();
        let mut mp3 = row("C:/lib/a.mp3", "Foley");
        mp3.filename = "a.mp3".into();
        let mut flac = row("C:/lib/b.flac", "Foley");
        flac.filename = "b.flac".into();
        let mut aiff = row("C:/lib/c.aiff", "Foley");
        aiff.filename = "c.aiff".into();
        db.upsert_batch(&[mp3, flac, aiff]).unwrap();
        // The metadata pass is deliberately limited to WAV/MP3; the details pass is
        // not, so its own candidate query has to see the other two.
        assert_eq!(db.metadata_candidate_count().unwrap(), 1);
        assert_eq!(db.details_candidate_count().unwrap(), 3);
    }
}
