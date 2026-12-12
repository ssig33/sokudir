//! Programs can only open paths, so files on SMB servers are shown to them through a read-only
//! FUSE file system that fetches exactly the parts they read.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    KernelConfig, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, Request,
};
use smb2::{ErrorKind, FileReader};

use crate::loc::SmbLoc;
use crate::smb::{Failure, Smb, nanos};

const TTL: Duration = Duration::from_secs(5);

/// Where SMB files appear, mounted when the first one is opened.
pub struct Mount {
    smb: Smb,
    active: Option<Active>,
}

struct Active {
    session: BackgroundSession,
    dir: PathBuf,
    state: Arc<State>,
    last_launch: Instant,
}

impl Mount {
    pub fn new(smb: Smb) -> Mount {
        Mount { smb, active: None }
    }

    /// The path of an SMB file for other programs.
    pub fn path(&mut self, at: &SmbLoc) -> io::Result<PathBuf> {
        if self.active.is_none() {
            let runtime = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
            remove_dead(&runtime);
            let dir = runtime.join(format!("sokudir-{}", std::process::id()));
            std::fs::create_dir_all(&dir)?;
            let state = Arc::new(State::default());
            let fs = SmbFs { smb: self.smb.clone(), state: state.clone() };
            let mut config = Config::default();
            config.mount_options = vec![
                MountOption::RO,
                MountOption::NoSuid,
                MountOption::NoDev,
                MountOption::FSName("sokudir".into()),
                MountOption::Subtype("smb".into()),
            ];
            let session = fuser::spawn_mount(fs, &dir, &config)?;
            self.active = Some(Active { session, dir, state, last_launch: Instant::now() });
        }
        let active = self.active.as_mut().unwrap();
        active.last_launch = Instant::now();
        Ok(active.dir.join(at.authority()).join(&at.share).join(&at.path))
    }

    /// Unmounts once no program is using a file any more.
    pub fn finish(self) {
        let Some(active) = self.active else { return };
        let mut idle = active.last_launch.max(Instant::now() - Duration::from_secs(8));
        while idle.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(200));
            if active.state.open.load(Relaxed) > 0 {
                idle = Instant::now();
            }
        }
        let _ = active.session.umount_and_join();
        let _ = std::fs::remove_dir(&active.dir);
    }
}

/// Removes mounts of processes that were killed before they could do it themselves.
fn remove_dead(runtime: &Path) {
    for e in std::fs::read_dir(runtime).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name.to_str().and_then(|n| n.strip_prefix("sokudir-")).and_then(|p| p.parse::<u32>().ok());
        if pid.is_some_and(|p| !Path::new(&format!("/proc/{p}")).exists()) {
            let _ = Command::new("fusermount3").arg("-uq").arg(e.path()).status();
            let _ = std::fs::remove_dir(e.path());
        }
    }
}

#[derive(Default)]
struct State {
    nodes: Mutex<Nodes>,
    files: Mutex<HashMap<u64, Arc<FileReader>>>,
    next_file: AtomicU64,
    open: AtomicU64,
}

/// Inode numbers, given out as paths are seen. Number 1 is the root.
#[derive(Default)]
struct Nodes {
    by_loc: HashMap<SmbLoc, u64>,
    locs: Vec<SmbLoc>,
}

impl Nodes {
    fn number(&mut self, loc: &SmbLoc) -> u64 {
        if loc.host.is_empty() {
            return 1;
        }
        *self.by_loc.entry(loc.clone()).or_insert_with(|| {
            self.locs.push(loc.clone());
            self.locs.len() as u64 + 1
        })
    }

    fn loc(&self, ino: INodeNo) -> Option<SmbLoc> {
        match u64::from(ino) {
            1 => Some(SmbLoc::default()),
            n => self.locs.get(n as usize - 2).cloned(),
        }
    }
}

struct SmbFs {
    smb: Smb,
    state: Arc<State>,
}

fn attr(ino: u64, dir: bool, size: u64, mtime: i64) -> FileAttr {
    let time = UNIX_EPOCH + Duration::from_nanos(mtime.max(0) as u64);
    FileAttr {
        ino: INodeNo(ino),
        size,
        blocks: size.div_ceil(512),
        atime: time,
        mtime: time,
        ctime: time,
        crtime: time,
        kind: if dir { FileType::Directory } else { FileType::RegularFile },
        perm: if dir { 0o555 } else { 0o444 },
        nlink: 1,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 1 << 20,
        flags: 0,
    }
}

fn errno(e: &Failure) -> Errno {
    match e {
        Failure::Login { .. } => Errno::EACCES,
        Failure::Other(e) => match e.kind() {
            ErrorKind::NotFound => Errno::ENOENT,
            ErrorKind::AccessDenied | ErrorKind::AuthRequired => Errno::EACCES,
            ErrorKind::NotADirectory => Errno::ENOTDIR,
            ErrorKind::IsADirectory => Errno::EISDIR,
            _ => Errno::EIO,
        },
    }
}

async fn stat(smb: &Smb, at: &SmbLoc, ino: u64) -> Result<FileAttr, Failure> {
    if at.path.is_empty() {
        return Ok(attr(ino, true, 0, 0));
    }
    let mut share = smb.share(at).await?;
    let info = share.tree.stat(&mut share.conn, &at.path).await?;
    Ok(attr(ino, info.is_directory, info.size, nanos(info.modified)))
}

impl Filesystem for SmbFs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Both settings are limits the kernel may lower further.
        let _ = config.set_max_readahead(4 << 20);
        let _ = config.set_max_background(64);
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let (smb, state) = (self.smb.clone(), self.state.clone());
        let parent = state.nodes.lock().unwrap().loc(parent);
        let (Some(parent), Some(name)) = (parent, name.to_str().map(String::from)) else {
            return reply.error(Errno::ENOENT);
        };
        // Desktop programs probe for these in every directory they see.
        if parent.path.is_empty() && name.starts_with('.') {
            return reply.error(Errno::ENOENT);
        }
        self.smb.runtime().spawn(async move {
            let at = parent.join(&name);
            let ino = state.nodes.lock().unwrap().number(&at);
            match stat(&smb, &at, ino).await {
                Ok(a) => reply.entry(&TTL, &a, Generation(0)),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let Some(at) = self.state.nodes.lock().unwrap().loc(ino) else { return reply.error(Errno::ENOENT) };
        let smb = self.smb.clone();
        self.smb.runtime().spawn(async move {
            match stat(&smb, &at, ino.into()).await {
                Ok(a) => reply.attr(&TTL, &a),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    fn open(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let Some(at) = self.state.nodes.lock().unwrap().loc(ino) else { return reply.error(Errno::ENOENT) };
        let (smb, state) = (self.smb.clone(), self.state.clone());
        self.smb.runtime().spawn(async move {
            let open = async {
                let share = smb.share(&at).await?;
                Ok::<_, Failure>(share.tree.open_file_reader(share.conn, &at.path).await?)
            };
            match open.await {
                Ok(reader) => {
                    let id = state.next_file.fetch_add(1, Relaxed);
                    state.files.lock().unwrap().insert(id, Arc::new(reader));
                    state.open.fetch_add(1, Relaxed);
                    reply.opened(FileHandle(id), FopenFlags::FOPEN_KEEP_CACHE);
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let reader = self.state.files.lock().unwrap().get(&u64::from(fh)).cloned();
        let Some(reader) = reader else { return reply.error(Errno::EBADF) };
        self.smb.runtime().spawn(async move {
            let len = (size as u64).min(reader.size().saturating_sub(offset));
            if len == 0 {
                return reply.data(&[]);
            }
            match reader.read_at(offset, len).await {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(errno(&e.into())),
            }
        });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let reader = self.state.files.lock().unwrap().remove(&u64::from(fh));
        self.state.open.fetch_sub(1, Relaxed);
        reply.ok();
        self.smb.runtime().spawn(async move {
            if let Some(reader) = reader.and_then(Arc::into_inner) {
                let _ = reader.close().await;
            }
        });
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(at) = self.state.nodes.lock().unwrap().loc(ino) else { return reply.error(Errno::ENOENT) };
        let (smb, state) = (self.smb.clone(), self.state.clone());
        self.smb.runtime().spawn(async move {
            let list = match smb.list(&at, |_| {}).await {
                Ok(l) => l,
                Err(e) => return reply.error(errno(&e)),
            };
            let mut nodes = state.nodes.lock().unwrap();
            for i in offset as u32..list.len() as u32 {
                let name = String::from_utf8_lossy(list.name(i)).into_owned();
                let kind = if list.entry(i).kind.is_dir() { FileType::Directory } else { FileType::RegularFile };
                if reply.add(INodeNo(nodes.number(&at.join(&name))), i as u64 + 1, kind, &name) {
                    break;
                }
            }
            drop(nodes);
            reply.ok();
        });
    }
}
