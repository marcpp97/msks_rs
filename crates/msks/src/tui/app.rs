//! TUI state and key handling. No I/O here: keys go in, an `Action` comes
//! out and `mod.rs` carries it out.

use super::input::Key;
use std::collections::HashMap;

pub const AGENTS: [&str; 6] = ["claude", "codex", "gemini", "opencode", "copilot", "shell"];
pub const BUTTONS: [&str; 4] = ["start|stop", "exec", "remove", "info"];

/// Tabs of the detail pane.
pub const T_RES: usize = 0;
pub const T_PROC: usize = 1;
pub const T_DISK: usize = 2;
pub const T_LOG: usize = 3;
pub const T_RULES: usize = 4;
pub const T_FS: usize = 5;
pub const TABS: usize = 6;

/// Chart windows in seconds (`w` cycles them).
pub const WINDOWS: [f64; 4] = [300.0, 900.0, 1800.0, 3600.0];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ws {
    pub id: String,
    pub name: String,
    pub status: String,
    pub mode: String,
    pub allow: Vec<String>,
    /// (host path, guest path, mode)
    pub mounts: Vec<(String, String, String)>,
    pub cpus: u64,
    pub mem_mib: u64,
    pub root_mib: u64,
    pub home_mib: u64,
}

impl Ws {
    pub fn running(&self) -> bool {
        matches!(self.status.as_str(), "running" | "active" | "starting")
    }
    /// The agent is the first word of the name sbx-style (`claude-myproj`).
    pub fn status_word(&self) -> &str {
        match self.status.as_str() {
            "active" => "running",
            s => s,
        }
    }
    pub fn agent(&self) -> String {
        let first = self.name.split('-').next().unwrap_or("");
        if AGENTS.contains(&first) {
            first.into()
        } else {
            "-".into()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stat {
    pub rss_bytes: u64,
    pub cpu_seconds: f64,
    pub uptime_seconds: f64,
    pub disk_bytes: u64,
    /// Percent of one CPU since the previous sample.
    pub cpu_pct: Option<f64>,
}

/// Samples are `[time, rss bytes, cpu percent of one core, disk bytes]`.
pub type Sample = [f64; 4];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Host {
    pub cpus: u64,
    pub load1: f64,
    pub mem_total: u64,
    pub mem_available: u64,
    pub disk_total: u64,
    pub disk_free: u64,
    /// `[time, cpu percent of the host, ram used, disk free]`
    pub samples: Vec<Sample>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u64,
    pub cpu_pct: f64,
    pub rss_bytes: u64,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiskInfo {
    /// (label, used bytes, max bytes, shared)
    pub host: Vec<(String, u64, u64, bool)>,
    /// (mount, used, total)
    pub fs: Vec<(String, u64, u64)>,
    pub dirs: Vec<(String, u64)>,
    pub guest_error: Option<String>,
}

/// Something fetched from a guest for one workspace.
#[derive(Clone, Debug, PartialEq)]
pub enum Fetch<T> {
    None,
    Loading,
    Ready(T),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Allowed,
    Blocked,
    Pending,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogRow {
    pub host: String,
    pub hits: usize,
    pub last: f64,
    pub verdict: Verdict,
    /// Id of the newest held request for this host, if it is pending.
    pub pending_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub id: String,
    pub action: String,
    pub rule: String,
    pub workspace: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Cards,
    Detail,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Prompt {
    /// Host to allow in the selected workspace's list.
    AllowHost,
    GlobalAllow,
    GlobalDeny,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Normal,
    Confirm(String),
    Prompt(Prompt, String),
    Create(Create),
    Global,
    /// A child runs quietly; the text says what for.
    Busy(String),
    /// Output of a command, shown in a box.
    Text(String, Vec<String>),
    /// Whole-host totals and the ranking of workspaces.
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rank {
    Cpu,
    Ram,
    Disk,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Create {
    pub agent: usize,
    pub dir: String,
    pub name: String,
    pub field: usize,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    Refresh,
    /// Run `msks <args>` with the terminal, then come back.
    Child(Vec<String>),
    /// Run `msks <args>` quietly and show its output in a box.
    Show(Vec<String>),
    /// `msks run <agent> <dir> [--name n]`: create quietly, then open the agent.
    Create(Vec<String>),
    Start(String),
    Stop(String),
    Remove(String),
    AllowHost {
        ws: String,
        host: String,
        pending: Option<String>,
    },
    BlockHost {
        ws: String,
        host: String,
    },
    RemoveFromList {
        ws: String,
        host: String,
    },
    GlobalRule {
        action: &'static str,
        rule: String,
    },
    DeleteRule(String),
}

pub struct App {
    pub wss: Vec<Ws>,
    pub stats: HashMap<String, Stat>,
    /// History of the running workspaces, by id.
    pub hist: HashMap<String, Vec<Sample>>,
    pub host: Option<Host>,
    /// The daemon's clock at the last history fetch.
    pub hist_now: f64,
    pub window: usize,
    pub procs: (String, Fetch<Vec<Proc>>),
    pub disk: (String, Fetch<DiskInfo>),
    /// Sort the processes by memory instead of CPU.
    pub by_mem: bool,
    pub rank: Rank,
    pub rank_sel: usize,
    pub line_sel: usize,
    /// A refresh of the guest tab was asked for (`r`).
    pub fetch_now: bool,
    pub sel: usize,
    /// Focused card button; `None` = the card itself (Enter opens the agent).
    pub btn: Option<usize>,
    pub focus: Focus,
    pub tab: usize,
    pub log: Vec<LogRow>,
    pub log_sel: usize,
    pub rule_sel: usize,
    pub global: Vec<Rule>,
    pub global_sel: usize,
    pub mode: Mode,
    pub msg: String,
    /// Whether this user may manage the global network rules (operator).
    pub operator: bool,
    pub spin: usize,
    pub cwd: String,
    pub version: String,
    pub cols: u16,
    pub rows: u16,
    /// First card showing in the left pane.
    pub scroll: usize,
}

impl App {
    pub fn new(cwd: String) -> Self {
        App {
            wss: vec![],
            spin: 0,
            stats: HashMap::new(),
            hist: HashMap::new(),
            host: None,
            hist_now: 0.0,
            window: 1,
            procs: (String::new(), Fetch::None),
            disk: (String::new(), Fetch::None),
            by_mem: false,
            rank: Rank::Cpu,
            rank_sel: 0,
            line_sel: 0,
            fetch_now: false,
            sel: 0,
            btn: None,
            focus: Focus::Cards,
            tab: T_RES,
            log: vec![],
            log_sel: 0,
            rule_sel: 0,
            global: vec![],
            global_sel: 0,
            mode: Mode::Normal,
            msg: String::new(),
            operator: true,
            cwd,
            version: env!("CARGO_PKG_VERSION").into(),
            cols: 80,
            rows: 24,
            scroll: 0,
        }
    }

    /// Record the terminal size and scroll so the selected card is visible.
    pub fn layout(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
        let per = super::view::cards_visible(rows).max(1);
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if self.sel >= self.scroll + per {
            self.scroll = self.sel + 1 - per;
        }
        self.scroll = self.scroll.min(self.wss.len().saturating_sub(per));
    }

    pub fn current(&self) -> Option<&Ws> {
        self.wss.get(self.sel)
    }

    /// Rows in the list of the detail tab that is showing.
    pub fn detail_len(&self) -> usize {
        match self.tab {
            T_LOG => self.log.len(),
            T_RULES => self.current().map_or(0, |w| w.allow.len()),
            T_FS => self.current().map_or(0, |w| w.mounts.len()),
            T_PROC => match &self.procs.1 {
                Fetch::Ready(p) => p.len(),
                _ => 0,
            },
            T_DISK => match &self.disk.1 {
                Fetch::Ready(d) => d.dirs.len(),
                _ => 0,
            },
            _ => 0,
        }
    }

    pub fn set_workspaces(&mut self, mut v: Vec<Ws>) {
        let keep = self.current().map(|w| w.id.clone());
        v.sort_by(|a, b| a.name.cmp(&b.name));
        self.wss = v;
        if let Some(i) = keep.and_then(|id| self.wss.iter().position(|w| w.id == id)) {
            self.sel = i;
        }
        self.sel = self.sel.min(self.wss.len().saturating_sub(1));
    }

    pub fn set_log(&mut self, v: Vec<LogRow>) {
        self.log = v;
        self.log_sel = self.log_sel.min(self.log.len().saturating_sub(1));
    }

    fn select(&mut self, i: usize) {
        if i != self.sel {
            self.sel = i;
            self.log.clear();
            self.log_sel = 0;
            self.rule_sel = 0;
            self.line_sel = 0;
        }
    }

    pub fn key(&mut self, k: Key) -> Action {
        self.msg.clear();
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.normal(k),
            Mode::Confirm(id) => match k {
                Key::Char('y') | Key::Enter => Action::Remove(id),
                _ => Action::None,
            },
            Mode::Prompt(p, t) => self.prompt(p, t, k),
            Mode::Create(c) => self.create(c, k),
            Mode::Global => self.global_key(k),
            Mode::Host => self.host_key(k),
            Mode::Busy(t) => {
                self.mode = Mode::Busy(t);
                Action::None
            }
            Mode::Text(..) => Action::None,
        }
    }

    fn normal(&mut self, k: Key) -> Action {
        let n = self.wss.len();
        let last = n.saturating_sub(1);
        match k {
            Key::Ctrl('c') => return Action::Quit,
            Key::Ctrl('s') => return Action::Show(vec!["diagnose".into()]),
            Key::Char('q') => return Action::Quit,
            Key::Char('c') => {
                self.mode = Mode::Create(Create {
                    agent: 0,
                    dir: self.cwd.clone(),
                    name: String::new(),
                    field: 0,
                });
            }
            Key::Char('n') if !self.operator => {
                self.msg = "global network rules are for the operator (root)".into();
            }
            Key::Char('n') => {
                self.mode = Mode::Global;
                return Action::Refresh;
            }
            Key::Char('o') => {
                self.mode = Mode::Host;
                self.rank_sel = self.sel;
                return Action::Refresh;
            }
            Key::Tab | Key::BackTab => {
                self.focus = if self.focus == Focus::Cards {
                    Focus::Detail
                } else {
                    Focus::Cards
                };
            }
            Key::WheelUp => return self.normal(Key::Up),
            Key::WheelDown => return self.normal(Key::Down),
            Key::Click(x, y) => return self.click(x, y),
            _ => {}
        }
        if self.focus == Focus::Cards {
            match k {
                Key::Up | Key::Char('k') => {
                    self.btn = None;
                    self.select(self.sel.saturating_sub(1));
                }
                Key::Down | Key::Char('j') => {
                    self.btn = None;
                    self.select((self.sel + 1).min(last));
                }
                Key::Right | Key::Char('l') => {
                    self.btn = Some(self.btn.map_or(0, |b| (b + 1).min(BUTTONS.len() - 1)));
                }
                Key::Left | Key::Char('h') => {
                    self.btn = match self.btn {
                        Some(0) | None => None,
                        Some(b) => Some(b - 1),
                    };
                }
                Key::Enter => return self.press(self.btn),
                Key::Char('s') => return self.press(Some(0)),
                Key::Char('e') => return self.press(Some(1)),
                Key::Char('r') => return self.press(Some(2)),
                Key::Char('i') => return self.press(Some(3)),
                _ => {}
            }
        } else {
            self.detail_key(k);
            return self.detail_action(k);
        }
        Action::None
    }

    /// A card button (or the card itself) was activated.
    pub fn press(&mut self, b: Option<usize>) -> Action {
        let Some(w) = self.current().cloned() else {
            return Action::None;
        };
        match b {
            None => {
                if w.running() {
                    Action::Child(vec!["agent".into(), w.name])
                } else {
                    self.msg = "stopped: press s to start it".into();
                    Action::None
                }
            }
            Some(0) if w.running() => Action::Stop(w.name),
            Some(0) => Action::Start(w.name),
            Some(1) if w.running() => Action::Child(vec!["shell".into(), w.name, "-t".into()]),
            Some(1) => {
                self.msg = "stopped: press s to start it".into();
                Action::None
            }
            Some(2) => {
                self.mode = Mode::Confirm(w.name);
                Action::None
            }
            Some(_) => Action::Show(vec!["inspect".into(), w.name]),
        }
    }

    /// Cards are `card_h` rows tall starting at `TOP`; the button row is the
    /// last line inside the box. A click on the right pane picks a tab.
    fn click(&mut self, x: u16, y: u16) -> Action {
        let (lw, rw) = super::view::pane_widths(self.cols);
        if y < super::view::TOP {
            return Action::None;
        }
        if x >= lw {
            if y == super::view::TOP + 1
                && let Some(t) = super::view::tab_at(self, x, lw, rw)
            {
                self.tab = t;
                self.focus = Focus::Detail;
                self.fetch_now = true;
            }
            return Action::None;
        }
        let ch = super::view::card_h(self.rows) as usize;
        let rel = (y - super::view::TOP) as usize;
        let i = self.scroll + rel / ch;
        if i >= self.wss.len() {
            return Action::None;
        }
        self.select(i);
        self.focus = Focus::Cards;
        if rel % ch == ch - 2 {
            let running = self.wss[i].running();
            return match super::view::button_at(x, running) {
                Some(b) => self.press(Some(b)),
                None => Action::None,
            };
        }
        self.btn = None;
        Action::None
    }

    fn detail_key(&mut self, k: Key) {
        let n = self.detail_len();
        let before = self.tab;
        let sel = match self.tab {
            T_LOG => &mut self.log_sel,
            T_RULES | T_FS => &mut self.rule_sel,
            _ => &mut self.line_sel,
        };
        match k {
            Key::Up | Key::Char('k') => *sel = sel.saturating_sub(1),
            Key::Down | Key::Char('j') => *sel = (*sel + 1).min(n.saturating_sub(1)),
            Key::PageUp => *sel = sel.saturating_sub(10),
            Key::PageDown => *sel = (*sel + 10).min(n.saturating_sub(1)),
            Key::Home => *sel = 0,
            Key::End => *sel = n.saturating_sub(1),
            Key::Left | Key::Char('h') => self.tab = (self.tab + TABS - 1) % TABS,
            Key::Right | Key::Char('l') => self.tab = (self.tab + 1) % TABS,
            Key::Char(c @ '1'..='6') => self.tab = c as usize - '1' as usize,
            Key::Char('w') if self.tab == T_RES => self.window = (self.window + 1) % WINDOWS.len(),
            Key::Char('s') if self.tab == T_PROC => self.by_mem = !self.by_mem,
            Key::Char('r') if matches!(self.tab, T_PROC | T_DISK) => self.fetch_now = true,
            _ => {}
        }
        if self.tab != before {
            self.line_sel = 0;
            self.fetch_now = true;
        }
    }

    /// The window being charted, in seconds.
    pub fn window_secs(&self) -> f64 {
        WINDOWS[self.window % WINDOWS.len()]
    }

    fn host_key(&mut self, k: Key) -> Action {
        self.mode = Mode::Host;
        let n = self.wss.len();
        match k {
            Key::Esc | Key::Char('q') | Key::Char('o') => self.mode = Mode::Normal,
            Key::Ctrl('c') => return Action::Quit,
            Key::Up | Key::Char('k') => self.rank_sel = self.rank_sel.saturating_sub(1),
            Key::Down | Key::Char('j') => {
                self.rank_sel = (self.rank_sel + 1).min(n.saturating_sub(1))
            }
            Key::Tab | Key::Right | Key::Char('l') => {
                self.rank = match self.rank {
                    Rank::Cpu => Rank::Ram,
                    Rank::Ram => Rank::Disk,
                    Rank::Disk => Rank::Cpu,
                }
            }
            Key::BackTab | Key::Left | Key::Char('h') => {
                self.rank = match self.rank {
                    Rank::Cpu => Rank::Disk,
                    Rank::Ram => Rank::Cpu,
                    Rank::Disk => Rank::Ram,
                }
            }
            Key::Char('c') => self.rank = Rank::Cpu,
            Key::Char('m') => self.rank = Rank::Ram,
            Key::Char('d') => self.rank = Rank::Disk,
            Key::Enter => {
                let order = self.ranking();
                if let Some(id) = order.get(self.rank_sel)
                    && let Some(i) = self.wss.iter().position(|w| w.id == *id)
                {
                    self.select(i);
                    self.tab = T_RES;
                    self.focus = Focus::Detail;
                    self.mode = Mode::Normal;
                }
            }
            _ => {}
        }
        Action::None
    }

    /// Workspace ids, biggest consumer first.
    pub fn ranking(&self) -> Vec<String> {
        let key = |w: &Ws| -> f64 {
            let st = self.stats.get(&w.id);
            match self.rank {
                Rank::Cpu => st.and_then(|s| s.cpu_pct).unwrap_or(0.0),
                Rank::Ram => st.map_or(0.0, |s| s.rss_bytes as f64),
                Rank::Disk => st.map_or(0.0, |s| s.disk_bytes as f64),
            }
        };
        let mut v: Vec<&Ws> = self.wss.iter().collect();
        v.sort_by(|a, b| key(b).total_cmp(&key(a)).then(a.name.cmp(&b.name)));
        v.into_iter().map(|w| w.id.clone()).collect()
    }

    fn detail_action(&mut self, k: Key) -> Action {
        let Some(w) = self.current().cloned() else {
            return Action::None;
        };
        match (self.tab, k) {
            (T_LOG, Key::Char('a')) | (T_LOG, Key::Enter) => match self.log.get(self.log_sel) {
                Some(r) => {
                    if w.mode == "allow" {
                        self.msg = "this workspace's network is open: nothing to allow".into();
                        return Action::None;
                    }
                    Action::AllowHost {
                        ws: w.id,
                        host: r.host.clone(),
                        pending: r.pending_id.clone(),
                    }
                }
                None => Action::None,
            },
            (T_LOG, Key::Char('b')) => match self.log.get(self.log_sel) {
                Some(r) => Action::BlockHost {
                    ws: w.id,
                    host: r.host.clone(),
                },
                None => Action::None,
            },
            (T_RULES, Key::Char('a')) => {
                self.mode = Mode::Prompt(Prompt::AllowHost, String::new());
                Action::None
            }
            (T_RULES, Key::Char('d')) | (T_RULES, Key::Delete) => {
                match w.allow.get(self.rule_sel) {
                    Some(h) => Action::RemoveFromList {
                        ws: w.id,
                        host: h.clone(),
                    },
                    None => Action::None,
                }
            }
            _ => Action::None,
        }
    }

    fn prompt(&mut self, p: Prompt, mut t: String, k: Key) -> Action {
        match k {
            Key::Esc | Key::Ctrl('c') => {
                if p != Prompt::AllowHost {
                    self.mode = Mode::Global;
                }
                Action::None
            }
            Key::Enter => {
                let host = t.trim().to_string();
                if p != Prompt::AllowHost {
                    self.mode = Mode::Global;
                }
                if host.is_empty() {
                    return Action::None;
                }
                match p {
                    Prompt::AllowHost => match self.current() {
                        Some(w) => Action::AllowHost {
                            ws: w.id.clone(),
                            host,
                            pending: None,
                        },
                        None => Action::None,
                    },
                    Prompt::GlobalAllow => Action::GlobalRule {
                        action: "allow",
                        rule: host,
                    },
                    Prompt::GlobalDeny => Action::GlobalRule {
                        action: "deny",
                        rule: host,
                    },
                }
            }
            Key::Backspace => {
                t.pop();
                self.mode = Mode::Prompt(p, t);
                Action::None
            }
            Key::Char(c) => {
                t.push(c);
                self.mode = Mode::Prompt(p, t);
                Action::None
            }
            _ => {
                self.mode = Mode::Prompt(p, t);
                Action::None
            }
        }
    }

    fn global_key(&mut self, k: Key) -> Action {
        self.mode = Mode::Global;
        let n = self.global.len();
        match k {
            Key::Esc | Key::Char('q') | Key::Char('n') => self.mode = Mode::Normal,
            Key::Ctrl('c') => return Action::Quit,
            Key::Up | Key::Char('k') => self.global_sel = self.global_sel.saturating_sub(1),
            Key::Down | Key::Char('j') => {
                self.global_sel = (self.global_sel + 1).min(n.saturating_sub(1))
            }
            Key::Char('a') => self.mode = Mode::Prompt(Prompt::GlobalAllow, String::new()),
            Key::Char('b') => self.mode = Mode::Prompt(Prompt::GlobalDeny, String::new()),
            Key::Char('d') | Key::Delete => {
                if let Some(r) = self.global.get(self.global_sel) {
                    return Action::DeleteRule(r.id.clone());
                }
            }
            _ => {}
        }
        Action::None
    }

    fn create(&mut self, mut c: Create, k: Key) -> Action {
        let fields = 3;
        match k {
            Key::Esc | Key::Ctrl('c') => return Action::None,
            Key::Tab | Key::Down => c.field = (c.field + 1) % fields,
            Key::BackTab | Key::Up => c.field = (c.field + fields - 1) % fields,
            Key::Left if c.field == 0 => c.agent = (c.agent + AGENTS.len() - 1) % AGENTS.len(),
            Key::Right if c.field == 0 => c.agent = (c.agent + 1) % AGENTS.len(),
            Key::Enter => {
                let dir = if c.dir.trim().is_empty() {
                    self.cwd.clone()
                } else {
                    c.dir.trim().to_string()
                };
                let mut a = vec!["run".to_string(), AGENTS[c.agent].to_string(), dir];
                if !c.name.trim().is_empty() {
                    a.push("--name".into());
                    a.push(c.name.trim().to_string());
                }
                return Action::Create(a);
            }
            Key::Backspace => {
                match c.field {
                    1 => c.dir.pop(),
                    2 => c.name.pop(),
                    _ => None,
                };
            }
            Key::Char(ch) => match c.field {
                1 => c.dir.push(ch),
                2 => c.name.push(ch),
                _ => {}
            },
            _ => {}
        }
        self.mode = Mode::Create(c);
        Action::None
    }
}
