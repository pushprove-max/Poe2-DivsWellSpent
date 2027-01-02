//! The local SQLite store: confirmed snapshots, reversible plan edits, versioned records, a cache,
//! export and erase.
//! Each write runs in one transaction, so a failed write leaves the last complete revision.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::domain::{self, BuildFields, BuildSnapshot, Evaluation, Plan};
use crate::{Selection, SelectionError, selection};

/// The schema version this build reads and writes. A file with any other version is refused.
pub const SCHEMA_VERSION: u32 = 1;

/// The version every user record is written at. A record stored at any other version is refused.
const RECORD_VERSION: i64 = 1;

/// The kinds of versioned user record. Each kind keeps one document per selection in `records`.
#[derive(Clone, Copy)]
pub enum RecordKind {
    Preferences,
    WalletSources,
    History,
    SavedPlans,
    Watches,
    Guides,
}

impl RecordKind {
    pub const ALL: [Self; 6] = [
        Self::Preferences,
        Self::WalletSources,
        Self::History,
        Self::SavedPlans,
        Self::Watches,
        Self::Guides,
    ];

    /// The kind's name in `records.kind`.
    fn name(self) -> &'static str {
        match self {
            Self::Preferences => "preferences",
            Self::WalletSources => "wallet_sources",
            Self::History => "history",
            Self::SavedPlans => "saved_plans",
            Self::Watches => "watches",
            Self::Guides => "guides",
        }
    }
}

/// Creates the version 1 tables. Run only on an empty file. `records` holds the versioned user
/// records: one row per kind and selection, with `body` the kind's whole JSON document. Caches stay
/// in `evaluations`.
const SCHEMA_V1: &str = "
CREATE TABLE snapshots (
    realm TEXT NOT NULL,
    league TEXT NOT NULL,
    character TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (realm, league, character)
);
CREATE TABLE plans (
    realm TEXT NOT NULL,
    league TEXT NOT NULL,
    character TEXT NOT NULL,
    cursor INTEGER NOT NULL,
    body TEXT,
    PRIMARY KEY (realm, league, character)
);
CREATE TABLE plan_edits (
    realm TEXT NOT NULL,
    league TEXT NOT NULL,
    character TEXT NOT NULL,
    rank INTEGER NOT NULL,
    before_body TEXT,
    after_body TEXT NOT NULL,
    PRIMARY KEY (realm, league, character, rank)
);
CREATE TABLE evaluations (
    combat_key TEXT NOT NULL,
    price_key TEXT NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (combat_key, price_key)
);
CREATE TABLE records (
    kind TEXT NOT NULL,
    realm TEXT NOT NULL,
    league TEXT NOT NULL,
    character TEXT NOT NULL,
    version INTEGER NOT NULL,
    body TEXT NOT NULL,
    PRIMARY KEY (kind, realm, league, character)
);
";

/// Why a store operation failed. Each failure is returned to the caller; none is replaced by a default.
#[derive(Debug)]
pub enum StorageError {
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Io(io::Error),
    /// The file's schema version is not one this build reads. The file was not changed.
    UnsupportedSchema { found: i64 },
    /// The file has no schema version but already holds objects, so it was not made by this app.
    /// The file was not changed.
    NonEmptyUnversioned { objects: i64 },
    /// A stored record was written at a version this build does not read. Its document is not returned.
    UnsupportedRecord { kind: &'static str, found: i64 },
    /// A stored selection key fails the same check as `selection()`.
    InvalidKey(SelectionError),
    /// A step of `self_check` did not read back what it wrote.
    SelfCheck { step: &'static str },
    /// `self_check` failed and its temporary file could not be erased. Both errors are kept.
    CheckAndErase { check: Box<StorageError>, erase: Box<StorageError> },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "database error: {error}"),
            Self::Json(error) => write!(f, "JSON error: {error}"),
            Self::Io(error) => write!(f, "file error: {error}"),
            Self::UnsupportedSchema { found } => write!(
                f,
                "database schema version {found} is not supported (this build reads {SCHEMA_VERSION}); nothing was changed"
            ),
            Self::NonEmptyUnversioned { objects } => write!(
                f,
                "database has no schema version but holds {objects} existing objects, so it is not this app's database; nothing was changed"
            ),
            Self::UnsupportedRecord { kind, found } => write!(
                f,
                "stored {kind} record has version {found}; this build reads version {RECORD_VERSION}"
            ),
            Self::InvalidKey(error) => write!(f, "stored selection is not valid: {error:?}"),
            Self::SelfCheck { step } => write!(f, "store self-check failed at the {step} step"),
            Self::CheckAndErase { check, erase } => {
                write!(f, "{check}; the self-check file could not be erased either: {erase}")
            }
        }
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<io::Error> for StorageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// One open database file. Every method commits or rolls back as a whole.
pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    /// Opens `path`, creating the schema in an empty file. A file with another schema version, or
    /// with objects but no version, is refused before any write.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        let mut conn = Connection::open(path)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// The plan document in effect for `key`, or `None` when no edit has been applied to it.
    pub fn load(&self, key: &Selection) -> Result<Option<Plan>, StorageError> {
        let (_, body) = read_state(&self.conn, key)?;
        Ok(match body {
            Some(text) => Some(serde_json::from_str(&text)?),
            None => None,
        })
    }

    /// Commits `after` as the new document for `key`, with its before document and the cursor, in
    /// one transaction. Edits above the cursor are dropped, so an earlier undo cannot be redone.
    pub fn apply(&mut self, key: &Selection, after: &Plan) -> Result<(), StorageError> {
        let after_body = serde_json::to_string(after)?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor, before_body) = read_state(&tx, key)?;
        tx.execute(
            "DELETE FROM plan_edits WHERE realm = ?1 AND league = ?2 AND character = ?3 AND rank > ?4",
            params![key.realm, key.league, key.character, cursor],
        )?;
        let rank = cursor + 1;
        tx.execute(
            "INSERT INTO plan_edits (realm, league, character, rank, before_body, after_body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key.realm, key.league, key.character, rank, before_body, after_body],
        )?;
        write_state(&tx, key, rank, Some(&after_body))?;
        tx.commit()?;
        Ok(())
    }

    /// Moves `key` back one edit and restores that edit's before document. Returns `false` when
    /// there is nothing to undo.
    pub fn undo(&mut self, key: &Selection) -> Result<bool, StorageError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor, _) = read_state(&tx, key)?;
        if cursor == 0 {
            return Ok(false);
        }
        let before_body: Option<String> = tx.query_row(
            "SELECT before_body FROM plan_edits WHERE realm = ?1 AND league = ?2 AND character = ?3 AND rank = ?4",
            params![key.realm, key.league, key.character, cursor],
            |row| row.get(0),
        )?;
        write_state(&tx, key, cursor - 1, before_body.as_deref())?;
        tx.commit()?;
        Ok(true)
    }

    /// Moves `key` forward one edit and restores that edit's after document. Returns `false` when
    /// no later edit is stored.
    pub fn redo(&mut self, key: &Selection) -> Result<bool, StorageError> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (cursor, _) = read_state(&tx, key)?;
        let after_body: Option<String> = tx
            .query_row(
                "SELECT after_body FROM plan_edits WHERE realm = ?1 AND league = ?2 AND character = ?3 AND rank = ?4",
                params![key.realm, key.league, key.character, cursor + 1],
                |row| row.get(0),
            )
            .optional()?;
        let Some(after_body) = after_body else {
            return Ok(false);
        };
        write_state(&tx, key, cursor + 1, Some(&after_body))?;
        tx.commit()?;
        Ok(true)
    }

    /// Stores the confirmed snapshot for its selection, without any item's raw mod text. It is never
    /// changed by an edit.
    pub fn put_snapshot(&self, snapshot: &BuildSnapshot) -> Result<(), StorageError> {
        let key = snapshot.selection();
        let body = serde_json::to_string(&StoredSnapshot::of(snapshot))?;
        self.conn.execute(
            "INSERT INTO snapshots (realm, league, character, body) VALUES (?1, ?2, ?3, ?4)",
            params![key.realm, key.league, key.character, body],
        )?;
        Ok(())
    }

    /// Stores a cached evaluation under its own combat and price keys.
    pub fn put_evaluation(&self, evaluation: &Evaluation) -> Result<(), StorageError> {
        let body = serde_json::to_string(evaluation)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO evaluations (combat_key, price_key, body) VALUES (?1, ?2, ?3)",
            params![evaluation.combat_key, evaluation.price_key, body],
        )?;
        Ok(())
    }

    /// Stores `document` as the record of `kind` under `key`, at the version this build writes. It
    /// replaces the kind's earlier document for that selection.
    pub fn put_record<T: Serialize>(&self, kind: RecordKind, key: &Selection, document: &T) -> Result<(), StorageError> {
        let body = serde_json::to_string(document)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO records (kind, realm, league, character, version, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![kind.name(), key.realm, key.league, key.character, RECORD_VERSION, body],
        )?;
        Ok(())
    }

    /// The document stored for `kind` under `key`, or `None` when none was stored. A record stored at
    /// another version is refused.
    pub fn load_record<T: DeserializeOwned>(&self, kind: RecordKind, key: &Selection) -> Result<Option<T>, StorageError> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT version, body FROM records WHERE kind = ?1 AND realm = ?2 AND league = ?3 AND character = ?4",
                params![kind.name(), key.realm, key.league, key.character],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((RECORD_VERSION, body)) => Ok(Some(serde_json::from_str(&body)?)),
            Some((found, _)) => Err(StorageError::UnsupportedRecord { kind: kind.name(), found }),
        }
    }

    /// Returns the snapshots, plans, their edit history and the versioned records as JSON text.
    /// Caches are not read. The caller decides where the text is saved.
    pub fn export(&mut self) -> Result<String, StorageError> {
        let tx = self.conn.transaction()?;
        let export = Export {
            schema: SCHEMA_VERSION,
            snapshots: export_snapshots(&tx)?,
            plans: export_plans(&tx)?,
            records: export_records(&tx)?,
        };
        tx.commit()?;
        Ok(serde_json::to_string_pretty(&export)?)
    }

    /// Removes every cached evaluation. Snapshots, plans, records and history are kept.
    pub fn clear_cache(&self) -> Result<(), StorageError> {
        self.conn.execute("DELETE FROM evaluations", [])?;
        Ok(())
    }

    /// Closes the file and removes it with its journal and WAL sidecars. Reopening the path then
    /// starts an empty database.
    pub fn erase(self) -> Result<(), StorageError> {
        self.conn.close().map_err(|(_, error)| StorageError::Sqlite(error))?;
        for suffix in ["", "-journal", "-wal", "-shm"] {
            remove_file_if_present(&sidecar(&self.path, suffix))?;
        }
        Ok(())
    }
}

/// Creates the version 1 schema in an empty file. A file at any other version is refused, and so is
/// a file with no version that already holds objects, since this app did not make it. Nothing in a
/// refused file is changed.
fn migrate(conn: &mut Connection) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    match found {
        0 => {
            let objects: i64 = tx.query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))?;
            if objects != 0 {
                return Err(StorageError::NonEmptyUnversioned { objects });
            }
            tx.execute_batch(SCHEMA_V1)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        version if version == i64::from(SCHEMA_VERSION) => {}
        found => return Err(StorageError::UnsupportedSchema { found }),
    }
    tx.commit()?;
    Ok(())
}

/// The cursor and the current document of `key`. No row means no edit yet: cursor 0, no document.
fn read_state(conn: &Connection, key: &Selection) -> Result<(i64, Option<String>), StorageError> {
    let state: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT cursor, body FROM plans WHERE realm = ?1 AND league = ?2 AND character = ?3",
            params![key.realm, key.league, key.character],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(state.unwrap_or((0, None)))
}

/// Sets the cursor and the current document of `key` in one statement.
fn write_state(
    tx: &Transaction<'_>,
    key: &Selection,
    cursor: i64,
    body: Option<&str>,
) -> Result<(), StorageError> {
    tx.execute(
        "INSERT INTO plans (realm, league, character, cursor, body) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (realm, league, character) DO UPDATE SET cursor = excluded.cursor, body = excluded.body",
        params![key.realm, key.league, key.character, cursor, body],
    )?;
    Ok(())
}

/// A copy of `plan` with one more purchase and a later time, so the copy differs in two fields.
fn revised(plan: &Plan) -> Plan {
    let mut next = plan.clone();
    next.buy.push("example-listing-2".to_string());
    next.time += 1;
    next
}

/// A build snapshot as the store keeps it: every field except each item's raw mod text, which is
/// raw import text the store does not keep. `hash` is the snapshot's own, so it no longer matches
/// these fields, and nothing decodes this body back into a `BuildSnapshot`.
#[derive(Serialize)]
struct StoredSnapshot<'a> {
    version: u32,
    engine: &'a str,
    hash: &'a str,
    fields: BuildFields,
}

impl<'a> StoredSnapshot<'a> {
    fn of(snapshot: &'a BuildSnapshot) -> Self {
        let mut fields = snapshot.fields().clone();
        for item in fields
            .gear
            .values_mut()
            .chain(fields.sets.iter_mut().flat_map(|set| set.weapons.values_mut()))
        {
            item.raw_mods.clear();
        }
        Self {
            version: domain::RECORD_VERSION,
            engine: snapshot.engine(),
            hash: snapshot.hash(),
            fields,
        }
    }
}

#[derive(Serialize)]
struct Export {
    schema: u32,
    snapshots: Vec<SnapshotRecord>,
    plans: Vec<PlanRecord>,
    records: Vec<VersionedRecord>,
}

#[derive(Serialize)]
struct VersionedRecord {
    selection: Selection,
    kind: String,
    version: i64,
    document: serde_json::Value,
}

#[derive(Serialize)]
struct SnapshotRecord {
    selection: Selection,
    /// The stored body as written by `StoredSnapshot`, so it cannot be decoded as a `BuildSnapshot`.
    snapshot: serde_json::Value,
}

#[derive(Serialize)]
struct PlanRecord {
    selection: Selection,
    cursor: i64,
    document: Option<Plan>,
    edits: Vec<EditRecord>,
}

#[derive(Serialize)]
struct EditRecord {
    rank: i64,
    before: Option<Plan>,
    after: Plan,
}

fn key_from_row(realm: String, league: String, character: String) -> Result<Selection, StorageError> {
    selection(&realm, &league, &character).map_err(StorageError::InvalidKey)
}

fn export_snapshots(conn: &Connection) -> Result<Vec<SnapshotRecord>, StorageError> {
    let mut statement = conn
        .prepare("SELECT realm, league, character, body FROM snapshots ORDER BY realm, league, character")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
    })?;
    let records: Result<Vec<SnapshotRecord>, StorageError> = rows
        .map(|row| -> Result<SnapshotRecord, StorageError> {
            let (realm, league, character, body) = row?;
            Ok(SnapshotRecord {
                selection: key_from_row(realm, league, character)?,
                snapshot: serde_json::from_str(&body)?,
            })
        })
        .collect();
    records
}

fn export_plans(conn: &Connection) -> Result<Vec<PlanRecord>, StorageError> {
    let mut statement = conn
        .prepare("SELECT realm, league, character, cursor, body FROM plans ORDER BY realm, league, character")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (realm, league, character, cursor, body) = row?;
        let key = key_from_row(realm, league, character)?;
        records.push(PlanRecord {
            edits: export_edits(conn, &key)?,
            cursor,
            document: match body {
                Some(text) => Some(serde_json::from_str(&text)?),
                None => None,
            },
            selection: key,
        });
    }
    Ok(records)
}

fn export_edits(conn: &Connection, key: &Selection) -> Result<Vec<EditRecord>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT rank, before_body, after_body FROM plan_edits
         WHERE realm = ?1 AND league = ?2 AND character = ?3 ORDER BY rank",
    )?;
    let rows = statement.query_map(params![key.realm, key.league, key.character], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, String>(2)?))
    })?;
    let mut edits = Vec::new();
    for row in rows {
        let (rank, before, after) = row?;
        edits.push(EditRecord {
            rank,
            before: match before {
                Some(text) => Some(serde_json::from_str(&text)?),
                None => None,
            },
            after: serde_json::from_str(&after)?,
        });
    }
    Ok(edits)
}

fn export_records(conn: &Connection) -> Result<Vec<VersionedRecord>, StorageError> {
    let mut statement = conn.prepare(
        "SELECT kind, realm, league, character, version, body FROM records
         ORDER BY kind, realm, league, character",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut records = Vec::new();
    for row in rows {
        let (kind, realm, league, character, version, body) = row?;
        records.push(VersionedRecord {
            selection: key_from_row(realm, league, character)?,
            kind,
            version,
            document: serde_json::from_str(&body)?,
        });
    }
    Ok(records)
}

/// `path` with `suffix` appended to its file name, such as the `-journal` sidecar.
fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Removes a file. A file that is not there is already removed; any other failure is returned.
fn remove_file_if_present(path: &Path) -> Result<(), StorageError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Runs the store's main operations on sample data in a temporary file, then erases the file. It
/// returns an error at the first step that does not read back what it wrote, and keeps an erase
/// failure with it. `main` calls it at start-up; it prints nothing.
pub fn self_check() -> Result<(), StorageError> {
    let path = std::env::temp_dir().join(format!("dws-self-check-{}.sqlite", std::process::id()));
    // If the file cannot be opened, nothing is erased: the file may not be this check's.
    let mut store = Store::open(&path)?;
    let checked = run_checks(&mut store);
    let erased = store.erase();
    match (checked, erased) {
        (Ok(()), erased) => erased,
        (Err(check), Ok(())) => Err(check),
        (Err(check), Err(erase)) => Err(StorageError::CheckAndErase {
            check: Box::new(check),
            erase: Box::new(erase),
        }),
    }
}

/// The checks `self_check` runs on its store. Each failed read-back is a `SelfCheck` error.
fn run_checks(store: &mut Store) -> Result<(), StorageError> {
    let sample = domain::example();
    let key = sample.build.selection().clone();
    store.put_snapshot(&sample.build)?;
    store.put_evaluation(&sample.evaluation)?;
    store.apply(&key, &sample.plan)?;
    let edited = revised(&sample.plan);
    store.apply(&key, &edited)?;
    check(store.undo(&key)? && store.load(&key)? == Some(sample.plan), "undo")?;
    check(store.redo(&key)? && store.load(&key)? == Some(edited), "redo")?;
    for kind in RecordKind::ALL {
        let document = serde_json::json!({ "kind": kind.name() });
        store.put_record(kind, &key, &document)?;
        check(store.load_record::<serde_json::Value>(kind, &key)? == Some(document), kind.name())?;
    }
    check(!store.export()?.contains(&sample.evaluation.combat_key), "export")?;
    store.clear_cache()
}

fn check(passed: bool, step: &'static str) -> Result<(), StorageError> {
    if passed { Ok(()) } else { Err(StorageError::SelfCheck { step }) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory under the system temp dir, removed when the test ends, even after a failed assertion.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("dws-storage-test-{}-{name}", std::process::id()));
            if path.exists() {
                fs::remove_dir_all(&path).expect("remove an earlier test directory");
            }
            fs::create_dir_all(&path).expect("create the test directory");
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("planner.sqlite")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            // Cleanup only: a failed removal leaves a directory that the next run of this test replaces.
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn key() -> Selection {
        selection("Local", "Example League", "Example Character").expect("example selection is not blank")
    }

    // Catches a record kind that is not stored, a document that changes on reopen, or a second league that reads the first.
    #[test]
    fn each_record_kind_is_restored_after_reopen() {
        let dir = TempDir::new("records");
        let store = Store::open(&dir.db()).expect("open a new database");
        for kind in RecordKind::ALL {
            store.put_record(kind, &key(), &serde_json::json!({"kind": kind.name()})).expect("store the record");
        }
        drop(store);
        let reopened = Store::open(&dir.db()).expect("reopen the database");
        for kind in RecordKind::ALL {
            let document: Option<serde_json::Value> = reopened.load_record(kind, &key()).expect("load the record");
            assert_eq!(document, Some(serde_json::json!({"kind": kind.name()})), "{} did not come back", kind.name());
        }
        let second_league = selection("Local", "Second League", "Example Character").expect("league is not blank");
        let other: Option<serde_json::Value> =
            reopened.load_record(RecordKind::Guides, &second_league).expect("load the second league");
        assert_eq!(other, None);
    }

    // Catches a record read that returns a document written at a version this build does not read.
    #[test]
    fn record_of_another_version_is_refused() {
        let dir = TempDir::new("record-version");
        let store = Store::open(&dir.db()).expect("open a new database");
        store
            .put_record(RecordKind::Preferences, &key(), &serde_json::json!({"defence": "keep"}))
            .expect("store the record");
        store.conn.execute("UPDATE records SET version = 2", []).expect("mark the record as version 2");
        let error = store
            .load_record::<serde_json::Value>(RecordKind::Preferences, &key())
            .expect_err("version 2 must be refused");
        assert!(matches!(error, StorageError::UnsupportedRecord { kind: "preferences", found: 2 }), "{error}");
    }

    // Catches a migration that stamps a file it did not create, and keeps its rows and version unchanged.
    #[test]
    fn unversioned_file_with_objects_is_refused_without_changes() {
        let dir = TempDir::new("foreign");
        let raw = Connection::open(dir.db()).expect("create a raw database");
        raw.execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('keep me');")
            .expect("write the foreign table");
        drop(raw);
        let error = Store::open(&dir.db()).err().expect("a file with objects and no version must be refused");
        assert!(matches!(error, StorageError::NonEmptyUnversioned { objects: 1 }), "{error}");
        let raw = Connection::open(dir.db()).expect("reopen the raw database");
        let version: i64 = raw.query_row("PRAGMA user_version", [], |row| row.get(0)).expect("read the version");
        let note: String = raw.query_row("SELECT body FROM notes", [], |row| row.get(0)).expect("read the note");
        let planner_tables: i64 = raw
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'snapshots'", [], |row| row.get(0))
            .expect("count the planner tables");
        assert_eq!((version, note.as_str(), planner_tables), (0, "keep me", 0));
    }

    // Catches an edit, or the edit cursor that undo depends on, that is lost when the file is reopened.
    #[test]
    fn reopened_store_restores_the_last_valid_edit() {
        let dir = TempDir::new("reopen");
        let first = domain::example().plan;
        let second = revised(&first);
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &first).expect("first edit");
        store.apply(&key(), &second).expect("second edit");
        drop(store);
        let mut reopened = Store::open(&dir.db()).expect("reopen the database");
        assert_eq!(reopened.load(&key()).expect("load the plan"), Some(second));
        assert!(reopened.undo(&key()).expect("undo after reopen"), "the edit cursor was not restored");
        assert_eq!(reopened.load(&key()).expect("load the plan"), Some(first));
    }

    // Catches undo or redo that restores only part of the document, or that steps the wrong way.
    #[test]
    fn undo_and_redo_restore_the_full_document() {
        let dir = TempDir::new("undo-redo");
        let first = domain::example().plan;
        let second = revised(&first);
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &first).expect("first edit");
        store.apply(&key(), &second).expect("second edit");
        assert!(store.undo(&key()).expect("undo"));
        assert_eq!(store.load(&key()).expect("load"), Some(first.clone()));
        assert!(store.redo(&key()).expect("redo"));
        assert_eq!(store.load(&key()).expect("load"), Some(second));
        assert!(store.undo(&key()).expect("undo"));
        assert!(store.undo(&key()).expect("undo"));
        assert_eq!(store.load(&key()).expect("load"), None);
        assert!(!store.undo(&key()).expect("undo at the start"));
        assert!(store.redo(&key()).expect("redo"));
        assert_eq!(store.load(&key()).expect("load"), Some(first));
    }

    // Catches an edit that keeps the undone edit available to redo.
    #[test]
    fn a_new_edit_drops_the_redo_history() {
        let dir = TempDir::new("new-edit");
        let first = domain::example().plan;
        let second = revised(&first);
        let third = revised(&second);
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &first).expect("first edit");
        store.apply(&key(), &second).expect("second edit");
        assert!(store.undo(&key()).expect("undo"));
        store.apply(&key(), &third).expect("third edit");
        assert!(!store.redo(&key()).expect("redo after a new edit"));
        assert_eq!(store.load(&key()).expect("load"), Some(third));
    }

    // Catches a failed write that leaves the plan row or the history row changed. The trigger
    // makes the plan write fail after the history row is written, so the rollback is tested.
    #[test]
    fn injected_write_failure_keeps_the_earlier_revision() {
        let dir = TempDir::new("write-failure");
        let first = domain::example().plan;
        let second = revised(&first);
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &first).expect("first edit");
        let injector = Connection::open(dir.db()).expect("open a second connection");
        injector
            .execute_batch(
                "CREATE TRIGGER fail_plan_write BEFORE UPDATE ON plans
                 BEGIN SELECT RAISE(ABORT, 'injected write failure'); END;",
            )
            .expect("install the failing trigger");
        let error = store.apply(&key(), &second).expect_err("the failed write must be reported");
        assert!(error.to_string().contains("injected write failure"), "{error}");
        injector
            .execute_batch("DROP TRIGGER fail_plan_write")
            .expect("remove the failing trigger");
        assert_eq!(store.load(&key()).expect("load"), Some(first.clone()));
        assert!(store.undo(&key()).expect("undo"));
        assert_eq!(store.load(&key()).expect("load"), None);
        assert!(store.redo(&key()).expect("redo"));
        assert!(!store.redo(&key()).expect("second redo"), "the failed edit left a history row");
    }

    // Catches a plan that is written with a version this build would refuse to read back.
    #[test]
    fn apply_refuses_a_plan_version_it_does_not_write() {
        let dir = TempDir::new("bad-version");
        let plan = domain::example().plan;
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &plan).expect("first edit");
        let mut future = revised(&plan);
        future.version = 2;
        let error = store.apply(&key(), &future).expect_err("version 2 must not be written");
        assert!(matches!(error, StorageError::Json(_)), "{error}");
        assert_eq!(store.load(&key()).expect("load"), Some(plan));
    }

    // Catches a migration that resets or rewrites a file it does not read.
    #[test]
    fn unsupported_schema_is_refused_without_resetting_data() {
        let dir = TempDir::new("schema");
        let raw = Connection::open(dir.db()).expect("create a raw database");
        raw.execute_batch("CREATE TABLE sentinel (note TEXT); INSERT INTO sentinel VALUES ('keep me'); PRAGMA user_version = 2;")
            .expect("write the future schema");
        drop(raw);
        let error = Store::open(&dir.db()).err().expect("schema version 2 must be refused");
        assert!(matches!(error, StorageError::UnsupportedSchema { found: 2 }), "{error}");
        let raw = Connection::open(dir.db()).expect("reopen the raw database");
        let version: i64 = raw.query_row("PRAGMA user_version", [], |row| row.get(0)).expect("read the version");
        let note: String = raw.query_row("SELECT note FROM sentinel", [], |row| row.get(0)).expect("read the sentinel");
        assert_eq!((version, note.as_str()), (2, "keep me"));
    }

    // Catches a plan lookup that ignores the league.
    #[test]
    fn a_second_league_cannot_read_the_first_plan() {
        let dir = TempDir::new("league");
        let plan = domain::example().plan;
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.apply(&key(), &plan).expect("apply the edit");
        let second_league = selection("Local", "Second League", "Example Character").expect("league is not blank");
        assert_eq!(store.load(&second_league).expect("load the second league"), None);
        assert_eq!(store.load(&key()).expect("load the first league"), Some(plan));
    }

    // Catches an export or stored snapshot that keeps raw mod text or the cache, or that drops the snapshot, the plan or a user record.
    #[test]
    fn export_omits_caches_and_raw_mod_text_and_keeps_the_snapshot_and_plans() {
        let dir = TempDir::new("export");
        let sample = domain::example();
        assert!(
            serde_json::to_string(&sample.build).expect("serialize the sample").contains("Example mod"),
            "the sample has no raw mod text to check for"
        );
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.put_snapshot(&sample.build).expect("store the snapshot");
        store.put_evaluation(&sample.evaluation).expect("store the cache");
        store.apply(&key(), &sample.plan).expect("apply the edit");
        store
            .put_record(RecordKind::Preferences, &key(), &serde_json::json!({"defence": "keep"}))
            .expect("store the record");
        let export = store.export().expect("export");
        let json: serde_json::Value = serde_json::from_str(&export).expect("export is JSON");
        let mut names: Vec<&str> = json.as_object().expect("export is an object").keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["plans", "records", "schema", "snapshots"]);
        assert_eq!(json["snapshots"][0]["snapshot"]["hash"], sample.build.hash());
        let plan: Plan = serde_json::from_value(json["plans"][0]["document"].clone()).expect("plan document");
        assert_eq!(plan, sample.plan);
        assert_eq!(json["records"][0]["kind"], "preferences");
        assert_eq!(json["records"][0]["version"], 1);
        assert_eq!(json["records"][0]["document"], serde_json::json!({"defence": "keep"}));
        assert!(!export.contains(&sample.evaluation.combat_key), "export kept the cache");
        assert!(!export.contains(&sample.evaluation.price_key), "export kept the cache");
        assert!(!export.contains("Example mod"), "export kept raw mod text");
        let stored: String = store
            .conn
            .query_row("SELECT body FROM snapshots", [], |row| row.get(0))
            .expect("read the stored snapshot");
        assert!(!stored.contains("Example mod"), "the store kept raw mod text");
    }

    // Catches a cache clear that also removes plans.
    #[test]
    fn clear_cache_keeps_plans() {
        let dir = TempDir::new("cache");
        let sample = domain::example();
        let mut store = Store::open(&dir.db()).expect("open a new database");
        store.put_evaluation(&sample.evaluation).expect("store the cache");
        store.apply(&key(), &sample.plan).expect("apply the edit");
        store.clear_cache().expect("clear the cache");
        let cached: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM evaluations", [], |row| row.get(0))
            .expect("count the cache");
        assert_eq!(cached, 0, "the cache was not cleared");
        assert_eq!(store.load(&key()).expect("load"), Some(sample.plan));
    }

    // Catches an erase that leaves the file, a sidecar, or any row behind for a reopen to find.
    #[test]
    fn erase_leaves_no_records_after_reopen() {
        let dir = TempDir::new("erase");
        let db = dir.db();
        let sample = domain::example();
        let mut store = Store::open(&db).expect("open a new database");
        store.put_snapshot(&sample.build).expect("store the snapshot");
        store.put_evaluation(&sample.evaluation).expect("store the cache");
        store.apply(&key(), &sample.plan).expect("apply the edit");
        store.put_record(RecordKind::Guides, &key(), &serde_json::json!({"steps": []})).expect("store the record");
        let journal = sidecar(&db, "-journal");
        fs::write(&journal, b"leftover journal").expect("create a sidecar");
        store.erase().expect("erase");
        assert!(!db.exists(), "the database file survived the erase");
        assert!(!journal.exists(), "the journal sidecar survived the erase");
        let reopened = Store::open(&db).expect("open after erase");
        assert_eq!(reopened.load(&key()).expect("load"), None);
        for table in ["snapshots", "plans", "plan_edits", "evaluations", "records"] {
            let rows: i64 = reopened
                .conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                .expect("count rows");
            assert_eq!(rows, 0, "{table} kept a row after erase");
        }
    }
}
