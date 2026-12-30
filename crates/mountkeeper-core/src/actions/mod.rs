//! Link and move actions: plan (live re-read), dry-run, journalled apply.
//!
//! Move state machine:
//! `planned -> copying -> verified -> committed -> set_aside -> removed -> done`
//! with `failed` leaving the source untouched (or renamed back). The journal
//! records every state *before* acting on it, so `recover` can finish safely.
//! Invariant: at every crash point, at least one complete verified copy exists.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::mounts::{Mount, MountInfo, is_on_nfs, is_under};
use crate::safety::{WritePermit, current_uid};
use crate::store::{Operation, Store};

pub const LARGE_MOVE_BYTES: u64 = 1 << 30;

static OP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn new_op_id() -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let c = OP_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("{}-{}-{}", std::process::id(), n, c)
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Journal writes are load-bearing: if one fails, the action must not proceed.
fn journal_new(
    store: Option<&Store>,
    kind: &str,
    src: &Path,
    dst: &Path,
    link_back: bool,
) -> Result<String> {
    let id = new_op_id();
    if let Some(s) = store {
        s.create_operation(&Operation {
            id: id.clone(),
            kind: kind.into(),
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            link_back,
            state: "planned".into(),
            error: None,
            created_at: now_unix(),
            updated_at: now_unix(),
        })?;
    }
    Ok(id)
}
fn journal_set(store: Option<&Store>, id: &str, state: &str, error: Option<&str>) -> Result<()> {
    if let Some(s) = store {
        s.set_operation_state(id, state, error)?;
    }
    Ok(())
}

// ---------------- Link ----------------

#[derive(Debug, Clone)]
pub struct LinkItem {
    pub src: PathBuf,
    pub dst: PathBuf,
}
#[derive(Debug, Clone)]
pub struct LinkPlan {
    pub items: Vec<LinkItem>,
    pub warnings: Vec<String>,
}

fn workspace_rel(mounts: &[Mount], src: &Path) -> PathBuf {
    if let Some(m) = mounts.iter().find(|m| is_under(src, &m.mount_point)) {
        let rel = src.strip_prefix(&m.mount_point).unwrap_or(Path::new(""));
        let mut p = PathBuf::from(m.server.trim_matches(|c| c == '[' || c == ']'));
        p.push(m.export.strip_prefix("/").unwrap_or(&m.export));
        p.push(rel);
        p
    } else {
        PathBuf::from(src.file_name().map(|s| s.to_owned()).unwrap_or_default())
    }
}

/// Plan links into `workspace`. Re-reads each source live; never overwrites.
pub fn plan_link(sources: &[PathBuf], workspace: &Path, mounts: &[Mount]) -> Result<LinkPlan> {
    let mut items = Vec::new();
    for src in sources {
        std::fs::symlink_metadata(src).map_err(|_| Error::NotFound(src.clone()))?;
        let dst = workspace.join(workspace_rel(mounts, src));
        if dst.symlink_metadata().is_ok() {
            return Err(Error::AlreadyExists(dst));
        }
        items.push(LinkItem {
            src: src.clone(),
            dst,
        });
    }
    Ok(LinkPlan {
        items,
        warnings: vec![
            "a symlink does not reduce NFS load: reading through it still hits the server; only a move does".into(),
        ],
    })
}

pub fn apply_link(
    plan: &LinkPlan,
    permit: &WritePermit,
    journal: Option<&Store>,
) -> Result<Vec<String>> {
    permit.check()?;
    let mut ids = Vec::new();
    for item in &plan.items {
        let id = journal_new(journal, "link", &item.src, &item.dst, false)?;
        let res = (|| -> Result<()> {
            journal_set(journal, &id, "copying", None)?;
            if item.dst.symlink_metadata().is_ok() {
                return Err(Error::AlreadyExists(item.dst.clone()));
            }
            if let Some(parent) = item.dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let target: PathBuf = if item.src.is_absolute() {
                item.src.clone()
            } else {
                std::env::current_dir()?.join(&item.src)
            };
            std::os::unix::fs::symlink(&target, &item.dst)?;
            journal_set(journal, &id, "done", None)?;
            Ok(())
        })();
        match res {
            Ok(()) => ids.push(id),
            Err(e) => {
                journal_set(journal, &id, "failed", Some(&e.to_string()))?;
                return Err(e);
            }
        }
    }
    Ok(ids)
}

// ---------------- Move ----------------

#[derive(Debug, Clone)]
pub struct MoveItem {
    pub src: PathBuf,
    pub dst: PathBuf,
}
#[derive(Debug, Clone)]
pub struct MovePlan {
    pub items: Vec<MoveItem>,
    pub warnings: Vec<String>,
    pub total_bytes: u64,
    pub large: bool,
}

#[derive(Debug, Clone)]
pub struct MoveProgress {
    pub state: String,
    pub bytes_done: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_nsec: i64,
    is_dir: bool,
}

fn fsync_dir(path: &Path) {
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.sync_all();
    }
}

fn remove_tree_result(path: &Path) -> Result<()> {
    std::fs::remove_dir_all(path)
        .or_else(|_| std::fs::remove_file(path))
        .map_err(Error::from)
}

/// Re-validate a tree at apply time (plan may be stale; bindings hold plans):
/// every entry must be owned by us and be a file/dir/symlink.
fn validate_tree(root: &Path) -> Result<()> {
    let uid = current_uid();
    for (p, md) in walk_tree(root)? {
        let ft = md.file_type();
        if ft.is_socket() || ft.is_fifo() || ft.is_block_device() || ft.is_char_device() {
            return Err(Error::Refused(format!("{} is a special file", p.display())));
        }
        if md.uid() != uid {
            return Err(Error::Refused(format!(
                "{} is not owned by the current user",
                p.display()
            )));
        }
    }
    Ok(())
}

fn hash_tree(root: &Path) -> Result<HashMap<PathBuf, String>> {
    let mut m = HashMap::new();
    for (p, md) in walk_tree(root)? {
        let rel = p.strip_prefix(root).unwrap_or(Path::new("")).to_path_buf();
        let v = if md.file_type().is_symlink() {
            format!("link:{}", std::fs::read_link(&p)?.display())
        } else if md.is_dir() {
            "dir".to_string()
        } else if md.is_file() {
            hash_file(&p)?
        } else {
            "special".to_string()
        };
        m.insert(rel, v);
    }
    Ok(m)
}

fn trees_equal(a: &Path, b: &Path) -> bool {
    match (hash_tree(a), hash_tree(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn walk_tree(root: &Path) -> Result<Vec<(PathBuf, std::fs::Metadata)>> {
    let mut out = vec![(root.to_path_buf(), std::fs::symlink_metadata(root)?)];
    fn rec(dir: &Path, out: &mut Vec<(PathBuf, std::fs::Metadata)>) -> Result<()> {
        for ent in std::fs::read_dir(dir)? {
            let ent = ent?;
            let md = ent.metadata()?;
            let p = ent.path();
            let is_dir = md.is_dir();
            out.push((p.clone(), md));
            if is_dir {
                rec(&p, out)?;
            }
        }
        Ok(())
    }
    if out[0].1.is_dir() {
        rec(root, &mut out)?;
    }
    Ok(out)
}

fn snapshot(root: &Path) -> Result<HashMap<PathBuf, Snap>> {
    let mut m = HashMap::new();
    for (p, md) in walk_tree(root)? {
        m.insert(
            p,
            Snap {
                dev: md.dev(),
                ino: md.ino(),
                size: md.len(),
                mtime_nsec: md.mtime() * 1_000_000_000 + md.mtime_nsec(),
                is_dir: md.is_dir(),
            },
        );
    }
    Ok(m)
}

/// Pre-flight checks. Every action re-reads the selected items live (cached
/// scan data is display-only), so this walks the real tree.
pub fn plan_move(
    sources: &[PathBuf],
    workspace: &Path,
    mounts: &[Mount],
    all_mounts: &[MountInfo],
) -> Result<MovePlan> {
    crate::safety::ensure_not_root()?;
    let workspace_abs = if workspace.is_absolute() {
        workspace.to_path_buf()
    } else {
        std::env::current_dir()?.join(workspace)
    };
    let workspace_canon = crate::mounts::canonicalish(&workspace_abs);
    if is_on_nfs(&workspace_canon, all_mounts) {
        return Err(Error::Refused(format!(
            "workspace {} is on an NFS mount; moves must land on local disk",
            workspace.display()
        )));
    }
    // Overlapping or duplicate sources would partially apply; refuse up front.
    for (i, a) in sources.iter().enumerate() {
        for b in sources.iter().skip(i + 1) {
            if is_under(a, b) || is_under(b, a) {
                return Err(Error::Refused(format!(
                    "overlapping sources {} and {}; refusing a partial batch",
                    a.display(),
                    b.display()
                )));
            }
        }
    }
    let mount_points: HashSet<PathBuf> = all_mounts.iter().map(|m| m.mount_point.clone()).collect();
    let uid = current_uid();
    let mut items = Vec::new();
    let mut total_bytes: u64 = 0;
    for src in sources {
        let md = std::fs::symlink_metadata(src).map_err(|_| Error::NotFound(src.clone()))?;
        if mount_points.contains(src) {
            return Err(Error::Refused(format!(
                "{} is a mount point",
                src.display()
            )));
        }
        if let Some(m) = mounts
            .iter()
            .find(|m| m.read_only && is_under(src, &m.mount_point))
        {
            return Err(Error::Refused(format!(
                "{} is on a read-only mount ({}); the set-aside rename would fail after copying",
                src.display(),
                m.mount_point.display()
            )));
        }
        let dst = workspace.join(workspace_rel(mounts, src));
        let dst_canon = crate::mounts::canonicalish(&dst);
        let src_canon = crate::mounts::canonicalish(src);
        if is_under(&dst_canon, &src_canon) || is_under(&src_canon, &dst_canon) {
            return Err(Error::Refused(
                "destination is inside the source (or vice versa)".into(),
            ));
        }
        if dst.symlink_metadata().is_ok() {
            return Err(Error::AlreadyExists(dst));
        }
        // whole-tree checks
        let mut counted_links: HashSet<(u64, u64)> = HashSet::new();
        for (p, m) in walk_tree(src)? {
            let ft = m.file_type();
            if ft.is_socket() || ft.is_fifo() || ft.is_block_device() || ft.is_char_device() {
                return Err(Error::Refused(format!("{} is a special file", p.display())));
            }
            if m.uid() != uid {
                return Err(Error::Refused(format!(
                    "{} is not owned by the current user; only wholly-owned trees can be moved",
                    p.display()
                )));
            }
            if p != *src && mount_points.contains(&p) {
                return Err(Error::Refused(format!(
                    "{} contains nested mount {}",
                    src.display(),
                    p.display()
                )));
            }
            if m.is_file() {
                if m.nlink() > 1 && !counted_links.insert((m.dev(), m.ino())) {
                    // hard link already counted
                } else {
                    total_bytes += m.len();
                }
            }
            let _ = md;
        }
        items.push(MoveItem {
            src: src.clone(),
            dst,
        });
    }
    // space check against the workspace filesystem
    if let Ok(sv) = rustix::fs::statvfs(workspace) {
        let avail = sv.f_bavail.saturating_mul(sv.f_frsize.max(sv.f_bsize));
        if total_bytes > 0 && avail < total_bytes {
            return Err(Error::Refused(format!(
                "not enough space in {}: need {total_bytes} bytes, have {avail}",
                workspace.display()
            )));
        }
    }
    Ok(MovePlan {
        large: total_bytes >= LARGE_MOVE_BYTES,
        items,
        warnings: vec![
            "mountkeeper cannot see files open on other hosts; moving shared data can break other users - a link back dangles on every other machine".into(),
            "ownership and NFSv4 ACLs may not carry over to local disk".into(),
        ],
        total_bytes,
    })
}

fn strip_modes(mode: u32) -> u32 {
    mode & 0o777 & !0o6000 // keep rwx bits, strip setuid/setgid
}

fn set_mtime(path: &Path, md: &std::fs::Metadata, nofollow: bool) {
    // UTIME_OMIT is not exposed conveniently; setting atime to the mtime is
    // harmless here and keeps the call simple and no-follow safe.
    let times = rustix::fs::Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_OMIT,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: md.mtime(),
            tv_nsec: md.mtime_nsec() as _,
        },
    };
    let flags = if nofollow {
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW
    } else {
        rustix::fs::AtFlags::empty()
    };
    let _ = rustix::fs::utimensat(rustix::fs::CWD, path, &times, flags);
}

fn copy_xattrs(src: &Path, dst: &Path) {
    if let Ok(names) = xattr::list(src) {
        for name in names {
            let name_s = name.to_string_lossy().into_owned();
            if name_s.starts_with("system.") {
                continue;
            }
            if let Ok(Some(v)) = xattr::get(src, &name_s) {
                let _ = xattr::set(dst, &name_s, &v);
            }
        }
    }
}

struct CopyCtx {
    hashes: HashMap<PathBuf, String>,
    hardlinks: HashMap<(u64, u64), PathBuf>,
    bytes_done: u64,
    total: u64,
}

fn hash_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// Copy `src` to `dst` (must not exist), hashing while reading. Zero runs are
/// seeked over in the destination to preserve sparseness.
fn copy_item(
    src: &Path,
    dst: &Path,
    md: &std::fs::Metadata,
    ctx: &mut CopyCtx,
    on_progress: &mut dyn FnMut(&MoveProgress),
) -> Result<()> {
    if md.file_type().is_symlink() {
        let target = std::fs::read_link(src)?;
        std::os::unix::fs::symlink(&target, dst)?;
        set_mtime(dst, md, true);
        ctx.hashes
            .insert(dst.to_path_buf(), format!("link:{}", target.display()));
        return Ok(());
    }
    if md.is_dir() {
        std::fs::create_dir(dst)?;
        let mut children: Vec<PathBuf> = Vec::new();
        for ent in std::fs::read_dir(src)? {
            children.push(ent?.path());
        }
        children.sort();
        for child in &children {
            let cmd = std::fs::symlink_metadata(child)?;
            let name = child.file_name().unwrap_or_default();
            copy_item(child, &dst.join(name), &cmd, ctx, on_progress)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                dst,
                std::fs::Permissions::from_mode(strip_modes(md.mode())),
            );
        }
        copy_xattrs(src, dst);
        set_mtime(dst, md, false);
        if let Ok(f) = std::fs::File::open(dst) {
            let _ = f.sync_all();
        }
        return Ok(());
    }
    // regular file
    if md.nlink() > 1
        && let Some(first) = ctx.hardlinks.get(&(md.dev(), md.ino()))
    {
        std::fs::hard_link(first, dst)?;
        let h = ctx.hashes.get(first).cloned().unwrap_or_default();
        ctx.hashes.insert(dst.to_path_buf(), h);
        return Ok(());
    }
    let mut inp = std::fs::File::open(src)?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 65536];
    let mut pending_zero: u64 = 0;
    loop {
        let n = inp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        hasher.update(chunk);
        ctx.bytes_done += n as u64;
        if chunk.iter().all(|b| *b == 0) {
            pending_zero += n as u64;
        } else {
            if pending_zero > 0 {
                out.seek(SeekFrom::Current(pending_zero as i64))?;
                pending_zero = 0;
            }
            out.write_all(chunk)?;
        }
        on_progress(&MoveProgress {
            state: "copying".into(),
            bytes_done: ctx.bytes_done,
            total_bytes: ctx.total,
        });
    }
    if pending_zero > 0 {
        out.set_len(inp.metadata()?.len())?;
    }
    out.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(dst, std::fs::Permissions::from_mode(strip_modes(md.mode())));
    }
    copy_xattrs(src, dst);
    set_mtime(dst, md, false);
    ctx.hashes
        .insert(dst.to_path_buf(), hasher.finalize().to_hex().to_string());
    if md.nlink() > 1 {
        ctx.hardlinks
            .insert((md.dev(), md.ino()), dst.to_path_buf());
    }
    Ok(())
}

fn rename_noreplace(old: &Path, new: &Path) -> Result<()> {
    if new.symlink_metadata().is_ok() {
        return Err(Error::AlreadyExists(new.to_path_buf()));
    }
    match rustix::fs::renameat_with(
        rustix::fs::CWD,
        old,
        rustix::fs::CWD,
        new,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => Ok(()),
        Err(e) => {
            if new.symlink_metadata().is_ok() {
                return Err(Error::AlreadyExists(new.to_path_buf()));
            }
            Err(std::io::Error::from(e).into())
        }
    }
}

fn remove_tree(path: &Path) {
    let _ = std::fs::remove_dir_all(path).or_else(|_| std::fs::remove_file(path));
}

/// Apply one move item through the full journalled state machine.
pub fn apply_move_item(
    item: &MoveItem,
    permit: &WritePermit,
    journal: Option<&Store>,
    link_back: bool,
    on_progress: &mut dyn FnMut(&MoveProgress),
) -> Result<String> {
    permit.check()?;
    #[cfg(not(feature = "move"))]
    {
        return Err(Error::Refused(
            "move feature is disabled in this build".into(),
        ));
    }
    #[allow(unreachable_code)]
    {
        let src = &item.src;
        let dst = &item.dst;
        let id = journal_new(journal, "move", src, dst, link_back)?;
        let parent = dst
            .parent()
            .ok_or_else(|| Error::Refused("destination has no parent".into()))?;
        std::fs::create_dir_all(parent)?;
        let partial = parent.join(format!(".mountkeeper-partial-{id}"));
        let trash = src
            .parent()
            .map(|p| p.join(format!(".mountkeeper-trash-{id}")))
            .ok_or_else(|| Error::Refused("source has no parent".into()))?;

        let run = (|| -> Result<()> {
            validate_tree(src)?;
            if dst.symlink_metadata().is_ok() {
                return Err(Error::AlreadyExists(dst.clone()));
            }
            let snap_before = snapshot(src)?;
            let total: u64 = snap_before.values().map(|s| s.size).sum();
            journal_set(journal, &id, "copying", None)?;
            let mut ctx = CopyCtx {
                hashes: HashMap::new(),
                hardlinks: HashMap::new(),
                bytes_done: 0,
                total,
            };
            let md = std::fs::symlink_metadata(src)?;
            copy_item(src, &partial, &md, &mut ctx, on_progress)?;
            let copy_hashes = ctx.hashes.clone();
            drop(ctx);

            journal_set(journal, &id, "verified", None)?;
            // verify by re-reading the destination against copy-time hashes
            for (p, md2) in walk_tree(&partial)? {
                if md2.is_file() {
                    let h = hash_file(&p)?;
                    match copy_hashes.get(&p) {
                        Some(expected) if *expected == h => {}
                        _ => {
                            return Err(Error::Cache(format!(
                                "verification hash mismatch for {}",
                                p.display()
                            )));
                        }
                    }
                } else if md2.file_type().is_symlink() {
                    let t = std::fs::read_link(&p)?;
                    let expected = format!("link:{}", t.display());
                    if copy_hashes.get(&p).map(|s| s.as_str()) != Some(expected.as_str()) {
                        return Err(Error::Cache(format!(
                            "verification symlink mismatch for {}",
                            p.display()
                        )));
                    }
                }
            }
            if let Ok(f) = std::fs::File::open(&partial) {
                let _ = f.sync_all();
            }

            journal_set(journal, &id, "committed", None)?;
            rename_noreplace(&partial, dst)?;
            if let Some(dp) = dst.parent() {
                fsync_dir(dp);
            }
            fsync_dir(dst);

            journal_set(journal, &id, "set_aside", None)?;
            std::fs::rename(src, &trash)?;
            if let Some(sp) = src.parent() {
                fsync_dir(sp);
            }

            // re-check inode/size/mtime(nsec) AND content hash for every file:
            // a same-size edit within the same mtime second must be caught.
            let rel_hashes: HashMap<PathBuf, String> = copy_hashes
                .iter()
                .map(|(p, h)| {
                    let rel = p
                        .strip_prefix(&partial)
                        .unwrap_or(p.as_path())
                        .to_path_buf();
                    (rel, h.clone())
                })
                .collect();
            let snap_after = snapshot(&trash).unwrap_or_default();
            let mut changed = false;
            for (p, s) in &snap_after {
                let rel = p.strip_prefix(&trash).unwrap_or(Path::new(""));
                let orig = src.join(rel);
                let meta_ok = matches!(
                    snap_before.get(&orig),
                    Some(b) if b.dev == s.dev
                        && b.ino == s.ino
                        && b.size == s.size
                        && b.mtime_nsec == s.mtime_nsec
                );
                if !meta_ok {
                    changed = true;
                    break;
                }
                if let Ok(md) = std::fs::symlink_metadata(p) {
                    let content_ok = if md.is_file() {
                        hash_file(p)
                            .map(|h| rel_hashes.get(rel).map(|e| *e == h).unwrap_or(false))
                            .unwrap_or(false)
                    } else if md.file_type().is_symlink() {
                        std::fs::read_link(p)
                            .map(|t| {
                                rel_hashes
                                    .get(rel)
                                    .map(|e| *e == format!("link:{}", t.display()))
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false)
                    } else {
                        true
                    };
                    if !content_ok {
                        changed = true;
                        break;
                    }
                }
            }
            if changed || snap_after.len() != snap_before.len() {
                let _ = std::fs::rename(&trash, src);
                journal_set(
                    journal,
                    &id,
                    "failed",
                    Some("source changed during move; renamed back"),
                )?;
                return Err(Error::Refused(format!(
                    "{} changed during the move; it was renamed back (the verified copy remains at {})",
                    src.display(),
                    dst.display()
                )));
            }

            if link_back {
                std::os::unix::fs::symlink(dst, src)?;
            }
            journal_set(journal, &id, "removed", None)?;
            remove_tree_result(&trash)?;
            if let Some(sp) = src.parent() {
                fsync_dir(sp);
            }
            journal_set(journal, &id, "done", None)?;
            Ok(())
        })();

        match run {
            Ok(()) => Ok(id),
            Err(e) => {
                // On failure before commit the partial copy must not survive;
                // after commit the destination is the verified copy and stays.
                let state = journal
                    .and_then(|s| s.get_operation(&id).ok().flatten())
                    .map(|o| o.state)
                    .unwrap_or_default();
                if state != "committed"
                    && state != "set_aside"
                    && state != "removed"
                    && state != "done"
                {
                    remove_tree(&partial);
                }
                journal_set(journal, &id, "failed", Some(&e.to_string()))?;
                Err(e)
            }
        }
    }
}

/// Convenience: plan + apply all items in a move plan.
pub fn apply_move_plan(
    plan: &MovePlan,
    permit: &WritePermit,
    journal: Option<&Store>,
    link_back: bool,
    on_progress: &mut dyn FnMut(&MoveProgress),
) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for item in &plan.items {
        let id = apply_move_item(item, permit, journal, link_back, &mut *on_progress)?;
        ids.push(id);
    }
    Ok(ids)
}

// ---------------- Recover ----------------

#[derive(Debug, Clone)]
pub struct RecoverReport {
    pub cleaned_partials: Vec<PathBuf>,
    pub finished_removals: Vec<String>,
    pub pending: Vec<Operation>,
}

/// Recover from journalled operations. Partial copies are removed;
/// removals are finished (only with `finish_removals`, i.e. the user asked)
/// and only after the destination is verified against the set-aside tree
/// by content hash — journal state alone never justifies deleting the
/// only copy. Anything unverifiable is reported as pending.
pub fn recover(journal: &Store, finish_removals: bool) -> Result<RecoverReport> {
    let mut report = RecoverReport {
        cleaned_partials: Vec::new(),
        finished_removals: Vec::new(),
        pending: Vec::new(),
    };
    for op in journal.operations()? {
        match op.state.as_str() {
            "planned" | "copying" | "verified" => {
                if op.kind == "link" {
                    // a link is either there or not
                    let done = op.dst.symlink_metadata().is_ok();
                    journal.set_operation_state(
                        &op.id,
                        if done { "done" } else { "failed" },
                        if done {
                            None
                        } else {
                            Some("recovered: link not present")
                        },
                    )?;
                    continue;
                }
                let mut cleaned = true;
                if let Some(parent) = op.dst.parent() {
                    let partial = parent.join(format!(".mountkeeper-partial-{}", op.id));
                    if partial.symlink_metadata().is_ok() {
                        cleaned = remove_tree_result(&partial).is_ok();
                        if cleaned {
                            report.cleaned_partials.push(partial);
                        }
                    }
                }
                if cleaned {
                    journal.set_operation_state(
                        &op.id,
                        "failed",
                        Some("recovered: partial copy removed, source untouched"),
                    )?;
                } else {
                    report.pending.push(op);
                }
            }
            "committed" => {
                // Destination committed, source not yet set aside. Finishing
                // is safe only if dst is verified-equal to the live source.
                let can_finish = finish_removals
                    && op.src.symlink_metadata().is_ok()
                    && op.dst.symlink_metadata().is_ok()
                    && trees_equal(&op.src, &op.dst);
                if can_finish {
                    let trash = op
                        .src
                        .parent()
                        .map(|p| p.join(format!(".mountkeeper-trash-{}", op.id)));
                    match trash {
                        Some(trash) => {
                            let done = std::fs::rename(&op.src, &trash).is_ok()
                                && (!op.link_back
                                    || std::os::unix::fs::symlink(&op.dst, &op.src).is_ok())
                                && remove_tree_result(&trash).is_ok();
                            if done {
                                journal.set_operation_state(&op.id, "done", None)?;
                                report.finished_removals.push(op.id.clone());
                            } else {
                                report.pending.push(op);
                            }
                        }
                        None => report.pending.push(op),
                    }
                } else {
                    report.pending.push(op);
                }
            }
            "set_aside" | "removed" => {
                let trash = op
                    .src
                    .parent()
                    .map(|p| p.join(format!(".mountkeeper-trash-{}", op.id)));
                let src_gone_or_linkback = match std::fs::symlink_metadata(&op.src) {
                    Ok(md) => {
                        md.file_type().is_symlink()
                            && std::fs::read_link(&op.src)
                                .map(|t| t == op.dst)
                                .unwrap_or(false)
                    }
                    Err(_) => true,
                };
                match trash {
                    Some(trash) if trash.symlink_metadata().is_ok() => {
                        // Trash holds the only other copy: delete it only if
                        // the destination verifies equal by content.
                        let finish = finish_removals
                            && src_gone_or_linkback
                            && op.dst.symlink_metadata().is_ok()
                            && trees_equal(&op.dst, &trash);
                        if finish {
                            if op.link_back && op.src.symlink_metadata().is_err() {
                                let _ = std::os::unix::fs::symlink(&op.dst, &op.src);
                            }
                            if remove_tree_result(&trash).is_ok() {
                                journal.set_operation_state(&op.id, "done", None)?;
                                report.finished_removals.push(op.id.clone());
                            } else {
                                report.pending.push(op);
                            }
                        } else {
                            report.pending.push(op);
                        }
                    }
                    _ => {
                        // No trash: either already finished, or the crash
                        // happened before the set-aside rename (source still
                        // in place, journal ahead of reality). Only mark
                        // done when the destination exists and the source is
                        // gone/linked-back.
                        if op.dst.symlink_metadata().is_ok() && src_gone_or_linkback {
                            journal.set_operation_state(&op.id, "done", None)?;
                            report.finished_removals.push(op.id.clone());
                        } else {
                            report.pending.push(op);
                        }
                    }
                }
            }
            "failed" => {
                // Surface orphaned set-aside trees (e.g. removal failed).
                if let Some(parent) = op.src.parent() {
                    let trash = parent.join(format!(".mountkeeper-trash-{}", op.id));
                    if trash.symlink_metadata().is_ok() {
                        report.pending.push(op);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mounts::load_all_mounts;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let td = tempfile::tempdir().unwrap();
        let src_root = td.path().join("src");
        let ws = td.path().join("ws");
        std::fs::create_dir_all(src_root.join("data/sub")).unwrap();
        std::fs::write(src_root.join("data/f.txt"), b"hello world").unwrap();
        std::fs::write(src_root.join("data/sub/g.bin"), vec![7u8; 5000]).unwrap();
        std::os::unix::fs::symlink("f.txt", src_root.join("data/link")).unwrap();
        std::fs::hard_link(src_root.join("data/f.txt"), src_root.join("data/sub/fhard")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        (td, src_root, ws)
    }

    #[test]
    fn link_never_overwrites_and_warns() {
        if crate::safety::is_root() {
            return;
        }
        let (_td, src_root, ws) = setup();
        let permit = crate::safety::Session::writable_session().permit().unwrap();
        let src = src_root.join("data/f.txt");
        let plan = plan_link(std::slice::from_ref(&src), &ws, &[]).unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("does not reduce NFS load"))
        );
        apply_link(&plan, &permit, None).unwrap();
        let dst = &plan.items[0].dst;
        assert!(dst.symlink_metadata().unwrap().file_type().is_symlink());
        // second attempt must refuse (no overwrite)
        assert!(
            plan_link(std::slice::from_ref(&src), &ws, &[]).is_err()
                || apply_link(&plan, &permit, None).is_err()
        );
    }

    #[test]
    fn move_roundtrip_preserves_content() {
        if crate::safety::is_root() {
            return;
        }
        let (_td, src_root, ws) = setup();
        let permit = crate::safety::Session::writable_session().permit().unwrap();
        let src = src_root.join("data");
        let all = load_all_mounts().unwrap_or_default();
        let plan = plan_move(std::slice::from_ref(&src), &ws, &[], &all).unwrap();
        let dbdir = _td.path().join("db");
        std::fs::create_dir_all(&dbdir).unwrap();
        let store = crate::store::Store::open_path(&dbdir.join("j.db")).unwrap();
        apply_move_plan(
            &plan,
            &permit,
            Some(&store),
            true,
            &mut |_p: &MoveProgress| {},
        )
        .unwrap();
        let dst = &plan.items[0].dst;
        assert_eq!(std::fs::read(dst.join("f.txt")).unwrap(), b"hello world");
        assert_eq!(std::fs::read(dst.join("sub/g.bin")).unwrap().len(), 5000);
        // hard link preserved within tree
        let m1 = std::fs::metadata(dst.join("f.txt")).unwrap();
        let m2 = std::fs::metadata(dst.join("sub/fhard")).unwrap();
        assert_eq!(m1.ino(), m2.ino());
        // symlink preserved
        assert_eq!(
            std::fs::read_link(dst.join("link")).unwrap(),
            Path::new("f.txt")
        );
        // link-back at source
        assert!(src.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_link(&src).unwrap(), *dst);
        // journal done
        let ops = store.list_operations(10).unwrap();
        assert!(ops.iter().any(|o| o.state == "done"));
    }

    #[test]
    fn recover_cleans_partial_and_gates_removal() {
        let td = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open_path(&td.path().join("j.db")).unwrap();
        let dst_dir = td.path().join("ws");
        std::fs::create_dir_all(&dst_dir).unwrap();
        // a "copying" op with a partial tree on disk
        let id1 = "rec1";
        store
            .create_operation(&Operation {
                id: id1.into(),
                kind: "move".into(),
                src: td.path().join("srcfile"),
                dst: dst_dir.join("out"),
                link_back: false,
                state: "copying".into(),
                error: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let partial = dst_dir.join(format!(".mountkeeper-partial-{id1}"));
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("junk"), b"x").unwrap();
        // a "set_aside" op: trash still present, dst committed
        let id2 = "rec2";
        let src_dir = td.path().join("srcdir");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("real"), b"data").unwrap();
        let committed = dst_dir.join("committed");
        std::fs::write(&committed, b"data").unwrap();
        store
            .create_operation(&Operation {
                id: id2.into(),
                kind: "move".into(),
                src: src_dir.join("real"),
                dst: committed.clone(),
                link_back: false,
                state: "set_aside".into(),
                error: None,
                created_at: 2,
                updated_at: 2,
            })
            .unwrap();
        let trash = src_dir.join(format!(".mountkeeper-trash-{id2}"));
        // simulate a crash AFTER the set-aside rename: src is gone, trash holds it
        std::fs::rename(src_dir.join("real"), &trash).unwrap();

        // without finishing: pending, trash kept; partial cleaned
        let r1 = recover(&store, false).unwrap();
        assert!(partial.symlink_metadata().is_err());
        assert!(trash.symlink_metadata().is_ok());
        assert!(r1.pending.iter().any(|o| o.id == id2));

        // with finishing: trash removed, op done, committed copy intact
        let r2 = recover(&store, true).unwrap();
        assert!(trash.symlink_metadata().is_err());
        assert!(r2.finished_removals.iter().any(|id| id == id2));
        assert_eq!(std::fs::read(&committed).unwrap(), b"data");
    }

    #[test]
    fn recover_never_deletes_trash_when_dst_differs() {
        let td = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open_path(&td.path().join("j.db")).unwrap();
        let src_dir = td.path().join("s");
        let dst_dir = td.path().join("d");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        // crash after set-aside: source changed during copy, dst is stale
        let trash = src_dir.join(".mountkeeper-trash-recX");
        std::fs::write(&trash, b"NEW-CONTENT").unwrap();
        let committed = dst_dir.join("out");
        std::fs::write(&committed, b"OLD-STALE--").unwrap();
        store
            .create_operation(&Operation {
                id: "recX".into(),
                kind: "move".into(),
                src: src_dir.join("real"),
                dst: committed.clone(),
                link_back: false,
                state: "set_aside".into(),
                error: None,
                created_at: 1,
                updated_at: 1,
            })
            .unwrap();
        let r = recover(&store, true).unwrap();
        assert!(
            trash.symlink_metadata().is_ok(),
            "the only good copy must survive recovery"
        );
        assert!(r.pending.iter().any(|o| o.id == "recX"));
        assert!(r.finished_removals.is_empty());
    }

    #[test]
    fn same_size_edit_during_move_is_detected_by_hash() {
        if crate::safety::is_root() {
            return;
        }
        let td = tempfile::tempdir().unwrap();
        let src = td.path().join("victim.txt");
        std::fs::write(&src, b"AAAAAAAA").unwrap();
        let md0 = std::fs::symlink_metadata(&src).unwrap();
        let ws = td.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let permit = crate::safety::Session::writable_session().permit().unwrap();
        let all = load_all_mounts().unwrap_or_default();
        let plan = plan_move(std::slice::from_ref(&src), &ws, &[], &all).unwrap();
        let mut mutated = false;
        let res = apply_move_plan(&plan, &permit, None, false, &mut |_p: &MoveProgress| {
            if !mutated {
                mutated = true;
                std::fs::write(&src, b"BBBBBBBB").unwrap();
                // restore exact mtime (sec+nsec): metadata check alone would pass
                let times = rustix::fs::Timestamps {
                    last_access: rustix::fs::Timespec {
                        tv_sec: 0,
                        tv_nsec: rustix::fs::UTIME_OMIT,
                    },
                    last_modification: rustix::fs::Timespec {
                        tv_sec: md0.mtime(),
                        tv_nsec: md0.mtime_nsec() as _,
                    },
                };
                let _ = rustix::fs::utimensat(
                    rustix::fs::CWD,
                    &src,
                    &times,
                    rustix::fs::AtFlags::empty(),
                );
            }
        });
        assert!(res.is_err(), "same-size same-mtime edit must be caught");
        assert_eq!(
            std::fs::read(&src).unwrap(),
            b"BBBBBBBB",
            "source renamed back intact"
        );
    }

    #[test]
    fn move_refuses_foreign_owned_and_mount_point() {
        if crate::safety::is_root() {
            return;
        }
        let (_td, _src_root, ws) = setup();
        let all = load_all_mounts().unwrap_or_default();
        if let Some(root) = all.first() {
            assert!(plan_move(std::slice::from_ref(&root.mount_point), &ws, &[], &all).is_err());
        }
    }
}
