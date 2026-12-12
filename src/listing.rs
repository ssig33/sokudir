//! Directory contents, packed for directories with millions of entries: names share one
//! buffer, an entry is 8 bytes, and sizes and times are filled in when someone needs them.

use std::cmp::Ordering;
use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use rayon::prelude::*;

/// Below this many entries, waking the thread pool costs more than it saves.
const PARALLEL: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    /// Symbolic links, by what they lead to.
    LinkDir,
    LinkFile,
    LinkBroken,
    /// Sockets, pipes and devices.
    Other,
}

impl Kind {
    pub fn is_dir(self) -> bool {
        matches!(self, Kind::Dir | Kind::LinkDir)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Entry {
    offset: u32,
    len: u16,
    pub kind: Kind,
    pub hidden: bool,
}

/// Size in bytes and modification time in nanoseconds. A time of 0 means not known yet.
#[derive(Default)]
struct Meta {
    size: AtomicU64,
    mtime: AtomicI64,
}

const FAILED: i64 = i64::MIN;

#[derive(Default)]
pub struct Listing {
    names: Vec<u8>,
    entries: Vec<Entry>,
    meta: Vec<Meta>,
    dir: Option<OwnedFd>,
}

impl Listing {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn entry(&self, i: u32) -> Entry {
        self.entries[i as usize]
    }

    pub fn name(&self, i: u32) -> &[u8] {
        let e = self.entries[i as usize];
        &self.names[e.offset as usize..e.offset as usize + e.len as usize]
    }

    /// Size and modification time (nanoseconds), if known.
    pub fn meta(&self, i: u32) -> Option<(u64, i64)> {
        let m = &self.meta[i as usize];
        match m.mtime.load(Relaxed) {
            0 | FAILED => None,
            t => Some((m.size.load(Relaxed), t)),
        }
    }

    pub fn needs_meta(&self, i: u32) -> bool {
        self.dir.is_some() && self.meta[i as usize].mtime.load(Relaxed) == 0
    }

    pub fn push(&mut self, name: &[u8], kind: Kind, hidden: bool, meta: Option<(u64, i64)>) {
        self.entries.push(Entry { offset: self.names.len() as u32, len: name.len() as u16, kind, hidden });
        self.names.extend_from_slice(name);
        self.meta.push(Meta::default());
        if let Some((size, mtime)) = meta {
            self.set_meta(self.entries.len() as u32 - 1, size, mtime);
        }
    }

    fn set_meta(&self, i: u32, size: u64, mtime: i64) {
        let m = &self.meta[i as usize];
        m.size.store(size, Relaxed);
        m.mtime.store(if mtime == 0 { 1 } else { mtime }, Relaxed);
    }

    /// A copy of the first entries read so far, to show while the rest is being read.
    pub fn snapshot(&self) -> Listing {
        let meta = self
            .meta
            .iter()
            .map(|m| Meta { size: AtomicU64::new(m.size.load(Relaxed)), mtime: AtomicI64::new(m.mtime.load(Relaxed)) });
        Listing {
            names: self.names.clone(),
            entries: self.entries.clone(),
            meta: meta.collect(),
            dir: self.dir.as_ref().and_then(|d| d.try_clone().ok()),
        }
    }

    pub fn same_names(&self, other: &Listing) -> bool {
        self.entries == other.entries && self.names == other.names
    }

    pub fn find(&self, name: &[u8]) -> Option<u32> {
        (0..self.len() as u32).find(|&i| self.name(i) == name)
    }

    /// Reads sizes and times from the disk.
    pub fn stat(&self, i: u32) {
        let Some(dir) = &self.dir else { return };
        match stat_at(dir, self.name(i), self.entry(i).kind == Kind::LinkBroken) {
            Some(st) => self.set_meta(i, st.st_size as u64, st.st_mtime * 1_000_000_000 + st.st_mtime_nsec),
            None => self.meta[i as usize].mtime.store(FAILED, Relaxed),
        }
    }

    pub fn stat_all(&self) {
        let one = |i: u32| {
            if self.needs_meta(i) {
                self.stat(i)
            }
        };
        if self.len() < 256 {
            (0..self.len() as u32).for_each(one);
        } else {
            (0..self.len() as u32).into_par_iter().with_min_len(64).for_each(one);
        }
    }

    /// Finds out what the symbolic links from `from` on lead to.
    fn resolve_links(&mut self, from: usize) {
        let resolve = |(i, kind): (usize, Kind)| {
            let dir = self.dir.as_ref()?;
            if !matches!(kind, Kind::LinkBroken) {
                return None;
            }
            let st = stat_at(dir, self.name(i as u32), false)?;
            Some((i, if st.st_mode & libc::S_IFMT == libc::S_IFDIR { Kind::LinkDir } else { Kind::LinkFile }))
        };
        let links: Vec<(usize, Kind)> = self.entries[from..]
            .iter()
            .enumerate()
            .filter(|(_, e)| e.kind == Kind::LinkBroken)
            .map(|(i, e)| (from + i, e.kind))
            .collect();
        let found: Vec<(usize, Kind)> = if links.len() < 256 {
            links.into_iter().filter_map(resolve).collect()
        } else {
            links.into_par_iter().filter_map(resolve).collect()
        };
        for (i, kind) in found {
            self.entries[i].kind = kind;
        }
    }
}

fn stat_at(dir: &OwnedFd, name: &[u8], nofollow: bool) -> Option<libc::stat> {
    let mut buf = [0u8; 256];
    let name = if name.len() < buf.len() {
        buf[..name.len()].copy_from_slice(name);
        CStr::from_bytes_until_nul(&buf).ok()?.to_owned()
    } else {
        CString::new(name).ok()?
    };
    let mut st = std::mem::MaybeUninit::uninit();
    let flags = if nofollow { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
    let r = unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), st.as_mut_ptr(), flags | libc::AT_NO_AUTOMOUNT) };
    (r == 0).then(|| unsafe { st.assume_init() })
}

/// Tells when to show what has been read so far: soon at first, then ever more rarely, so that
/// the copies never add up to more than a fraction of the reading itself.
pub struct Pace {
    start: Instant,
    next: Duration,
}

impl Pace {
    pub fn new() -> Pace {
        Pace { start: Instant::now(), next: Duration::from_millis(8) }
    }

    pub fn due(&mut self) -> bool {
        let due = self.start.elapsed() >= self.next;
        if due {
            self.next = self.start.elapsed() * 4;
        }
        due
    }
}

/// Reads a local directory. `partial` gets what has been read so far when it takes long, and
/// returns false to stop reading.
pub fn read_dir(path: &Path, mut partial: impl FnMut(&Listing) -> bool) -> io::Result<Listing> {
    let cpath = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut list = Listing { dir: Some(fd.try_clone()?), ..Default::default() };
    let mut buf = vec![0u64; 32 * 1024];
    let mut pace = Pace::new();
    let mut resolved = 0;
    loop {
        let n = unsafe { libc::syscall(libc::SYS_getdents64, fd.as_raw_fd(), buf.as_mut_ptr(), buf.len() * 8) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            break;
        }
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n as usize) };
        let mut at = 0;
        while at < bytes.len() {
            // struct linux_dirent64: u64 ino, i64 off, u16 reclen, u8 type, name with a NUL.
            let reclen = u16::from_ne_bytes([bytes[at + 16], bytes[at + 17]]) as usize;
            let name = &bytes[at + 19..at + reclen];
            let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
            let d_type = bytes[at + 18];
            at += reclen;
            if name == b"." || name == b".." {
                continue;
            }
            let kind = match d_type {
                libc::DT_DIR => Kind::Dir,
                libc::DT_REG => Kind::File,
                libc::DT_LNK => Kind::LinkBroken,
                libc::DT_UNKNOWN => kind_of(&fd, name),
                _ => Kind::Other,
            };
            list.push(name, kind, name[0] == b'.', None);
        }
        if pace.due() {
            list.resolve_links(resolved);
            resolved = list.len();
            if !partial(&list) {
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
    }
    list.resolve_links(resolved);
    Ok(list)
}

/// For file systems that do not report types while listing.
fn kind_of(dir: &OwnedFd, name: &[u8]) -> Kind {
    match stat_at(dir, name, true).map(|st| st.st_mode & libc::S_IFMT) {
        Some(libc::S_IFDIR) => Kind::Dir,
        Some(libc::S_IFREG) => Kind::File,
        Some(libc::S_IFLNK) => Kind::LinkBroken,
        _ => Kind::Other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Name,
    Size,
    Time,
    Ext,
}

impl SortKey {
    pub fn parse(s: &str) -> Option<SortKey> {
        Some(match s {
            "name" => SortKey::Name,
            "size" => SortKey::Size,
            "time" => SortKey::Time,
            "type" => SortKey::Ext,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub reverse: bool,
}

impl Sort {
    pub fn new(key: SortKey) -> Sort {
        Sort { key, reverse: false }
    }
}

/// The entries in display order: directories first, then by `sort`. Names sort naturally
/// (`a2` before `a10`) and ignore ASCII case; sizes and times put the largest and newest first.
pub fn sorted(list: &Listing, sort: Sort) -> Vec<u32> {
    if matches!(sort.key, SortKey::Size | SortKey::Time) {
        list.stat_all();
    }
    let key = |i: u32| -> (u128, u32) {
        let name = list.name(i);
        let key = match sort.key {
            SortKey::Name => prefix(collate(name)),
            SortKey::Ext => prefix(collate(extension(name))),
            SortKey::Size => !(list.meta(i).map_or(0, |m| m.0)) as u128,
            SortKey::Time => !((list.meta(i).map_or(i64::MIN, |m| m.1) as u64) ^ (1 << 63)) as u128,
        };
        (key, i)
    };
    let compare = |a: &(u128, u32), b: &(u128, u32)| -> Ordering {
        let (ea, eb) = (list.entry(a.1), list.entry(b.1));
        let group = eb.kind.is_dir().cmp(&ea.kind.is_dir());
        let (na, nb) = (list.name(a.1), list.name(b.1));
        let within = a.0.cmp(&b.0).then_with(|| {
            let ext = match sort.key {
                SortKey::Ext => collate(extension(na)).cmp(collate(extension(nb))),
                _ => Ordering::Equal,
            };
            ext.then_with(|| collate(na).cmp(collate(nb))).then_with(|| na.cmp(nb))
        });
        group.then(if sort.reverse { within.reverse() } else { within })
    };
    let n = list.len() as u32;
    if list.len() < PARALLEL {
        let mut keyed: Vec<_> = (0..n).map(key).collect();
        keyed.sort_unstable_by(compare);
        keyed.into_iter().map(|k| k.1).collect()
    } else {
        let mut keyed: Vec<_> = (0..n).into_par_iter().map(key).collect();
        keyed.par_sort_unstable_by(compare);
        keyed.into_par_iter().map(|k| k.1).collect()
    }
}

/// A byte sequence that compares like the name should sort: lower case, and each number as `0`,
/// its count of digits, then the digits, so that longer numbers are larger.
fn collate(name: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut i = 0;
    let mut digits_end = 0;
    let mut pending_len = None;
    std::iter::from_fn(move || {
        if let Some(len) = pending_len.take() {
            return Some(len);
        }
        let b = *name.get(i)?;
        if i >= digits_end && b.is_ascii_digit() {
            digits_end = i + name[i..].iter().take_while(|b| b.is_ascii_digit()).count();
            while i + 1 < digits_end && name[i] == b'0' {
                i += 1;
            }
            pending_len = Some((digits_end - i).min(255) as u8);
            return Some(b'0');
        }
        i += 1;
        Some(b.to_ascii_lowercase())
    })
}

fn prefix(bytes: impl Iterator<Item = u8>) -> u128 {
    let mut out = [0u8; 16];
    for (o, b) in out.iter_mut().zip(bytes) {
        *o = b;
    }
    u128::from_be_bytes(out)
}

fn extension(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&b| b == b'.') {
        Some(i) if i > 0 => &name[i + 1..],
        _ => b"",
    }
}

/// Substring search that ignores ASCII case unless the pattern has an upper-case letter.
pub struct Matcher {
    pattern: Vec<u8>,
    fold: bool,
}

impl Matcher {
    pub fn new(pattern: &str) -> Matcher {
        Matcher { pattern: pattern.as_bytes().to_vec(), fold: !pattern.bytes().any(|b| b.is_ascii_uppercase()) }
    }

    pub fn find(&self, name: &[u8]) -> Option<usize> {
        let (&first, rest) = self.pattern.split_first()?;
        let last = name.len().checked_sub(self.pattern.len())?;
        let (a, b) = if self.fold { (first, first.to_ascii_uppercase()) } else { (first, first) };
        (0..=last).find(|&i| {
            (name[i] == a || name[i] == b) && {
                let tail = &name[i + 1..i + 1 + rest.len()];
                if self.fold { tail.eq_ignore_ascii_case(rest) } else { tail == rest }
            }
        })
    }

    pub fn len(&self) -> usize {
        self.pattern.len()
    }
}

/// The part of `order` to show.
pub fn visible(list: &Listing, order: &[u32], hidden: bool, filter: &str) -> Vec<u32> {
    let matcher = (!filter.is_empty()).then(|| Matcher::new(filter));
    let keep =
        |&i: &u32| (hidden || !list.entry(i).hidden) && matcher.as_ref().is_none_or(|m| m.find(list.name(i)).is_some());
    if hidden && filter.is_empty() {
        order.to_vec()
    } else if order.len() < PARALLEL {
        order.iter().copied().filter(keep).collect()
    } else {
        order.par_iter().copied().filter(keep).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[(&str, Kind)]) -> Listing {
        let mut l = Listing::default();
        for (i, (n, k)) in names.iter().enumerate() {
            l.push(n.as_bytes(), *k, n.starts_with('.'), Some((i as u64, 1000 + i as i64)));
        }
        l
    }

    fn names(l: &Listing, sort: Sort) -> Vec<String> {
        sorted(l, sort).into_iter().map(|i| String::from_utf8_lossy(l.name(i)).into()).collect()
    }

    #[test]
    fn names_sort_naturally_with_directories_first() {
        let f = Kind::File;
        let l = list(&[
            ("a-rather-long-name-10", f),
            ("a-rather-long-name-9", f),
            ("img10.png", f),
            ("IMG2.png", f),
            ("img02.png", f),
            ("zdir", Kind::Dir),
            ("link", Kind::LinkDir),
            ("日本", f),
        ]);
        let want = [
            "link",
            "zdir",
            "a-rather-long-name-9",
            "a-rather-long-name-10",
            "IMG2.png",
            "img02.png",
            "img10.png",
            "日本",
        ];
        assert_eq!(names(&l, Sort::new(SortKey::Name)), want);
        let reversed = names(&l, Sort { key: SortKey::Name, reverse: true });
        assert_eq!(&reversed[..3], ["zdir", "link", "日本"]);
    }

    #[test]
    fn other_keys() {
        let f = Kind::File;
        let l = list(&[("b.txt", f), ("a.zip", f), ("c.txt", f)]);
        assert_eq!(names(&l, Sort::new(SortKey::Size)), ["c.txt", "a.zip", "b.txt"]);
        assert_eq!(names(&l, Sort::new(SortKey::Time)), ["c.txt", "a.zip", "b.txt"]);
        assert_eq!(names(&l, Sort::new(SortKey::Ext)), ["b.txt", "c.txt", "a.zip"]);
    }

    #[test]
    fn large_listings_sort_like_small_ones() {
        let all: Vec<String> = (0..20_000).map(|i| format!("file_number_{i}")).collect();
        let mut l = Listing::default();
        for i in (0..20_000).rev() {
            l.push(all[i].as_bytes(), Kind::File, false, None);
        }
        assert_eq!(names(&l, Sort::new(SortKey::Name)), all);
    }

    #[test]
    fn matching_is_smart_case() {
        assert_eq!(Matcher::new("read").find(b"a README"), Some(2));
        assert_eq!(Matcher::new("Read").find(b"a README"), None);
        assert_eq!(Matcher::new("toolong").find(b"tool"), None);
        assert_eq!(Matcher::new("本").find("日本".as_bytes()), Some(3));
    }

    #[test]
    fn hidden_and_filtered_entries_are_left_out() {
        let l = list(&[(".x", Kind::File), ("y", Kind::File), ("xy", Kind::File)]);
        assert_eq!(visible(&l, &[0, 1, 2], false, ""), [1, 2]);
        assert_eq!(visible(&l, &[0, 1, 2], true, "x"), [0, 2]);
    }

    #[test]
    fn reads_a_directory() {
        let dir = std::env::temp_dir().join(format!("sokudir-list-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("f"), b"12345").unwrap();
        std::os::unix::fs::symlink("sub", dir.join("to-dir")).unwrap();
        std::os::unix::fs::symlink("nowhere", dir.join("broken")).unwrap();
        let l = read_dir(&dir, |_| true).unwrap();
        l.stat_all();
        let get = |n: &str| l.find(n.as_bytes()).unwrap();
        assert_eq!(l.len(), 4);
        assert_eq!(l.meta(get("f")).unwrap().0, 5);
        assert_eq!(l.entry(get("to-dir")).kind, Kind::LinkDir);
        assert_eq!(l.entry(get("broken")).kind, Kind::LinkBroken);
        assert_eq!(l.entry(get("sub")).kind, Kind::Dir);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
