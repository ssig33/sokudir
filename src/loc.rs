//! Where things are: a local path or a place on an SMB server.

use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Loc {
    Local(PathBuf),
    Smb(SmbLoc),
}

/// `smb://user@host/share/path`. With no host it is the list of known servers, with no share
/// the list of the host's shares.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct SmbLoc {
    pub user: String,
    pub host: String,
    pub share: String,
    pub path: String,
}

impl SmbLoc {
    pub fn parse(rest: &str) -> SmbLoc {
        let rest = rest.trim_start_matches('/');
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (user, host) = authority.rsplit_once('@').unwrap_or(("", authority));
        let mut parts = path.split('/').filter(|p| !p.is_empty() && *p != ".");
        let share = parts.next().unwrap_or("").to_string();
        let mut dirs: Vec<&str> = vec![];
        for p in parts {
            if p == ".." {
                dirs.pop();
            } else {
                dirs.push(p);
            }
        }
        SmbLoc { user: user.into(), host: host.to_lowercase(), share, path: dirs.join("/") }
    }

    pub fn authority(&self) -> String {
        if self.user.is_empty() { self.host.clone() } else { format!("{}@{}", self.user, self.host) }
    }

    pub fn join(&self, name: &str) -> SmbLoc {
        let mut l = self.clone();
        if l.host.is_empty() {
            return SmbLoc::parse(name);
        } else if l.share.is_empty() {
            l.share = name.into();
        } else if l.path.is_empty() {
            l.path = name.into();
        } else {
            l.path = format!("{}/{name}", l.path);
        }
        l
    }

    fn parent(&self) -> Option<SmbLoc> {
        let mut l = self.clone();
        if !l.path.is_empty() {
            l.path = l.path.rsplit_once('/').map_or(String::new(), |(p, _)| p.into());
        } else if !l.share.is_empty() {
            l.share.clear();
        } else if !l.host.is_empty() {
            return Some(SmbLoc::default());
        } else {
            return None;
        }
        Some(l)
    }

    pub fn name(&self) -> String {
        if !self.path.is_empty() {
            self.path.rsplit('/').next().unwrap_or("").into()
        } else if !self.share.is_empty() {
            self.share.clone()
        } else {
            self.authority()
        }
    }
}

impl Loc {
    /// Reads what a person typed: an absolute or relative path, `~`, or an `smb://` address.
    pub fn parse(text: &str, base: &Loc) -> Loc {
        if let Some(rest) = text.strip_prefix("smb://") {
            return Loc::Smb(SmbLoc::parse(rest));
        }
        if text == "~" {
            return Loc::Local(home());
        }
        if let Some(rest) = text.strip_prefix("~/") {
            return Loc::Local(normalize(&home().join(rest)));
        }
        if text.starts_with('/') {
            return Loc::Local(normalize(Path::new(text)));
        }
        match base {
            Loc::Local(p) => Loc::Local(normalize(&p.join(text))),
            Loc::Smb(s) => Loc::Smb(SmbLoc::parse(&format!("{}/{}/{}/{text}", s.authority(), s.share, s.path))),
        }
    }

    pub fn from_uri(uri: &str) -> Option<Loc> {
        if let Some(rest) = uri.strip_prefix("file://") {
            let path = &rest[rest.find('/')?..];
            return Some(Loc::Local(PathBuf::from(std::ffi::OsString::from_vec(percent_decode(path)))));
        }
        let rest = uri.strip_prefix("smb://")?;
        Some(Loc::Smb(SmbLoc::parse(&String::from_utf8(percent_decode(rest)).ok()?)))
    }

    pub fn uri(&self) -> String {
        match self {
            Loc::Local(p) => format!("file://{}", percent_encode(p.as_os_str().as_bytes())),
            Loc::Smb(_) => format!("smb://{}", percent_encode(&self.display().as_bytes()["smb://".len()..])),
        }
    }

    /// The full address, also accepted by `parse`.
    pub fn display(&self) -> String {
        match self {
            Loc::Local(p) => p.to_string_lossy().into_owned(),
            Loc::Smb(s) => {
                let mut out = format!("smb://{}", s.authority());
                for part in [&s.share, &s.path] {
                    if !part.is_empty() {
                        out.push('/');
                        out.push_str(part);
                    }
                }
                out
            }
        }
    }

    pub fn join(&self, name: &[u8]) -> Loc {
        match self {
            Loc::Local(p) => Loc::Local(p.join(OsStr::from_bytes(name))),
            Loc::Smb(s) => Loc::Smb(s.join(&String::from_utf8_lossy(name))),
        }
    }

    pub fn parent(&self) -> Option<Loc> {
        match self {
            Loc::Local(p) => p.parent().map(|p| Loc::Local(p.into())),
            Loc::Smb(s) => s.parent().map(Loc::Smb),
        }
    }

    pub fn name(&self) -> Vec<u8> {
        match self {
            Loc::Local(p) => p.file_name().map_or(vec![], |n| n.as_bytes().to_vec()),
            Loc::Smb(s) => s.name().into_bytes(),
        }
    }

    /// Whether files can live directly in here (not a list of servers or shares).
    pub fn holds_files(&self) -> bool {
        match self {
            Loc::Local(_) => true,
            Loc::Smb(s) => !s.share.is_empty(),
        }
    }

    pub fn is_within(&self, dir: &Loc) -> bool {
        match (self, dir) {
            (Loc::Local(a), Loc::Local(b)) => a.starts_with(b),
            (Loc::Smb(a), Loc::Smb(b)) => {
                a.host == b.host
                    && a.share == b.share
                    && (a.path == b.path || b.path.is_empty() || a.path.starts_with(&format!("{}/", b.path)))
            }
            _ => false,
        }
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from)
}

/// An XDG base directory of this application.
pub fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
        .join("sokudir")
}

/// Resolves `.` and `..` without touching the disk.
fn normalize(p: &Path) -> PathBuf {
    use std::path::Component::*;
    let mut out = PathBuf::from("/");
    for c in p.components() {
        match c {
            Normal(c) => out.push(c),
            ParentDir => {
                out.pop();
            }
            _ => {}
        }
    }
    out
}

pub fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-._~/@:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (b.get(i + 1).and_then(|c| hex(*c)), b.get(i + 2).and_then(|c| hex(*c)))
        {
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_what_people_type() {
        let base = Loc::Local("/a/b".into());
        assert_eq!(Loc::parse("../c/./d", &base), Loc::Local("/a/c/d".into()));
        assert_eq!(Loc::parse("/x//y/", &base), Loc::Local("/x/y".into()));
        let smb = Loc::parse("smb://me@NAS/share/dir/sub/", &base);
        assert_eq!(smb.display(), "smb://me@nas/share/dir/sub");
        assert_eq!(Loc::parse("../other", &smb).display(), "smb://me@nas/share/dir/other");
    }

    #[test]
    fn smb_parents_lead_to_the_server_list() {
        let mut l = Loc::parse("smb://nas/share/dir", &Loc::Local("/".into()));
        let mut seen = vec![];
        while let Some(p) = l.parent() {
            seen.push(p.display());
            l = p;
        }
        assert_eq!(seen, ["smb://nas/share", "smb://nas", "smb://"]);
    }

    #[test]
    fn uris_round_trip() {
        for s in ["/tmp/100% 日本 #1?.txt", "smb://me@nas/share/あ b.txt"] {
            let l = Loc::parse(s, &Loc::Local("/".into()));
            assert_eq!(Loc::from_uri(&l.uri()), Some(l));
        }
    }

    #[test]
    fn containment() {
        let p = |s| Loc::parse(s, &Loc::Local("/".into()));
        assert!(p("/a/b").is_within(&p("/a")));
        assert!(!p("/ab").is_within(&p("/a")));
        assert!(p("smb://n/s/a/b").is_within(&p("smb://n/s/a")));
        assert!(!p("smb://n/s/ab").is_within(&p("smb://n/s/a")));
    }
}
