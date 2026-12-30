//! Mount discovery: read `/proc/self/mountinfo` only, never `stat` a mount point.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct MountId(pub String);
impl std::fmt::Display for MountId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl MountId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mount {
    pub id: MountId,
    pub server: String,
    pub export: PathBuf,
    pub mount_point: PathBuf,
    pub root: PathBuf,
    pub device: String,
    pub fs_type: String,
    pub version: Option<String>,
    pub hard: bool,
    pub read_only: bool,
}
impl Mount {
    pub fn source(&self) -> String {
        format!("{}:{}", self.server, self.export.display())
    }
}

/// One line of mountinfo, all filesystems (used for boundaries & locality checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    pub mount_point: PathBuf,
    pub root: PathBuf,
    pub device: String,
    pub fs_type: String,
    pub source: String,
    pub options: String,
    pub super_options: String,
}
impl MountInfo {
    pub fn is_autofs(&self) -> bool {
        self.fs_type == "autofs"
    }
}

pub trait MountProvider {
    fn discover(&self) -> Result<Vec<Mount>>;
}

#[derive(Debug, Clone)]
pub struct LinuxMountProvider {
    pub mountinfo_path: PathBuf,
}
impl LinuxMountProvider {
    pub fn new() -> Self {
        Self {
            mountinfo_path: PathBuf::from("/proc/self/mountinfo"),
        }
    }
    pub fn from_path(p: impl Into<PathBuf>) -> Self {
        Self {
            mountinfo_path: p.into(),
        }
    }
}
impl Default for LinuxMountProvider {
    fn default() -> Self {
        Self::new()
    }
}
impl MountProvider for LinuxMountProvider {
    fn discover(&self) -> Result<Vec<Mount>> {
        // Lossy: one non-UTF8 path must not break the whole listing.
        let bytes = std::fs::read(&self.mountinfo_path)?;
        let content = String::from_utf8_lossy(&bytes);
        let all = parse_mountinfo(&content)?;
        Ok(nfs_mounts(&all))
    }
}

/// Decode mountinfo octal escapes (`\040` space, `\011` tab, `\012` newline, `\134` backslash).
pub fn decode_octal(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() {
            let d = [b[i + 1], b[i + 2], b[i + 3]];
            if d.iter().all(|c| (b'0'..=b'7').contains(c)) {
                let v = (d[0] - b'0') * 64 + (d[1] - b'0') * 8 + (d[2] - b'0');
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse raw mountinfo content. Pure string work — no filesystem access.
pub fn parse_mountinfo(content: &str) -> Result<Vec<MountInfo>> {
    let mut out = Vec::new();
    for (n, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        // fields: id parent major:minor root mount_point options [opt...] - fs source super
        let mut parts = line.split_whitespace();
        let _id = parts.next();
        let _parent = parts.next();
        let device = parts.next().unwrap_or("").to_string();
        let root = decode_octal(parts.next().unwrap_or(""));
        let mount_point = decode_octal(parts.next().unwrap_or(""));
        let options = parts.next().unwrap_or("").to_string();
        let rest: Vec<&str> = parts.collect();
        let dash = rest
            .iter()
            .position(|x| *x == "-")
            .ok_or_else(|| Error::MountParse(format!("line {}: missing '-' separator", n + 1)))?;
        let fs_type = rest.get(dash + 1).copied().unwrap_or("").to_string();
        let source = decode_octal(rest.get(dash + 2).copied().unwrap_or(""));
        let super_options = rest.get(dash + 3).copied().unwrap_or("").to_string();
        out.push(MountInfo {
            mount_point: PathBuf::from(mount_point),
            root: PathBuf::from(root),
            device,
            fs_type,
            source,
            options,
            super_options,
        });
    }
    Ok(out)
}

/// Split an NFS source into (server, export): `[::1]:/exp` and `nas01:/exp` both work.
pub fn split_nfs_source(source: &str) -> (String, PathBuf) {
    if let Some(rest) = source.strip_prefix('[')
        && let Some(end) = rest.find("]:")
    {
        return (rest[..end].to_string(), PathBuf::from(&rest[end + 2..]));
    }
    if let Some(idx) = source.find(":/") {
        (source[..idx].to_string(), PathBuf::from(&source[idx + 1..]))
    } else if let Some(idx) = source.find(':') {
        (source[..idx].to_string(), PathBuf::from(&source[idx + 1..]))
    } else {
        (source.to_string(), PathBuf::from("/"))
    }
}

/// Filter to NFSv3/v4 mounts, de-duplicated by (device, root). autofs points are excluded.
pub fn nfs_mounts(all: &[MountInfo]) -> Vec<Mount> {
    let mut seen: HashSet<(String, PathBuf)> = HashSet::new();
    let mut out = Vec::new();
    for m in all {
        if m.fs_type != "nfs" && m.fs_type != "nfs4" {
            continue; // autofs and everything else: not counted, never triggered
        }
        if !seen.insert((m.device.clone(), m.root.clone())) {
            continue; // bind mount alias
        }
        let (server, export) = split_nfs_source(&m.source);
        // `vers=`/`hard` live in super-options for NFS; fall back to mount options.
        let combined = format!("{},{}", m.options, m.super_options);
        let opts: Vec<&str> = combined.split(',').collect();
        let version = opts
            .iter()
            .find_map(|o| o.strip_prefix("vers=").or_else(|| o.strip_prefix("v=")))
            .map(str::to_string);
        out.push(Mount {
            id: MountId(m.mount_point.to_string_lossy().into_owned()),
            server,
            export,
            mount_point: m.mount_point.clone(),
            root: m.root.clone(),
            device: m.device.clone(),
            fs_type: m.fs_type.clone(),
            version,
            hard: opts.contains(&"hard"),
            read_only: opts.contains(&"ro"),
        });
    }
    out
}

pub fn load_all_mounts() -> Result<Vec<MountInfo>> {
    let bytes = std::fs::read("/proc/self/mountinfo")?;
    parse_mountinfo(&String::from_utf8_lossy(&bytes))
}
pub fn load_mounts() -> Result<Vec<Mount>> {
    Ok(nfs_mounts(&load_all_mounts()?))
}

/// Lexical containment: `path` equals or sits under `base`. No filesystem access.
pub fn is_under(path: &Path, base: &Path) -> bool {
    path == base || path.starts_with(base)
}

/// Canonicalize the longest existing prefix of `path` (resolving symlinks
/// there) and append the remainder lexically. For locality/containment
/// checks on paths that may not exist yet (e.g. a workspace-to-be).
pub fn canonicalish(path: &Path) -> PathBuf {
    let mut cur: &Path = path;
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            let mut out = c;
            for comp in rest.iter().rev() {
                out.push(comp);
            }
            return out;
        }
        match cur.file_name() {
            Some(name) => {
                rest.push(name.to_owned());
                cur = cur.parent().unwrap_or(Path::new("/"));
            }
            None => return path.to_path_buf(),
        }
    }
}

/// True if `path` is under any NFS mount point (from the mount table only).
pub fn is_on_nfs(path: &Path, mounts: &[MountInfo]) -> bool {
    mounts
        .iter()
        .any(|m| (m.fs_type == "nfs" || m.fs_type == "nfs4") && is_under(path, &m.mount_point))
}

/// The set of mount points that act as scanner boundaries for a scan rooted at `root`.
pub fn boundary_points(root: &Path, all: &[MountInfo]) -> HashSet<PathBuf> {
    all.iter()
        .map(|m| m.mount_point.clone())
        .filter(|p| p != root && is_under(p, root))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const FIXTURE: &str = "\
22 1 0:21 / /sys rw,nosuid shared:1 - sysfs sysfs rw\n\
30 22 0:26 / /proc rw shared:2 - proc proc rw\n\
40 30 0:37 / /mnt/nas\\040office rw,relatime shared:5 - nfs4 nas01:/home vers=4.2,hard,rw\n\
41 30 0:38 /exports/me /mnt/nas\\040office/sub ro - nfs server:/exports/me vers=3,ro,soft\n\
42 30 0:39 / /mnt/ipv6 rw - nfs6 [2001:db8::1]:/data vers=4.0,hard,rw\n\
43 30 0:40 / /mnt/v6 rw - nfs4 [2001:db8::2]:/data vers=4.1,hard,rw\n\
44 30 0:41 / /auto rw - autofs systemd-1 rw\n\
45 40 0:37 / /mnt/nas\\040office/bind rw - nfs4 nas01:/home vers=4.2,hard,rw\n";
    // note line 41 device differs on purpose to exercise (device,root) dedup separately below

    #[test]
    fn parses_nfs_and_decodes_octal_spaces() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        let nfs = nfs_mounts(&all);
        // lines: 40 nfs4, 41 nfs, 43 nfs4 ipv6 ; line42 is nfs6 (wrong type), 45 bind duplicate device+root as line40? device 0:37 vs 0:37? check below
        assert!(
            nfs.iter()
                .any(|m| m.mount_point == Path::new("/mnt/nas office"))
        );
        let first = &nfs[0];
        assert_eq!(first.server, "nas01");
        assert_eq!(first.export, Path::new("/home"));
        assert_eq!(first.version.as_deref(), Some("4.2"));
        assert!(first.hard && !first.read_only);
    }

    #[test]
    fn parses_bracketed_ipv6() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        let nfs = nfs_mounts(&all);
        let m = nfs.iter().find(|m| m.server.contains("db8")).unwrap();
        assert_eq!(m.server, "2001:db8::2");
        assert_eq!(m.export, Path::new("/data"));
    }

    #[test]
    fn autofs_excluded_and_bind_deduped() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        let nfs = nfs_mounts(&all);
        assert!(!nfs.iter().any(|m| m.fs_type == "autofs"));
        // line45 has same device 0:37 and root "/" as... no, line40 device 0:37 root "/" too -> dedup drops bind
        let count_nas01_home = nfs
            .iter()
            .filter(|m| m.server == "nas01" && m.export == Path::new("/home"))
            .count();
        assert_eq!(count_nas01_home, 1);
    }

    #[test]
    fn read_only_and_soft_parsed() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        let nfs = nfs_mounts(&all);
        let m = nfs.iter().find(|m| m.mount_point.ends_with("sub")).unwrap();
        assert!(m.read_only && !m.hard);
        assert_eq!(m.version.as_deref(), Some("3"));
    }

    #[test]
    fn locality_is_lexical() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        assert!(is_on_nfs(Path::new("/mnt/nas office/me/x"), &all));
        assert!(!is_on_nfs(Path::new("/scratch/me"), &all));
        assert!(!is_on_nfs(Path::new("/mnt/nas office2"), &all));
    }

    #[test]
    fn boundaries_are_nested_mounts_only() {
        let all = parse_mountinfo(FIXTURE).unwrap();
        let b = boundary_points(Path::new("/mnt/nas office"), &all);
        assert!(b.contains(Path::new("/mnt/nas office/sub")));
        assert!(!b.contains(Path::new("/mnt/nas office")));
        assert!(!b.contains(Path::new("/proc")));
    }

    #[test]
    fn malformed_line_is_error() {
        assert!(parse_mountinfo("garbage\n").is_err());
    }
}
