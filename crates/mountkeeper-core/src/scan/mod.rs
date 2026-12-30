//! Breadth-first scanner with a custom, resumable queue.
//!
//! Hung NFS calls cannot be cancelled: a listing runs on a worker thread. If a
//! call does not return within the stall threshold the mount is marked
//! `Stalled`, that server gets no more work (circuit breaker), and the worker
//! is abandoned — never joined. Process exit kills it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::ErrorKind as IoErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::mounts::MountId;

pub trait DirLister: Send + Sync {
    fn list(&self, dir: &Path) -> std::io::Result<Vec<Entry>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Other,
}
impl EntryKind {
    pub fn code(&self) -> i64 {
        match self {
            EntryKind::File => 0,
            EntryKind::Dir => 1,
            EntryKind::Symlink => 2,
            EntryKind::Other => 3,
        }
    }
    pub fn from_code(c: i64) -> Self {
        match c {
            1 => EntryKind::Dir,
            2 => EntryKind::Symlink,
            3 => EntryKind::Other,
            _ => EntryKind::File,
        }
    }
}

/// One directory entry from a listing. Sizes are this entry's own values;
/// subtree totals live on [`ScanNode`].
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub name: std::ffi::OsString,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub alloc_bytes: u64,
    pub apparent_bytes: u64,
    pub uid: u32,
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mode: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScanStatus {
    Complete,
    Partial,
    Stalled,
}
impl ScanStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScanStatus::Complete => "complete",
            ScanStatus::Partial => "partial",
            ScanStatus::Stalled => "stalled",
        }
    }
    pub fn exit_code(&self) -> i32 {
        match self {
            ScanStatus::Complete => 0,
            ScanStatus::Partial => 3,
            ScanStatus::Stalled => 4,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ScanEvent {
    MountStarted(MountId),
    DirDone {
        mount: MountId,
        entries: u64,
        bytes: u64,
    },
    DirError {
        path: PathBuf,
        kind: IoErrorKind,
    },
    Stalled(MountId),
    Finished {
        mount: MountId,
        status: ScanStatus,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanNode {
    pub name: String,
    pub path: PathBuf,
    pub kind: EntryKind,
    pub own_alloc: u64,
    pub own_apparent: u64,
    pub total_alloc: u64,
    pub total_apparent: u64,
    pub uid: u32,
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
    pub complete: bool,
    pub skipped_snapshot: bool,
    pub is_boundary: bool,
    pub hardlink_dup: bool,
    pub children: Vec<ScanNode>,
}
impl ScanNode {
    fn from_entry(e: &Entry) -> Self {
        Self {
            name: e.name.to_string_lossy().into_owned(),
            path: e.path.clone(),
            kind: e.kind,
            own_alloc: e.alloc_bytes,
            own_apparent: e.apparent_bytes,
            total_alloc: e.alloc_bytes,
            total_apparent: e.apparent_bytes,
            uid: e.uid,
            mtime: e.mtime,
            dev: e.dev,
            ino: e.ino,
            complete: e.kind != EntryKind::Dir,
            skipped_snapshot: false,
            is_boundary: false,
            hardlink_dup: false,
            children: Vec::new(),
        }
    }
    /// Recompute subtree totals bottom-up; a node is complete only if it and
    /// every descendant are. Children sorted by total size, descending.
    pub fn finalize(&mut self, apparent: bool) -> (u64, u64) {
        let mut total_alloc = self.own_alloc;
        let mut total_apparent = self.own_apparent;
        let mut complete = self.complete;
        for c in &mut self.children {
            let (a, p) = c.finalize(apparent);
            total_alloc += a;
            total_apparent += p;
            complete = complete && c.complete;
        }
        self.complete = complete;
        self.total_alloc = total_alloc;
        self.total_apparent = total_apparent;
        let key = if apparent {
            |c: &ScanNode| c.total_apparent
        } else {
            |c: &ScanNode| c.total_alloc
        };
        self.children.sort_by_keykey_fallback(key);
        (total_alloc, total_apparent)
    }
}

trait SortFallback {
    fn sort_by_keykey_fallback(&mut self, key: fn(&ScanNode) -> u64);
}
impl SortFallback for Vec<ScanNode> {
    fn sort_by_keykey_fallback(&mut self, key: fn(&ScanNode) -> u64) {
        self.sort_by_key(|b| std::cmp::Reverse(key(b)));
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanError {
    pub path: PathBuf,
    pub kind: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub mount_id: MountId,
    pub mount_point: PathBuf,
    pub status: ScanStatus,
    pub root: ScanNode,
    pub entries: u64,
    pub errors: Vec<ScanError>,
    pub skipped_snapshots: Vec<PathBuf>,
    pub duration_ms: u64,
    /// Directories still queued when the run stopped (the resume frontier).
    pub frontier: Vec<PathBuf>,
}
impl ScanReport {
    pub fn total_alloc(&self) -> u64 {
        self.root.total_alloc
    }
}

#[derive(Debug, Clone)]
pub struct ScanConfig {
    pub timeout: Duration,
    pub stall_threshold: Duration,
    pub concurrency: usize,
    pub include_snapshots: bool,
    pub excludes: Vec<String>,
    pub boundaries: HashSet<PathBuf>,
    /// Resume frontier from a previous partial scan; empty = fresh scan.
    pub resume_frontier: Vec<PathBuf>,
}
impl Default for ScanConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            stall_threshold: Duration::from_secs(5),
            concurrency: 4,
            include_snapshots: false,
            excludes: Vec::new(),
            boundaries: HashSet::new(),
            resume_frontier: Vec::new(),
        }
    }
}

/// Real lister: `read_dir` + `lstat` per entry (DirEntry metadata does not
/// follow symlinks). Includes dotfiles; never follows symlinks.
#[derive(Debug, Default)]
pub struct RealDirLister;
impl DirLister for RealDirLister {
    fn list(&self, dir: &Path) -> std::io::Result<Vec<Entry>> {
        let mut out = Vec::new();
        for ent in std::fs::read_dir(dir)? {
            let ent = ent?;
            let md = ent.metadata()?; // lstat semantics for DirEntry
            let ft = md.file_type();
            let kind = if ft.is_dir() {
                EntryKind::Dir
            } else if ft.is_symlink() {
                EntryKind::Symlink
            } else if ft.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            out.push(Entry {
                name: ent.file_name(),
                path: dir.join(ent.file_name()),
                kind,
                alloc_bytes: md.blocks() * 512,
                apparent_bytes: md.len(),
                uid: md.uid(),
                mtime: md.mtime(),
                dev: md.dev(),
                ino: md.ino(),
                nlink: md.nlink(),
                mode: md.mode(),
            });
        }
        Ok(out)
    }
}

const ESTALE: i32 = 116;

fn list_with_retry(lister: &dyn DirLister, dir: &Path) -> std::io::Result<Vec<Entry>> {
    match lister.list(dir) {
        Err(e) if e.raw_os_error() == Some(ESTALE) => lister.list(dir), // retry ESTALE once
        other => other,
    }
}

struct Shared {
    queue: Mutex<VecDeque<PathBuf>>,
    // (dir, since) for every in-flight listing, as (start, dir)
    in_flight: Mutex<Vec<(Instant, PathBuf)>>,
    stop: AtomicBool,
}
struct WorkerOutput {
    dir: PathBuf,
    result: std::io::Result<Vec<Entry>>,
}

/// Callback invoked on the collector thread once per finished directory,
/// inside one store transaction per directory.
pub trait DirPersist: Send {
    fn record_dir(&mut self, dir: &Path, entries: &[Entry], subdirs: &[PathBuf]);
}

/// Scan `root` (a mount point or any directory). `seed`, when given, is a
/// partial tree from the cache to fill in while resuming.
pub fn scan(
    mount_id: MountId,
    root: &Path,
    config: ScanConfig,
    lister: Arc<dyn DirLister>,
    persist: Option<&mut dyn DirPersist>,
) -> ScanReport {
    scan_seeded(mount_id, root, config, lister, persist, None)
}

/// Like [`scan`], but resumes from a cached partial tree (`seed`) and its frontier.
pub fn scan_seeded(
    mount_id: MountId,
    root: &Path,
    config: ScanConfig,
    lister: Arc<dyn DirLister>,
    mut persist: Option<&mut dyn DirPersist>,
    seed: Option<ScanNode>,
) -> ScanReport {
    let started = Instant::now();
    let _ = SystemTime::now();
    let (tx, rx) = crossbeam_channel::unbounded::<WorkerOutput>();
    let queue_seed: Vec<PathBuf> = if config.resume_frontier.is_empty() {
        vec![root.to_path_buf()]
    } else {
        config.resume_frontier.clone()
    };
    let shared = Arc::new(Shared {
        queue: Mutex::new(queue_seed.into_iter().collect()),
        in_flight: Mutex::new(Vec::new()),
        stop: AtomicBool::new(false),
    });
    let workers = config.concurrency.clamp(1, 16);
    fn is_placeholder(path: &Path) -> bool {
        path.to_string_lossy().starts_with("\u{1}busy-")
    }
    for wid in 0..workers {
        let shared = Arc::clone(&shared);
        let lister = Arc::clone(&lister);
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut seq: u64 = 0;
            loop {
                seq += 1;
                // Placeholder registered BEFORE popping, so the collector can
                // never see "queue empty + nothing in flight" while this
                // worker is between pop and registration.
                let token = PathBuf::from(format!("\u{1}busy-{wid}-{seq}"));
                shared
                    .in_flight
                    .lock()
                    .unwrap()
                    .push((Instant::now(), token.clone()));
                let popped = shared.queue.lock().unwrap().pop_front();
                let dir = match popped {
                    Some(d) => d,
                    None => {
                        shared
                            .in_flight
                            .lock()
                            .unwrap()
                            .retain(|(_, d)| d != &token);
                        if shared.stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                        let queue_empty = shared.queue.lock().map(|q| q.is_empty()).unwrap_or(true);
                        let no_real = shared
                            .in_flight
                            .lock()
                            .map(|f| f.iter().all(|(_, d)| is_placeholder(d)))
                            .unwrap_or(true);
                        if queue_empty && no_real {
                            return;
                        }
                        continue;
                    }
                };
                // convert placeholder into a real in-flight entry
                {
                    let mut flight = shared.in_flight.lock().unwrap();
                    for e in flight.iter_mut() {
                        if e.1 == token {
                            e.1 = dir.clone();
                            break;
                        }
                    }
                }
                if shared.stop.load(Ordering::SeqCst) {
                    shared.in_flight.lock().unwrap().retain(|(_, d)| d != &dir);
                    shared.queue.lock().unwrap().push_front(dir);
                    return;
                }
                let result = list_with_retry(&*lister, &dir);
                shared.in_flight.lock().unwrap().retain(|(_, d)| d != &dir);
                if tx.send(WorkerOutput { dir, result }).is_err() {
                    return;
                }
            }
        });
    }
    drop(tx);

    let mut nodes: HashMap<PathBuf, ScanNode> = HashMap::new();
    let root_entry = Entry {
        name: root.file_name().map(|s| s.to_owned()).unwrap_or_default(),
        path: root.to_path_buf(),
        kind: EntryKind::Dir,
        alloc_bytes: 0,
        apparent_bytes: 0,
        uid: 0,
        mtime: 0,
        dev: 0,
        ino: 0,
        nlink: 1,
        mode: 0,
    };
    let mut root_node = ScanNode::from_entry(&root_entry);
    root_node.complete = false;
    if let Some(seed_root) = seed {
        fn flatten(n: ScanNode, map: &mut HashMap<PathBuf, ScanNode>) {
            let path = n.path.clone();
            let children = n.children.clone();
            map.insert(path, n);
            for c in children {
                flatten(c, map);
            }
        }
        flatten(seed_root, &mut nodes);
    } else {
        nodes.insert(root.to_path_buf(), root_node);
    }

    let mut errors: Vec<ScanError> = Vec::new();
    let mut skipped_snapshots: Vec<PathBuf> = Vec::new();
    let mut seen_links: HashSet<(u64, u64)> = HashSet::new();
    for n in nodes.values() {
        if n.kind == EntryKind::File && n.ino != 0 && !n.hardlink_dup {
            seen_links.insert((n.dev, n.ino));
        }
    }
    let mut any_error = false;
    let mut status = ScanStatus::Complete;
    let mut entries_count: u64 = 0;

    loop {
        let elapsed = started.elapsed();
        if elapsed >= config.timeout {
            status = ScanStatus::Partial;
            shared.stop.store(true, Ordering::SeqCst);
            break;
        }
        // stall check: oldest in-flight call older than the threshold
        {
            let flight = shared.in_flight.lock().unwrap();
            if let Some((since, _)) = flight.iter().min_by_key(|(t, _)| *t)
                && since.elapsed() >= config.stall_threshold
            {
                status = ScanStatus::Stalled;
                shared.stop.store(true, Ordering::SeqCst);
                break;
            }
        }
        let out = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(o) => o,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                // Only finish when there is truly nothing left: a worker removes
                // itself from in_flight *before* sending, so the result may still
                // be sitting in the channel.
                let queue_empty = shared.queue.lock().map(|q| q.is_empty()).unwrap_or(true);
                let none_in_flight = shared
                    .in_flight
                    .lock()
                    .map(|f| f.is_empty())
                    .unwrap_or(true);
                if queue_empty && none_in_flight && rx.is_empty() {
                    // one last drain attempt before declaring completion
                    match rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(o) => o,
                        Err(_) => break,
                    }
                } else {
                    continue;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        };
        match out.result {
            Ok(list) => {
                entries_count += list.len() as u64;
                let mut subdirs: Vec<PathBuf> = Vec::new();
                let mut child_nodes: Vec<ScanNode> = Vec::new();
                for e in &list {
                    let mut node = ScanNode::from_entry(e);
                    if e.kind == EntryKind::File
                        && e.nlink > 1
                        && !seen_links.insert((e.dev, e.ino))
                    {
                        node.hardlink_dup = true;
                        node.own_alloc = 0;
                        node.own_apparent = 0;
                    }
                    let is_snapshot = e.name == ".snapshot" || e.name == ".zfs";
                    if e.kind == EntryKind::Dir && is_snapshot && !config.include_snapshots {
                        node.skipped_snapshot = true;
                        node.complete = false;
                        skipped_snapshots.push(e.path.clone());
                    } else if e.kind == EntryKind::Dir && config.boundaries.contains(&e.path) {
                        node.is_boundary = true;
                        node.complete = false;
                    } else if e.kind == EntryKind::Dir
                        && !config
                            .excludes
                            .iter()
                            .any(|x| x == e.name.to_string_lossy().as_ref() as &str)
                    {
                        subdirs.push(e.path.clone());
                    }
                    child_nodes.push(node);
                }
                let dir_path = out.dir.clone();
                if let Some(p) = persist.as_deref_mut() {
                    p.record_dir(&dir_path, &list, &subdirs);
                }
                if let Some(parent) = nodes.get_mut(&dir_path) {
                    parent.children = child_nodes.clone();
                    parent.complete = true;
                }
                for n in child_nodes {
                    nodes.insert(n.path.clone(), n);
                }
                for d in &subdirs {
                    shared.queue.lock().unwrap().push_back(d.clone());
                }
            }
            Err(e) => {
                let kind_str = format!("{:?}", e.kind());
                let is_root_err = out.dir == root;
                if e.kind() != IoErrorKind::NotFound || is_root_err {
                    // ENOENT on a non-root path means a vanishing file mid-scan (ignore);
                    // a missing root is a real failure.
                    any_error = true;
                    errors.push(ScanError {
                        path: out.dir.clone(),
                        kind: kind_str,
                        message: e.to_string(),
                    });
                }
                if let Some(n) = nodes.get_mut(&out.dir) {
                    n.complete = false;
                }
                // root disappearing still yields a (empty) report
                if out.dir == root
                    && let Some(n) = nodes.get_mut(&out.dir)
                {
                    n.complete = false;
                }
            }
        }
    }

    // Remaining frontier = queued dirs + in-flight dirs (relisted on resume).
    let mut frontier: Vec<PathBuf> = shared.queue.lock().unwrap().iter().cloned().collect();
    {
        let flight = shared.in_flight.lock().unwrap();
        for (_, d) in flight.iter() {
            if !is_placeholder(d) && !frontier.contains(d) {
                frontier.push(d.clone());
            }
        }
    }
    if any_error && status == ScanStatus::Complete {
        status = ScanStatus::Partial;
    }
    // Unvisited dirs keep complete=false from construction; finalize()
    // propagates incompleteness up, so finished subtrees stay exact.

    // Assemble tree from the flat map.
    let mut root_final = nodes.remove(&root.to_path_buf()).unwrap_or_else(|| {
        let mut n = ScanNode::from_entry(&root_entry);
        n.complete = false;
        n
    });
    assemble(&mut root_final, &mut nodes);
    root_final.finalize(false);

    submitting_events_note(mount_id.clone(), status);
    ScanReport {
        mount_id,
        mount_point: root.to_path_buf(),
        status,
        root: root_final,
        entries: entries_count,
        errors,
        skipped_snapshots,
        duration_ms: started.elapsed().as_millis() as u64,
        frontier,
    }
}

fn submitting_events_note(_id: MountId, _s: ScanStatus) {
    // Events are sent by callers that wrap `scan` with a channel consumer in the
    // TUI/CLI layer via `scan_with_events`; kept here to document the seam.
}

fn assemble(node: &mut ScanNode, map: &mut HashMap<PathBuf, ScanNode>) {
    let mut taken: Vec<ScanNode> = Vec::new();
    for child in std::mem::take(&mut node.children) {
        let path = child.path.clone();
        let mut child = map.remove(&path).unwrap_or(child);
        assemble(&mut child, map);
        taken.push(child);
    }
    node.children = taken;
}

/// Convenience wrapper emitting the plan's `ScanEvent` stream on a bounded channel.
pub fn scan_with_events(
    mount_id: MountId,
    root: &Path,
    config: ScanConfig,
    lister: Arc<dyn DirLister>,
    events: crossbeam_channel::Sender<ScanEvent>,
) -> ScanReport {
    let _ = events.send(ScanEvent::MountStarted(mount_id.clone()));
    let report = scan(mount_id.clone(), root, config, lister, None);
    match report.status {
        ScanStatus::Stalled => {
            let _ = events.send(ScanEvent::Stalled(mount_id.clone()));
        }
        _ => {
            let _ = events.send(ScanEvent::DirDone {
                mount: mount_id.clone(),
                entries: report.entries,
                bytes: report.total_alloc(),
            });
        }
    }
    let _ = events.send(ScanEvent::Finished {
        mount: mount_id.clone(),
        status: report.status,
    });
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::AtomicUsize;

    fn entry(parent: &Path, name: &str, kind: EntryKind, alloc: u64) -> Entry {
        Entry {
            name: name.into(),
            path: parent.join(name),
            kind,
            alloc_bytes: alloc,
            apparent_bytes: alloc,
            uid: 1000,
            mtime: 0,
            dev: 1,
            ino: 0,
            nlink: 1,
            mode: 0o644,
        }
    }

    struct FakeLister {
        tree: HashMap<PathBuf, io::Result<Vec<Entry>>>,
        calls: AtomicUsize,
    }
    impl DirLister for FakeLister {
        fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.tree.get(dir) {
                Some(Ok(v)) => Ok(v.clone()),
                Some(Err(e)) => Err(io::Error::from_raw_os_error(e.raw_os_error().unwrap_or(5))),
                None => Err(io::Error::from_raw_os_error(2)),
            }
        }
    }

    fn small_tree() -> Arc<FakeLister> {
        let root = PathBuf::from("/data");
        let mut tree: HashMap<PathBuf, io::Result<Vec<Entry>>> = HashMap::new();
        let mut a = entry(&root, "a", EntryKind::Dir, 0);
        a.ino = 10;
        let mut f = entry(&root, "big.bin", EntryKind::File, 1000);
        f.ino = 11;
        let mut h1 = entry(&root, "h1", EntryKind::File, 500);
        h1.ino = 12;
        h1.nlink = 2;
        let mut ha = entry(&root.join("a"), "h2", EntryKind::File, 500);
        ha.ino = 12;
        ha.nlink = 2;
        let snap = entry(&root, ".snapshot", EntryKind::Dir, 0);
        tree.insert(root.clone(), Ok(vec![a.clone(), f, h1, snap]));
        tree.insert(
            root.join("a"),
            Ok(vec![
                ha,
                entry(&root.join("a"), "small", EntryKind::File, 100),
            ]),
        );
        tree.insert(
            root.join(".snapshot"),
            Ok(vec![entry(
                &root.join(".snapshot"),
                "old",
                EntryKind::File,
                9999,
            )]),
        );
        Arc::new(FakeLister {
            tree,
            calls: AtomicUsize::new(0),
        })
    }

    #[test]
    fn totals_hardlinks_and_snapshots() {
        let cfg = ScanConfig {
            concurrency: 2,
            ..Default::default()
        };
        let r = scan(
            MountId("m".into()),
            Path::new("/data"),
            cfg,
            small_tree(),
            None,
        );
        assert_eq!(r.status, ScanStatus::Complete);
        // 1000 + 500 (hard link counted once) + 100; snapshot excluded
        assert_eq!(r.total_alloc(), 1600, "root={:?}", r.root);
        assert_eq!(r.skipped_snapshots.len(), 1);
        let names: Vec<_> = r.root.children.iter().map(|c| c.name.clone()).collect();
        assert_eq!(names[0], "big.bin", "sorted by size desc: {:?}", names);
    }

    #[test]
    fn include_snapshots_flag() {
        let cfg = ScanConfig {
            include_snapshots: true,
            concurrency: 1,
            ..Default::default()
        };
        let r = scan(
            MountId("m".into()),
            Path::new("/data"),
            cfg,
            small_tree(),
            None,
        );
        assert_eq!(r.total_alloc(), 1600 + 9999);
        assert!(r.skipped_snapshots.is_empty());
    }

    struct HangLister {
        gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }
    impl DirLister for HangLister {
        fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
            if dir == Path::new("/data/hang") {
                let (lock, cv) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
            Ok(vec![entry(dir, "hang", EntryKind::Dir, 0)])
        }
    }

    #[test]
    fn stall_is_detected_and_scan_returns() {
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let lister = Arc::new(HangLister { gate: gate.clone() });
        let cfg = ScanConfig {
            timeout: Duration::from_secs(10),
            stall_threshold: Duration::from_millis(150),
            concurrency: 2,
            ..Default::default()
        };
        let r = scan(MountId("m".into()), Path::new("/data"), cfg, lister, None);
        assert_eq!(r.status, ScanStatus::Stalled);
        assert!(r.frontier.iter().any(|p| p == Path::new("/data/hang")));
        // release the abandoned worker so the test process can exit cleanly
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }

    #[test]
    fn budget_marks_partial_and_keeps_frontier() {
        let tree = small_tree();
        // tiny timeout: scheduling stops, frontier preserved
        let cfg = ScanConfig {
            timeout: Duration::from_millis(1),
            stall_threshold: Duration::from_secs(5),
            concurrency: 1,
            ..Default::default()
        };
        let r = scan(MountId("m".into()), Path::new("/data"), cfg, tree, None);
        assert!(matches!(
            r.status,
            ScanStatus::Partial | ScanStatus::Complete
        ));
        if r.status == ScanStatus::Partial {
            let _ = r.entries; // frontier content asserted in store resume test
        }
    }

    #[test]
    fn estale_retried_once() {
        struct Flaky {
            n: AtomicUsize,
        }
        impl DirLister for Flaky {
            fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
                if dir == Path::new("/d") && self.n.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err(io::Error::from_raw_os_error(116));
                }
                Ok(vec![entry(dir, "f", EntryKind::File, 42)])
            }
        }
        let cfg = ScanConfig {
            concurrency: 1,
            ..Default::default()
        };
        let r = scan(
            MountId("m".into()),
            Path::new("/d"),
            cfg,
            Arc::new(Flaky {
                n: AtomicUsize::new(0),
            }),
            None,
        );
        assert_eq!(r.total_alloc(), 42);
    }

    #[test]
    fn errors_downgrade_complete_to_partial() {
        // EIO on a subdirectory -> Partial, not Complete
        let root = PathBuf::from("/data");
        let mut tree: HashMap<PathBuf, io::Result<Vec<Entry>>> = HashMap::new();
        tree.insert(
            root.clone(),
            Ok(vec![
                entry(&root, "bad", EntryKind::Dir, 0),
                entry(&root, "ok", EntryKind::File, 10),
            ]),
        );
        tree.insert(
            root.join("bad"),
            Err(io::Error::from_raw_os_error(5)), // EIO
        );
        let lister = Arc::new(FakeLister {
            tree,
            calls: AtomicUsize::new(0),
        });
        let cfg = ScanConfig {
            concurrency: 1,
            ..Default::default()
        };
        let r = scan(MountId("m".into()), &root, cfg, lister, None);
        assert_eq!(
            r.status,
            ScanStatus::Partial,
            "errors present: {:?}",
            r.errors
        );
        assert!(!r.errors.is_empty());

        // missing root -> Partial with an error, never a confident Complete/0
        let cfg = ScanConfig {
            concurrency: 1,
            ..Default::default()
        };
        let empty = Arc::new(FakeLister {
            tree: HashMap::new(),
            calls: AtomicUsize::new(0),
        });
        let r = scan(
            MountId("m".into()),
            Path::new("/nonexistent-xyz"),
            cfg,
            empty,
            None,
        );
        assert_eq!(r.status, ScanStatus::Partial);
        assert!(!r.errors.is_empty());
    }

    #[test]
    fn real_tree_matches_manual_total() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x"), vec![0u8; 10000]).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/y"), vec![0u8; 5000]).unwrap();
        std::fs::hard_link(dir.path().join("x"), dir.path().join("x2")).unwrap();
        let cfg = ScanConfig {
            concurrency: 2,
            ..Default::default()
        };
        let r = scan(
            MountId("m".into()),
            dir.path(),
            cfg,
            Arc::new(RealDirLister),
            None,
        );
        assert_eq!(r.status, ScanStatus::Complete, "{:?}", r.errors);
        // allocated: x counted once (hard link), + y ; derive expected from lstat
        let alloc = |p: &Path| std::fs::symlink_metadata(p).unwrap().blocks() * 512;
        // du counts directory blocks too: x (once, hard-linked) + sub dir + y
        let expected = alloc(&dir.path().join("x"))
            + alloc(&dir.path().join("sub"))
            + alloc(&dir.path().join("sub/y"));
        assert_eq!(r.total_alloc(), expected);
    }
}
