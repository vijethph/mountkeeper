//! Pure state model: `Event -> update(state) -> view(state)`.
//! Rendering never touches the filesystem; effects are executed by the loop.

use std::collections::HashSet;
use std::path::PathBuf;

use mountkeeper_core::Mount;
use mountkeeper_core::actions::MovePlan;
use mountkeeper_core::scan::{EntryKind, ScanNode, ScanReport};
use mountkeeper_core::store::Operation;

use super::keys::Key;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Mounts,
    Browser,
    Confirm,
    History,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    SizeDesc,
    NameAsc,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub node: ScanNode,
    pub cursor: usize,
}

#[derive(Debug, Clone)]
pub struct ConfirmState {
    pub kind: ConfirmKind,
    pub items: Vec<PathBuf>,
    pub workspace: PathBuf,
    pub typed: String,
    pub large: bool,
    pub warnings: Vec<String>,
    pub plan_summary: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKind {
    Link,
    Move,
}

#[derive(Debug, Clone)]
pub enum Effect {
    Scan {
        mount: Mount,
        resume: bool,
    },
    Link {
        items: Vec<PathBuf>,
        workspace: PathBuf,
    },
    Move {
        items: Vec<PathBuf>,
        workspace: PathBuf,
        link_back: bool,
    },
    LoadHistory,
}

#[derive(Debug, Clone)]
pub enum Event {
    Key(Key),
    ScanFinished(Box<ScanReport>),
    ActionDone(String),
    ActionFailed(String),
    HistoryLoaded(Vec<Operation>),
}

pub struct App {
    pub screen: Screen,
    pub mounts: Vec<Mount>,
    pub mount_cursor: usize,
    pub scan_only: bool,
    pub apparent: bool,
    pub sort: SortMode,
    pub filter: String,
    pub filtering: bool,
    pub frames: Vec<Frame>,
    pub selected: HashSet<PathBuf>,
    pub scanning: Option<String>,
    pub status_msg: String,
    pub cached_note: String,
    pub confirm: Option<ConfirmState>,
    pub history: Vec<Operation>,
    pub history_cursor: usize,
    pub workspace: PathBuf,
    pub should_quit: bool,
    /// Last move plan (for tests / confirm display).
    pub last_move_plan: Option<MovePlan>,
}

impl App {
    pub fn new(mounts: Vec<Mount>, scan_only: bool, workspace: PathBuf) -> Self {
        Self {
            screen: Screen::Mounts,
            mounts,
            mount_cursor: 0,
            scan_only,
            apparent: false,
            sort: SortMode::SizeDesc,
            filter: String::new(),
            filtering: false,
            frames: Vec::new(),
            selected: HashSet::new(),
            scanning: None,
            status_msg: String::new(),
            cached_note: String::new(),
            confirm: None,
            history: Vec::new(),
            history_cursor: 0,
            workspace,
            should_quit: false,
            last_move_plan: None,
        }
    }

    pub fn current_mount(&self) -> Option<&Mount> {
        self.mounts.get(self.mount_cursor)
    }
    pub fn current_frame(&self) -> Option<&Frame> {
        self.frames.last()
    }
    pub fn current_node(&self) -> Option<&ScanNode> {
        self.frames.last().map(|f| &f.node)
    }

    /// Visible (filtered, sorted) children of the current frame.
    pub fn visible_entries(&self) -> Vec<&ScanNode> {
        let Some(frame) = self.frames.last() else {
            return Vec::new();
        };
        let mut v: Vec<&ScanNode> = frame
            .node
            .children
            .iter()
            .filter(|c| {
                self.filter.is_empty()
                    || c.name.to_lowercase().contains(&self.filter.to_lowercase())
            })
            .collect();
        match self.sort {
            SortMode::SizeDesc => {
                if self.apparent {
                    v.sort_by(|a, b| b.total_apparent.cmp(&a.total_apparent));
                } else {
                    v.sort_by(|a, b| b.total_alloc.cmp(&a.total_alloc));
                }
            }
            SortMode::NameAsc => v.sort_by(|a, b| a.name.cmp(&b.name)),
        }
        v
    }

    pub fn selected_entry(&self) -> Option<&ScanNode> {
        let frame = self.frames.last()?;
        let vis = self.visible_entries();
        vis.get(frame.cursor.min(vis.len().saturating_sub(1)))
            .copied()
    }

    fn move_cursor(&mut self, delta: i32) {
        match self.screen {
            Screen::Mounts => {
                if self.mounts.is_empty() {
                    return;
                }
                let n = self.mounts.len() as i32;
                self.mount_cursor = (self.mount_cursor as i32 + delta).clamp(0, n - 1) as usize;
            }
            Screen::Browser => {
                let len = self.visible_len();
                if let Some(frame) = self.frames.last_mut() {
                    if len == 0 {
                        frame.cursor = 0;
                        return;
                    }
                    let cur = frame.cursor as i32 + delta;
                    frame.cursor = cur.clamp(0, len as i32 - 1) as usize;
                }
            }
            Screen::History => {
                if self.history.is_empty() {
                    return;
                }
                let n = self.history.len() as i32;
                self.history_cursor = (self.history_cursor as i32 + delta).clamp(0, n - 1) as usize;
            }
            _ => {}
        }
    }
    fn visible_len(&self) -> usize {
        self.visible_entries().len()
    }

    pub fn update(&mut self, ev: Event) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.screen == Screen::Confirm && self.confirm.is_some() {
            match ev {
                Event::Key(k) => {
                    self.confirm_key(k, &mut effects);
                }
                Event::ActionDone(m) => {
                    self.status_msg = m;
                    self.screen = if self.frames.is_empty() {
                        Screen::Mounts
                    } else {
                        Screen::Browser
                    };
                }
                Event::ActionFailed(m) => {
                    self.status_msg = m;
                    self.screen = Screen::Browser;
                }
                _ => {}
            }
            return effects;
        }
        match ev {
            Event::Key(k) => self.key(k, &mut effects),
            Event::ScanFinished(report) => {
                self.scanning = None;
                let status = match report.status {
                    mountkeeper_core::scan::ScanStatus::Complete => "complete",
                    mountkeeper_core::scan::ScanStatus::Partial => "partial",
                    mountkeeper_core::scan::ScanStatus::Stalled => "stalled",
                };
                self.status_msg = format!("scan {status}: {} entries", report.entries);
                self.frames = vec![Frame {
                    node: report.root,
                    cursor: 0,
                }];
                self.selected.clear();
                self.screen = Screen::Browser;
            }
            Event::ActionDone(m) => self.status_msg = m,
            Event::ActionFailed(m) => self.status_msg = m,
            Event::HistoryLoaded(ops) => {
                self.history = ops;
                self.history_cursor = 0;
            }
        }
        effects
    }

    fn confirm_key(&mut self, k: Key, effects: &mut Vec<Effect>) {
        if self.confirm.is_none() {
            return;
        }
        match k {
            Key::Esc => {
                self.confirm = None;
                self.screen = Screen::Browser;
                self.status_msg = "cancelled".into();
            }
            Key::Backspace => {
                if let Some(c) = self.confirm.as_mut() {
                    c.typed.pop();
                }
            }
            Key::Char(c) => {
                if let Some(cf) = self.confirm.as_mut() {
                    cf.typed.push(c);
                }
            }
            Key::Enter => {
                let conf = self.confirm.clone().unwrap();
                if conf.large {
                    let expect = conf
                        .items
                        .first()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if conf.typed != expect {
                        self.status_msg = format!("type '{expect}' to confirm this large move");
                        return;
                    }
                }
                self.confirm = None;
                self.screen = Screen::Browser;
                self.status_msg = "working…".into();
                match conf.kind {
                    ConfirmKind::Link => effects.push(Effect::Link {
                        items: conf.items,
                        workspace: conf.workspace,
                    }),
                    ConfirmKind::Move => effects.push(Effect::Move {
                        items: conf.items,
                        workspace: conf.workspace,
                        link_back: false,
                    }),
                }
            }
            _ => {}
        }
    }

    fn key(&mut self, k: Key, effects: &mut Vec<Effect>) {
        if self.filtering {
            match k {
                Key::Enter => self.filtering = false,
                Key::Esc => {
                    self.filtering = false;
                    self.filter.clear();
                }
                Key::Backspace => {
                    self.filter.pop();
                }
                Key::Char(c) => self.filter.push(c),
                Key::Space => self.filter.push(' '),
                _ => {}
            }
            return;
        }
        match k {
            Key::Char('q') => {
                if self.screen == Screen::Confirm {
                    // handled above
                } else {
                    self.should_quit = true;
                }
            }
            Key::Char('?') => {
                self.screen = if self.screen == Screen::Help {
                    Screen::Mounts
                } else {
                    Screen::Help
                };
            }
            Key::Char('j') | Key::Down => self.move_cursor(1),
            Key::Char('k') | Key::Up => self.move_cursor(-1),
            Key::Enter => match self.screen {
                Screen::Mounts => {
                    if let Some(m) = self.current_mount().cloned() {
                        self.scanning = Some(m.id.as_str().to_string());
                        self.status_msg = format!("scanning {} …", m.mount_point.display());
                        effects.push(Effect::Scan {
                            mount: m,
                            resume: false,
                        });
                    }
                }
                Screen::Browser => {
                    if let Some(node) = self.selected_entry().cloned()
                        && node.kind == EntryKind::Dir
                    {
                        let max = self.visible_len().saturating_sub(1);
                        if let Some(f) = self.frames.last_mut() {
                            f.cursor = f.cursor.min(max);
                        }
                        self.frames.push(Frame { node, cursor: 0 });
                    }
                }
                _ => {}
            },
            Key::Esc | Key::Char('h') if self.screen == Screen::Browser => {
                self.frames.pop();
                if self.frames.is_empty() {
                    self.screen = Screen::Mounts;
                }
            }
            Key::Char('h') if self.screen == Screen::Mounts => {
                self.screen = Screen::History;
                effects.push(Effect::LoadHistory);
            }
            Key::Char('c') if self.screen == Screen::Browser || self.screen == Screen::Mounts => {
                // continue scan from cached frontier
                let mount = if self.screen == Screen::Mounts {
                    self.current_mount().cloned()
                } else {
                    self.frames.first().and_then(|f| {
                        self.mounts
                            .iter()
                            .find(|m| m.mount_point == f.node.path)
                            .cloned()
                    })
                };
                if let Some(m) = mount {
                    self.scanning = Some(m.id.as_str().to_string());
                    effects.push(Effect::Scan {
                        mount: m,
                        resume: true,
                    });
                } else {
                    self.status_msg = "nothing to continue".into();
                }
            }
            Key::Char('r') => {
                if let Some(m) = self.current_mount().cloned() {
                    self.scanning = Some(m.id.as_str().to_string());
                    effects.push(Effect::Scan {
                        mount: m,
                        resume: false,
                    });
                }
            }
            Key::Char('a') => self.apparent = !self.apparent,
            Key::Char('s') => {
                self.sort = match self.sort {
                    SortMode::SizeDesc => SortMode::NameAsc,
                    SortMode::NameAsc => SortMode::SizeDesc,
                };
            }
            Key::Char('/') => self.filtering = true,
            Key::Space if self.screen == Screen::Browser => {
                if let Some(node) = self.selected_entry().cloned() {
                    if self.selected.contains(&node.path) {
                        self.selected.remove(&node.path);
                    } else {
                        self.selected.insert(node.path.clone());
                    }
                }
            }
            Key::Char('l') | Key::Char('m') if self.screen == Screen::Browser => {
                if self.scan_only {
                    self.status_msg = "[READ-ONLY] scan-only session: actions disabled".into();
                    return;
                }
                let kind = if k == Key::Char('l') {
                    ConfirmKind::Link
                } else {
                    ConfirmKind::Move
                };
                let items = self.action_items();
                if items.is_empty() {
                    self.status_msg = "select an item first (space)".into();
                    return;
                }
                let total_bytes: u64 = {
                    let mut t = 0u64;
                    let paths = self.action_items();
                    if let Some(frame) = self.frames.last() {
                        for c in &frame.node.children {
                            if paths.contains(&c.path) {
                                t += c.total_alloc;
                            }
                        }
                    }
                    t
                };
                self.confirm = Some(ConfirmState {
                    kind,
                    items,
                    workspace: self.workspace.clone(),
                    typed: String::new(),
                    large: total_bytes >= mountkeeper_core::actions::LARGE_MOVE_BYTES,
                    warnings: vec![],
                    plan_summary: Vec::new(),
                });
                self.screen = Screen::Confirm;
            }
            _ => {}
        }
    }

    pub fn action_items(&self) -> Vec<PathBuf> {
        if !self.selected.is_empty() {
            let mut v: Vec<PathBuf> = self.selected.iter().cloned().collect();
            v.sort();
            return v;
        }
        self.selected_entry()
            .map(|n| n.path.clone())
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::keys::Key;

    fn test_app() -> App {
        let m = Mount {
            id: mountkeeper_core::MountId("/mnt/nas".into()),
            server: "nas01".into(),
            export: PathBuf::from("/home"),
            mount_point: PathBuf::from("/mnt/nas"),
            root: PathBuf::from("/"),
            device: "0:1".into(),
            fs_type: "nfs4".into(),
            version: Some("4.2".into()),
            hard: true,
            read_only: false,
        };
        App::new(vec![m], false, PathBuf::from("/scratch/test"))
    }

    #[test]
    fn j_moves_mount_cursor_and_q_quits() {
        let mut app = test_app();
        app.mounts.push(app.mounts[0].clone());
        app.update(Event::Key(Key::Char('j')));
        assert_eq!(app.mount_cursor, 1);
        app.update(Event::Key(Key::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn scan_only_blocks_action_keys() {
        let mut app = test_app();
        app.scan_only = true;
        app.screen = Screen::Browser;
        app.frames = vec![Frame {
            node: mountkeeper_core::scan::ScanNode {
                name: "x".into(),
                path: PathBuf::from("/mnt/nas"),
                kind: EntryKind::Dir,
                own_alloc: 0,
                own_apparent: 0,
                total_alloc: 0,
                total_apparent: 0,
                uid: 0,
                mtime: 0,
                dev: 0,
                ino: 0,
                complete: true,
                skipped_snapshot: false,
                is_boundary: false,
                hardlink_dup: false,
                children: vec![],
            },
            cursor: 0,
        }];
        app.update(Event::Key(Key::Char('l')));
        assert!(app.status_msg.contains("READ-ONLY"));
        assert!(app.confirm.is_none());
    }
}
