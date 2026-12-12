//! What the window shows and what the keys do. Knows nothing about Wayland or pixels.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::bus::{Loaded, Msg, Tx};
use crate::config::Config;
use crate::edit::Line;
use crate::fuse::Mount;
use crate::i18n::{Strings, fill};
use crate::listing::{Listing, Matcher, Sort, SortKey, read_dir, sorted, visible};
use crate::loc::{Loc, SmbLoc, home, xdg};
use crate::ops::{Action, Job, Ops};
use crate::smb::{Login, Smb, Watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Tab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F1,
}

pub enum Mode {
    Normal,
    Prompt(Prompt, Line),
    Confirm(Vec<Loc>),
    Help,
    Marks,
}

pub enum Prompt {
    Command,
    Search { forward: bool, origin: usize },
    Filter,
    Rename(Loc),
    Create,
    User(SmbLoc),
    Password(SmbLoc, String),
}

/// What the app wants from the window.
pub enum Request {
    Quit,
    /// Offer `clip` to other programs.
    OfferClip,
    ReadClipboard,
}

pub enum Clip {
    Files { locs: Vec<Loc>, cut: bool },
    Text(String),
}

struct Cached {
    loc: Loc,
    listing: Arc<Listing>,
    order: Arc<Vec<u32>>,
    sort: Sort,
}

const CACHE_DIRS: usize = 64;
const CACHE_ENTRIES: usize = 4_000_000;

pub struct App {
    pub t: &'static Strings,
    tx: Tx,
    smb: Smb,
    ops: Ops,
    pub mount: Mount,
    inotify: Inotify,
    _smb_watch: Option<Watch>,

    pub loc: Loc,
    pub listing: Arc<Listing>,
    order: Arc<Vec<u32>>,
    /// The entries shown, in order.
    pub view: Vec<u32>,
    pub cursor: usize,
    pub top: usize,
    /// How many entries fit in the window.
    pub rows: usize,
    pub sort: Sort,
    pub hidden: bool,
    pub filter: String,
    pub search: Option<Matcher>,
    search_forward: bool,

    selected: Vec<bool>,
    pub selected_count: usize,
    pub visual: Option<usize>,

    /// Waiting for a listing with nothing to show yet.
    pub loading: bool,
    /// Whether all of the directory has been read.
    pub complete: bool,
    ticket: Arc<AtomicU64>,
    refreshing: bool,
    load_started: Instant,
    load_time: Duration,
    reload_at: Option<Instant>,
    prefetch_at: Option<Instant>,
    focus: Option<Vec<u8>>,
    came_from: Option<Loc>,
    back: Vec<Loc>,
    forward: Vec<Loc>,
    cursors: HashMap<Loc, Vec<u8>>,
    cache: Vec<Cached>,
    /// Sizes and times of rows on the screen, shown until a reload has read them again.
    stale_meta: HashMap<Vec<u8>, (u64, i64)>,
    meta_asked: (usize, usize, usize),

    pub mode: Mode,
    pub pending: String,
    count: usize,
    completion: Option<(Vec<String>, usize)>,
    pub message: Option<(String, bool)>,
    pub jobs: Vec<Arc<Job>>,
    pub clip: Option<Clip>,
    pub marks: Vec<(char, Loc)>,
    pub requests: Vec<Request>,
}

impl App {
    pub fn new(config: &Config, start: Loc, focus: Option<Vec<u8>>, t: &'static Strings, tx: Tx) -> App {
        let smb = Smb::new(&config.smb);
        let mut app = App {
            t,
            ops: Ops { smb: smb.clone(), tx: tx.clone(), t },
            mount: Mount::new(smb.clone()),
            tx,
            smb,
            inotify: Inotify::new(),
            _smb_watch: None,
            loc: start.clone(),
            listing: Arc::default(),
            order: Arc::default(),
            view: vec![],
            cursor: 0,
            top: 0,
            rows: 1,
            sort: config.sort,
            hidden: config.hidden,
            filter: String::new(),
            search: None,
            search_forward: true,
            selected: vec![],
            selected_count: 0,
            visual: None,
            loading: true,
            complete: false,
            ticket: Arc::default(),
            refreshing: false,
            load_started: Instant::now(),
            load_time: Duration::ZERO,
            reload_at: None,
            prefetch_at: None,
            focus: None,
            came_from: None,
            back: vec![],
            forward: vec![],
            cursors: HashMap::new(),
            cache: vec![],
            stale_meta: HashMap::new(),
            meta_asked: (0, 0, 0),
            mode: Mode::Normal,
            pending: String::new(),
            count: 0,
            completion: None,
            message: None,
            jobs: vec![],
            clip: None,
            marks: load_marks(),
            requests: vec![],
        };
        app.enter(start, focus);
        app
    }

    // ---- moving between directories ----

    pub fn go(&mut self, to: Loc, focus: Option<Vec<u8>>) {
        if to == self.loc {
            self.focus = focus;
            return self.reload();
        }
        self.back.push(self.loc.clone());
        self.forward.clear();
        self.enter(to, focus);
    }

    fn history(&mut self, forward: bool) {
        let (from, to) =
            if forward { (&mut self.forward, &mut self.back) } else { (&mut self.back, &mut self.forward) };
        if let Some(loc) = from.pop() {
            to.push(self.loc.clone());
            self.enter(loc, None);
        }
    }

    fn enter(&mut self, to: Loc, focus: Option<Vec<u8>>) {
        self.remember();
        if !self.loading {
            self.came_from = Some(self.loc.clone()).filter(|l| *l != to);
        }
        self.focus = focus.or_else(|| self.cursors.get(&to).cloned());
        self.loc = to;
        self.filter.clear();
        self.visual = None;
        self.message = None;
        self.reload_at = None;
        self.prefetch_at = None;
        self.stale_meta.clear();
        self.listing = Arc::default();
        self.order = Arc::default();
        self.view.clear();
        self.clear_selection();
        (self.cursor, self.top) = (0, 0);
        self.loading = true;
        self.complete = false;
        if let Some(i) = self.cache.iter().position(|c| c.loc == self.loc) {
            let c = self.cache.remove(i);
            let focus = self.focus.clone();
            let sort = c.sort;
            self.show(c.listing.clone(), c.order.clone());
            self.focus = focus;
            self.cache.push(c);
            self.loading = false;
            self.complete = true;
            if sort != self.sort {
                self.resort();
            }
        }
        self._smb_watch = None;
        self.load(false);
    }

    /// Keeps the current listing and cursor for coming back.
    fn remember(&mut self) {
        if self.loading {
            return;
        }
        if let Some(&i) = self.view.get(self.cursor) {
            self.cursors.insert(self.loc.clone(), self.listing.name(i).to_vec());
        }
        if !self.complete {
            return;
        }
        let current =
            Cached { loc: self.loc.clone(), listing: self.listing.clone(), order: self.order.clone(), sort: self.sort };
        self.keep(current);
    }

    fn keep(&mut self, c: Cached) {
        self.cache.retain(|o| o.loc != c.loc);
        self.cache.push(c);
        while self.cache.len() > 1
            && (self.cache.len() > CACHE_DIRS
                || self.cache.iter().map(|c| c.listing.len()).sum::<usize>() > CACHE_ENTRIES)
        {
            self.cache.remove(0);
        }
    }

    pub fn reload(&mut self) {
        self.load(true);
    }

    fn load(&mut self, refreshing: bool) {
        self.reload_at = None;
        self.refreshing = refreshing;
        self.load_started = Instant::now();
        let ticket = self.ticket.fetch_add(1, SeqCst) + 1;
        match self.loc.clone() {
            Loc::Local(path) => {
                let (tx, t, sort, hidden) = (self.tx.clone(), self.t, self.sort, self.hidden);
                let (current, inotify) = (self.ticket.clone(), self.inotify.clone());
                std::thread::spawn(move || {
                    let wanted = || current.load(SeqCst) == ticket;
                    let before = modified(&path);
                    load_local(path.clone(), ticket, &wanted, sort, hidden, &tx, t);
                    // Only now, because the kernel takes its time to start watching a large
                    // directory. What happened in between shows in the directory's own time.
                    inotify.watch(&path, &wanted);
                    if modified(&path) != before && wanted() {
                        tx.send(Msg::Changed(Loc::Local(path)));
                    }
                });
            }
            Loc::Smb(at) => self.smb.load(at, ticket, self.sort, self.tx.clone(), self.t),
        }
    }

    fn resort(&mut self) {
        let (listing, sort, tx) = (self.listing.clone(), self.sort, self.tx.clone());
        std::thread::spawn(move || {
            let order = sorted(&listing, sort);
            tx.send(Msg::Sorted { listing, order, sort });
        });
    }

    /// Replaces the listing, keeping the cursor and the selection on the same names.
    fn show(&mut self, listing: Arc<Listing>, order: Arc<Vec<u32>>) {
        let old = std::mem::replace(&mut self.listing, listing);
        self.order = order;
        for &i in self.view.iter().skip(self.top).take(self.rows) {
            if let Some(m) = old.meta(i) {
                self.stale_meta.insert(old.name(i).to_vec(), m);
            }
        }
        let same = old.same_names(&self.listing);
        if self.selected_count > 0 && !same {
            let names: HashSet<&[u8]> =
                (0..old.len() as u32).filter(|&i| self.selected[i as usize]).map(|i| old.name(i)).collect();
            self.selected = (0..self.listing.len() as u32).map(|i| names.contains(self.listing.name(i))).collect();
            self.selected_count = self.selected.iter().filter(|s| **s).count();
        } else if self.selected_count == 0 {
            self.selected = vec![false; self.listing.len()];
        }
        let at = self.view.get(self.cursor).filter(|_| self.cursor > 0).map(|&i| old.name(i).to_vec());
        self.refilter(at);
    }

    /// Rebuilds the view and puts the cursor on `name`, or leaves it where it is.
    fn refilter(&mut self, name: Option<Vec<u8>>) {
        let offset = self.cursor.saturating_sub(self.top);
        self.view = visible(&self.listing, &self.order, self.hidden, &self.filter);
        let row = |n: &Vec<u8>| self.listing.find(n).and_then(|i| self.view.iter().position(|&v| v == i));
        let focused = self.focus.as_ref().and_then(row);
        let found = focused.or_else(|| name.as_ref().and_then(row));
        if focused.is_some() {
            self.focus = None;
        }
        self.cursor = found.unwrap_or(self.cursor);
        self.meta_asked = (0, 0, 0);
        self.top = self.cursor.saturating_sub(offset);
        if let Some(a) = &mut self.visual {
            *a = (*a).min(self.view.len().saturating_sub(1));
        }
        self.scroll();
    }

    /// Clamps the cursor and scrolls just enough to show it, with some context around it.
    pub fn scroll(&mut self) {
        self.cursor = self.cursor.min(self.view.len().saturating_sub(1));
        let margin = 3.min(self.rows.saturating_sub(1) / 2);
        let last_top = self.view.len().saturating_sub(self.rows);
        let lowest = (self.cursor + margin + 1).saturating_sub(self.rows);
        self.top = self.top.max(lowest).min(self.cursor.saturating_sub(margin)).min(last_top);
    }

    // ---- messages ----

    pub fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Redraw => {}
            Msg::Loaded(l) => self.loaded(l),
            Msg::Sorted { listing, order, sort } => {
                if Arc::ptr_eq(&listing, &self.listing) && sort == self.sort {
                    self.order = Arc::new(order);
                    let at = self.current_name();
                    self.refilter(at);
                }
            }
            Msg::LoadFailed { loc, ticket, error, gone } => {
                if ticket != self.ticket.load(SeqCst) || loc != self.loc {
                    return;
                }
                self.loading = false;
                // A directory that cannot be shown is left again: towards where we came from,
                // or upwards if it was deleted while we were in it.
                let next = if self.refreshing && gone { loc.parent() } else { self.came_from.take().or(loc.parent()) };
                if let (Some(next), true) = (next, !self.refreshing || gone) {
                    self.back.retain(|l| *l != loc);
                    if self.back.last() == Some(&next) {
                        self.back.pop();
                    }
                    self.view.clear();
                    self.cache.retain(|c| c.loc != loc);
                    self.loading = true;
                    self.enter(next, None);
                }
                self.message = Some((error, true));
            }
            Msg::Login { at, ticket, failed } => {
                if ticket != self.ticket.load(SeqCst) {
                    return;
                }
                self.message = failed.then(|| (self.t.auth_failed.into(), true));
                self.mode = if at.user.is_empty() {
                    let tried = self.smb.login(&at).map(|l| l.user);
                    let user = tried.unwrap_or_else(|| std::env::var("USER").unwrap_or_default());
                    Mode::Prompt(Prompt::User(at), Line::new(user))
                } else {
                    let user = at.user.clone();
                    Mode::Prompt(Prompt::Password(at, user), Line::default())
                };
            }
            Msg::Changed(loc) => {
                if loc == self.loc && self.reload_at.is_none() {
                    // Never spend more than a tenth of the time on reloading.
                    let wait = Duration::from_millis(50).max(self.load_time * 10);
                    self.reload_at = Some(Instant::now() + wait);
                }
            }
            Msg::Done { text, error, focus, touched } => {
                self.jobs.retain(|j| !j.finished.load(SeqCst));
                if !text.is_empty() {
                    self.message = Some((text, error));
                }
                self.cache.retain(|c| !touched.contains(&c.loc));
                if touched.contains(&self.loc) {
                    if let Some((dir, name)) = focus
                        && dir == self.loc
                    {
                        self.focus = Some(name);
                    }
                    self.reload();
                }
            }
            Msg::Pasted(text) => self.paste_text(&text),
        }
    }

    fn loaded(&mut self, l: Loaded) {
        if l.ticket == 0 {
            // Read ahead of need.
            if l.complete && l.loc != self.loc {
                self.keep(Cached { loc: l.loc, listing: l.listing, order: Arc::new(l.order), sort: l.sort });
            }
            return;
        }
        if l.ticket != self.ticket.load(SeqCst) || l.loc != self.loc {
            return;
        }
        // While something complete is on the screen, a half-read listing would be a step back.
        if !l.complete && self.complete {
            return;
        }
        let first = self.loading;
        self.loading = false;
        self.complete = l.complete;
        self.show(l.listing, Arc::new(l.order));
        if l.sort != self.sort {
            self.resort();
        }
        if l.complete {
            self.focus = None;
            self.came_from = None;
            self.load_time = self.load_started.elapsed();
            if let Loc::Smb(at) = &self.loc
                && self._smb_watch.is_none()
            {
                self._smb_watch = self.smb.watch(at.clone(), self.tx.clone());
            }
        }
        if first {
            self.cursor_moved();
        }
    }

    pub fn load_started(&self) -> Instant {
        self.load_started
    }

    // ---- time ----

    pub fn deadline(&self) -> Option<Instant> {
        let job = (!self.jobs.is_empty()).then(|| Instant::now() + Duration::from_millis(100));
        [self.reload_at, self.prefetch_at, job].into_iter().flatten().min()
    }

    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.reload_at.is_some_and(|t| t <= now) {
            self.reload();
        }
        if self.prefetch_at.is_some_and(|t| t <= now) {
            self.prefetch_at = None;
            if let (Some(i), Loc::Smb(_)) = (self.current(), &self.loc)
                && self.listing.entry(i).kind.is_dir()
                && let Loc::Smb(at) = self.loc.join(self.listing.name(i))
                && !at.share.is_empty()
                && !self.cache.iter().any(|c| c.loc == Loc::Smb(at.clone()))
            {
                self.smb.load(at, 0, self.sort, self.tx.clone(), self.t);
            }
        }
    }

    pub fn inotify_fd(&self) -> RawFd {
        self.inotify.fd.as_raw_fd()
    }

    pub fn inotify_ready(&mut self) {
        if let Some(dir) = self.inotify.drain() {
            self.handle(Msg::Changed(Loc::Local(dir)));
        }
    }

    /// On a server, the directory under a resting cursor is read before it is opened.
    fn cursor_moved(&mut self) {
        self.scroll();
        self.prefetch_at = match self.loc {
            Loc::Smb(_) => Some(Instant::now() + Duration::from_millis(60)),
            Loc::Local(_) => None,
        };
    }

    /// Gets sizes and times for the rows on the screen, and for a page in both directions.
    pub fn want_meta(&mut self) {
        let end = (self.top + self.rows).min(self.view.len());
        if !self.view[self.top.min(end)..end].iter().any(|&i| self.listing.needs_meta(i)) {
            return;
        }
        let asked = (Arc::as_ptr(&self.listing) as usize, self.top, end);
        if std::mem::replace(&mut self.meta_asked, asked) == asked {
            return;
        }
        let around = self.top.saturating_sub(self.rows)..(end + self.rows).min(self.view.len());
        let visible = self.view[self.top..end].to_vec();
        let rest = self.view[around].to_vec();
        let (listing, tx) = (self.listing.clone(), self.tx.clone());
        let (done, wait) = mpsc::channel();
        let late = Arc::new(AtomicBool::new(false));
        let is_late = late.clone();
        rayon::spawn(move || {
            visible.iter().filter(|&&i| listing.needs_meta(i)).for_each(|&i| listing.stat(i));
            let _ = done.send(());
            if is_late.load(SeqCst) {
                tx.send(Msg::Redraw);
            }
            rest.iter().filter(|&&i| listing.needs_meta(i)).for_each(|&i| listing.stat(i));
        });
        // Usually this takes microseconds, so it makes it into this very frame.
        if wait.recv_timeout(Duration::from_millis(2)).is_err() {
            late.store(true, SeqCst);
        }
    }

    pub fn meta(&self, i: u32) -> Option<(u64, i64)> {
        self.listing.meta(i).or_else(|| self.stale_meta.get(self.listing.name(i)).copied())
    }

    // ---- selection ----

    pub fn current(&self) -> Option<u32> {
        self.view.get(self.cursor).copied()
    }

    fn current_name(&self) -> Option<Vec<u8>> {
        self.current().map(|i| self.listing.name(i).to_vec())
    }

    fn visual_range(&self) -> Option<std::ops::RangeInclusive<usize>> {
        self.visual.map(|a| a.min(self.cursor)..=a.max(self.cursor))
    }

    pub fn is_selected(&self, row: usize) -> bool {
        self.visual_range().is_some_and(|r| r.contains(&row)) || self.selected[self.view[row] as usize]
    }

    pub fn select_count(&self) -> usize {
        match self.visual_range() {
            None => self.selected_count,
            Some(r) => self.selected_count + r.filter(|&row| !self.selected[self.view[row] as usize]).count(),
        }
    }

    fn clear_selection(&mut self) {
        self.selected = vec![false; self.listing.len()];
        self.selected_count = 0;
        self.visual = None;
    }

    fn set_selected(&mut self, row: usize, on: bool) {
        if let Some(&i) = self.view.get(row) {
            let s = &mut self.selected[i as usize];
            self.selected_count = self.selected_count + on as usize - *s as usize;
            *s = on;
        }
    }

    fn end_visual(&mut self) {
        if let Some(r) = self.visual_range()
            && !self.view.is_empty()
        {
            r.for_each(|row| self.set_selected(row, true));
        }
        self.visual = None;
    }

    /// The selection, or else `count` entries from the cursor on.
    fn targets(&mut self, count: usize) -> Vec<Loc> {
        self.end_visual();
        let loc = |i: u32| self.loc.join(self.listing.name(i));
        if self.selected_count == 0 {
            return self.view.iter().skip(self.cursor).take(count.max(1)).map(|&i| loc(i)).collect();
        }
        self.order.iter().filter(|&&i| self.selected[i as usize]).map(|&i| loc(i)).collect()
    }

    // ---- keys ----

    pub fn typing(&self) -> bool {
        matches!(self.mode, Mode::Prompt(..))
    }

    pub fn key(&mut self, key: Key) {
        match &self.mode {
            Mode::Normal => self.normal(key),
            Mode::Prompt(..) => self.prompt(key),
            Mode::Help => self.mode = Mode::Normal,
            Mode::Marks => {
                self.mode = Mode::Normal;
                if let Key::Char(c) = key {
                    self.jump_to_mark(c);
                }
            }
            Mode::Confirm(_) => {
                if let Mode::Confirm(locs) = std::mem::replace(&mut self.mode, Mode::Normal)
                    && key == Key::Char('y')
                {
                    self.start_job(Action::Delete, locs, None);
                    self.clear_selection();
                }
            }
        }
    }

    fn move_to(&mut self, row: usize) {
        self.cursor = row.min(self.view.len().saturating_sub(1));
        self.cursor_moved();
    }

    pub fn move_by(&mut self, rows: isize) {
        self.move_to(self.cursor.saturating_add_signed(rows));
    }

    fn normal(&mut self, key: Key) {
        self.message = None;
        if let Key::Char(c) = key
            && self.pending.is_empty()
            && (c.is_ascii_digit() && (c != '0' || self.count > 0))
        {
            self.count = (self.count * 10 + c as usize - '0' as usize).min(100_000_000);
            return;
        }
        let given = std::mem::take(&mut self.count);
        let n = given.max(1);
        let pending = std::mem::take(&mut self.pending);
        if !pending.is_empty() {
            if let Key::Char(c) = key {
                self.sequence(&pending, c, given);
            }
            return;
        }
        let step = n as isize;
        let half = (self.rows / 2).max(1) as isize * step;
        let page = self.rows.saturating_sub(2).max(1) as isize * step;
        match key {
            Key::Char('j') | Key::Down | Key::Ctrl('j') => self.move_by(step),
            Key::Char('k') | Key::Up | Key::Ctrl('p') => self.move_by(-step),
            Key::Ctrl('d') => self.move_by(half),
            Key::Ctrl('u') => self.move_by(-half),
            Key::Ctrl('f') | Key::PageDown => self.move_by(page),
            Key::Ctrl('b') | Key::PageUp => self.move_by(-page),
            Key::Ctrl('e') => {
                self.top = (self.top + n).min(self.view.len().saturating_sub(self.rows));
                let margin = 3.min(self.rows.saturating_sub(1) / 2);
                self.cursor = self.cursor.max(self.top + if self.top > 0 { margin } else { 0 });
                self.cursor_moved();
            }
            Key::Ctrl('y') => {
                self.top = self.top.saturating_sub(n);
                let margin = 3.min(self.rows.saturating_sub(1) / 2);
                self.cursor = self.cursor.min((self.top + self.rows).saturating_sub(margin + 1));
                self.cursor_moved();
            }
            Key::Home => self.move_to(0),
            Key::End => self.move_to(usize::MAX),
            Key::Char('G') if given > 0 => self.move_to(given - 1),
            Key::Char('G') => self.move_to(usize::MAX),
            Key::Char('H') => self.move_to(self.top + if self.top > 0 { 3.min(self.rows / 2) } else { 0 }),
            Key::Char('M') => self.move_to(self.top + self.rows.min(self.view.len()) / 2),
            Key::Char('L') => {
                let end = self.top + self.rows;
                let margin = if end < self.view.len() { 3.min(self.rows / 2) } else { 0 };
                self.move_to(end.saturating_sub(1 + margin));
            }
            Key::Char('l') | Key::Enter | Key::Right => self.open(),
            Key::Char('h' | '-') | Key::Backspace | Key::Left => {
                if let Some(up) = self.loc.parent() {
                    let name = self.loc.name();
                    self.go(up, Some(name));
                }
            }
            Key::Ctrl('o') => (0..n).for_each(|_| self.history(false)),
            Key::Ctrl('i') | Key::Tab => (0..n).for_each(|_| self.history(true)),
            Key::Char('~') => self.go(Loc::Local(home()), None),
            Key::Char('/' | '?') => {
                let forward = key == Key::Char('/');
                self.ask(Prompt::Search { forward, origin: self.cursor }, "");
            }
            Key::Char('n') => (0..n).for_each(|_| self.find_next(self.search_forward)),
            Key::Char('N') => (0..n).for_each(|_| self.find_next(!self.search_forward)),
            Key::Char('f') => {
                let filter = self.filter.clone();
                self.ask(Prompt::Filter, &filter);
            }
            Key::Char(' ') if self.visual.is_some() => self.end_visual(),
            Key::Char(' ') => {
                for _ in 0..n.min(self.view.len() - self.cursor.min(self.view.len())) {
                    let row = self.cursor;
                    self.set_selected(row, !self.selected[self.view[row] as usize]);
                    self.move_by(1);
                }
            }
            Key::Char('v' | 'V') => {
                if self.visual.is_some() {
                    self.end_visual();
                } else if !self.view.is_empty() {
                    self.visual = Some(self.cursor);
                }
            }
            Key::Esc => {
                if self.visual.is_some() {
                    self.visual = None;
                } else if self.selected_count > 0 {
                    self.clear_selection();
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                    let at = self.current_name();
                    self.refilter(at);
                }
                self.search = None;
            }
            Key::Char(c @ ('y' | 'd')) => {
                if self.visual.is_some() || self.selected_count > 0 {
                    self.yank(c == 'd', 1);
                } else {
                    self.pending.push(c);
                    self.count = given;
                }
            }
            Key::Char('Y') => {
                let paths: Vec<String> = self.targets(n).iter().map(Loc::display).collect();
                if !paths.is_empty() {
                    self.clip = Some(Clip::Text(paths.join("\n")));
                    self.requests.push(Request::OfferClip);
                    self.clear_selection();
                    self.message = Some((self.t.path_yanked.into(), false));
                }
            }
            Key::Char('p' | 'P') => self.paste(),
            Key::Char('x') | Key::Delete => {
                if !self.loc.holds_files() {
                    return self.not_here();
                }
                let targets = self.targets(n);
                if targets.is_empty() {
                } else if matches!(self.loc, Loc::Smb(_)) {
                    // Servers have no trash.
                    self.mode = Mode::Confirm(targets);
                } else {
                    self.start_job(Action::Trash, targets, None);
                    self.clear_selection();
                }
            }
            Key::Char('X') => {
                if !self.loc.holds_files() {
                    return self.not_here();
                }
                let targets = self.targets(n);
                if !targets.is_empty() {
                    self.mode = Mode::Confirm(targets);
                }
            }
            Key::Char('r') => self.ask_rename(),
            Key::Char('o') => {
                if self.loc.holds_files() {
                    self.ask(Prompt::Create, "");
                } else {
                    self.not_here();
                }
            }
            Key::Char('.') => {
                self.hidden = !self.hidden;
                let at = self.current_name();
                self.refilter(at);
            }
            Key::Char('\'') => self.mode = Mode::Marks,
            Key::Char(c @ ('g' | 's' | 'c' | 'm' | 'Z' | 'z')) => {
                self.pending.push(c);
                self.count = given;
            }
            Key::Char(':') => self.ask(Prompt::Command, ""),
            Key::Ctrl('l') => {
                let mut text = self.loc.display();
                if !text.ends_with('/') {
                    text.push('/');
                }
                self.ask(Prompt::Command, &text);
            }
            Key::Char('R') | Key::Ctrl('r') => self.reload(),
            Key::Ctrl('c') => self.jobs.iter().for_each(|j| j.cancel.store(true, SeqCst)),
            Key::Ctrl('n') => self.new_window(),
            Key::F1 => self.mode = Mode::Help,
            Key::Char('q') => self.requests.push(Request::Quit),
            _ => {}
        }
    }

    fn sequence(&mut self, first: &str, c: char, given: usize) {
        match (first, c) {
            ("g", 'g') => self.move_to(given.saturating_sub(1)),
            ("g", 's') => self.go(Loc::Smb(SmbLoc::default()), None),
            ("g", '?') => self.mode = Mode::Help,
            ("y", 'y') => self.yank(false, given),
            ("d", 'd') => self.yank(true, given),
            ("c", 'w' | 'c') => self.ask_rename(),
            ("Z", 'Z' | 'Q') => self.requests.push(Request::Quit),
            ("z", 'h') => self.normal(Key::Char('.')),
            ("z", 'z' | 't' | 'b') => {
                let above = match c {
                    'z' => self.rows / 2,
                    't' => 0,
                    _ => self.rows,
                };
                self.top = self.cursor.saturating_sub(above);
                self.scroll();
            }
            ("s", _) => {
                let key = match c {
                    'n' => SortKey::Name,
                    's' => SortKey::Size,
                    't' => SortKey::Time,
                    'e' => SortKey::Ext,
                    _ => return,
                };
                self.sort_by(key);
            }
            ("m", c) if c.is_ascii_alphabetic() => {
                self.marks.retain(|m| m.0 != c);
                self.marks.push((c, self.loc.clone()));
                self.marks.sort_by_key(|m| m.0);
                let saved = save_marks(&self.marks);
                self.message = Some(match saved {
                    Ok(()) => (fill(self.t.mark_set, &[&c.to_string()]), false),
                    Err(e) => (self.t.io_error(&e), true),
                });
            }
            _ => {}
        }
    }

    fn sort_by(&mut self, key: SortKey) {
        self.sort = Sort { key, reverse: self.sort.key == key && !self.sort.reverse };
        self.resort();
    }

    fn not_here(&mut self) {
        self.message = Some((self.t.not_here.into(), true));
    }

    fn jump_to_mark(&mut self, c: char) {
        match self.marks.iter().find(|m| m.0 == c) {
            Some((_, loc)) => self.go(loc.clone(), None),
            None => self.message = Some((fill(self.t.no_mark, &[&c.to_string()]), true)),
        }
    }

    fn find_next(&mut self, forward: bool) {
        if let Some(row) = self.find_from(self.cursor, forward, false) {
            self.move_to(row);
        }
    }

    /// The nearest match, wrapping around.
    fn find_from(&self, from: usize, forward: bool, inclusive: bool) -> Option<usize> {
        let m = self.search.as_ref()?;
        let n = self.view.len();
        let start = if inclusive { 0 } else { 1 };
        (start..n + start)
            .map(|d| if forward { (from + d) % n } else { (from + 2 * n - d) % n })
            .find(|&row| m.find(self.listing.name(self.view[row])).is_some())
    }

    // ---- prompts ----

    fn ask(&mut self, prompt: Prompt, text: &str) {
        self.completion = None;
        self.mode = Mode::Prompt(prompt, Line::new(text));
    }

    fn ask_rename(&mut self) {
        if !self.loc.holds_files() {
            return self.not_here();
        }
        let Some(i) = self.current() else { return };
        let name = String::from_utf8_lossy(self.listing.name(i)).into_owned();
        let mut line = Line::new(name.clone());
        if !self.listing.entry(i).kind.is_dir()
            && let Some(dot) = name.rfind('.').filter(|&d| d > 0)
        {
            line.caret = dot;
        }
        self.mode = Mode::Prompt(Prompt::Rename(self.loc.join(self.listing.name(i))), line);
    }

    pub fn line(&mut self) -> Option<&mut Line> {
        match &mut self.mode {
            Mode::Prompt(_, l) => Some(l),
            _ => None,
        }
    }

    /// Text from the keyboard or an input method.
    pub fn insert(&mut self, text: &str) {
        self.completion = None;
        if let Some(l) = self.line() {
            l.insert(text);
            self.edited();
        }
    }

    pub fn edited(&mut self) {
        let Mode::Prompt(prompt, line) = &self.mode else { return };
        let text = line.text.clone();
        match *prompt {
            Prompt::Filter => {
                let at = self.current_name();
                self.filter = text;
                self.refilter(at);
            }
            Prompt::Search { forward, origin } => {
                self.search = (!text.is_empty()).then(|| Matcher::new(&text));
                let row = self.find_from(origin, forward, true).unwrap_or(origin);
                self.move_to(row);
            }
            _ => {}
        }
    }

    fn prompt(&mut self, key: Key) {
        if key == Key::Tab {
            return self.complete();
        }
        self.completion = None;
        let Some(line) = self.line() else { return };
        match key {
            Key::Char(c) => line.insert(c.encode_utf8(&mut [0; 4])),
            Key::Left | Key::Ctrl('b') => return line.left(),
            Key::Right | Key::Ctrl('f') => return line.right(),
            Key::Home | Key::Ctrl('a') => return line.home(),
            Key::End | Key::Ctrl('e') => return line.end(),
            Key::Backspace | Key::Ctrl('h') if line.text.is_empty() => return self.cancel_prompt(),
            Key::Backspace | Key::Ctrl('h') => line.backspace(),
            Key::Delete | Key::Ctrl('d') => line.delete(),
            Key::Ctrl('w') => line.delete_word(),
            Key::Ctrl('u') => line.delete_to_start(),
            Key::Ctrl('k') => line.delete_to_end(),
            Key::Esc | Key::Ctrl('c' | '[') => return self.cancel_prompt(),
            Key::Enter | Key::Ctrl('m' | 'j') => return self.submit(),
            _ => return,
        }
        self.edited();
    }

    fn cancel_prompt(&mut self) {
        let Mode::Prompt(prompt, _) = std::mem::replace(&mut self.mode, Mode::Normal) else { return };
        match prompt {
            Prompt::Filter => {
                let at = self.current_name();
                self.filter.clear();
                self.refilter(at);
            }
            Prompt::Search { origin, .. } => {
                self.search = None;
                self.move_to(origin);
            }
            Prompt::User(at) | Prompt::Password(at, _) => {
                let ticket = self.ticket.load(SeqCst);
                let error = self.t.auth_failed.into();
                self.handle(Msg::LoadFailed { loc: Loc::Smb(at), ticket, error, gone: false });
                self.message = None;
            }
            _ => {}
        }
    }

    fn submit(&mut self) {
        let Mode::Prompt(prompt, line) = std::mem::replace(&mut self.mode, Mode::Normal) else { return };
        let text = line.text;
        match prompt {
            Prompt::Filter => {}
            Prompt::Search { forward, .. } => self.search_forward = forward,
            Prompt::Command => self.command(text.trim()),
            Prompt::Rename(from) => {
                if text.as_bytes() == from.name() {
                } else if valid_name(&text) {
                    self.ops.rename(from, text);
                } else {
                    self.message = Some((self.t.bad_name.into(), true));
                }
            }
            Prompt::Create => self.create(&text, text.ends_with('/')),
            Prompt::User(at) => self.ask(Prompt::Password(at, text), ""),
            Prompt::Password(at, user) => {
                self.message = None;
                self.smb.set_login(&at, Login { user, password: text });
                self.load(false);
            }
        }
    }

    fn create(&mut self, name: &str, is_dir: bool) {
        let name = name.trim_end_matches('/');
        if !self.loc.holds_files() {
            self.not_here();
        } else if name.split('/').all(valid_name) {
            self.ops.create(self.loc.clone(), name.into(), is_dir);
        } else {
            self.message = Some((self.t.bad_name.into(), true));
        }
    }

    fn command(&mut self, text: &str) {
        let (word, arg) = text.split_once(' ').unwrap_or((text, ""));
        let arg = arg.trim();
        match word {
            "" => {}
            "q" | "quit" | "q!" | "qa" => self.requests.push(Request::Quit),
            "cd" => self.go_typed(if arg.is_empty() { "~" } else { arg }),
            "mkdir" => self.create(arg, true),
            "touch" => self.create(arg, false),
            "open" if !arg.is_empty() => self.open_with(arg),
            "hidden" => self.normal(Key::Char('.')),
            "help" | "h" => self.mode = Mode::Help,
            "sort" if SortKey::parse(arg).is_some() => self.sort_by(SortKey::parse(arg).unwrap()),
            _ if text.starts_with(['/', '~', '.']) || text.starts_with("smb://") => self.go_typed(text),
            _ if word.parse::<usize>().is_ok() => self.move_to(word.parse::<usize>().unwrap().saturating_sub(1)),
            _ => self.message = Some((fill(self.t.unknown_command, &[word]), true)),
        }
    }

    fn go_typed(&mut self, text: &str) {
        let to = Loc::parse(text, &self.loc);
        let (dir, focus) = split_file(to);
        self.go(dir, focus);
    }

    /// Completes the path being typed; again for the next candidate.
    fn complete(&mut self) {
        let Mode::Prompt(Prompt::Command, line) = &self.mode else { return };
        if self.completion.is_none() {
            let (head, path) = match line.text.strip_prefix("cd ") {
                Some(p) => ("cd ", p),
                None => ("", line.text.as_str()),
            };
            let Some(slash) = path.rfind('/') else { return };
            let (dir, prefix) = path.split_at(slash + 1);
            let loc = Loc::parse(dir, &self.loc);
            let listing = match &loc {
                _ if loc == self.loc => self.listing.clone(),
                Loc::Local(p) => Arc::new(read_dir(p, |_| true).unwrap_or_default()),
                Loc::Smb(_) => match self.cache.iter().find(|c| c.loc == loc) {
                    Some(c) => c.listing.clone(),
                    None => return,
                },
            };
            let candidates: Vec<String> = sorted(&listing, Sort::new(SortKey::Name))
                .into_iter()
                .filter(|&i| listing.entry(i).kind.is_dir())
                .filter(|&i| !listing.entry(i).hidden || prefix.starts_with('.'))
                .map(|i| String::from_utf8_lossy(listing.name(i)).into_owned())
                .filter(|n| n.to_lowercase().starts_with(&prefix.to_lowercase()))
                .map(|n| format!("{head}{dir}{n}/"))
                .collect();
            if candidates.is_empty() {
                return;
            }
            self.completion = Some((candidates, 0));
        }
        let Some((candidates, next)) = &mut self.completion else { return };
        let text = candidates[*next].clone();
        // With a single candidate, the next Tab goes one level deeper.
        if candidates.len() == 1 {
            self.completion = None;
        } else {
            *next = (*next + 1) % candidates.len();
        }
        if let Some(l) = self.line() {
            l.set(text);
        }
    }

    // ---- files ----

    pub fn open(&mut self) {
        let Some(i) = self.current() else { return };
        let target = self.loc.join(self.listing.name(i));
        if self.listing.entry(i).kind.is_dir() {
            return self.go(target, None);
        }
        let path = self.real_path(&target);
        if let Err(e) = path.and_then(|p| launch(Command::new("xdg-open").arg(p))) {
            self.message = Some((format!("xdg-open: {}", self.t.io_error(&e)), true));
        }
    }

    /// Runs `command`, a program and its arguments separated by spaces, with the targets appended.
    fn open_with(&mut self, command: &str) {
        if !self.loc.holds_files() {
            return self.not_here();
        }
        let mut words = command.split_whitespace();
        let Some(program) = words.next() else { return };
        let targets = self.targets(1);
        if targets.is_empty() {
            return;
        }
        let paths: std::io::Result<Vec<PathBuf>> = targets.iter().map(|t| self.real_path(t)).collect();
        match paths.and_then(|p| launch(Command::new(program).args(words).args(p))) {
            Ok(()) => self.clear_selection(),
            Err(e) => self.message = Some((format!("{program}: {}", self.t.io_error(&e)), true)),
        }
    }

    /// The path of a file for other programs.
    fn real_path(&mut self, loc: &Loc) -> std::io::Result<PathBuf> {
        match loc {
            Loc::Local(p) => Ok(p.clone()),
            Loc::Smb(s) => self.mount.path(s),
        }
    }

    fn new_window(&mut self) {
        let dir = match &self.loc {
            Loc::Local(p) => p.as_os_str().to_owned(),
            Loc::Smb(_) => self.loc.display().into(),
        };
        if let Err(e) = std::env::current_exe().and_then(|exe| launch(Command::new(exe).arg(dir))) {
            self.message = Some((self.t.io_error(&e), true));
        }
    }

    fn start_job(&mut self, action: Action, sources: Vec<Loc>, dest: Option<Loc>) {
        self.jobs.push(self.ops.start(action, sources, dest));
    }

    fn yank(&mut self, cut: bool, count: usize) {
        if !self.loc.holds_files() {
            return self.not_here();
        }
        let locs = self.targets(count);
        if locs.is_empty() {
            return;
        }
        let text = if cut { self.t.cut } else { self.t.yanked };
        self.message = Some((fill(text, &[&locs.len().to_string()]), false));
        self.clip = Some(Clip::Files { locs, cut });
        self.requests.push(Request::OfferClip);
        self.clear_selection();
    }

    fn paste(&mut self) {
        if !self.loc.holds_files() {
            return self.not_here();
        }
        match &self.clip {
            Some(Clip::Files { locs, cut }) => {
                let (locs, cut) = (locs.clone(), *cut);
                if cut {
                    self.clip = None;
                }
                self.paste_files(locs, cut);
            }
            Some(Clip::Text(_)) => self.message = Some((self.t.nothing_to_paste.into(), true)),
            None => self.requests.push(Request::ReadClipboard),
        }
    }

    /// Takes a list of URIs, optionally headed by `copy` or `cut` as GNOME programs do.
    fn paste_text(&mut self, text: &str) {
        let cut = text.lines().next() == Some("cut");
        let locs: Vec<Loc> = text.lines().filter_map(|l| Loc::from_uri(l.trim())).collect();
        self.paste_files(locs, cut);
    }

    fn paste_files(&mut self, locs: Vec<Loc>, cut: bool) {
        if locs.is_empty() || !self.loc.holds_files() {
            self.message = Some((self.t.nothing_to_paste.into(), true));
            return;
        }
        self.start_job(if cut { Action::Move } else { Action::Copy }, locs, Some(self.loc.clone()));
    }

    // ---- mouse ----

    pub fn click(&mut self, row: usize, double: bool, extend: bool, toggle: bool) {
        if !matches!(self.mode, Mode::Normal) || row >= self.view.len() {
            return;
        }
        self.message = None;
        if extend {
            self.visual.get_or_insert(self.cursor);
        } else if toggle {
            self.set_selected(row, !self.selected[self.view[row] as usize]);
        } else {
            self.visual = None;
        }
        self.cursor = row;
        self.prefetch_at = None;
        if double {
            self.open();
        }
    }

    pub fn wheel(&mut self, rows: isize) {
        if matches!(self.mode, Mode::Normal) {
            self.normal(if rows > 0 { Key::Ctrl('e') } else { Key::Ctrl('y') });
            for _ in 1..rows.unsigned_abs() {
                self.normal(if rows > 0 { Key::Ctrl('e') } else { Key::Ctrl('y') });
            }
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

/// A path to a file means its directory, with the cursor on the file.
pub fn split_file(loc: Loc) -> (Loc, Option<Vec<u8>>) {
    if let Loc::Local(p) = &loc
        && p.metadata().is_ok_and(|m| !m.is_dir())
        && let Some(dir) = loc.parent()
    {
        return (dir, Some(loc.name()));
    }
    (loc, None)
}

/// Starts a program that outlives this one.
fn launch(command: &mut Command) -> std::io::Result<()> {
    let mut child =
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

fn modified(dir: &Path) -> Option<std::time::SystemTime> {
    dir.metadata().ok()?.modified().ok()
}

fn load_local(path: PathBuf, ticket: u64, wanted: &dyn Fn() -> bool, sort: Sort, hidden: bool, tx: &Tx, t: &Strings) {
    let loc = Loc::Local(path.clone());
    let send = |listing: Listing, complete: bool| {
        let order = sorted(&listing, sort);
        // Have the first screen ready, unless the disk is slow.
        let start = Instant::now();
        for &i in order.iter().filter(|&&i| hidden || !listing.entry(i).hidden).take(80) {
            if start.elapsed() > Duration::from_millis(3) {
                break;
            }
            if listing.needs_meta(i) {
                listing.stat(i);
            }
        }
        let listing = Arc::new(listing);
        tx.send(Msg::Loaded(Loaded { loc: loc.clone(), ticket, listing, order, sort, complete }));
    };
    let result = read_dir(&path, |l| {
        if wanted() {
            send(l.snapshot(), false);
        }
        wanted()
    });
    match result {
        Ok(l) => send(l, true),
        Err(_) if !wanted() => {}
        Err(e) => {
            let gone = e.kind() == std::io::ErrorKind::NotFound;
            tx.send(Msg::LoadFailed { loc, ticket, error: t.io_error(&e), gone });
        }
    }
}

/// Tells when the local directory on the screen changes.
#[derive(Clone)]
struct Inotify {
    fd: Arc<OwnedFd>,
    /// The directory being watched and its number.
    watch: Arc<Mutex<(PathBuf, i32)>>,
}

impl Inotify {
    fn new() -> Inotify {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        assert!(fd >= 0, "inotify: {}", std::io::Error::last_os_error());
        Inotify { fd: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }), watch: Arc::new(Mutex::new((PathBuf::new(), -1))) }
    }

    /// Watches `path` instead of what was watched before.
    fn watch(&self, path: &Path, wanted: &dyn Fn() -> bool) {
        let mut watch = self.watch.lock().unwrap();
        if !wanted() || watch.0 == path {
            return;
        }
        let fd = self.fd.as_raw_fd();
        if watch.1 >= 0 {
            unsafe { libc::inotify_rm_watch(fd, watch.1) };
        }
        let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else { return };
        let events = libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_MOVE
            | libc::IN_ATTRIB
            | libc::IN_CLOSE_WRITE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF
            | libc::IN_ONLYDIR;
        *watch = (path.into(), unsafe { libc::inotify_add_watch(fd, cpath.as_ptr(), events) });
    }

    /// The directory something happened in, if it is still the one being watched.
    fn drain(&self) -> Option<PathBuf> {
        let mut buf = [0u64; 1024];
        let mut seen = vec![];
        loop {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), size_of_val(&buf)) };
            if n <= 0 {
                break;
            }
            let mut at = 0;
            while at < n as usize {
                // Records are aligned to 4 bytes.
                let event = unsafe { buf.as_ptr().cast::<u8>().add(at).cast::<libc::inotify_event>().read_unaligned() };
                if event.mask & libc::IN_IGNORED == 0 && !seen.contains(&event.wd) {
                    seen.push(event.wd);
                }
                at += size_of::<libc::inotify_event>() + event.len as usize;
            }
        }
        // While the lock is taken, a new watch is being set up and the old one does not matter.
        let watch = self.watch.try_lock().ok()?;
        seen.contains(&watch.1).then(|| watch.0.clone())
    }
}

fn marks_file() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("marks")
}

fn load_marks() -> Vec<(char, Loc)> {
    let text = std::fs::read_to_string(marks_file()).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let (c, uri) = l.split_once(' ')?;
            Some((c.chars().next()?, Loc::from_uri(uri)?))
        })
        .collect()
}

fn save_marks(marks: &[(char, Loc)]) -> std::io::Result<()> {
    let path = marks_file();
    std::fs::create_dir_all(path.parent().unwrap())?;
    let text: String = marks.iter().map(|(c, l)| format!("{c} {}\n", l.uri())).collect();
    std::fs::write(path, text)
}
