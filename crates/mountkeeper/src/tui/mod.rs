//! TUI event loop: terminal guard, poll, run effects, render.
//! State lives in `app`, rendering in `view`; this module only wires I/O.

pub mod app;
pub mod keys;
pub mod theme;
pub mod view;

pub use app::{App, Effect, Event};
pub use view::sanitize;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{self, Event as CrosstermEvent};
use ratatui::backend::CrosstermBackend;

use mountkeeper_core::MountId;
use mountkeeper_core::mounts::{load_all_mounts, load_mounts};
use mountkeeper_core::scan::{RealDirLister, ScanConfig, ScanStatus};
use mountkeeper_core::store::{Store, StoreSession, default_cache_dir, ensure_safe_dir};

use crate::cli::{Cli, Config};

struct TerminalGuard;
impl TerminalGuard {
    fn enter() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
        Ok(Self)
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(
            std::io::stdout(),
            crossterm::terminal::LeaveAlternateScreen,
            crossterm::cursor::Show
        );
    }
}

pub fn run(cli: &Cli, cfg: &Config) -> i32 {
    let mounts = load_mounts().unwrap_or_default();
    let workspace = cfg
        .workspace
        .clone()
        .or_else(|| {
            std::env::var("USER")
                .ok()
                .map(|u| PathBuf::from(format!("/scratch/{u}")))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let mut app = App::new(mounts, cli.scan_only, workspace);

    // restore terminal on panic
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen);
        hook(info);
    }));

    let _guard = match TerminalGuard::enter() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("mountkeeper: cannot enter TUI: {e}");
            return 1;
        }
    };
    let backend = CrosstermBackend::new(std::io::stdout());
    let mut terminal = match ratatui::Terminal::new(backend) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("mountkeeper: {e}");
            return 1;
        }
    };

    let (tx, rx) = crossbeam_channel::unbounded::<Event>();
    let timeout = Duration::from_millis(50);
    let mut exit = 0i32;
    loop {
        if let Err(e) = terminal.draw(|f| view::render(f, &app)) {
            eprintln!("mountkeeper: draw failed: {e}");
            exit = 1;
            break;
        }
        if app.should_quit {
            break;
        }
        // drain scan results
        let mut effects: Vec<Effect> = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            effects.extend(app.update(ev));
        }
        if !effects.is_empty() {
            execute_effects(effects, &mut app, cli, cfg, &tx);
            continue;
        }
        match event::poll(timeout) {
            Ok(true) => match event::read() {
                Ok(CrosstermEvent::Key(key)) => {
                    if key.kind == event::KeyEventKind::Press
                        && let Some(k) = keys::from_crossterm(key.code)
                    {
                        let effs = app.update(Event::Key(k));
                        execute_effects(effs, &mut app, cli, cfg, &tx);
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            },
            Ok(false) => {}
            Err(_) => break,
        }
    }
    exit
}

fn execute_effects(
    effects: Vec<Effect>,
    app: &mut App,
    cli: &Cli,
    cfg: &Config,
    tx: &crossbeam_channel::Sender<Event>,
) {
    for eff in effects {
        match eff {
            Effect::Scan { mount, resume } => {
                let tx2 = tx.clone();
                let root = mount.mount_point.clone();
                let mount_id = mount.id.clone();
                let source = mount.source();
                let concurrency = cli.concurrency.or(cfg.concurrency).unwrap_or(4);
                let excludes = cfg.exclude.clone();
                let no_cache = cli.no_cache;
                let refresh = cli.refresh;
                let timeout_secs = cfg.timeout_secs.unwrap_or(30);
                std::thread::spawn(move || {
                    let report = run_scan_thread(ScanThreadArgs {
                        root,
                        mount_id,
                        source,
                        concurrency,
                        excludes,
                        resume,
                        no_cache,
                        refresh,
                        timeout_secs,
                    });
                    let _ = tx2.send(Event::ScanFinished(Box::new(report)));
                });
            }
            Effect::Link { items, workspace } => {
                let tx2 = tx.clone();
                let scan_only = app.scan_only;
                std::thread::spawn(move || {
                    let (msg, ok) = do_link(&items, &workspace, scan_only);
                    let _ = tx2.send(if ok {
                        Event::ActionDone(msg)
                    } else {
                        Event::ActionFailed(msg)
                    });
                });
            }
            Effect::Move {
                items,
                workspace,
                link_back,
            } => {
                let tx2 = tx.clone();
                let scan_only = app.scan_only;
                std::thread::spawn(move || {
                    let (msg, ok) = do_move(&items, &workspace, scan_only, link_back);
                    let _ = tx2.send(if ok {
                        Event::ActionDone(msg)
                    } else {
                        Event::ActionFailed(msg)
                    });
                });
            }
            Effect::LoadHistory => {
                let ops = crate::cli::open_journal()
                    .ok()
                    .flatten()
                    .and_then(|s| s.list_operations(100).ok())
                    .unwrap_or_default();
                let _ = tx.send(Event::HistoryLoaded(ops));
            }
        }
    }
}

struct ScanThreadArgs {
    root: PathBuf,
    mount_id: MountId,
    source: String,
    concurrency: usize,
    excludes: Vec<String>,
    resume: bool,
    no_cache: bool,
    refresh: bool,
    timeout_secs: u64,
}

fn run_scan_thread(args: ScanThreadArgs) -> mountkeeper_core::scan::ScanReport {
    let ScanThreadArgs {
        root,
        mount_id,
        source,
        concurrency,
        excludes,
        resume,
        no_cache,
        refresh,
        timeout_secs,
    } = args;
    let all = load_all_mounts().unwrap_or_default();
    let boundaries = mountkeeper_core::mounts::boundary_points(&root, &all);
    let mut store: Option<Store> = None;
    let mut seed = None;
    let mut resume_frontier = Vec::new();
    let mut resume_scan_id: Option<i64> = None;
    if !no_cache {
        let cache_dir = default_cache_dir(&all);
        if ensure_safe_dir(&cache_dir).is_ok()
            && let Ok(s) = Store::open_or_rebuild(&cache_dir.join("cache.db"))
        {
            if resume
                && !refresh
                && let Ok(Some(snap)) = s.latest_scan(&root)
                && snap.status != ScanStatus::Complete
            {
                resume_frontier = snap.frontier.clone();
                seed = Some(snap.root.clone());
                resume_scan_id = Some(snap.scan_id);
            }
            store = Some(s);
        }
    }
    let cfg = ScanConfig {
        timeout: std::time::Duration::from_secs(timeout_secs),
        concurrency,
        excludes,
        boundaries,
        resume_frontier,
        ..Default::default()
    };
    let root_clone = root.clone();
    match store.as_mut() {
        Some(s) => {
            let id = resume_scan_id.unwrap_or_else(|| {
                s.create_scan(&source, &root, ScanStatus::Partial)
                    .unwrap_or(0)
            });
            let mut session = StoreSession {
                store: s,
                scan_id: id,
                mount_point: root_clone.clone(),
            };
            let report = mountkeeper_core::scan::scan_seeded(
                mount_id,
                &root,
                cfg,
                Arc::new(RealDirLister),
                Some(&mut session),
                seed,
            );
            let _ = store
                .as_mut()
                .map(|st| st.set_scan_status(id, report.status));
            report
        }
        None => mountkeeper_core::scan::scan_seeded(
            mount_id,
            &root,
            cfg,
            Arc::new(RealDirLister),
            None,
            seed,
        ),
    }
}

fn do_link(items: &[PathBuf], workspace: &std::path::Path, scan_only: bool) -> (String, bool) {
    let session = mountkeeper_core::Session { scan_only };
    let permit = match session.permit() {
        Ok(p) => p,
        Err(e) => return (e.to_string(), false),
    };
    let mounts = load_mounts().unwrap_or_default();
    let plan = match mountkeeper_core::actions::plan_link(items, workspace, &mounts) {
        Ok(p) => p,
        Err(e) => return (e.to_string(), false),
    };
    match crate::cli::open_journal() {
        Ok(journal) => {
            match mountkeeper_core::actions::apply_link(&plan, &permit, journal.as_ref()) {
                Ok(_) => (format!("linked {} item(s)", plan.items.len()), true),
                Err(e) => (e.to_string(), false),
            }
        }
        Err(e) => (e.to_string(), false),
    }
}

fn do_move(
    items: &[PathBuf],
    workspace: &std::path::Path,
    scan_only: bool,
    link_back: bool,
) -> (String, bool) {
    let session = mountkeeper_core::Session { scan_only };
    let permit = match session.permit() {
        Ok(p) => p,
        Err(e) => return (e.to_string(), false),
    };
    let mounts = load_mounts().unwrap_or_default();
    let all = load_all_mounts().unwrap_or_default();
    let plan = match mountkeeper_core::actions::plan_move(items, workspace, &mounts, &all) {
        Ok(p) => p,
        Err(e) => return (e.to_string(), false),
    };
    match crate::cli::open_journal() {
        Ok(journal) => match mountkeeper_core::actions::apply_move_plan(
            &plan,
            &permit,
            journal.as_ref(),
            link_back,
            &mut |_| {},
        ) {
            Ok(_) => (format!("moved {} item(s)", plan.items.len()), true),
            Err(e) => (e.to_string(), false),
        },
        Err(e) => (e.to_string(), false),
    }
}
