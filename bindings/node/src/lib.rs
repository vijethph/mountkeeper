//! Node.js bindings (napi-rs v3): thin layer over mountkeeper-core.
//! Blocking work runs via `spawn_blocking`, off the event loop.
//! Byte counts are `bigint`; paths that are not valid UTF-8 are `Buffer`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use napi::bindgen_prelude::*;
use napi_derive::napi;

use mountkeeper_core::actions::{LinkPlan, MovePlan};
use mountkeeper_core::error::Error as CoreError;
use mountkeeper_core::mounts::{LinuxMountProvider, MountProvider};
use mountkeeper_core::scan::{
    EntryKind, RealDirLister, ScanConfig, ScanNode, ScanReport, ScanStatus,
};
use mountkeeper_core::{MountId, Session};

fn map_err(e: CoreError) -> napi::Error {
    // JS Error message carries the stable code: "[refused] ..."
    napi::Error::new(Status::GenericFailure, format!("[{}] {}", e.code(), e))
}

fn join_err_to_napi(msg: &str) -> napi::Error {
    napi::Error::new(Status::GenericFailure, format!("[io] {msg}"))
}

fn path_value(p: &Path) -> Either<String, Buffer> {
    use std::os::unix::ffi::OsStrExt;
    match p.to_str() {
        Some(s) => Either::A(s.to_string()),
        None => Either::B(Buffer::from(p.as_os_str().as_bytes().to_vec())),
    }
}

#[napi(object)]
pub struct MountJs {
    pub server: String,
    pub export: Either<String, Buffer>,
    pub mount_point: Either<String, Buffer>,
    pub fs_type: String,
    pub version: Option<String>,
    pub hard: bool,
    pub read_only: bool,
    pub source: String,
}

#[napi(object)]
pub struct ScanEntryJs {
    pub name: String,
    pub path: Either<String, Buffer>,
    pub kind: String,
    pub total_alloc: BigInt,
    pub total_apparent: BigInt,
    pub complete: bool,
    pub children: Vec<ScanEntryJs>,
}

#[napi(object)]
pub struct ScanReportJs {
    pub mount_point: Either<String, Buffer>,
    pub status: String,
    pub total_alloc: BigInt,
    pub entries: BigInt,
    pub duration_ms: BigInt,
    pub root: ScanEntryJs,
}

#[napi(object)]
pub struct ScanOptions {
    pub timeout_ms: Option<f64>,
}

#[napi(object)]
pub struct PlanItemJs {
    pub src: Either<String, Buffer>,
    pub dst: Either<String, Buffer>,
}

fn entry_to_js(n: &ScanNode) -> ScanEntryJs {
    let kind = match n.kind {
        EntryKind::File => "file",
        EntryKind::Dir => "dir",
        EntryKind::Symlink => "symlink",
        EntryKind::Other => "other",
    };
    ScanEntryJs {
        name: n.name.clone(),
        path: path_value(&n.path),
        kind: kind.to_string(),
        total_alloc: BigInt::from(n.total_alloc),
        total_apparent: BigInt::from(n.total_apparent),
        complete: n.complete,
        children: n.children.iter().map(entry_to_js).collect(),
    }
}

fn report_to_js(r: &ScanReport) -> ScanReportJs {
    ScanReportJs {
        mount_point: path_value(&r.mount_point),
        status: r.status.as_str().to_string(),
        total_alloc: BigInt::from(r.total_alloc()),
        entries: BigInt::from(r.entries),
        duration_ms: BigInt::from(r.duration_ms),
        root: entry_to_js(&r.root),
    }
}

#[napi]
pub async fn discover() -> Result<Vec<MountJs>> {
    let mounts = spawn_blocking(|| LinuxMountProvider::new().discover())
        .await
        .map_err(|e| join_err_to_napi(&e.to_string()))?
        .map_err(map_err)?;
    Ok(mounts
        .into_iter()
        .map(|m| MountJs {
            server: m.server.clone(),
            export: path_value(&m.export),
            mount_point: path_value(&m.mount_point),
            fs_type: m.fs_type.clone(),
            version: m.version.clone(),
            hard: m.hard,
            read_only: m.read_only,
            source: m.source(),
        })
        .collect())
}

#[napi]
pub async fn scan(path: String, options: Option<ScanOptions>) -> Result<ScanReportJs> {
    let timeout_ms = options.and_then(|o| o.timeout_ms).unwrap_or(30_000.0);
    let root = PathBuf::from(path.clone());
    let report = spawn_blocking(move || {
        let id = MountId(root.to_string_lossy().into_owned());
        let boundaries = mountkeeper_core::mounts::load_all_mounts()
            .map(|all| mountkeeper_core::mounts::boundary_points(&root, &all))
            .unwrap_or_default();
        let cfg = ScanConfig {
            timeout: std::time::Duration::from_secs_f64((timeout_ms / 1000.0).max(0.0)),
            boundaries,
            ..Default::default()
        };
        mountkeeper_core::scan::scan(id, &root, cfg, Arc::new(RealDirLister), None)
    })
    .await
    .map_err(|e| join_err_to_napi(&e.to_string()))?;
    Ok(report_to_js(&report))
}

#[napi]
pub struct Plan {
    link: Option<LinkPlan>,
    mv: Option<MovePlan>,
}

#[napi]
impl Plan {
    #[napi(getter)]
    pub fn warnings(&self) -> Vec<String> {
        match (&self.link, &self.mv) {
            (Some(p), _) => p.warnings.clone(),
            (_, Some(p)) => p.warnings.clone(),
            _ => Vec::new(),
        }
    }
    #[napi(getter)]
    pub fn large(&self) -> bool {
        self.mv.as_ref().map(|p| p.large).unwrap_or(false)
    }
    #[napi(getter)]
    pub fn total_bytes(&self) -> BigInt {
        BigInt::from(self.mv.as_ref().map(|p| p.total_bytes).unwrap_or(0))
    }
    #[napi(getter)]
    pub fn operations(&self) -> Vec<PlanItemJs> {
        let items: Vec<(PathBuf, PathBuf)> = match (&self.link, &self.mv) {
            (Some(p), _) => p
                .items
                .iter()
                .map(|i| (i.src.clone(), i.dst.clone()))
                .collect(),
            (_, Some(p)) => p
                .items
                .iter()
                .map(|i| (i.src.clone(), i.dst.clone()))
                .collect(),
            _ => Vec::new(),
        };
        items
            .into_iter()
            .map(|(src, dst)| PlanItemJs {
                src: path_value(&src),
                dst: path_value(&dst),
            })
            .collect()
    }

    #[napi]
    pub async fn apply(&self, link_back: Option<bool>) -> Result<Vec<String>> {
        let permit = Session::writable_session().permit().map_err(map_err)?;
        let link_back = link_back.unwrap_or(false);
        if let Some(plan) = &self.link {
            let plan = plan.clone();
            let ids = spawn_blocking(move || -> std::result::Result<Vec<String>, String> {
                let journal = mountkeeper_bin::cli::open_journal().map_err(|e| e.to_string())?;
                mountkeeper_core::actions::apply_link(&plan, &permit, journal.as_ref())
                    .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| join_err_to_napi(&e.to_string()))?
            .map_err(|e| napi::Error::new(Status::GenericFailure, e))?;
            Ok(ids)
        } else if let Some(plan) = &self.mv {
            let plan = plan.clone();
            let ids = spawn_blocking(move || -> std::result::Result<Vec<String>, String> {
                let journal = mountkeeper_bin::cli::open_journal().map_err(|e| e.to_string())?;
                mountkeeper_core::actions::apply_move_plan(
                    &plan,
                    &permit,
                    journal.as_ref(),
                    link_back,
                    &mut |_| {},
                )
                .map_err(|e| e.to_string())
            })
            .await
            .map_err(|e| join_err_to_napi(&e.to_string()))?
            .map_err(|e| napi::Error::new(Status::GenericFailure, e))?;
            Ok(ids)
        } else {
            Err(napi::Error::new(
                Status::GenericFailure,
                "[refused] empty plan",
            ))
        }
    }
}

#[napi]
pub async fn plan_link(sources: Vec<String>, workspace: String) -> Result<Plan> {
    let srcs: Vec<PathBuf> = sources.into_iter().map(PathBuf::from).collect();
    let ws = PathBuf::from(workspace);
    let plan = spawn_blocking(move || {
        let mounts = LinuxMountProvider::new().discover()?;
        mountkeeper_core::actions::plan_link(&srcs, &ws, &mounts)
    })
    .await
    .map_err(|e| join_err_to_napi(&e.to_string()))?
    .map_err(map_err)?;
    Ok(Plan {
        link: Some(plan),
        mv: None,
    })
}

#[napi]
pub async fn plan_move(sources: Vec<String>, workspace: String) -> Result<Plan> {
    let srcs: Vec<PathBuf> = sources.into_iter().map(PathBuf::from).collect();
    let ws = PathBuf::from(workspace);
    let plan = spawn_blocking(move || {
        let mounts = LinuxMountProvider::new().discover()?;
        let all = mountkeeper_core::mounts::load_all_mounts()?;
        mountkeeper_core::actions::plan_move(&srcs, &ws, &mounts, &all)
    })
    .await
    .map_err(|e| join_err_to_napi(&e.to_string()))?
    .map_err(map_err)?;
    Ok(Plan {
        link: None,
        mv: Some(plan),
    })
}

#[napi]
pub async fn run(argv: Vec<String>) -> Result<i32> {
    let code = spawn_blocking(move || mountkeeper_bin::run(argv))
        .await
        .map_err(|e| join_err_to_napi(&e.to_string()))?;
    Ok(code)
}

// Keep ScanStatus referenced for the status-string mapping documentation.
#[allow(dead_code)]
fn _status_str(s: ScanStatus) -> &'static str {
    s.as_str()
}
