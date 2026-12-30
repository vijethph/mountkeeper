use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use mountkeeper_core::error::Error as CoreError;
use mountkeeper_core::mounts::load_all_mounts;
use mountkeeper_core::mounts::load_mounts;
use mountkeeper_core::scan::{RealDirLister, ScanConfig, ScanStatus};
use mountkeeper_core::store::{
    Store, StoreSession, default_cache_dir, default_state_dir, ensure_safe_dir,
};
use mountkeeper_core::{MountId, Session};
use serde::Serialize;

#[derive(Parser, Debug)]
#[command(
    name = "mountkeeper",
    version,
    about = "Find NFS mounts, rank space use, link or move files to local disk"
)]
pub struct Cli {
    /// TUI with no actions; never modifies NFS data or the workspace.
    #[arg(long, global = true)]
    pub scan_only: bool,
    #[arg(long, global = true)]
    pub verbose: bool,
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Do not read or write the local cache.
    #[arg(long, global = true)]
    pub no_cache: bool,
    /// Ignore cached results and scan from scratch.
    #[arg(long, global = true)]
    pub refresh: bool,
    /// Resume an interrupted scan from the cache frontier.
    #[arg(long, global = true)]
    pub resume: bool,
    /// Workers per server (default 4).
    #[arg(long, global = true, value_name = "N")]
    pub concurrency: Option<usize>,
    /// Exclude entries with this name (repeatable).
    #[arg(long, global = true, value_name = "NAME")]
    pub exclude: Vec<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// List NFS mounts (never stats mount points).
    Mounts {
        #[arg(long)]
        json: bool,
    },
    /// Scan a path (default: every NFS mount) and rank space use.
    Scan {
        path: Option<PathBuf>,
        /// Run budget, e.g. 30s, 5m, 500ms (default 30s).
        #[arg(long, value_name = "DUR")]
        timeout: Option<String>,
        #[arg(long)]
        json: bool,
        /// Include .snapshot / .zfs trees (off by default: they inflate totals).
        #[arg(long)]
        include_snapshots: bool,
    },
    /// Create symlinks in a local workspace pointing at NFS items.
    /// Note: a symlink does not reduce NFS load; only a move does.
    Link {
        src: Vec<PathBuf>,
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy-verify-move items to a local workspace (journalled; crash-safe).
    Move {
        src: Vec<PathBuf>,
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        /// Leave a symlink at the source pointing at the local copy.
        /// Warns: the link dangles on every other host.
        #[arg(long)]
        link_back: bool,
        #[arg(long)]
        dry_run: bool,
        /// Actually perform the move (required; --dry-run previews).
        #[arg(long)]
        yes: bool,
    },
    /// Show the operations journal.
    History,
    /// Recover from interrupted operations.
    Recover {
        /// Finish removals that were set aside before a crash (asks otherwise).
        #[arg(long)]
        yes: bool,
    },
    /// Emit shell completions.
    Completions { shell: ShellKind },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    PowerShell,
    Elvish,
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct Config {
    pub workspace: Option<PathBuf>,
    pub timeout_secs: Option<u64>,
    pub concurrency: Option<usize>,
    pub exclude: Vec<String>,
}

impl Config {
    pub fn load(explicit: Option<&PathBuf>) -> Self {
        let path = explicit.cloned().or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
                .map(|d| d.join("mountkeeper").join("config.toml"))
        });
        if let Some(p) = path
            && p.exists()
        {
            match std::fs::read_to_string(&p) {
                Ok(text) => match toml::from_str::<Config>(&text) {
                    Ok(cfg) => return cfg,
                    Err(e) => {
                        eprintln!("warning: ignoring invalid config {}: {e}", p.display())
                    }
                },
                Err(e) => eprintln!("warning: cannot read config {}: {e}", p.display()),
            }
        }
        Self::default()
    }
}

pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if let Ok(n) = s.parse::<u64>() {
        return Ok(Duration::from_secs(n));
    }
    for (suffix, mult) in [("ms", 0.001f64), ("s", 1.0), ("m", 60.0), ("h", 3600.0)] {
        if let Some(num) = s.strip_suffix(suffix)
            && let Ok(v) = num.parse::<f64>()
        {
            return Ok(Duration::from_secs_f64(v * mult));
        }
    }
    Err(format!("invalid duration '{s}' (try 30s, 5m, 500ms)"))
}

fn san(s: &str) -> String {
    mountkeeper_core::safety::sanitize_display_name(s)
}
fn san_path(p: &std::path::Path) -> String {
    san(&p.to_string_lossy())
}

pub fn exit_code_for(err: &CoreError) -> i32 {
    match err {
        CoreError::Refused(_)
        | CoreError::RootRefused
        | CoreError::ReadOnly
        | CoreError::AlreadyExists(_) => 5,
        CoreError::Stalled(_) => 4,
        CoreError::Partial(_) => 3,
        _ => 1,
    }
}

pub fn format_bytes(bytes: u64, complete: bool) -> String {
    let prefix = if complete { "" } else { "≥ " };
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{prefix}{bytes} B")
    } else if v >= 100.0 {
        format!("{prefix}{v:.0} {}", UNITS[u])
    } else {
        format!("{prefix}{v:.1} {}", UNITS[u])
    }
}

#[derive(Serialize)]
struct MountsJson<'a> {
    schema_version: u32,
    mounts: &'a [mountkeeper_core::Mount],
}
#[derive(Serialize)]
struct ScanJson {
    schema_version: u32,
    mount_id: String,
    mount_point: PathBuf,
    status: ScanStatus,
    total_alloc: u64,
    entries: u64,
    duration_ms: u64,
    errors: Vec<mountkeeper_core::scan::ScanError>,
    skipped_snapshots: Vec<PathBuf>,
    frontier: Vec<PathBuf>,
    root: mountkeeper_core::scan::ScanNode,
}

/// Resolve scan root + display mount for a CLI `scan [PATH]`.
fn resolve_scan_target(path: Option<&PathBuf>) -> Result<(PathBuf, MountId, String), CoreError> {
    let mounts = load_mounts()?;
    match path {
        Some(p) => {
            let abs = if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()?.join(p)
            };
            if let Some(m) = mounts
                .iter()
                .find(|m| mountkeeper_core::mounts::is_under(&abs, &m.mount_point))
            {
                Ok((abs, m.id.clone(), m.source()))
            } else {
                Ok((
                    abs.clone(),
                    MountId(abs.to_string_lossy().into_owned()),
                    format!("local:{}", abs.display()),
                ))
            }
        }
        None => Err(CoreError::NotFound(PathBuf::from(
            "(no path given and no default mount)",
        ))),
    }
}

pub struct ScanOutcome {
    pub report: mountkeeper_core::scan::ScanReport,
    /// true when the report came straight from cache (age in secs).
    pub cached_age: Option<i64>,
}

pub fn run_scan(
    cli: &Cli,
    cfg: &Config,
    root: &std::path::Path,
    mount_id: MountId,
    source: &str,
    timeout: Duration,
    include_snapshots: bool,
) -> Result<ScanOutcome, CoreError> {
    let all = load_all_mounts()?;
    let boundaries = mountkeeper_core::mounts::boundary_points(root, &all);
    let concurrency = cli.concurrency.or(cfg.concurrency).unwrap_or(4);
    let mut excludes = cfg.exclude.clone();
    excludes.extend(cli.exclude.iter().cloned());

    let mut store: Option<Store> = None;
    let mut seed = None;
    let mut resume_frontier: Vec<PathBuf> = Vec::new();
    let mut resume_scan_id: Option<i64> = None;
    if !cli.no_cache {
        let cache_dir = default_cache_dir(&all);
        match ensure_safe_dir(&cache_dir) {
            Ok(_) => {
                if let Ok(s) = Store::open_or_rebuild(&cache_dir.join("cache.db")) {
                    if cli.resume
                        && !cli.refresh
                        && let Ok(Some(snap)) = s.latest_scan(root)
                        && snap.status != ScanStatus::Complete
                    {
                        resume_frontier = snap.frontier.clone();
                        seed = Some(snap.root.clone());
                        // Resume INTO the same scan row: a fresh scan_id would
                        // lose the seeded entries (their parent chain resolves
                        // only inside the original scan) and poison the cache.
                        resume_scan_id = Some(snap.scan_id);
                    }
                    store = Some(s);
                }
            }
            Err(e) => eprintln!("warning: cache unavailable: {e}"),
        }
    }

    let scan_cfg = ScanConfig {
        timeout,
        concurrency,
        include_snapshots,
        excludes,
        boundaries,
        resume_frontier,
        ..Default::default()
    };
    let mut scan_id: Option<i64> = resume_scan_id;
    if scan_id.is_none()
        && let Some(s) = store.as_mut()
    {
        scan_id = Some(
            s.create_scan(source, root, ScanStatus::Partial)
                .unwrap_or(0),
        );
    }
    let report = match (store.as_mut(), scan_id) {
        (Some(s), Some(id)) if id != 0 => {
            let mut session = StoreSession {
                store: s,
                scan_id: id,
                mount_point: root.to_path_buf(),
            };
            mountkeeper_core::scan::scan_seeded(
                mount_id.clone(),
                root,
                scan_cfg,
                std::sync::Arc::new(RealDirLister),
                Some(&mut session),
                seed,
            )
        }
        _ => mountkeeper_core::scan::scan_seeded(
            mount_id.clone(),
            root,
            scan_cfg,
            std::sync::Arc::new(RealDirLister),
            None,
            seed,
        ),
    };
    if let (Some(s), Some(id)) = (store.as_mut(), scan_id) {
        let _ = s.set_scan_status(id, report.status);
    }
    Ok(ScanOutcome {
        report,
        cached_age: None,
    })
}

pub fn print_scan_human(outcome: &ScanOutcome, apparent: bool) {
    let r = &outcome.report;
    let status = match r.status {
        ScanStatus::Complete => "COMPLETE",
        ScanStatus::Partial => "PARTIAL",
        ScanStatus::Stalled => "STALLED",
    };
    let total = if apparent {
        r.root.total_apparent
    } else {
        r.root.total_alloc
    };
    println!(
        "{}  {}  {} entries  {} ms",
        r.mount_point.display(),
        status,
        r.entries,
        r.duration_ms
    );
    println!("  Total: {}", format_bytes(total, r.root.complete));
    if !r.errors.is_empty() {
        println!(
            "  {} errors (first: {} {})",
            r.errors.len(),
            r.errors[0].path.display(),
            r.errors[0].kind
        );
    }
    if !r.skipped_snapshots.is_empty() {
        println!(
            "  skipped {} snapshot dir(s) (use --include-snapshots to include)",
            r.skipped_snapshots.len()
        );
    }
    for child in &r.root.children {
        let size = if apparent {
            child.total_apparent
        } else {
            child.total_alloc
        };
        let state = if child.skipped_snapshot {
            "skipped"
        } else if child.is_boundary {
            "boundary"
        } else if child.complete {
            "complete"
        } else {
            "partial"
        };
        println!(
            "  {:>12}  {:>4}  {}{}  {}",
            format_bytes(size, child.complete),
            state,
            crate::tui::sanitize(&child.name),
            if child.kind == mountkeeper_core::scan::EntryKind::Dir {
                "/"
            } else {
                ""
            },
            state_label(child)
        );
    }
}
fn state_label(n: &mountkeeper_core::scan::ScanNode) -> &'static str {
    if n.skipped_snapshot {
        "skipped"
    } else if n.is_boundary {
        "boundary"
    } else if n.complete {
        "complete"
    } else {
        "partial"
    }
}

pub fn dispatch(cli: Cli) -> i32 {
    let cfg = Config::load(cli.config.as_ref());
    match dispatch_inner(&cli, &cfg) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mountkeeper: {e}");
            exit_code_for(&e)
        }
    }
}

fn dispatch_inner(cli: &Cli, cfg: &Config) -> Result<i32, CoreError> {
    match &cli.command {
        None => Ok(crate::tui::run(cli, cfg)),
        Some(Command::Mounts { json }) => {
            let mounts = load_mounts()?;
            if *json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&MountsJson {
                        schema_version: 1,
                        mounts: &mounts
                    })
                    .map_err(|e| CoreError::Cache(format!("json: {e}")))?
                );
            } else if mounts.is_empty() {
                println!("no NFS mounts found");
            } else {
                for m in &mounts {
                    println!(
                        "{}:{}  {}  {}{}  {}",
                        san(&m.server),
                        san_path(&m.export),
                        san_path(&m.mount_point),
                        m.version.as_deref().unwrap_or(&m.fs_type),
                        if m.read_only { "  [READ-ONLY]" } else { "" },
                        if m.hard { "hard" } else { "soft" }
                    );
                }
            }
            Ok(0)
        }
        Some(Command::Scan {
            path,
            timeout,
            json,
            include_snapshots,
        }) => {
            let timeout_dur = match timeout.as_deref() {
                Some(t) => match parse_duration(t) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("mountkeeper: {e}");
                        return Ok(2);
                    }
                },
                None => Duration::from_secs(cfg.timeout_secs.unwrap_or(30)),
            };
            // No path: scan every NFS mount, one after another.
            let targets: Vec<(PathBuf, MountId, String)> = match path {
                Some(_) => vec![resolve_scan_target(path.as_ref())?],
                None => load_mounts()?
                    .into_iter()
                    .map(|m| (m.mount_point.clone(), m.id.clone(), m.source()))
                    .collect(),
            };
            if targets.is_empty() {
                println!("no NFS mounts found (pass a PATH to scan a local directory)");
                return Ok(0);
            }
            let mut worst = 0i32;
            for (root, mount_id, source) in &targets {
                let outcome = run_scan(
                    cli,
                    cfg,
                    root,
                    mount_id.clone(),
                    source,
                    timeout_dur,
                    *include_snapshots,
                )?;
                if *json {
                    let r = &outcome.report;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&ScanJson {
                            schema_version: 1,
                            mount_id: r.mount_id.as_str().to_string(),
                            mount_point: r.mount_point.clone(),
                            status: r.status,
                            total_alloc: r.total_alloc(),
                            entries: r.entries,
                            duration_ms: r.duration_ms,
                            errors: r.errors.clone(),
                            skipped_snapshots: r.skipped_snapshots.clone(),
                            frontier: r.frontier.clone(),
                            root: r.root.clone(),
                        })
                        .map_err(|e| CoreError::Cache(format!("json: {e}")))?
                    );
                } else {
                    print_scan_human(&outcome, false);
                }
                worst = worst.max(outcome.report.status.exit_code());
            }
            Ok(worst)
        }
        Some(Command::Link { src, to, dry_run }) => {
            let workspace = resolve_workspace(cfg, to.as_ref())?;
            let mounts = load_mounts()?;
            let plan = mountkeeper_core::actions::plan_link(src, &workspace, &mounts)?;
            for w in &plan.warnings {
                eprintln!("warning: {w}");
            }
            for item in &plan.items {
                println!("link {} -> {}", san_path(&item.src), san_path(&item.dst));
            }
            if *dry_run {
                println!(
                    "dry-run: {} link(s) planned, nothing written",
                    plan.items.len()
                );
                return Ok(0);
            }
            let session = Session {
                scan_only: cli.scan_only,
            };
            let permit = session.permit()?;
            let journal = open_journal()?;
            mountkeeper_core::actions::apply_link(&plan, &permit, journal.as_ref())?;
            println!("linked {} item(s)", plan.items.len());
            Ok(0)
        }
        Some(Command::Move {
            src,
            to,
            link_back,
            dry_run,
            yes,
        }) => {
            let workspace = resolve_workspace(cfg, to.as_ref())?;
            let mounts = load_mounts()?;
            let all = load_all_mounts()?;
            let plan = mountkeeper_core::actions::plan_move(src, &workspace, &mounts, &all)?;
            for w in &plan.warnings {
                eprintln!("warning: {w}");
            }
            println!(
                "move {} item(s), {} bytes{}",
                plan.items.len(),
                plan.total_bytes,
                if plan.large { " [LARGE]" } else { "" }
            );
            for item in &plan.items {
                println!("  {} -> {}", san_path(&item.src), san_path(&item.dst));
            }
            if *dry_run {
                println!("dry-run: nothing moved");
                return Ok(0);
            }
            if !yes {
                eprintln!("refusing to move without --yes (preview with --dry-run)");
                return Ok(2);
            }
            let session = Session {
                scan_only: cli.scan_only,
            };
            let permit = session.permit()?;
            let journal = open_journal()?;
            let mut last_pct = 0u64;
            mountkeeper_core::actions::apply_move_plan(
                &plan,
                &permit,
                journal.as_ref(),
                *link_back,
                &mut |p| {
                    if p.total_bytes > 0 {
                        let pct = p.bytes_done * 100 / p.total_bytes.max(1);
                        if pct >= last_pct + 10 {
                            last_pct = pct;
                            eprintln!("copying {} ({}%)", p.state, pct);
                        }
                    }
                },
            )?;
            println!("moved {} item(s)", plan.items.len());
            Ok(0)
        }
        Some(Command::History) => {
            let journal = open_journal()?;
            match journal {
                Some(store) => {
                    let ops = store.list_operations(100)?;
                    if ops.is_empty() {
                        println!("no operations recorded");
                    }
                    for op in &ops {
                        println!(
                            "{}  {}  {} -> {}  [{}]{}",
                            op.created_at,
                            op.kind,
                            san_path(&op.src),
                            san_path(&op.dst),
                            op.state,
                            op.error
                                .as_ref()
                                .map(|e| format!(" ({e})"))
                                .unwrap_or_default()
                        );
                    }
                }
                None => println!("no journal found"),
            }
            Ok(0)
        }
        Some(Command::Recover { yes }) => {
            let journal = open_journal()?;
            match journal {
                Some(store) => {
                    let report = mountkeeper_core::actions::recover(&store, *yes)?;
                    println!(
                        "cleaned {} partial cop(y/ies)",
                        report.cleaned_partials.len()
                    );
                    for p in &report.cleaned_partials {
                        println!("  removed {}", san_path(p));
                    }
                    println!("finished {} removal(s)", report.finished_removals.len());
                    if !report.pending.is_empty() {
                        println!(
                            "{} operation(s) need attention (rerun with --yes to finish removals):",
                            report.pending.len()
                        );
                        for op in &report.pending {
                            println!(
                                "  {} {} {} [{}]",
                                san(&op.id),
                                san(&op.kind),
                                san_path(&op.src),
                                op.state
                            );
                        }
                        return Ok(1);
                    }
                }
                None => println!("no journal found; nothing to recover"),
            }
            Ok(0)
        }
        Some(Command::Completions { shell }) => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            let name = cmd.get_name().to_string();
            let sh = match shell {
                ShellKind::Bash => clap_complete::Shell::Bash,
                ShellKind::Zsh => clap_complete::Shell::Zsh,
                ShellKind::Fish => clap_complete::Shell::Fish,
                ShellKind::PowerShell => clap_complete::Shell::PowerShell,
                ShellKind::Elvish => clap_complete::Shell::Elvish,
            };
            clap_complete::generate(sh, &mut cmd, name, &mut std::io::stdout());
            Ok(0)
        }
    }
}

fn resolve_workspace(cfg: &Config, to: Option<&PathBuf>) -> Result<PathBuf, CoreError> {
    // `--to` wins; config next; otherwise /scratch/$USER (plan open-question default).
    if let Some(w) = to {
        return Ok(w.clone());
    }
    if let Some(w) = &cfg.workspace {
        return Ok(w.clone());
    }
    if let Ok(u) = std::env::var("USER")
        && !u.is_empty()
    {
        return Ok(PathBuf::from(format!("/scratch/{u}")));
    }
    Err(CoreError::Refused(
        "--to DIR is required (no workspace configured)".into(),
    ))
}

pub fn open_journal() -> Result<Option<Store>, CoreError> {
    let all = load_all_mounts()?;
    let dir = default_state_dir(&all);
    ensure_safe_dir(&dir)?;
    // strict: a corrupt journal stops all actions (no rebuild here)
    match Store::open_path(&dir.join("journal.db")) {
        Ok(s) => Ok(Some(s)),
        Err(e) => Err(CoreError::JournalCorrupt(e.to_string())),
    }
}

/// Cache age helper for the TUI (display-only).
pub fn cached_age_secs(root: &std::path::Path) -> Option<i64> {
    let all = load_all_mounts().ok()?;
    let store = Store::open_or_rebuild(&default_cache_dir(&all).join("cache.db")).ok()?;
    let snap = store.latest_scan(root).ok()??;
    Some(snap.age_secs())
}
