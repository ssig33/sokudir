//! File operations, run in the background. Nothing ever overwrites an existing file: a taken
//! name gets a number instead.

use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use rayon::prelude::*;
use smb2::client::times::FileTimes;
use smb2::{Error as SmbError, ErrorKind};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::bus::{Msg, Tx};
use crate::i18n::{Strings, fill};
use crate::listing::Kind;
use crate::loc::{Loc, SmbLoc, home, percent_encode};
use crate::smb::{Failure, Share, Smb, nanos};

/// Files up to this size cross the network in a single round trip.
const SMALL: u64 = 256 * 1024;
const CHUNK: usize = 1024 * 1024;
/// Requests in flight on one SMB connection.
const IN_FLIGHT: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Copy,
    Move,
    Trash,
    Delete,
}

pub struct Job {
    pub action: Action,
    pub bytes: AtomicU64,
    pub total_bytes: AtomicU64,
    pub files: AtomicU64,
    pub total_files: AtomicU64,
    pub cancel: AtomicBool,
    pub finished: AtomicBool,
    errors: Mutex<(Option<String>, usize)>,
    /// Names created directly in the destination.
    created: Mutex<Vec<Vec<u8>>>,
}

impl Job {
    fn new(action: Action) -> Job {
        Job {
            action,
            bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            files: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            errors: Mutex::default(),
            created: Mutex::default(),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }

    fn fail(&self, name: &str, why: &str) {
        let mut e = self.errors.lock().unwrap();
        e.0.get_or_insert_with(|| format!("{name}: {why}"));
        e.1 += 1;
    }

    /// A cancelled copy ends with `Interrupted`, which is no failure. Without a cancel it is one.
    fn fail_io(&self, path: &Path, e: &io::Error, t: &Strings) {
        if e.kind() != io::ErrorKind::Interrupted || !self.cancelled() {
            self.fail(&file_name(path), &t.io_error(e));
        }
    }

    /// Notes that an entry is left out. For a move that is a failure, which keeps the source.
    fn skip(&self, name: &str, why: &str) {
        if self.action == Action::Move {
            self.fail(name, why);
        }
    }

    fn failures(&self) -> usize {
        self.errors.lock().unwrap().1
    }

    fn plan(&self, size: u64) {
        self.total_files.fetch_add(1, Relaxed);
        self.total_bytes.fetch_add(size, Relaxed);
    }

    fn file_done(&self) {
        self.files.fetch_add(1, Relaxed);
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned()
}

#[derive(Clone)]
pub struct Ops {
    pub smb: Smb,
    pub tx: Tx,
    pub t: &'static Strings,
}

impl Ops {
    /// Starts an action on `sources`; `dest` is the directory to copy or move to.
    pub fn start(&self, action: Action, sources: Vec<Loc>, dest: Option<Loc>) -> Arc<Job> {
        let job = Arc::new(Job::new(action));
        let (ops, j) = (self.clone(), job.clone());
        std::thread::Builder::new()
            .name("job".into())
            .spawn(move || {
                let mut touched: HashSet<Loc> = dest.iter().cloned().collect();
                if action != Action::Copy {
                    touched.extend(sources.iter().filter_map(|s| s.parent()));
                }
                let count = sources.len();
                ops.run(&j, sources, dest.as_ref());
                ops.report(&j, count, dest, touched.into_iter().collect());
            })
            .expect("cannot start a thread");
        job
    }

    fn report(&self, job: &Job, count: usize, dest: Option<Loc>, touched: Vec<Loc>) {
        let t = self.t;
        job.finished.store(true, Relaxed);
        let (first, failures) = job.errors.lock().unwrap().clone();
        let text = match first {
            Some(e) if failures > 1 => fill(t.more_errors, &[&e, &(failures - 1).to_string()]),
            Some(e) => e,
            None if job.cancelled() => t.cancelled.into(),
            None => {
                let done = match job.action {
                    Action::Copy => t.copied,
                    Action::Move => t.moved,
                    Action::Trash => t.trashed,
                    Action::Delete => t.deleted,
                };
                fill(done, &[&count.to_string()])
            }
        };
        let created = job.created.lock().unwrap().first().cloned();
        let focus = dest.zip(created);
        self.tx.send(Msg::Done { text, error: failures > 0, focus, touched });
    }

    fn run(&self, job: &Arc<Job>, sources: Vec<Loc>, dest: Option<&Loc>) {
        let (local, remote): (Vec<Loc>, Vec<Loc>) = sources.into_iter().partition(|l| matches!(l, Loc::Local(_)));
        let local: Vec<PathBuf> =
            local.into_iter().filter_map(|l| if let Loc::Local(p) = l { Some(p) } else { None }).collect();
        let remote: Vec<SmbLoc> =
            remote.into_iter().filter_map(|l| if let Loc::Smb(s) = l { Some(s) } else { None }).collect();
        match (job.action, dest) {
            (Action::Trash, _) => {
                job.total_files.store(local.len() as u64, Relaxed);
                for p in &local {
                    if job.cancelled() {
                        break;
                    }
                    match trash(p) {
                        Ok(()) => job.file_done(),
                        Err(e) => job.fail_io(p, &e, self.t),
                    }
                }
            }
            (Action::Delete, _) => {
                if !local.is_empty() {
                    self.pool().install(|| local.par_iter().for_each(|p| self.delete_local(job, p)));
                }
                if !remote.is_empty() {
                    self.smb.runtime().block_on(self.delete_remote(job, remote));
                }
            }
            (_, Some(Loc::Local(dir))) => {
                if !local.is_empty() {
                    self.local_to_local(job, &local, dir);
                }
                if !remote.is_empty() {
                    self.smb.runtime().block_on(self.download(job, remote, dir));
                }
            }
            (_, Some(Loc::Smb(dir))) => {
                if !local.is_empty() {
                    self.smb.runtime().block_on(self.upload(job, local, dir));
                }
                if !remote.is_empty() {
                    self.smb.runtime().block_on(self.remote_to_remote(job, remote, dir));
                }
            }
            (_, None) => {}
        }
    }

    /// Threads of its own, so that a long copy never holds up listing and sorting.
    fn pool(&self) -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new().num_threads(8).build().expect("cannot start threads")
    }

    // ---- local ----

    fn local_to_local(&self, job: &Job, sources: &[PathBuf], dir: &Path) {
        let mut copies = vec![];
        for src in sources {
            if job.cancelled() {
                return;
            }
            let is_dir = match src.symlink_metadata() {
                Ok(m) => m.is_dir(),
                Err(e) => {
                    job.fail_io(src, &e, self.t);
                    continue;
                }
            };
            if is_dir && dir.starts_with(src) {
                job.fail(&file_name(src), self.t.into_itself);
                continue;
            }
            if job.action == Action::Move {
                if src.parent() == Some(dir) {
                    continue;
                }
                match rename_to_free(src, dir, is_dir) {
                    Ok(name) => {
                        job.file_done();
                        job.created.lock().unwrap().push(name.into_vec());
                        continue;
                    }
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                    Err(e) => {
                        job.fail_io(src, &e, self.t);
                        continue;
                    }
                }
            }
            copies.push((src, is_dir));
        }
        if copies.is_empty() {
            return;
        }
        let pool = self.pool();
        for (src, is_dir) in copies {
            let before = job.failures();
            let mut target = None;
            for name in free_names(src.file_name().unwrap_or_default(), is_dir) {
                let to = dir.join(&name);
                if to.symlink_metadata().is_err() {
                    target = Some((to, name));
                    break;
                }
            }
            let Some((to, name)) = target else { continue };
            job.created.lock().unwrap().push(name.into_vec());
            pool.install(|| self.copy_tree(job, src, &to));
            if job.action == Action::Move && !job.cancelled() && job.failures() == before {
                pool.install(|| remove_tree(src)).unwrap_or_else(|e| job.fail_io(src, &e, self.t));
            }
        }
    }

    fn copy_tree(&self, job: &Job, src: &Path, dst: &Path) {
        let mut files = vec![];
        let mut dirs = vec![];
        let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
        while let Some((from, to)) = stack.pop() {
            if job.cancelled() {
                return;
            }
            let step = || -> io::Result<()> {
                let meta = from.symlink_metadata()?;
                if !meta.is_dir() {
                    job.plan(meta.len());
                    files.push((from.clone(), to.clone(), meta));
                    return Ok(());
                }
                fs::DirBuilder::new().mode(0o700).create(&to)?;
                for e in fs::read_dir(&from)? {
                    let name = e?.file_name();
                    stack.push((from.join(&name), to.join(&name)));
                }
                dirs.push((to.clone(), meta));
                Ok(())
            }();
            if let Err(e) = step {
                job.fail_io(&from, &e, self.t);
            }
        }
        files.par_iter().with_max_len(8).for_each(|(from, to, meta)| {
            if job.cancelled() {
                return;
            }
            match copy_file(job, from, to, meta) {
                Ok(()) => job.file_done(),
                Err(e) => job.fail_io(from, &e, self.t),
            }
        });
        // Innermost first: filling a directory changes its time, and a read-only one refuses.
        for (dir, meta) in dirs.iter().rev() {
            let _ = fs::set_permissions(dir, meta.permissions());
            let _ = File::open(dir).and_then(|d| d.set_modified(meta.modified()?));
        }
    }

    fn delete_local(&self, job: &Job, p: &Path) {
        if job.cancelled() {
            return;
        }
        job.plan(0);
        match remove_tree(p) {
            Ok(()) => job.file_done(),
            Err(e) => job.fail_io(p, &e, self.t),
        }
    }

    // ---- SMB ----

    async fn share(&self, job: &Job, at: &SmbLoc) -> Option<Share> {
        match self.smb.share(at).await {
            Ok(s) => Some(s),
            Err(e) => {
                job.fail(&at.name(), &e.text(self.t));
                None
            }
        }
    }

    /// Lists everything below `root`: directories before their contents, with paths relative
    /// to `root`. Directories at the same depth are listed at the same time.
    async fn walk(&self, root: &SmbLoc) -> Result<Vec<RemoteItem>, Failure> {
        let mut out = vec![];
        let mut level = vec![String::new()];
        while !level.is_empty() {
            let gate = Arc::new(Semaphore::new(IN_FLIGHT));
            let mut tasks = JoinSet::new();
            for rel in level.drain(..) {
                let at = if rel.is_empty() { root.clone() } else { root.join(&rel) };
                let (smb, gate) = (self.smb.clone(), gate.clone());
                tasks.spawn(async move {
                    let _slot = gate.acquire_owned().await;
                    smb.list(&at, |_| {}).await.map(|l| (rel, l))
                });
            }
            while let Some(r) = tasks.join_next().await {
                let (rel, list) = r.expect("listing task")?;
                for i in 0..list.len() as u32 {
                    let name = String::from_utf8_lossy(list.name(i)).into_owned();
                    let rel = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                    let kind = list.entry(i).kind;
                    if kind == Kind::Dir {
                        level.push(rel.clone());
                    }
                    let (size, mtime) = list.meta(i).unwrap_or((0, 0));
                    out.push(RemoteItem { rel, kind, size, mtime });
                }
            }
        }
        Ok(out)
    }

    /// The item itself followed by everything in it; its own path is empty.
    async fn expand(&self, job: &Job, share: &mut Share, src: &SmbLoc) -> Option<Vec<RemoteItem>> {
        let all = async {
            let info = share.tree.stat(&mut share.conn, &src.path).await?;
            let kind = match (info.is_link(), info.is_directory) {
                (false, true) => Kind::Dir,
                (false, false) => Kind::File,
                (true, true) => Kind::LinkDir,
                (true, false) => Kind::LinkFile,
            };
            let mut items = vec![RemoteItem { rel: String::new(), kind, size: info.size, mtime: nanos(info.modified) }];
            if kind == Kind::Dir {
                items.extend(self.walk(src).await?);
            }
            Ok::<_, Failure>(items)
        };
        match all.await {
            Ok(items) => Some(items),
            Err(e) => {
                job.fail(&src.name(), &e.text(self.t));
                None
            }
        }
    }

    async fn download(&self, job: &Arc<Job>, sources: Vec<SmbLoc>, dir: &Path) {
        for src in sources {
            if job.cancelled() {
                return;
            }
            let Some(mut share) = self.share(job, &src).await else { continue };
            let Some(items) = self.expand(job, &mut share, &src).await else { continue };
            let before = job.failures();
            let is_dir = items[0].kind == Kind::Dir;
            let name = src.name();
            let Some(name) = free_names(OsStr::new(&name), is_dir).find(|n| dir.join(n).symlink_metadata().is_err())
            else {
                continue;
            };
            let to = dir.join(&name);
            job.created.lock().unwrap().push(name.into_vec());
            let mut files = vec![];
            for item in items {
                // A server must not be able to place files outside the destination.
                if item.rel.split('/').any(|c| c == "..") {
                    continue;
                }
                let target = if item.rel.is_empty() { to.clone() } else { to.join(&item.rel) };
                let remote = if item.rel.is_empty() { src.clone() } else { src.join(&item.rel) };
                match item.kind {
                    Kind::Dir => {
                        if let Err(e) = fs::create_dir(&target) {
                            job.fail_io(&target, &e, self.t);
                        }
                    }
                    Kind::LinkDir => job.skip(&remote.name(), self.t.link_to_dir),
                    _ => {
                        job.plan(item.size);
                        files.push((remote, target, item.size, item.mtime));
                    }
                }
            }
            let (ops, j) = (self.clone(), job.clone());
            each(files, move |(remote, target, size, mtime)| {
                let (mut share, job, t) = (share.clone(), j.clone(), ops.t);
                async move {
                    if job.cancelled() {
                        return;
                    }
                    match download_file(&job, &mut share, &remote.path, &target, size, mtime).await {
                        Ok(()) => job.file_done(),
                        Err(e) => {
                            let _ = fs::remove_file(&target);
                            match e {
                                Transfer::Smb(e) => job.fail(&remote.name(), &t.smb_error(&e)),
                                Transfer::Io(e) => job.fail_io(&target, &e, t),
                                Transfer::Cancelled => {}
                            }
                        }
                    }
                }
            })
            .await;
            if job.action == Action::Move && !job.cancelled() && job.failures() == before {
                self.delete_remote_tree(job, &src).await;
            }
        }
    }

    async fn upload(&self, job: &Arc<Job>, sources: Vec<PathBuf>, dir: &SmbLoc) {
        let Some(mut share) = self.share(job, dir).await else { return };
        for src in sources {
            if job.cancelled() {
                return;
            }
            let before = job.failures();
            let is_dir = src.metadata().is_ok_and(|m| m.is_dir());
            let name = src.file_name().unwrap_or_default();
            let Some(name) = self.claim(job, &mut share, dir, name, is_dir).await else { continue };
            let to = dir.join(&name);
            job.created.lock().unwrap().push(name.into_bytes());
            let mut files = vec![];
            let mut stack = vec![(src.clone(), to)];
            while let Some((from, to)) = stack.pop() {
                let meta = match from.metadata() {
                    Ok(m) => m,
                    Err(e) => {
                        job.fail_io(&from, &e, self.t);
                        continue;
                    }
                };
                if meta.is_file() {
                    job.plan(meta.len());
                    files.push((from, to, meta));
                } else if meta.is_dir() {
                    // Links to directories are not followed: they can loop.
                    if from != src && from.is_symlink() {
                        job.skip(&file_name(&from), self.t.link_to_dir);
                        continue;
                    }
                    if from != src
                        && let Err(e) = share.tree.create_directory(&mut share.conn, &to.path).await
                    {
                        job.fail(&to.name(), &self.t.smb_error(&e));
                        continue;
                    }
                    match fs::read_dir(&from) {
                        Ok(entries) => {
                            for e in entries {
                                match e {
                                    Ok(e) => {
                                        let name = e.file_name();
                                        stack.push((from.join(&name), to.join(&name.to_string_lossy())));
                                    }
                                    Err(e) => job.skip(&file_name(&from), &self.t.io_error(&e)),
                                }
                            }
                        }
                        Err(e) => job.fail_io(&from, &e, self.t),
                    }
                } else {
                    job.skip(&file_name(&from), self.t.special_file);
                }
            }
            let (ops, j, s) = (self.clone(), job.clone(), share.clone());
            each(files, move |(from, to, meta)| {
                let (mut share, job, t) = (s.clone(), j.clone(), ops.t);
                async move {
                    if job.cancelled() {
                        return;
                    }
                    match upload_file(&job, &mut share, &from, &to.path, &meta).await {
                        Ok(()) => job.file_done(),
                        Err(Transfer::Smb(e)) => job.fail(&to.name(), &t.smb_error(&e)),
                        Err(Transfer::Io(e)) => job.fail_io(&from, &e, t),
                        Err(Transfer::Cancelled) => {}
                    }
                }
            })
            .await;
            if job.action == Action::Move && !job.cancelled() && job.failures() == before {
                remove_tree(&src).unwrap_or_else(|e| job.fail_io(&src, &e, self.t));
            }
        }
    }

    /// Finds a free name in an SMB directory, and creates it if it is for a directory.
    async fn claim(&self, job: &Job, share: &mut Share, dir: &SmbLoc, name: &OsStr, is_dir: bool) -> Option<String> {
        for n in free_names(name, is_dir) {
            let n = n.to_string_lossy().into_owned();
            let path = dir.join(&n).path;
            let free = if is_dir {
                share.tree.create_directory(&mut share.conn, &path).await.map(|_| true)
            } else {
                share.tree.stat(&mut share.conn, &path).await.map(|_| false)
            };
            match free {
                Ok(true) => return Some(n),
                Ok(false) => {}
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == ErrorKind::NotFound && !is_dir => return Some(n),
                Err(e) => {
                    job.fail(&n, &self.t.smb_error(&e));
                    return None;
                }
            }
        }
        None
    }

    async fn remote_to_remote(&self, job: &Arc<Job>, sources: Vec<SmbLoc>, dir: &SmbLoc) {
        let Some(mut to_share) = self.share(job, dir).await else { return };
        for src in sources {
            if job.cancelled() {
                return;
            }
            if Loc::Smb(dir.clone()).is_within(&Loc::Smb(src.clone())) {
                job.fail(&src.name(), self.t.into_itself);
                continue;
            }
            let same_share = src.authority() == dir.authority() && src.share == dir.share;
            if job.action == Action::Move && same_share {
                self.rename_remote(job, &mut to_share, &src, dir).await;
                continue;
            }
            let Some(mut from_share) = self.share(job, &src).await else { continue };
            let Some(items) = self.expand(job, &mut from_share, &src).await else { continue };
            let before = job.failures();
            let is_dir = items[0].kind == Kind::Dir;
            let name = src.name();
            let Some(name) = self.claim(job, &mut to_share, dir, OsStr::new(&name), is_dir).await else { continue };
            let to = dir.join(&name);
            job.created.lock().unwrap().push(name.into_bytes());
            let mut files = vec![];
            for item in items {
                let (from, to) = if item.rel.is_empty() {
                    (src.clone(), to.clone())
                } else {
                    (src.join(&item.rel), to.join(&item.rel))
                };
                match item.kind {
                    Kind::Dir if item.rel.is_empty() => {}
                    Kind::Dir => {
                        if let Err(e) = to_share.tree.create_directory(&mut to_share.conn, &to.path).await {
                            job.fail(&to.name(), &self.t.smb_error(&e));
                        }
                    }
                    Kind::LinkDir => job.skip(&from.name(), self.t.link_to_dir),
                    _ => {
                        job.plan(item.size);
                        files.push((from, to, item));
                    }
                }
            }
            let (ops, j, a, b) = (self.clone(), job.clone(), from_share.clone(), to_share.clone());
            each(files, move |(from, to, item)| {
                let (mut a, mut b, job, t) = (a.clone(), b.clone(), j.clone(), ops.t);
                async move {
                    if job.cancelled() {
                        return;
                    }
                    match relay_file(&job, &mut a, &from.path, &mut b, &to.path, &item, same_share).await {
                        Ok(()) => job.file_done(),
                        Err(Transfer::Smb(e)) => job.fail(&from.name(), &t.smb_error(&e)),
                        Err(Transfer::Io(e)) => job.fail(&from.name(), &t.io_error(&e)),
                        Err(Transfer::Cancelled) => {}
                    }
                }
            })
            .await;
            if job.action == Action::Move && !job.cancelled() && job.failures() == before {
                self.delete_remote_tree(job, &src).await;
            }
        }
    }

    async fn rename_remote(&self, job: &Job, share: &mut Share, src: &SmbLoc, dir: &SmbLoc) {
        if Loc::Smb(src.clone()).parent() == Some(Loc::Smb(dir.clone())) {
            return;
        }
        let is_dir = match share.tree.stat(&mut share.conn, &src.path).await {
            Ok(i) => i.is_directory,
            Err(e) => return job.fail(&src.name(), &self.t.smb_error(&e)),
        };
        let name = src.name();
        for n in free_names(OsStr::new(&name), is_dir) {
            let n = n.to_string_lossy().into_owned();
            match share.tree.rename(&mut share.conn, &src.path, &dir.join(&n).path).await {
                Ok(()) => {
                    job.file_done();
                    job.created.lock().unwrap().push(n.into_bytes());
                    return;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return job.fail(&src.name(), &self.t.smb_error(&e)),
            }
        }
    }

    async fn delete_remote(&self, job: &Arc<Job>, sources: Vec<SmbLoc>) {
        for src in sources {
            if job.cancelled() {
                return;
            }
            self.delete_remote_tree(job, &src).await;
        }
    }

    async fn delete_remote_tree(&self, job: &Arc<Job>, src: &SmbLoc) {
        let Some(mut share) = self.share(job, src).await else { return };
        let Some(items) = self.expand(job, &mut share, src).await else { return };
        let at = |rel: &str| if rel.is_empty() { src.clone() } else { src.join(rel) };
        let (dirs, files): (Vec<_>, Vec<_>) = items.into_iter().partition(|i| i.kind == Kind::Dir);
        let deleting = job.action == Action::Delete;
        if deleting {
            job.total_files.fetch_add((dirs.len() + files.len()) as u64, Relaxed);
        }
        let (j, s, t) = (job.clone(), share.clone(), self.t);
        let files: Vec<_> = files.into_iter().map(|i| (at(&i.rel), i.kind)).collect();
        each(files, move |(loc, kind)| {
            let (job, mut share) = (j.clone(), s.clone());
            async move {
                if job.cancelled() {
                    return;
                }
                let r = match kind {
                    Kind::File => share.tree.delete_file(&mut share.conn, &loc.path).await,
                    _ => share.tree.delete_link(&mut share.conn, &loc.path).await,
                };
                match r {
                    Ok(()) if deleting => job.file_done(),
                    Ok(()) => {}
                    Err(e) => job.fail(&loc.name(), &t.smb_error(&e)),
                }
            }
        })
        .await;
        // Deepest first. They are listed parents first, level by level.
        for d in dirs.iter().rev() {
            if job.cancelled() {
                return;
            }
            let loc = at(&d.rel);
            match share.tree.delete_directory(&mut share.conn, &loc.path).await {
                Ok(()) if deleting => job.file_done(),
                Ok(()) => {}
                Err(e) => job.fail(&loc.name(), &t.smb_error(&e)),
            }
        }
    }

    // ---- single items ----

    /// Renames an entry in place. Fails if the new name is taken.
    pub fn rename(&self, from: Loc, name: String) {
        let Some(dir) = from.parent() else { return };
        self.quick(dir.clone(), name.clone(), move |ops| match (&from, &dir) {
            (Loc::Local(p), Loc::Local(d)) => rename_noreplace(p, &d.join(&name)).map_err(|e| ops.t.io_error(&e)),
            (Loc::Smb(s), Loc::Smb(d)) => {
                ops.on_share(s, async |share| share.tree.rename(&mut share.conn, &s.path, &d.join(&name).path).await)
            }
            _ => Ok(()),
        });
    }

    /// Creates an empty file or directory, with any missing parents.
    pub fn create(&self, dir: Loc, name: String, is_dir: bool) {
        let first = name.split('/').next().unwrap_or("").to_string();
        self.quick(dir.clone(), first, move |ops| match &dir {
            Loc::Local(d) => {
                let path = d.join(&name);
                let make = || {
                    if is_dir && path.symlink_metadata().is_ok() {
                        return Err(io::Error::from_raw_os_error(libc::EEXIST));
                    } else if is_dir {
                        return fs::create_dir_all(&path);
                    }
                    fs::create_dir_all(path.parent().unwrap_or(d))?;
                    File::create_new(&path).map(|_| ())
                };
                make().map_err(|e| ops.t.io_error(&e))
            }
            Loc::Smb(s) => ops.on_share(s, async |share| {
                let parts: Vec<&str> = name.split('/').collect();
                let dirs = if is_dir { parts.len() } else { parts.len() - 1 };
                for n in 1..=dirs {
                    let path = s.join(&parts[..n].join("/")).path;
                    match share.tree.create_directory(&mut share.conn, &path).await {
                        Err(e) if e.kind() == ErrorKind::AlreadyExists && n < parts.len() => {}
                        r => r?,
                    }
                }
                if !is_dir {
                    let path = s.join(&name).path;
                    share.tree.write_file_compound_exclusive(&mut share.conn, &path, b"").await?;
                }
                Ok(())
            }),
        });
    }

    fn on_share(&self, at: &SmbLoc, f: impl AsyncFnOnce(&mut Share) -> Result<(), SmbError>) -> Result<(), String> {
        self.smb.runtime().block_on(async {
            let mut share = self.smb.share(at).await.map_err(|e| e.text(self.t))?;
            f(&mut share).await.map_err(|e| self.t.smb_error(&e))
        })
    }

    fn quick(&self, dir: Loc, focus: String, f: impl FnOnce(&Ops) -> Result<(), String> + Send + 'static) {
        let ops = self.clone();
        std::thread::spawn(move || {
            let r = f(&ops);
            let error = r.is_err();
            let focus = r.is_ok().then(|| (dir.clone(), focus.into_bytes()));
            ops.tx.send(Msg::Done { text: r.err().unwrap_or_default(), error, focus, touched: vec![dir] });
        });
    }
}

struct RemoteItem {
    rel: String,
    kind: Kind,
    size: u64,
    mtime: i64,
}

enum Transfer {
    Smb(SmbError),
    Io(io::Error),
    Cancelled,
}

impl From<SmbError> for Transfer {
    fn from(e: SmbError) -> Self {
        Transfer::Smb(e)
    }
}

impl From<io::Error> for Transfer {
    fn from(e: io::Error) -> Self {
        Transfer::Io(e)
    }
}

/// Runs `f` on every item, a limited number at a time.
async fn each<T, F>(items: Vec<T>, f: impl Fn(T) -> F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let gate = Arc::new(Semaphore::new(IN_FLIGHT));
    let mut tasks = JoinSet::new();
    for item in items {
        let slot = gate.clone().acquire_owned().await;
        let work = f(item);
        tasks.spawn(async move {
            work.await;
            drop(slot);
        });
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
}

async fn download_file(
    job: &Job,
    share: &mut Share,
    from: &str,
    to: &Path,
    size: u64,
    mtime: i64,
) -> Result<(), Transfer> {
    let mut out = File::create_new(to)?;
    if size > 0 && size <= SMALL {
        let data = share.tree.read_file_compound_sized(&mut share.conn, from, size).await?;
        out.write_all(&data)?;
        job.bytes.fetch_add(size, Relaxed);
    } else if size > 0 {
        let mut download = share.tree.download(&mut share.conn, from).await?;
        while let Some(chunk) = download.next_chunk().await {
            let chunk = chunk?;
            out.write_all(&chunk)?;
            job.bytes.fetch_add(chunk.len() as u64, Relaxed);
            if job.cancelled() {
                return Err(Transfer::Cancelled);
            }
        }
    }
    out.set_modified(UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64))?;
    Ok(())
}

async fn upload_file(job: &Job, share: &mut Share, from: &Path, to: &str, meta: &fs::Metadata) -> Result<(), Transfer> {
    let times = FileTimes::new().set_modified(meta.modified()?);
    if meta.len() <= SMALL {
        let data = fs::read(from)?;
        share.tree.write_file_compound_exclusive(&mut share.conn, to, &data).await?;
        share.tree.set_times(&mut share.conn, to, times).await?;
        job.bytes.fetch_add(data.len() as u64, Relaxed);
        return Ok(());
    }
    let mut input = File::open(from)?;
    let mut writer = share.tree.create_file_writer_exclusive(share.conn.clone(), to).await?;
    let mut buf = vec![0; CHUNK];
    let result = loop {
        if job.cancelled() {
            break Err(Transfer::Cancelled);
        }
        match input.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                if let Err(e) = writer.write_chunk(&buf[..n]).await {
                    break Err(e.into());
                }
                job.bytes.fetch_add(n as u64, Relaxed);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e.into()),
        }
    };
    if let Err(e) = result {
        let _ = writer.abort().await;
        let _ = share.tree.delete_file(&mut share.conn, to).await;
        return Err(e);
    }
    writer.set_times(times).await?;
    writer.finish().await?;
    Ok(())
}

/// Copies between SMB places: on the server itself if it can, otherwise through this machine.
async fn relay_file(
    job: &Job,
    a: &mut Share,
    from: &str,
    b: &mut Share,
    to: &str,
    item: &RemoteItem,
    same_share: bool,
) -> Result<(), Transfer> {
    if same_share {
        match a.tree.server_side_copy_file(&mut a.conn, from, to).await {
            Ok(_) => {
                job.bytes.fetch_add(item.size, Relaxed);
                set_mtime(b, to, item.mtime).await?;
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::Unsupported => {
                let _ = b.tree.delete_file(&mut b.conn, to).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    if item.size <= SMALL {
        let data = match item.size {
            0 => vec![],
            size => a.tree.read_file_compound_sized(&mut a.conn, from, size).await?,
        };
        b.tree.write_file_compound_exclusive(&mut b.conn, to, &data).await?;
        job.bytes.fetch_add(item.size, Relaxed);
        set_mtime(b, to, item.mtime).await?;
        return Ok(());
    }
    let mut download = a.tree.download(&mut a.conn, from).await?;
    let mut writer = b.tree.create_file_writer_exclusive(b.conn.clone(), to).await?;
    let result = loop {
        if job.cancelled() {
            break Err(Transfer::Cancelled);
        }
        match download.next_chunk().await {
            None => break Ok(()),
            Some(Err(e)) => break Err(e.into()),
            Some(Ok(chunk)) => {
                if let Err(e) = writer.write_chunk(&chunk).await {
                    break Err(e.into());
                }
                job.bytes.fetch_add(chunk.len() as u64, Relaxed);
            }
        }
    };
    if let Err(e) = result {
        let _ = writer.abort().await;
        let _ = b.tree.delete_file(&mut b.conn, to).await;
        return Err(e);
    }
    writer.finish().await?;
    set_mtime(b, to, item.mtime).await?;
    Ok(())
}

async fn set_mtime(share: &mut Share, path: &str, mtime: i64) -> Result<(), SmbError> {
    let time = UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64);
    share.tree.set_times(&mut share.conn, path, FileTimes::new().set_modified(time)).await
}

/// `name.ext`, then `name (2).ext`, `name (3).ext` and so on.
fn free_names(name: &OsStr, is_dir: bool) -> impl Iterator<Item = OsString> + use<> {
    let name = name.as_bytes().to_vec();
    let dot = match name.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 && !is_dir => i,
        _ => name.len(),
    };
    (1..10_000).map(move |n| {
        if n == 1 {
            return OsString::from_vec(name.clone());
        }
        let mut out = name[..dot].to_vec();
        out.extend_from_slice(format!(" ({n})").as_bytes());
        out.extend_from_slice(&name[dot..]);
        OsString::from_vec(out)
    })
}

fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    let a = CString::new(from.as_os_str().as_bytes())?;
    let b = CString::new(to.as_os_str().as_bytes())?;
    let at = libc::AT_FDCWD;
    if unsafe { libc::renameat2(at, a.as_ptr(), at, b.as_ptr(), libc::RENAME_NOREPLACE) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    // Some file systems, NFS among them, do not know the flag.
    if e.raw_os_error() == Some(libc::EINVAL) {
        if to.symlink_metadata().is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        return fs::rename(from, to);
    }
    Err(e)
}

fn rename_to_free(src: &Path, dir: &Path, is_dir: bool) -> io::Result<OsString> {
    for name in free_names(src.file_name().unwrap_or_default(), is_dir) {
        match rename_noreplace(src, &dir.join(&name)) {
            Ok(()) => return Ok(name),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

fn copy_file(job: &Job, from: &Path, to: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
    }
    if !meta.is_file() {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }
    let src = File::open(from)?;
    let dst = OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
    let result = copy_data(job, &src, &dst, meta.len()).and_then(|_| {
        dst.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o7777))?;
        dst.set_modified(meta.modified()?)
    });
    if result.is_err() {
        let _ = fs::remove_file(to);
    }
    result
}

/// Shares the blocks if the file system can, lets the kernel copy if not, and reads and writes
/// as the last resort.
fn copy_data(job: &Job, mut src: &File, mut dst: &File, size: u64) -> io::Result<()> {
    if size > 0 && unsafe { libc::ioctl(dst.as_raw_fd(), libc::FICLONE, src.as_raw_fd()) } == 0 {
        job.bytes.fetch_add(size, Relaxed);
        return Ok(());
    }
    let cancelled = || Err(io::ErrorKind::Interrupted.into());
    let null = std::ptr::null_mut();
    let mut copied = 0u64;
    loop {
        if job.cancelled() {
            return cancelled();
        }
        let n = unsafe { libc::copy_file_range(src.as_raw_fd(), null, dst.as_raw_fd(), null, 32 << 20, 0) };
        match n {
            0 if copied >= size && size > 0 => return Ok(()),
            // Files in /proc and the like claim to be empty; ask by reading.
            0 => break,
            n if n > 0 => {
                copied += n as u64;
                job.bytes.fetch_add(n as u64, Relaxed);
            }
            _ => match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::Interrupted => {}
                _ if copied == 0 => break,
                e => return Err(e),
            },
        }
    }
    let mut buf = vec![0; CHUNK];
    loop {
        if job.cancelled() {
            return cancelled();
        }
        let n = match src.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        job.bytes.fetch_add(n as u64, Relaxed);
    }
}

/// Deletes without following links.
fn remove_tree(p: &Path) -> io::Result<()> {
    if !p.symlink_metadata()?.is_dir() {
        return fs::remove_file(p);
    }
    let entries = fs::read_dir(p)?.collect::<io::Result<Vec<_>>>()?;
    entries
        .par_iter()
        .try_for_each(|e| if e.file_type()?.is_dir() { remove_tree(&e.path()) } else { fs::remove_file(e.path()) })?;
    fs::remove_dir(p)
}

fn trash(p: &Path) -> io::Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"));
    trash_in(p, &data)
}

/// Moves to the trash as the freedesktop.org trash specification says: the home trash, which is
/// in `data`, or the one at the top of the file system the file is on.
fn trash_in(p: &Path, data: &Path) -> io::Result<()> {
    let dev = p.symlink_metadata()?.dev();
    fs::create_dir_all(data)?;
    let (root, recorded) = if data.metadata()?.dev() == dev {
        (data.join("Trash"), p.to_path_buf())
    } else {
        let mut top = p.parent().unwrap_or(p);
        while let Some(up) = top.parent()
            && up.metadata()?.dev() == dev
        {
            top = up;
        }
        let uid = unsafe { libc::getuid() };
        (top.join(format!(".Trash-{uid}")), p.strip_prefix(top).unwrap_or(p).to_path_buf())
    };
    let (files, info) = (root.join("files"), root.join("info"));
    for d in [&files, &info] {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(d)?;
    }
    let text = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(recorded.as_os_str().as_bytes()),
        local_time(None, b"%Y-%m-%dT%H:%M:%S\0"),
    );
    for name in free_names(p.file_name().unwrap_or_default(), false) {
        let mut record = name.clone();
        record.push(".trashinfo");
        let record = info.join(record);
        let mut f = match File::create_new(&record) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        f.write_all(text.as_bytes())?;
        match rename_noreplace(p, &files.join(&name)) {
            Ok(()) => return Ok(()),
            Err(e) => {
                fs::remove_file(&record)?;
                if e.raw_os_error() != Some(libc::EEXIST) {
                    return Err(e);
                }
            }
        }
    }
    Err(io::Error::from_raw_os_error(libc::EEXIST))
}

/// Formats seconds since the epoch, or now, in the local time zone. `format` ends with a NUL.
pub fn local_time(seconds: Option<i64>, format: &[u8]) -> String {
    let time = seconds.unwrap_or_else(|| unsafe { libc::time(std::ptr::null_mut()) });
    let mut buf = [0u8; 64];
    assert_eq!(format.last(), Some(&0));
    let n = unsafe {
        let mut tm = std::mem::zeroed();
        if libc::localtime_r(&time, &mut tm).is_null() {
            return String::new();
        }
        libc::strftime(buf.as_mut_ptr().cast(), buf.len(), format.as_ptr().cast(), &tm)
    };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus;
    use crate::i18n::strings;

    fn run(action: Action, sources: &[PathBuf], dest: Option<&Path>) -> Arc<Job> {
        let (tx, _rx) = bus::channel();
        let ops = Ops { smb: Smb::new(&[]), tx, t: strings() };
        let job = Arc::new(Job::new(action));
        let dest = dest.map(|d| Loc::Local(d.into()));
        ops.run(&job, sources.iter().map(|p| Loc::Local(p.clone())).collect(), dest.as_ref());
        job
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sokudir-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn free_names_number_before_the_extension() {
        let names = |n: &str, dir| free_names(OsStr::new(n), dir).nth(1).unwrap().into_string().unwrap();
        assert_eq!(names("a.tar", false), "a (2).tar");
        assert_eq!(names("a.d", true), "a.d (2)");
        assert_eq!(names(".rc", false), ".rc (2)");
    }

    #[test]
    fn copies_trees_without_overwriting() {
        let d = scratch("copy");
        fs::create_dir_all(d.join("src/in/ner")).unwrap();
        fs::create_dir(d.join("dst")).unwrap();
        fs::write(d.join("src/in/ner/f"), vec![7; 3_000_000]).unwrap();
        fs::write(d.join("src/empty"), b"").unwrap();
        fs::set_permissions(d.join("src/empty"), fs::Permissions::from_mode(0o751)).unwrap();
        File::open(d.join("src/empty")).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(5)).unwrap();
        std::os::unix::fs::symlink("in", d.join("src/link")).unwrap();
        for copy in ["src", "src (2)"] {
            let job = run(Action::Copy, &[d.join("src")], Some(&d.join("dst")));
            assert_eq!(*job.errors.lock().unwrap(), (None, 0));
            let to = d.join("dst").join(copy);
            assert_eq!(fs::read(to.join("in/ner/f")).unwrap(), vec![7; 3_000_000]);
            assert_eq!(fs::read_link(to.join("link")).unwrap(), Path::new("in"));
            let m = to.join("empty").metadata().unwrap();
            assert_eq!((m.mode() & 0o777, m.mtime()), (0o751, 5));
            assert_eq!(job.bytes.load(Relaxed), 3_000_000);
        }
        assert_eq!(run(Action::Copy, &[d.join("src")], Some(&d.join("src/in"))).failures(), 1);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn only_a_move_fails_for_skipped_entries() {
        for (action, failures) in [(Action::Copy, 0), (Action::Move, 1)] {
            let job = Job::new(action);
            job.skip("link", "why");
            assert_eq!(job.failures(), failures);
        }
    }

    #[test]
    fn interruptions_are_failures_unless_cancelled() {
        let job = Job::new(Action::Move);
        let e = io::Error::from_raw_os_error(libc::EINTR);
        job.fail_io(Path::new("f"), &e, strings());
        assert_eq!(job.failures(), 1);
        job.cancel.store(true, Relaxed);
        job.fail_io(Path::new("f"), &e, strings());
        assert_eq!(job.failures(), 1);
    }

    #[test]
    fn moves_and_deletes() {
        let d = scratch("move");
        fs::create_dir_all(d.join("a/sub")).unwrap();
        fs::create_dir(d.join("b")).unwrap();
        fs::write(d.join("a/f.txt"), b"new").unwrap();
        fs::write(d.join("b/f.txt"), b"old").unwrap();
        let job = run(Action::Move, &[d.join("a/f.txt"), d.join("a/sub")], Some(&d.join("b")));
        assert_eq!(job.failures(), 0);
        assert_eq!(fs::read(d.join("b/f.txt")).unwrap(), b"old");
        assert_eq!(fs::read(d.join("b/f (2).txt")).unwrap(), b"new");
        assert!(d.join("b/sub").is_dir() && !d.join("a/f.txt").exists());
        std::os::unix::fs::symlink(d.join("a"), d.join("b/to-a")).unwrap();
        assert_eq!(run(Action::Delete, &[d.join("b")], None).failures(), 0);
        assert!(d.join("a").is_dir() && !d.join("b").exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn trashes_to_the_home_trash() {
        let d = scratch("trash");
        let (file, trash) = (d.join("100% é.txt"), d.join("data/Trash"));
        for (text, name) in [("first", "100% é.txt"), ("second", "100% é (2).txt")] {
            fs::write(&file, text).unwrap();
            trash_in(&file, &d.join("data")).unwrap();
            assert!(!file.exists());
            assert_eq!(fs::read_to_string(trash.join("files").join(name)).unwrap(), text);
            let info = fs::read_to_string(trash.join("info").join(format!("{name}.trashinfo"))).unwrap();
            let path = format!("Path={}/100%25%20%C3%A9.txt", d.to_str().unwrap());
            assert_eq!(info.lines().take(2).collect::<Vec<_>>(), ["[Trash Info]", path.as_str()]);
        }
        fs::remove_dir_all(&d).unwrap();
    }
}
