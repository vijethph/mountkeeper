//! SQLite cache on local disk + operations journal.
//!
//! Schema v1 follows the plan, with `dev`/`ino`/`nlink` added to `entries`
//! so subtree totals rebuilt from cache stay hard-link correct. A directory
//! is one transaction: insert its entries, drop it from the frontier, add
//! its subdirectories. The frontier table is the resume queue.

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};
use crate::mounts::{MountInfo, is_on_nfs};
use crate::safety::current_uid;
use crate::scan::{DirPersist, Entry, EntryKind, ScanNode, ScanStatus};

pub const SCHEMA_VERSION: i64 = 1;

/// (id, name, kind, alloc, apparent, uid, mtime, complete, dev, ino)
type EntryRow = (i64, Vec<u8>, i64, i64, i64, i64, i64, i64, i64, i64);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS scans (
  id          INTEGER PRIMARY KEY,
  source      TEXT NOT NULL,
  mount_point BLOB NOT NULL,
  status      TEXT NOT NULL CHECK (status IN ('running','complete','partial','stalled')),
  started_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS entries (
  id             INTEGER PRIMARY KEY,
  scan_id        INTEGER NOT NULL REFERENCES scans(id) ON DELETE CASCADE,
  parent_id      INTEGER REFERENCES entries(id) ON DELETE CASCADE,
  name           BLOB NOT NULL,
  kind           INTEGER NOT NULL,
  alloc_bytes    INTEGER NOT NULL,
  apparent_bytes INTEGER NOT NULL,
  uid            INTEGER NOT NULL,
  mtime          INTEGER NOT NULL,
  complete       INTEGER NOT NULL DEFAULT 0,
  dev            INTEGER NOT NULL DEFAULT 0,
  ino            INTEGER NOT NULL DEFAULT 0,
  nlink          INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS entries_top ON entries(scan_id, parent_id, alloc_bytes DESC);
CREATE TABLE IF NOT EXISTS frontier (
  entry_id INTEGER PRIMARY KEY REFERENCES entries(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS operations (
  id         TEXT PRIMARY KEY,
  kind       TEXT NOT NULL CHECK (kind IN ('link','move')),
  src        BLOB NOT NULL,
  dst        BLOB NOT NULL,
  link_back  INTEGER NOT NULL DEFAULT 0,
  state      TEXT NOT NULL,
  error      TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
";

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn path_bytes(p: &Path) -> Vec<u8> {
    p.as_os_str().as_bytes().to_vec()
}
fn bytes_path(b: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsStr::from_bytes(b))
}

pub struct Store {
    conn: Connection,
    _lock: std::fs::File,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Operation {
    pub id: String,
    pub kind: String,
    pub src: PathBuf,
    pub dst: PathBuf,
    pub link_back: bool,
    pub state: String,
    pub error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct ScanSnapshot {
    pub scan_id: i64,
    pub source: String,
    pub mount_point: PathBuf,
    pub status: ScanStatus,
    pub started_at: i64,
    pub updated_at: i64,
    pub root: ScanNode,
    pub frontier: Vec<PathBuf>,
}
impl ScanSnapshot {
    pub fn age_secs(&self) -> i64 {
        (now_unix() - self.updated_at).max(0)
    }
}

impl Store {
    /// Strict open (used for the journal: corruption stops all actions).
    pub fn open_path(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            ensure_safe_dir(parent)?;
        }
        let lock_path = {
            let mut s = path.as_os_str().to_owned();
            s.push(".lock");
            PathBuf::from(s)
        };
        let lock = {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .mode(0o600)
                .open(&lock_path)?;
            let _ = f.write_all(b"");
            f
        };
        match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(e) => {
                return Err(Error::Locked(format!(
                    "another mountkeeper process holds {} ({e})",
                    lock_path.display()
                )));
            }
        }
        let conn = Connection::open(path).map_err(|e| Error::Cache(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;",
        )
        .map_err(|e| Error::Cache(e.to_string()))?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(|e| Error::Cache(format!("corrupt database: {e}")))?;
        if version > SCHEMA_VERSION {
            return Err(Error::Cache(format!(
                "unsupported schema version {version} (this build knows {SCHEMA_VERSION})"
            )));
        }
        conn.execute_batch(SCHEMA)
            .map_err(|e| Error::Cache(e.to_string()))?;
        if version == 0 {
            conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"))
                .map_err(|e| Error::Cache(e.to_string()))?;
        }
        // Plain mode for db file itself.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            conn,
            _lock: lock,
            path: path.to_path_buf(),
        })
    }

    /// Cache open: a corrupt cache is rebuilt (it is display-only data).
    pub fn open_or_rebuild(path: &Path) -> Result<Self> {
        match Self::open_path(path) {
            Ok(s) => {
                let ok = s
                    .conn
                    .query_row("SELECT count(*) FROM scans", [], |r| r.get::<_, i64>(0))
                    .is_ok();
                if ok {
                    return Ok(s);
                }
                drop(s);
                remove_db_files(path);
                Self::open_path(path)
            }
            // A locked (live) database is never deleted: that would unlink
            // the running process's files mid-transaction.
            Err(Error::Locked(_)) => Self::open_path(path),
            Err(Error::Cache(_)) => {
                remove_db_files(path);
                Self::open_path(path)
            }
            Err(e) => Err(e),
        }
    }

    pub fn create_scan(
        &mut self,
        source: &str,
        mount_point: &Path,
        status: ScanStatus,
    ) -> Result<i64> {
        let now = now_unix();
        self.conn
            .execute(
                "INSERT INTO scans (source, mount_point, status, started_at, updated_at) VALUES (?1,?2,?3,?4,?4)",
                params![source, path_bytes(mount_point), status.as_str(), now],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .execute(
                "INSERT INTO entries (scan_id, parent_id, name, kind, alloc_bytes, apparent_bytes, uid, mtime, complete) VALUES (?1,NULL,?2,1,0,0,?3,0,0)",
                params![id, path_bytes(mount_point), current_uid() as i64],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        let root_id = self.conn.last_insert_rowid();
        self.conn
            .execute(
                "INSERT INTO frontier (entry_id) VALUES (?1)",
                params![root_id],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        Ok(id)
    }

    pub fn set_scan_status(&mut self, scan_id: i64, status: ScanStatus) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scans SET status=?1, updated_at=?2 WHERE id=?3",
                params![status.as_str(), now_unix(), scan_id],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        Ok(())
    }

    fn resolve_entry_id(
        &self,
        scan_id: i64,
        mount_point: &Path,
        dir: &Path,
    ) -> Result<Option<i64>> {
        let root_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM entries WHERE scan_id=?1 AND parent_id IS NULL",
                params![scan_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| Error::Cache(e.to_string()))?;
        let mut cur = match root_id {
            Some(id) => id,
            None => return Ok(None),
        };
        if dir == mount_point {
            return Ok(Some(cur));
        }
        let rel = dir
            .strip_prefix(mount_point)
            .map_err(|_| Error::Cache("dir outside scan root".into()))?;
        for comp in rel.components() {
            let name = comp.as_os_str().as_bytes();
            let next: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM entries WHERE scan_id=?1 AND parent_id=?2 AND name=?3",
                    params![scan_id, cur, name],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| Error::Cache(e.to_string()))?;
            match next {
                Some(id) => cur = id,
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    /// One transaction per directory (the resume unit).
    pub fn record_dir(
        &mut self,
        scan_id: i64,
        mount_point: &Path,
        dir: &Path,
        entries: &[Entry],
        subdirs: &[PathBuf],
    ) -> Result<()> {
        let dir_id = self.resolve_entry_id(scan_id, mount_point, dir)?;
        let dir_id = match dir_id {
            Some(id) => id,
            None => return Ok(()), // out-of-order delivery; frontier keeps it queued
        };
        let tx = self
            .conn
            .transaction()
            .map_err(|e| Error::Cache(e.to_string()))?;
        tx.execute("DELETE FROM entries WHERE parent_id=?1", params![dir_id])
            .map_err(|e| Error::Cache(e.to_string()))?;
        tx.execute("DELETE FROM frontier WHERE entry_id=?1", params![dir_id])
            .map_err(|e| Error::Cache(e.to_string()))?;
        tx.execute("UPDATE entries SET complete=1 WHERE id=?1", params![dir_id])
            .map_err(|e| Error::Cache(e.to_string()))?;
        for e in entries {
            tx.execute(
                "INSERT INTO entries (scan_id,parent_id,name,kind,alloc_bytes,apparent_bytes,uid,mtime,complete,dev,ino,nlink) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    scan_id,
                    dir_id,
                    e.name.as_bytes(),
                    e.kind.code(),
                    e.alloc_bytes as i64,
                    e.apparent_bytes as i64,
                    e.uid as i64,
                    e.mtime,
                    if e.kind == EntryKind::Dir { 0 } else { 1 },
                    e.dev as i64,
                    e.ino as i64,
                    e.nlink as i64,
                ],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
            if subdirs.iter().any(|s| s == &e.path) {
                let cid = tx.last_insert_rowid();
                tx.execute(
                    "INSERT OR IGNORE INTO frontier (entry_id) VALUES (?1)",
                    params![cid],
                )
                .map_err(|e| Error::Cache(e.to_string()))?;
            }
        }
        tx.execute(
            "UPDATE scans SET updated_at=?1 WHERE id=?2",
            params![now_unix(), scan_id],
        )
        .map_err(|e| Error::Cache(e.to_string()))?;
        tx.commit().map_err(|e| Error::Cache(e.to_string()))?;
        Ok(())
    }

    pub fn latest_scan(&self, mount_point: &Path) -> Result<Option<ScanSnapshot>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, source, status, started_at, updated_at FROM scans WHERE mount_point=?1 ORDER BY id DESC LIMIT 1",
                params![path_bytes(mount_point)],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| Error::Cache(e.to_string()))?;
        let (scan_id, source, status_str, started_at, updated_at) = match row {
            Some(r) => r,
            None => return Ok(None),
        };
        let status = match status_str.as_str() {
            "complete" => ScanStatus::Complete,
            "stalled" => ScanStatus::Stalled,
            _ => ScanStatus::Partial,
        };
        // Load all entries of the scan and rebuild the tree.
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id,parent_id,name,kind,alloc_bytes,apparent_bytes,uid,mtime,complete,dev,ino FROM entries WHERE scan_id=?1 ORDER BY id",
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        let rows = stmt
            .query_map(params![scan_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                ))
            })
            .map_err(|e| Error::Cache(e.to_string()))?;
        let mut by_parent: HashMap<Option<i64>, Vec<EntryRow>> = HashMap::new();
        let mut names: HashMap<i64, String> = HashMap::new();
        let mut root_id: Option<i64> = None;
        for row in rows {
            let (id, parent, name, kind, alloc, apparent, uid, mtime, complete, dev, ino) =
                row.map_err(|e| Error::Cache(e.to_string()))?;
            if parent.is_none() {
                root_id = Some(id);
            }
            names.insert(id, String::from_utf8_lossy(&name).into_owned());
            by_parent.entry(parent).or_default().push((
                id, name, kind, alloc, apparent, uid, mtime, complete, dev, ino,
            ));
        }
        fn build(
            id: i64,
            path: PathBuf,
            meta: (i64, i64, i64, i64, i64, i64, i64),
            by_parent: &HashMap<Option<i64>, Vec<EntryRow>>,
            seen: &mut HashMap<(i64, i64), bool>,
        ) -> ScanNode {
            let (kind_c, alloc, apparent, uid, mtime, dev, ino) = meta;
            let mut node = ScanNode {
                name: path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path: path.clone(),
                kind: EntryKind::from_code(kind_c),
                own_alloc: alloc.max(0) as u64,
                own_apparent: apparent.max(0) as u64,
                total_alloc: alloc.max(0) as u64,
                total_apparent: apparent.max(0) as u64,
                uid: uid.max(0) as u32,
                mtime,
                dev: dev.max(0) as u64,
                ino: ino.max(0) as u64,
                complete: true,
                skipped_snapshot: false,
                is_boundary: false,
                hardlink_dup: false,
                children: Vec::new(),
            };
            if node.kind == EntryKind::File && node.ino != 0 {
                if let std::collections::hash_map::Entry::Vacant(e) =
                    seen.entry((node.dev as i64, node.ino as i64))
                {
                    e.insert(true);
                } else {
                    node.hardlink_dup = true;
                    node.own_alloc = 0;
                    node.own_apparent = 0;
                }
            }
            if let Some(kids) = by_parent.get(&Some(id)) {
                for (cid, cname, ckind, calloc, capparent, cuid, cmtime, ccomplete, cdev, cino) in
                    kids
                {
                    let child_path = if id == -1 {
                        path.join(String::from_utf8_lossy(cname).as_ref())
                    } else {
                        path.join(bytes_or_lossy(cname))
                    };
                    let mut c = build(
                        *cid,
                        child_path,
                        (*ckind, *calloc, *capparent, *cuid, *cmtime, *cdev, *cino),
                        by_parent,
                        seen,
                    );
                    c.complete = *ccomplete != 0 || c.kind != EntryKind::Dir;
                    node.children.push(c);
                }
                if node.children.iter().any(|c| !c.complete) {
                    node.complete = false;
                }
            }
            node
        }
        fn bytes_or_lossy(b: &[u8]) -> std::ffi::OsString {
            std::ffi::OsStr::from_bytes(b).to_owned()
        }
        let root_path = mount_point.to_path_buf();
        let mut root_node = match root_id {
            Some(rid) => {
                // root meta: own sizes unknown (0); children carry the data
                build(
                    rid,
                    root_path.clone(),
                    (1, 0, 0, current_uid() as i64, 0, 0, 0),
                    &by_parent,
                    &mut HashMap::new(),
                )
            }
            None => ScanNode {
                name: root_path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path: root_path,
                kind: EntryKind::Dir,
                own_alloc: 0,
                own_apparent: 0,
                total_alloc: 0,
                total_apparent: 0,
                uid: current_uid(),
                mtime: 0,
                dev: 0,
                ino: 0,
                complete: false,
                skipped_snapshot: false,
                is_boundary: false,
                hardlink_dup: false,
                children: Vec::new(),
            },
        };
        root_node.finalize(false);
        // frontier paths
        let frontier_rows = self
            .conn
            .prepare("SELECT f.entry_id FROM frontier f JOIN entries e ON e.id=f.entry_id WHERE e.scan_id=?1 ORDER BY f.entry_id")
            .map_err(|e| Error::Cache(e.to_string()))?;
        let _ = frontier_rows; // paths reconstructed below via tree walk
        let mut frontier: Vec<PathBuf> = Vec::new();
        collect_frontier_ids(self, scan_id, &root_node, &mut frontier);
        Ok(Some(ScanSnapshot {
            scan_id,
            source,
            mount_point: mount_point.to_path_buf(),
            status,
            started_at,
            updated_at,
            root: root_node,
            frontier,
        }))
    }

    // ---- operations journal ----

    pub fn create_operation(&self, op: &Operation) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO operations (id,kind,src,dst,link_back,state,error,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?8)",
                params![op.id, op.kind, path_bytes(&op.src), path_bytes(&op.dst), op.link_back as i64, op.state, op.error, op.created_at],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        Ok(())
    }

    pub fn set_operation_state(&self, id: &str, state: &str, error: Option<&str>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE operations SET state=?1, error=?2, updated_at=?3 WHERE id=?4",
                params![state, error, now_unix(), id],
            )
            .map_err(|e| Error::Cache(e.to_string()))?;
        Ok(())
    }

    pub fn get_operation(&self, id: &str) -> Result<Option<Operation>> {
        let row = self
            .conn
            .query_row(
                "SELECT id,kind,src,dst,link_back,state,error,created_at,updated_at FROM operations WHERE id=?1",
                params![id],
                op_from_row,
            )
            .optional()
            .map_err(|e| Error::Cache(e.to_string()))?;
        Ok(row)
    }

    pub fn list_operations(&self, limit: i64) -> Result<Vec<Operation>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,kind,src,dst,link_back,state,error,created_at,updated_at FROM operations ORDER BY created_at DESC, id DESC LIMIT ?1")
            .map_err(|e| Error::Cache(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit], op_from_row)
            .map_err(|e| Error::Cache(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| Error::Cache(e.to_string()))?);
        }
        Ok(out)
    }

    pub fn operations(&self) -> Result<Vec<Operation>> {
        self.list_operations(10_000)
    }
}

fn op_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Operation> {
    Ok(Operation {
        id: r.get(0)?,
        kind: r.get(1)?,
        src: bytes_path(&r.get::<_, Vec<u8>>(2)?),
        dst: bytes_path(&r.get::<_, Vec<u8>>(3)?),
        link_back: r.get::<_, i64>(4)? != 0,
        state: r.get(5)?,
        error: r.get(6)?,
        created_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

fn collect_frontier_ids(store: &Store, scan_id: i64, root: &ScanNode, out: &mut Vec<PathBuf>) {
    // Query frontier entry ids, then map id->path by walking the tree.
    let mut id_by_path: HashMap<PathBuf, i64> = HashMap::new();
    fn walk(n: &ScanNode, map: &mut HashMap<PathBuf, i64>) {
        // ids are not stored on nodes; rebuilt below from DB instead
        let _ = (n, map);
    }
    let _ = walk;
    let mut stmt = match store.conn.prepare(
        "SELECT e.id, e.name, e.parent_id FROM entries e JOIN frontier f ON f.entry_id=e.id WHERE e.scan_id=?1",
    ) {
        Ok(s) => s,
        Err(_) => return,
    };
    let rows = match stmt.query_map(params![scan_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Vec<u8>>(1)?,
            r.get::<_, Option<i64>>(2)?,
        ))
    }) {
        Ok(r) => r,
        Err(_) => return,
    };
    let mut parent_of: HashMap<i64, Option<i64>> = HashMap::new();
    let mut name_of: HashMap<i64, Vec<u8>> = HashMap::new();
    for r in rows.flatten() {
        parent_of.insert(r.0, r.2);
        name_of.insert(r.0, r.1);
    }
    // also need all ancestors
    let mut all = match store
        .conn
        .prepare("SELECT id,parent_id,name FROM entries WHERE scan_id=?1")
    {
        Ok(s) => s,
        Err(_) => return,
    };
    let allrows = match all.query_map(params![scan_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    }) {
        Ok(r) => r,
        Err(_) => return,
    };
    let mut root_id: Option<i64> = None;
    for r in allrows.flatten() {
        if r.1.is_none() {
            root_id = Some(r.0);
        }
        parent_of.insert(r.0, r.1);
        name_of.insert(r.0, r.2);
    }
    for id in parent_of.keys().collect::<Vec<_>>() {
        if !name_of.contains_key(id) {
            continue;
        }
        // reconstruct path if this id is in frontier set (checked via node walk fallback)
        let _ = id;
    }
    // Simpler correct path: every frontier node exists in the rebuilt tree;
    // but tree nodes don't carry DB ids. Reconstruct from root down:
    let _ = root_id;
    fn find_paths(node: &ScanNode, wanted: &HashMap<PathBuf, ()>, out: &mut Vec<PathBuf>) {
        if wanted.contains_key(&node.path) {
            out.push(node.path.clone());
        }
        for c in &node.children {
            find_paths(c, wanted, out);
        }
    }
    // Build wanted set = frontier paths reconstructed from ancestors.
    let frontier_ids: Vec<i64> = {
        let mut s = match store.conn.prepare(
            "SELECT f.entry_id FROM frontier f JOIN entries e ON e.id=f.entry_id WHERE e.scan_id=?1",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let r = match s.query_map(params![scan_id], |row| row.get::<_, i64>(0)) {
            Ok(r) => r,
            Err(_) => return,
        };
        r.flatten().collect()
    };
    let mut wanted_map: HashMap<PathBuf, ()> = HashMap::new();
    for fid in &frontier_ids {
        let mut comps: Vec<Vec<u8>> = Vec::new();
        let mut cur = Some(*fid);
        let mut guard = 0;
        while let Some(id) = cur {
            guard += 1;
            if guard > 10_000 {
                break;
            }
            match parent_of.get(&id) {
                Some(Some(pid)) => {
                    comps.push(name_of.get(&id).cloned().unwrap_or_default());
                    cur = Some(*pid);
                }
                _ => break,
            }
        }
        comps.reverse();
        let mut p = root.path.clone();
        for c in comps {
            p = p.join(bytes_path(&c));
        }
        wanted_map.insert(p, ());
    }
    let _ = &mut id_by_path;
    find_paths(root, &wanted_map, out);
    if out.is_empty() {
        out.extend(wanted_map.keys().cloned());
    }
}

fn remove_db_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(Path::new(&p));
    }
}

/// Persist adapter: scanner → one transaction per directory.
pub struct StoreSession<'a> {
    pub store: &'a mut Store,
    pub scan_id: i64,
    pub mount_point: PathBuf,
}
impl DirPersist for StoreSession<'_> {
    fn record_dir(&mut self, dir: &Path, entries: &[Entry], subdirs: &[PathBuf]) {
        let _ = self.store.record_dir(
            self.scan_id,
            &self.mount_point.clone(),
            dir,
            entries,
            subdirs,
        );
    }
}
// DirPersist needs &mut dyn; provide blanket impl for StoreSession via trait object safety above.

/// Ensure `path` is a real directory (not a symlink), owned by us, mode 0700.
pub fn ensure_safe_dir(path: &Path) -> Result<PathBuf> {
    // Also refuse if the nearest existing ancestor is a symlink: a symlinked
    // parent would redirect the cache onto whatever it points at.
    {
        let mut cur = path.parent().unwrap_or(Path::new("/"));
        loop {
            match std::fs::symlink_metadata(cur) {
                Ok(md) => {
                    if md.file_type().is_symlink() {
                        return Err(Error::Refused(format!(
                            "{} (ancestor of cache dir) is a symlink",
                            cur.display()
                        )));
                    }
                    break;
                }
                Err(_) => {
                    cur = cur.parent().unwrap_or(Path::new("/"));
                }
            }
        }
    }
    let uid = current_uid();
    match std::fs::symlink_metadata(path) {
        Ok(md) => {
            if md.file_type().is_symlink() {
                return Err(Error::Refused(format!("{} is a symlink", path.display())));
            }
            if !md.is_dir() {
                return Err(Error::Refused(format!(
                    "{} is not a directory",
                    path.display()
                )));
            }
            if md.uid() != uid {
                return Err(Error::Refused(format!(
                    "{} is not owned by the current user",
                    path.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if md.mode() & 0o777 != 0o700 {
                    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(path)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(path.to_path_buf())
}

fn local_base(
    xdg: Option<std::ffi::OsString>,
    all: &[MountInfo],
    fallback_suffix: &str,
) -> PathBuf {
    if let Some(v) = xdg {
        let base = PathBuf::from(v);
        if base.is_absolute() && !is_on_nfs(&base, all) {
            return base;
        }
    }
    PathBuf::from(format!(
        "/var/tmp/mountkeeper-{}{}",
        current_uid(),
        fallback_suffix
    ))
}

/// `$XDG_CACHE_HOME/mountkeeper` if local, else `/var/tmp/mountkeeper-$UID`.
pub fn default_cache_dir(all: &[MountInfo]) -> PathBuf {
    local_base(std::env::var_os("XDG_CACHE_HOME"), all, "").join("mountkeeper")
}
/// Journal dir under `$XDG_STATE_HOME` with the same locality rule.
pub fn default_state_dir(all: &[MountInfo]) -> PathBuf {
    local_base(std::env::var_os("XDG_STATE_HOME"), all, "-state").join("mountkeeper")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{RealDirLister, ScanConfig, scan};
    use std::sync::Arc;

    #[test]
    fn roundtrip_and_resume_same_totals() {
        let dir = tempfile::tempdir().unwrap();
        // tree with several dirs/files
        for d in ["a", "a/b", "c"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        std::fs::write(dir.path().join("a/f1"), vec![0u8; 3000]).unwrap();
        std::fs::write(dir.path().join("a/b/f2"), vec![0u8; 7000]).unwrap();
        std::fs::write(dir.path().join("c/f3"), vec![0u8; 1000]).unwrap();

        // uninterrupted baseline (in-memory)
        let cfg = ScanConfig {
            concurrency: 2,
            ..Default::default()
        };
        let base = scan(
            MountIdForTest::id("m"),
            dir.path(),
            cfg,
            Arc::new(RealDirLister),
            None,
        );
        assert_eq!(base.status, ScanStatus::Complete);

        // store-backed scan (cache in a SEPARATE tempdir so it is not scanned)
        let cache_dir = tempfile::tempdir().unwrap();
        let db = cache_dir.path().join("cache.db");
        let mut store = Store::open_path(&db).unwrap();
        let scan_id = store
            .create_scan("local:/x", dir.path(), ScanStatus::Partial)
            .unwrap();
        // first run gets a tiny budget -> partial; second run resumes
        let cfg2 = ScanConfig {
            concurrency: 1,
            timeout: std::time::Duration::from_millis(2),
            ..Default::default()
        };
        {
            let mut session = StoreSession {
                store: &mut store,
                scan_id,
                mount_point: dir.path().to_path_buf(),
            };
            let _partial = scan(
                MountIdForTest::id("m"),
                dir.path(),
                cfg2,
                Arc::new(RealDirLister),
                Some(&mut session),
            );
        }
        let snap = store.latest_scan(dir.path()).unwrap().expect("snapshot");
        // resume from the cached frontier with the cached tree as seed;
        // even if the tiny budget happened to finish, totals must match.
        let cfg3 = ScanConfig {
            concurrency: 2,
            resume_frontier: snap.frontier.clone(),
            ..Default::default()
        };
        let resumed = {
            let mut session = StoreSession {
                store: &mut store,
                scan_id,
                mount_point: dir.path().to_path_buf(),
            };
            crate::scan::scan_seeded(
                MountIdForTest::id("m"),
                dir.path(),
                cfg3,
                Arc::new(RealDirLister),
                Some(&mut session),
                Some(snap.root.clone()),
            )
        };
        assert_eq!(resumed.status, ScanStatus::Complete, "{:?}", resumed.errors);
        let snap2 = store
            .latest_scan(dir.path())
            .unwrap()
            .expect("snapshot after resume");
        assert_eq!(
            snap2.root.total_alloc,
            base.total_alloc(),
            "resumed cached totals match uninterrupted scan"
        );
        assert_eq!(resumed.total_alloc(), base.total_alloc());
    }

    struct MountIdForTest;
    impl MountIdForTest {
        fn id(s: &str) -> crate::mounts::MountId {
            crate::mounts::MountId(s.into())
        }
    }

    #[test]
    fn corrupt_cache_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("c.db");
        std::fs::write(&db, b"not sqlite at all").unwrap();
        let store = Store::open_or_rebuild(&db).unwrap();
        assert_eq!(store.list_operations(10).unwrap().len(), 0);
    }

    #[test]
    fn locked_db_is_never_rebuilt() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cache.db");
        let first = Store::open_path(&db).unwrap();
        // second open_or_rebuild while first holds the flock must fail Locked,
        // and must NOT delete the live database files
        let res = Store::open_or_rebuild(&db);
        assert!(
            matches!(res, Err(Error::Locked(_))),
            "got {:?}",
            res.map(|_| "ok")
        );
        assert!(db.exists());
        drop(first);
        // after release it opens fine and data survives
        let again = Store::open_or_rebuild(&db).unwrap();
        assert_eq!(again.list_operations(10).unwrap().len(), 0);
    }

    #[test]
    fn frontier_is_per_scan() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("c.db");
        let mut store = Store::open_path(&db).unwrap();
        let scan_a = store
            .create_scan("s:/x", Path::new("/x"), ScanStatus::Partial)
            .unwrap();
        let sub = Entry {
            name: "sub".into(),
            path: PathBuf::from("/x/sub"),
            kind: EntryKind::Dir,
            alloc_bytes: 0,
            apparent_bytes: 0,
            uid: 1000,
            mtime: 0,
            dev: 1,
            ino: 9,
            nlink: 1,
            mode: 0o755,
        };
        store
            .record_dir(
                scan_a,
                Path::new("/x"),
                Path::new("/x"),
                std::slice::from_ref(&sub),
                std::slice::from_ref(&sub.path),
            )
            .unwrap();
        let _scan_b = store
            .create_scan("s:/y", Path::new("/y"), ScanStatus::Partial)
            .unwrap();
        let snap_b = store.latest_scan(Path::new("/y")).unwrap().unwrap();
        assert_eq!(
            snap_b.frontier,
            vec![PathBuf::from("/y")],
            "scan B frontier must not contain scan A dirs"
        );
        let snap_a = store.latest_scan(Path::new("/x")).unwrap().unwrap();
        assert_eq!(snap_a.frontier, vec![PathBuf::from("/x/sub")]);
    }

    #[test]
    fn operations_journal_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("j.db");
        let store = Store::open_path(&db).unwrap();
        store
            .create_operation(&Operation {
                id: "op1".into(),
                kind: "link".into(),
                src: PathBuf::from("/src"),
                dst: PathBuf::from("/dst"),
                link_back: false,
                state: "planned".into(),
                error: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        store.set_operation_state("op1", "done", None).unwrap();
        let op = store.get_operation("op1").unwrap().unwrap();
        assert_eq!(op.state, "done");
    }

    #[test]
    fn safe_dir_refuses_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real");
        std::fs::create_dir(&target).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(ensure_safe_dir(&link).is_err());
    }
}
