// Search reads the database through its own read-only connection. A snapshot
// keeps ranking off the writer's mutex, and data_version detects commits.
use crate::search::{Entry, Snapshot};
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

pub fn load_entries(conn: &Connection) -> rusqlite::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    let mut positions = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT m.id, m.name, m.folder, m.added, m.creator, m.collection, l.path \
         FROM models m JOIN libraries l ON l.id = m.library_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, String>(3)?,
            row.get::<_, String>(4)?, row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    for row in rows {
        let (id, name, folder, added, creator, collection, root) = row?;
        let root = root.trim_end_matches(['/', '\\']);
        let relative = folder.strip_prefix(root)
            .filter(|tail| tail.is_empty() || tail.starts_with('/') || tail.starts_with('\\'))
            .unwrap_or(&folder);
        let folder_parts = relative.split(['/', '\\'])
            .filter(|part| !part.is_empty()).map(str::to_owned).collect();
        positions.insert(id.clone(), entries.len());
        entries.push(Entry {
            id, name, added, creator, collection, folder_parts,
            tags: Vec::new(), files: Vec::new(),
        });
    }
    for (sql, tags) in [
        ("SELECT model_id, tag FROM tags", true),
        ("SELECT model_id, name FROM files", false),
    ] {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, text) = row?;
            if let Some(&i) = positions.get(&id) {
                if tags {
                    entries[i].tags.push(text);
                } else {
                    entries[i].files.push(text);
                }
            }
        }
    }
    let has_names: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='names')",
        [], |r| r.get(0),
    )?;
    let mut names = HashMap::new();
    for (sql, enabled) in [
        ("SELECT kind, id, name FROM names \
          WHERE kind IS NOT NULL AND id IS NOT NULL AND name IS NOT NULL", has_names),
        ("SELECT kind, id, name FROM name_overrides", true),
    ] {
        if !enabled {
            continue;
        }
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (kind, id, name) = row?;
            if sql.contains("name_overrides") && name.trim().is_empty() {
                continue;
            }
            names.insert((kind, id), name);
        }
    }
    // Same precedence as index.rs::lookup_name.
    for e in &mut entries {
        if let Some(name) = names.get(&("creator".into(), e.creator.clone())) {
            e.creator = name.clone();
        }
        if let Some(name) = names.get(&("collection".into(), e.collection.clone())) {
            e.collection = name.clone();
        }
    }
    Ok(entries)
}

#[derive(Default)]
struct Inner {
    conn: Option<Connection>,
    version: i64,
    stamp: u64,
    snap: Option<Arc<Snapshot>>,
}

pub struct SearchIndex {
    path: PathBuf,
    clock: AtomicU64,
    inner: Mutex<Inner>,
    #[cfg(test)]
    after_load: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    build_durations: Mutex<Vec<Duration>>,
}

impl SearchIndex {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            clock: AtomicU64::new(0),
            inner: Mutex::new(Inner::default()),
            #[cfg(test)]
            after_load: Mutex::new(None),
            #[cfg(test)]
            build_durations: Mutex::new(Vec::new()),
        }
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => {
                let mut inner = poisoned.into_inner();
                *inner = Inner::default();
                self.inner.clear_poison();
                inner
            }
        }
    }

    fn with_reader<T>(
        &self,
        inner: &mut Inner,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        let result = (|| {
            if inner.conn.is_none() {
                let conn = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                conn.busy_timeout(Duration::from_millis(250))?;
                inner.conn = Some(conn);
            }
            f(inner.conn.as_ref().expect("reader opened"))
        })();
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                // A failed transaction or reader cannot safely validate a cached snapshot.
                *inner = Inner::default();
                Err(error.to_string())
            }
        }
    }

    fn version(&self, inner: &mut Inner) -> Result<i64, String> {
        self.with_reader(inner, |conn| {
            if !conn.is_autocommit() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            conn.pragma_query_value(None, "data_version", |r| r.get(0))
        })
    }

    fn in_read_tx<T>(
        &self,
        inner: &mut Inner,
        f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        self.with_reader(inner, |conn| {
            let tx = conn.unchecked_transaction()?;
            let value = f(&tx)?;
            tx.commit()?;
            Ok(value)
        })
    }

    fn refresh(&self, inner: &mut Inner, arrival: u64) -> Result<Arc<Snapshot>, String> {
        if let Some(snap) = &inner.snap {
            if inner.stamp > arrival {
                return Ok(Arc::clone(snap));
            }
        }
        // Stamp before checking so a waiter may share only a check after its arrival.
        // Read the version before loading so a concurrent commit triggers another load.
        let stamp = self.tick();
        let version = self.version(inner)?;
        if inner.snap.is_none() || version != inner.version {
            #[cfg(test)]
            let started = std::time::Instant::now();
            let entries = self.in_read_tx(inner, load_entries)?;
            #[cfg(test)]
            if let Some(callback) = self.after_load.lock().unwrap().take() {
                callback();
            }
            inner.snap = Some(Arc::new(Snapshot::build(entries)));
            #[cfg(test)]
            self.build_durations.lock().unwrap().push(started.elapsed());
            inner.version = version;
        }
        inner.stamp = stamp;
        Ok(Arc::clone(inner.snap.as_ref().expect("snapshot built")))
    }

    #[cfg(test)]
    fn snapshot_at(&self, arrival: u64) -> Result<Arc<Snapshot>, String> {
        self.refresh(&mut self.lock(), arrival)
    }

    pub fn snapshot(&self) -> Result<Arc<Snapshot>, String> {
        // Arrival must precede waiting on the lock to permit safe sharing.
        let arrival = self.tick();
        self.refresh(&mut self.lock(), arrival)
    }

    pub fn read<T>(
        &self,
        fresh: bool,
        f: impl FnOnce(Option<&Snapshot>, &Connection) -> rusqlite::Result<T>,
    ) -> Result<T, String> {
        let arrival = fresh.then(|| self.tick());
        let mut inner = self.lock();
        // A short read doesn't validate the snapshot and must not move its stamp.
        let snap = match arrival {
            Some(a) => Some(self.refresh(&mut inner, a)?),
            None => None,
        };
        self.in_read_tx(&mut inner, |conn| f(snap.as_deref(), conn))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(test: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "trove_search_index_{}_{}_{}",
                test, std::process::id(), NEXT.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            Self::at(path)
        }

        fn at(path: PathBuf) -> Self {
            if path.exists() {
                std::fs::remove_dir_all(&path).unwrap();
            }
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let result = std::fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                assert!(result.is_ok() && !self.0.exists(), "[temp/cleanup]");
            }
        }
    }

    fn fixture() -> (TempDir, PathBuf, Connection, SearchIndex) {
        let thread = std::thread::current();
        let test = thread.name().unwrap_or("test").rsplit("::").next().unwrap();
        let dir = TempDir::new(test);
        let path = dir.0.join("trove.db");
        let writer = crate::db::open(&path).unwrap();
        writer.execute_batch(
            "INSERT INTO libraries(id,name,type,path)
             VALUES ('lib','Example','local','/mnt/zzzrootmarker/share');
             INSERT INTO models(id,library_id,name,folder,creator,collection) VALUES
             ('one','lib','Copper Vessel','/mnt/zzzrootmarker/share/Props/Koi_Flexi',
              'maker-slug','collection-slug');",
        ).unwrap();
        let index = SearchIndex::new(path.clone());
        (dir, path, writer, index)
    }

    fn insert_model(conn: &Connection, id: &str, name: &str) {
        conn.execute(
            "INSERT INTO models(id,library_id,name,folder) \
             VALUES (?1,'lib',?2,'/mnt/zzzrootmarker/share/Props')",
            (id, name),
        ).unwrap();
    }

    fn ids(snap: &Snapshot, query: &str) -> Vec<String> {
        snap.rank(query, 500).iter().map(|hit| hit.id.to_owned()).collect()
    }

    #[test]
    fn load_entries_reads_every_field() {
        let (_dir, _, writer, _) = fixture();
        writer.execute("UPDATE models SET added='2025-02-03' WHERE id='one'", []).unwrap();
        let first = load_entries(&writer).unwrap();
        assert_eq!(first[0].id, "one", "[loader/id]");
        assert_eq!(first[0].added, "2025-02-03", "[loader/added]");
        assert_eq!(first[0].creator, "maker-slug", "[loader/slug]");
        writer.execute_batch(
            "CREATE TABLE names(kind TEXT,id TEXT,name TEXT);
             INSERT INTO names VALUES ('creator','maker-slug','Named Maker'),
                 ('collection','collection-slug','Named Collection');
             INSERT INTO name_overrides VALUES ('creator','maker-slug','  '),
                 ('collection','collection-slug','Override Collection');
             INSERT INTO tags VALUES ('one','tag two'),('one','tag one');
             INSERT INTO files(model_id,name,type,path,is_part) VALUES
                 ('one','second.stl','stl','/second',0),('one','first.stl','stl','/first',1);",
        ).unwrap();
        let mut rows = load_entries(&writer).unwrap();
        let entry = rows.pop().unwrap();
        assert_eq!(entry.name, "Copper Vessel", "[loader/name]");
        assert_eq!(entry.folder_parts, ["Props", "Koi_Flexi"], "[loader/folder]");
        let mut tags = entry.tags; tags.sort();
        let mut files = entry.files; files.sort();
        assert_eq!(tags, ["tag one", "tag two"], "[loader/tags]");
        assert_eq!(files, ["first.stl", "second.stl"], "[loader/files]");
        assert_eq!(entry.creator, "Named Maker", "[loader/creator]");
        assert_eq!(entry.collection, "Override Collection", "[loader/collection]");
        writer.execute_batch(
            "UPDATE models SET creator='missing-name';
             INSERT INTO names VALUES ('creator','missing-name',NULL);",
        ).unwrap();
        let null_row = load_entries(&writer);
        assert!(
            null_row.as_ref().is_ok_and(|rows| rows[0].creator == "missing-name"),
            "[loader/null name]"
        );
    }

    #[test]
    fn library_root_words_are_not_indexed() {
        let (_dir, _, writer, _) = fixture();
        for (root, folder) in [
            ("/mnt/zzzrootmarker/share", "/mnt/zzzrootmarker/share/Props/Koi_Flexi"),
            ("/mnt/zzzrootmarker/share/", "/mnt/zzzrootmarker/share/Props/Koi_Flexi"),
            ("C:\\zzzrootmarker\\lib", "C:\\zzzrootmarker\\lib\\Props\\Koi_Flexi"),
            ("C:\\zzzrootmarker\\lib\\", "C:\\zzzrootmarker\\lib\\Props\\Koi_Flexi"),
        ] {
            writer.execute("UPDATE libraries SET path=?1", [root]).unwrap();
            writer.execute("UPDATE models SET folder=?1", [folder]).unwrap();
            let snap = Snapshot::build(load_entries(&writer).unwrap());
            assert!(ids(&snap, "zzzrootmarker").is_empty(), "[root]");
            assert_eq!(ids(&snap, "koiflexi"), ["one"], "[root/model]");
        }
        writer.execute("UPDATE libraries SET path='/mnt/zzzrootmarker/share'", []).unwrap();
        writer.execute("UPDATE models SET folder='/mnt/zzzrootmarker/share'", []).unwrap();
        let equal_root = Snapshot::build(load_entries(&writer).unwrap());
        assert!(ids(&equal_root, "zzzrootmarker").is_empty(), "[root/equal]");
        writer.execute("UPDATE models SET folder='/mnt/zzzrootmarker/share2/Props'", []).unwrap();
        assert_eq!(
            ids(&Snapshot::build(load_entries(&writer).unwrap()), "zzzrootmarker"),
            ["one"], "[root/boundary]"
        );
    }

    #[test]
    fn committed_writes_are_visible_to_the_next_search() {
        let cases = [
            "insert", "delete", "replace model", "delete library", "replace library",
            "creator override", "collection override", "names", "tag", "file",
        ];
        let mut mismatches = Vec::new();
        for case in cases {
            let (_dir, path, writer, index) = fixture();
            let writer2 = crate::db::open(&path).unwrap();
            let query = match case {
                "insert" => "quartz", "delete" | "delete library" | "replace library" => "copper",
                "replace model" => "sapphire", "creator override" => "zebramaker",
                "collection override" => "zebracollection", "names" => "zebraname",
                "tag" => "zebratag", _ => "zebrafile",
            };
            if case == "names" {
                writer.execute_batch("CREATE TABLE names(kind TEXT,id TEXT,name TEXT);").unwrap();
            }
            let before = ids(&index.snapshot().unwrap(), query);
            match case {
                "insert" => insert_model(&writer2, "two", "Quartz Beacon"),
                "delete" => {
                    writer2.execute("DELETE FROM models WHERE id='one'", []).unwrap();
                }
                "replace model" => {
                    writer2.execute_batch(
                        "DELETE FROM models WHERE id='one';
                         INSERT INTO models(id,library_id,name,folder)
                         VALUES ('one','lib','Sapphire Beacon','/else');",
                    ).unwrap();
                }
                "delete library" => {
                    writer2.execute("DELETE FROM libraries WHERE id='lib'", []).unwrap();
                }
                "replace library" => {
                    writer2.execute(
                        "INSERT OR REPLACE INTO libraries(id,name,type,path) \
                         VALUES ('lib','Example','local','/mnt/zzzrootmarker/share')", [],
                    ).unwrap();
                }
                "creator override" => {
                    writer2.execute(
                        "INSERT INTO name_overrides VALUES ('creator','maker-slug','zebramaker')", [],
                    ).unwrap();
                }
                "collection override" => {
                    writer2.execute(
                        "INSERT INTO name_overrides VALUES \
                         ('collection','collection-slug','zebracollection')", [],
                    ).unwrap();
                }
                "names" => {
                    writer2.execute(
                        "INSERT INTO names VALUES ('creator','maker-slug','zebraname')", [],
                    ).unwrap();
                }
                "tag" => {
                    writer2.execute("INSERT INTO tags VALUES ('one','zebratag')", []).unwrap();
                }
                "file" => {
                    writer2.execute(
                        "INSERT INTO files(model_id,name,type,path) \
                         VALUES ('one','zebrafile.stl','stl','/zebra')", [],
                    ).unwrap();
                }
                _ => unreachable!(),
            }
            let after = ids(&index.snapshot().unwrap(), query);
            let expected: Vec<String> = match case {
                "delete" | "delete library" => vec![],
                "replace library" => {
                    let mut stmt = writer2.prepare("SELECT id FROM models ORDER BY id").unwrap();
                    stmt.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
                },
                "insert" => vec!["two".into()],
                _ => vec!["one".into()],
            };
            let before_expected: Vec<String> =
                if matches!(case, "delete" | "delete library" | "replace library") {
                    vec!["one".into()]
                } else {
                    vec![]
                };
            if before != before_expected || after != expected { mismatches.push(case); }
        }
        assert!(mismatches.is_empty(), "[writes] mismatches={}: {:?}", mismatches.len(), mismatches);
        let (_dir, _, writer, index) = fixture();
        let first = index.snapshot().unwrap();
        writer.execute_batch("BEGIN; UPDATE models SET name='Rolled Back'; ROLLBACK;").unwrap();
        let second = index.snapshot().unwrap();
        assert!(Arc::ptr_eq(&first, &second), "[writes/rollback]");
        assert!(Arc::ptr_eq(&second, &index.snapshot().unwrap()), "[writes/no-write]");
    }

    #[test]
    fn a_commit_during_the_load_is_not_lost() {
        let (_dir, path, writer, index) = fixture();
        let index = Arc::new(index);
        let callback_path = path.clone();
        *index.after_load.lock().unwrap() = Some(Box::new(move || {
            let writer = crate::db::open(&callback_path).unwrap();
            insert_model(&writer, "two", "Quartz Beacon");
        }));
        let first = index.snapshot().unwrap();
        assert!(ids(&first, "quartz").is_empty(), "[load/first]");
        let held = index.snapshot().unwrap();
        assert_eq!(ids(&held, "quartz"), ["two"], "[load/next]");
        insert_model(&writer, "three", "Sapphire Beacon");
        let arrival = Arc::new(AtomicU64::new(0));
        let callback_arrival = Arc::clone(&arrival);
        let callback_index = Arc::clone(&index);
        *index.after_load.lock().unwrap() = Some(Box::new(move || {
            let writer = crate::db::open(&path).unwrap();
            insert_model(&writer, "four", "Emerald Beacon");
            callback_arrival.store(callback_index.tick(), Ordering::SeqCst);
        }));
        let rebuilt = index.snapshot().unwrap();
        let after = index.snapshot_at(arrival.load(Ordering::SeqCst)).unwrap();
        assert!(
            ids(&rebuilt, "emerald").is_empty() && ids(&after, "emerald") == ["four"],
            "[load/rebuild]"
        );
    }

    #[test]
    fn a_search_shares_a_build_that_began_after_it_arrived() {
        let (_dir, _, writer, index) = fixture();
        let arrival = index.tick();
        let first = index.snapshot().unwrap();
        insert_model(&writer, "two", "Quartz Beacon");
        let shared = index.snapshot_at(arrival).unwrap();
        assert!(Arc::ptr_eq(&first, &shared) && ids(&shared, "quartz").is_empty(), "[share/earlier]");
        let later = index.snapshot().unwrap();
        assert!(!Arc::ptr_eq(&first, &later) && ids(&later, "quartz") == ["two"], "[share/later]");
    }

    #[test]
    fn a_kept_check_is_shared_by_an_earlier_arrival_only() {
        let (_dir, _, writer, index) = fixture();
        let first = index.snapshot().unwrap();
        let arrival = index.tick();
        assert!(Arc::ptr_eq(&first, &index.snapshot().unwrap()), "[kept/check]");
        insert_model(&writer, "two", "Quartz Beacon");
        let shared = index.snapshot_at(arrival).unwrap();
        assert!(Arc::ptr_eq(&first, &shared) && ids(&shared, "quartz").is_empty(), "[kept/share]");
        let later = index.snapshot().unwrap();
        assert!(!Arc::ptr_eq(&first, &later) && ids(&later, "quartz") == ["two"], "[kept/later]");
    }

    #[test]
    fn a_short_read_never_moves_the_stamp() {
        let (_dir, _, writer, index) = fixture();
        index.snapshot().unwrap();
        index.read(false, |snap, _| { assert!(snap.is_none(), "[short-read/none]"); Ok(()) }).unwrap();
        insert_model(&writer, "two", "Quartz Beacon");
        assert_eq!(ids(&index.snapshot().unwrap(), "quartz"), ["two"], "[short-read/first]");
        insert_model(&writer, "three", "Sapphire Beacon");
        let arrival = index.tick();
        let count: i64 = index.read(false, |_, conn| {
            conn.query_row("SELECT count(*) FROM models", [], |r| r.get(0))
        }).unwrap();
        assert_eq!(count, 3, "[short-read/count]");
        assert_eq!(ids(&index.snapshot_at(arrival).unwrap(), "sapphire"), ["three"], "[short-read/stamp]");
    }

    #[test]
    fn reader_is_read_only_and_recovers() {
        let _dir = TempDir::new("reader_is_read_only_and_recovers");
        let path = _dir.0.join("trove.db");
        let index = SearchIndex::new(path.clone());
        assert!(index.snapshot().is_err() && !path.exists(), "[reader/no-create]");
        let writer = crate::db::open(&path).unwrap();
        writer.execute_batch(
            "INSERT INTO libraries(id,name,type,path) VALUES ('lib','Example','local','/lib');
             INSERT INTO models(id,library_id,name,folder) VALUES ('one','lib','Copper','/lib');",
        ).unwrap();
        let first = index.snapshot().unwrap();
        assert!(
            index.read(false, |_, conn| conn.execute("DELETE FROM models", [])).is_err(),
            "[reader/read-only]"
        );
        let count: i64 = writer.query_row("SELECT count(*) FROM models", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1, "[reader/intact]");
        let second = index.snapshot().unwrap();
        assert!(!Arc::ptr_eq(&first, &second), "[reader/reset]");
        writer.execute("DROP TABLE tags", []).unwrap();
        let failed = index.snapshot();
        writer.execute_batch(
            "CREATE TABLE tags(model_id TEXT NOT NULL, tag TEXT NOT NULL, UNIQUE(model_id, tag));",
        ).unwrap();
        let recovered = index.snapshot_at(0);
        assert!(
            failed.is_err() && recovered.as_ref().is_ok_and(|snap| !Arc::ptr_eq(&second, snap)),
            "[reader/failed load]"
        );
        let recovered = recovered.unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: Result<(), String> = index.read(false, |_, _| {
                panic!("deliberate reader panic")
            });
        }));
        let after_poison = index.snapshot_at(0);
        assert!(
            panic.is_err() && after_poison.as_ref().is_ok_and(|snap| !Arc::ptr_eq(&recovered, snap)),
            "[reader/poison]"
        );
    }

    #[test]
    fn rows_are_read_at_one_point() {
        let (_dir, _, writer, index) = fixture();
        let (first, second) = index.read(true, |snap, conn| {
            assert!(snap.is_some() && !conn.is_autocommit(), "[rows/transaction]");
            let first: i64 = conn.query_row("SELECT count(*) FROM models", [], |r| r.get(0))?;
            insert_model(&writer, "two", "Quartz Beacon");
            let second = conn.query_row("SELECT count(*) FROM models", [], |r| r.get(0))?;
            Ok((first, second))
        }).unwrap();
        assert_eq!((first, second), (1, 1), "[rows/consistent]");
        let count: i64 = index.read(false, |_, c| {
            c.query_row("SELECT count(*) FROM models", [], |r| r.get(0))
        }).unwrap();
        assert_eq!(count, 2, "[rows/after]");
        let found = index.read(true, |snap, _| {
            Ok(ids(snap.expect("fresh snapshot"), "quartz"))
        }).unwrap();
        assert_eq!(found, ["two"], "[rows/fresh]");
    }

    #[test]
    #[ignore = "private index probe: set TROVE_SEARCH_PROBE_DB"]
    fn probe_private_index() {
        use std::collections::BTreeMap;
        use std::sync::atomic::AtomicBool;
        use std::time::Instant;
        use rusqlite::OptionalExtension;

        fn percentile(values: &[f64], percent: usize) -> f64 {
            if values.is_empty() { return 0.0; }
            let mut sorted = values.to_vec();
            sorted.sort_by(|a, b| a.total_cmp(b));
            sorted[(sorted.len() * percent).div_ceil(100).saturating_sub(1)]
        }
        fn ms(d: Duration) -> f64 { d.as_secs_f64() * 1000.0 }
        let source = match std::env::var_os("TROVE_SEARCH_PROBE_DB") {
            Some(path) => PathBuf::from(path),
            None => { println!("PROBE SKIPPED"); return; }
        };
        let query_path = std::env::var_os("TROVE_SEARCH_PROBE_QUERIES").expect("query file");
        let dir = std::env::temp_dir().join(format!("trove_search_probe_{}", std::process::id()));
        let _dir = TempDir::at(dir);
        let db_path = _dir.0.join("trove.db");
        std::fs::copy(&source, &db_path).unwrap();
        let wal = PathBuf::from(format!("{}-wal", source.display()));
        if wal.exists() { std::fs::copy(wal, _dir.0.join("trove.db-wal")).unwrap(); }
        let conn = Connection::open(&db_path).unwrap();
        let models: i64 = conn.query_row("SELECT count(*) FROM models", [], |r| r.get(0)).unwrap();
        let files: i64 = conn.query_row("SELECT count(*) FROM files", [], |r| r.get(0)).unwrap();
        let contents = std::fs::read_to_string(query_path).unwrap();
        let queries: Vec<(&str, &str, Vec<&str>)> = contents.lines().map(|line| {
            let mut fields = line.split('\t');
            let set = fields.next().expect("set");
            let query = fields.next().expect("query");
            let expected = fields.next().expect("ids").split(',').collect();
            assert!(fields.next().is_none() && !set.is_empty() && !query.is_empty(), "[probe/parse]");
            (set, query, expected)
        }).collect();
        let mut sets: BTreeMap<&str, Vec<(Option<usize>, bool, f64)>> = BTreeMap::new();
        println!(
            "PROBE models={models} files={files} queries={} sets={}",
            queries.len(), queries.iter().map(|q| q.0)
                .collect::<std::collections::BTreeSet<_>>().len()
        );
        let mut builds = Vec::new();
        let mut snapshot = None;
        for _ in 0..5 {
            let start = Instant::now();
            let snap = Snapshot::build(load_entries(&conn).unwrap());
            builds.push(ms(start.elapsed()));
            snapshot = Some(snap);
        }
        let snapshot = snapshot.unwrap();
        println!(
            "PROBE build_ms={:.3},{:.3},{:.3},{:.3},{:.3} build_ms_median={:.3} heap_bytes={}",
            builds[0], builds[1], builds[2], builds[3], builds[4],
            percentile(&builds, 50), snapshot.heap_bytes()
        );
        for (_, query, _) in &queries { let _ = snapshot.rank(query, 500); }
        for (set, query, expected) in &queries {
            let start = Instant::now();
            let hits = snapshot.rank(query, 500);
            let elapsed = ms(start.elapsed());
            let rank = hits.iter().position(|hit| expected.contains(&hit.id)).map(|i| i + 1);
            sets.entry(set).or_default().push((rank, hits.is_empty(), elapsed));
        }
        let mut all = Vec::new();
        for (set, rows) in &sets {
            let times: Vec<f64> = rows.iter().map(|r| r.2).collect();
            all.extend_from_slice(&times);
            let top = |n| rows.iter().filter(|r| r.0.is_some_and(|rank| rank <= n)).count();
            let missing = rows.iter().filter(|r| r.0.is_none()).count();
            let zero = rows.iter().filter(|r| r.1).count();
            let worst = rows.iter().filter_map(|r| r.0).max().unwrap_or(0);
            println!(
                concat!("PROBE set={set} n={} top1={} top5={} top7={} ",
                    "missing={missing} zero={zero} worst_rank={worst} ",
                    "rank_ms_p50={:.3} rank_ms_p95={:.3} rank_ms_max={:.3}"),
                rows.len(), top(1), top(5), top(7),
                percentile(&times, 50), percentile(&times, 95), percentile(&times, 100),
                set=set, missing=missing, zero=zero, worst=worst
            );
        }
        println!(
            "PROBE all n={} rank_ms_p50={:.3} rank_ms_p95={:.3} rank_ms_max={:.3}",
            all.len(), percentile(&all, 50), percentile(&all, 95), percentile(&all, 100)
        );
        let model_id: Option<String> = conn
            .query_row("SELECT id FROM models LIMIT 1", [], |r| r.get(0))
            .optional().unwrap();
        drop(conn);
        for run in 1..=3 {
            let index = Arc::new(SearchIndex::new(db_path.clone()));
            let stop = Arc::new(AtomicBool::new(false));
            let writer_stop = Arc::clone(&stop);
            let writer_path = db_path.clone();
            let id = model_id.clone();
            let writer = std::thread::spawn(move || {
                let conn = Connection::open(writer_path).unwrap();
                let mut n = 0;
                while !writer_stop.load(Ordering::SeqCst) {
                    if let Some(id) = &id {
                        conn.execute(
                            "UPDATE models SET thumb=?2 WHERE id=?1",
                            (id, format!("probe-{run}-{n}")),
                        ).unwrap();
                    }
                    n += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            let mut threads = Vec::new();
            for i in 0..10 {
                let index = Arc::clone(&index);
                threads.push(std::thread::spawn(move || {
                    let start = Instant::now();
                    if i == 9 {
                        // fts_query is private; this is the equivalent MATCH text for stl.
                        index.read(true, |_, conn| {
                            let mut stmt = conn.prepare(
                                "SELECT f.id FROM search_fts \
                                 JOIN files f ON f.id = search_fts.ref_id \
                                 JOIN models m ON m.id = f.model_id \
                                 WHERE search_fts MATCH ?1 AND search_fts.kind = 'file' \
                                 ORDER BY search_fts.rank LIMIT 7",
                            )?;
                            let ids = stmt.query_map(["\"stl\""], |r| r.get::<_, i64>(0))?
                                .collect::<rusqlite::Result<Vec<_>>>()?;
                            Ok(ids)
                        }).unwrap();
                    } else { index.snapshot().unwrap(); }
                    ms(start.elapsed())
                }));
                std::thread::sleep(Duration::from_millis(80));
            }
            let waits: Vec<f64> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            stop.store(true, Ordering::SeqCst);
            writer.join().unwrap();
            let durations = index.build_durations.lock().unwrap();
            let build_ms: Vec<f64> = durations.iter().copied().map(ms).collect();
            println!(
                concat!("PROBE burst run={} searches=10 longest_wait_ms={:.3} ",
                    "burst_build_ms_max={:.3} builds={}"),
                run, percentile(&waits, 100), percentile(&build_ms, 100), build_ms.len()
            );
        }
    }
}
