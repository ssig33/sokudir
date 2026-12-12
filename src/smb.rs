//! SMB access. One connection per server carries all requests concurrently; listings are shown
//! while they arrive.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use smb2::client::Connection;
use smb2::{ClientConfig, DirectoryEntry, Error, ErrorKind, SmbClient, Tree};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::oneshot;

use crate::bus::{Loaded, Msg, Tx};
use crate::config::Server;
use crate::i18n::Strings;
use crate::listing::{Kind, Listing, Pace, Sort, sorted};
use crate::loc::{Loc, SmbLoc};

#[derive(Clone)]
pub struct Smb(Arc<Inner>);

struct Inner {
    runtime: Mutex<Option<Runtime>>,
    /// Logins by host and user; an empty user is the host's default login.
    logins: Mutex<HashMap<(String, String), Login>>,
    hosts: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Host>>>>,
}

#[derive(Clone, PartialEq)]
pub struct Login {
    pub user: String,
    pub password: String,
}

#[derive(Default)]
struct Host {
    client: Option<SmbClient>,
    shares: HashMap<String, Arc<Tree>>,
}

/// What every file request needs. Cloning the connection shares the one TCP stream.
#[derive(Clone)]
pub struct Share {
    pub tree: Arc<Tree>,
    pub conn: Connection,
}

pub enum Failure {
    Login { failed: bool },
    Other(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Other(e)
    }
}

impl Failure {
    pub fn text(&self, t: &Strings) -> String {
        match self {
            Failure::Login { .. } => t.auth_failed.into(),
            Failure::Other(e) => t.smb_error(e),
        }
    }
}

impl Smb {
    pub fn new(servers: &[Server]) -> Smb {
        let mut logins = HashMap::new();
        for s in servers {
            let login = Login { user: s.loc.user.clone(), password: s.password.clone() };
            logins.insert((s.loc.host.clone(), s.loc.user.clone()), login.clone());
            logins.entry((s.loc.host.clone(), String::new())).or_insert(login);
        }
        Smb(Arc::new(Inner { runtime: Mutex::new(None), logins: Mutex::new(logins), hosts: Mutex::default() }))
    }

    /// The runtime, started on first use so that local browsing does not pay for it.
    pub fn runtime(&self) -> Handle {
        let mut rt = self.0.runtime.lock().unwrap();
        rt.get_or_insert_with(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .thread_name("smb")
                .enable_all()
                .build()
                .expect("cannot start the SMB runtime")
        })
        .handle()
        .clone()
    }

    pub fn set_login(&self, at: &SmbLoc, login: Login) {
        let mut logins = self.0.logins.lock().unwrap();
        logins.insert((at.host.clone(), at.user.clone()), login);
        self.0.hosts.lock().unwrap().remove(&at.authority());
    }

    fn host(&self, at: &SmbLoc) -> Arc<tokio::sync::Mutex<Host>> {
        self.0.hosts.lock().unwrap().entry(at.authority()).or_default().clone()
    }

    async fn connect(&self, at: &SmbLoc) -> Result<SmbClient, Failure> {
        let login = self.login(at);
        if login.is_none() && !at.user.is_empty() {
            return Err(Failure::Login { failed: false });
        }
        let asked = login.is_some();
        let guests = || {
            vec![
                Login { user: "Guest".into(), password: String::new() },
                Login { user: String::new(), password: String::new() },
            ]
        };
        let mut last = None;
        for login in login.map_or_else(guests, |l| vec![l]) {
            let (domain, user) = login.user.split_once(';').unwrap_or(("", &login.user));
            let has_port = at.host.rsplit_once(':').is_some_and(|(h, p)| p.parse::<u16>().is_ok() && !h.ends_with(':'));
            let config = ClientConfig {
                addr: if has_port { at.host.clone() } else { format!("{}:445", at.host) },
                username: user.into(),
                password: login.password.clone(),
                domain: domain.into(),
                auto_reconnect: true,
                ..Default::default()
            };
            match SmbClient::connect(config).await {
                Ok(c) => return Ok(c),
                Err(e) if is_login_error(&e) => last = Some(e),
                Err(e) => return Err(e.into()),
            }
        }
        debug_assert!(last.is_some());
        Err(Failure::Login { failed: asked })
    }

    /// Connects to the server and share of `at`, or reuses what is open.
    pub async fn share(&self, at: &SmbLoc) -> Result<Share, Failure> {
        let host = self.host(at);
        let mut host = host.lock().await;
        if host.client.is_none() {
            host.client = Some(self.connect(at).await?);
        }
        let Host { client, shares } = &mut *host;
        let client = client.as_mut().unwrap();
        let tree = match shares.get(&at.share) {
            Some(t) => t.clone(),
            None => match client.connect_share(&at.share).await {
                Ok(t) => {
                    let t = Arc::new(t);
                    shares.insert(at.share.clone(), t.clone());
                    t
                }
                Err(e) => {
                    if self.login(at).is_none() && is_login_error(&e) {
                        return Err(Failure::Login { failed: false });
                    }
                    if e.kind() == ErrorKind::ConnectionLost {
                        *host = Host::default();
                    }
                    return Err(e.into());
                }
            },
        };
        let conn = client.connection_for(&tree)?;
        Ok(Share { tree, conn })
    }

    pub fn login(&self, at: &SmbLoc) -> Option<Login> {
        self.0.logins.lock().unwrap().get(&(at.host.clone(), at.user.clone())).cloned()
    }

    /// Forgets the connection, so that the next request makes a new one.
    fn drop_host(&self, at: &SmbLoc) {
        self.0.hosts.lock().unwrap().remove(&at.authority());
    }

    async fn shares(&self, at: &SmbLoc) -> Result<Listing, Failure> {
        let host = self.host(at);
        let mut host = host.lock().await;
        if host.client.is_none() {
            host.client = Some(self.connect(at).await?);
        }
        let shares = host.client.as_mut().unwrap().list_shares().await;
        let shares = match shares {
            Err(e) if is_login_error(&e) && self.login(at).is_none() => return Err(Failure::Login { failed: false }),
            r => r?,
        };
        let mut list = Listing::default();
        for s in shares.iter().filter(|s| !s.name.ends_with('$')) {
            list.push(s.name.as_bytes(), Kind::Dir, false, None);
        }
        Ok(list)
    }

    fn servers(&self) -> Listing {
        let mut names: Vec<String> = self.0.hosts.lock().unwrap().keys().cloned().collect();
        for (host, user) in self.0.logins.lock().unwrap().keys() {
            let loc = SmbLoc { host: host.clone(), user: user.clone(), ..Default::default() };
            names.push(loc.authority());
        }
        names.sort();
        names.dedup();
        // A host with a named login is reachable without naming the user, too; list it once.
        let named: Vec<String> = names.iter().filter_map(|n| n.split_once('@').map(|(_, h)| h.to_string())).collect();
        let mut list = Listing::default();
        for n in names.iter().filter(|n| !named.contains(n)) {
            list.push(n.as_bytes(), Kind::Dir, false, None);
        }
        list
    }

    async fn read_dir(&self, at: &SmbLoc, mut partial: impl FnMut(&Listing)) -> Result<Listing, Failure> {
        if at.host.is_empty() {
            return Ok(self.servers());
        }
        if at.share.is_empty() {
            return self.shares(at).await;
        }
        let share = self.share(at).await?;
        let mut reader = share.tree.open_directory_reader(share.conn, &at.path).await?;
        let mut list = Listing::default();
        let mut pace = Pace::new();
        while let Some(batch) = reader.next_batch().await? {
            for e in &batch {
                push(&mut list, e);
            }
            if pace.due() {
                partial(&list);
            }
        }
        // The server is told about the end of the listing without anyone waiting for it.
        tokio::spawn(reader.close());
        Ok(list)
    }

    /// Lists a directory, reconnecting once if the connection turns out to be dead.
    pub async fn list(&self, at: &SmbLoc, mut partial: impl FnMut(&Listing)) -> Result<Listing, Failure> {
        match self.read_dir(at, &mut partial).await {
            Err(Failure::Other(e)) if matches!(e.kind(), ErrorKind::ConnectionLost | ErrorKind::SessionExpired) => {
                self.drop_host(at);
                self.read_dir(at, &mut partial).await
            }
            r => r,
        }
    }

    /// Lists a directory in the background and reports to the main loop.
    pub fn load(&self, at: SmbLoc, ticket: u64, sort: Sort, tx: Tx, t: &'static Strings) {
        let smb = self.clone();
        self.runtime().spawn(async move {
            let loc = Loc::Smb(at.clone());
            let report = |listing: Listing, complete: bool| {
                let order = sorted(&listing, sort);
                let listing = Arc::new(listing);
                tx.send(Msg::Loaded(Loaded { loc: loc.clone(), ticket, listing, order, sort, complete }));
            };
            match smb.list(&at, |l| report(l.snapshot(), false)).await {
                Ok(l) => report(l, true),
                Err(Failure::Login { failed }) => tx.send(Msg::Login { at, ticket, failed }),
                Err(Failure::Other(e)) => {
                    let gone = e.kind() == ErrorKind::NotFound;
                    tx.send(Msg::LoadFailed { loc, ticket, error: t.smb_error(&e), gone });
                }
            }
        });
    }

    /// Reports changes in a directory until the returned guard is dropped.
    pub fn watch(&self, at: SmbLoc, tx: Tx) -> Option<Watch> {
        if at.share.is_empty() {
            return None;
        }
        let (stop, mut stopped) = oneshot::channel();
        let smb = self.clone();
        self.runtime().spawn(async move {
            let Ok(mut share) = smb.share(&at).await else { return };
            let Ok(mut watcher) = share.tree.watch(&mut share.conn, &at.path, false).await else { return };
            loop {
                tokio::select! {
                    _ = &mut stopped => break,
                    events = watcher.next_events() => match events {
                        Ok(_) => tx.send(Msg::Changed(Loc::Smb(at.clone()))),
                        Err(_) => break,
                    },
                }
            }
            let _ = watcher.close().await;
        });
        Some(Watch(Some(stop)))
    }
}

pub struct Watch(Option<oneshot::Sender<()>>);

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            let _ = stop.send(());
        }
    }
}

fn is_login_error(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::AuthRequired | ErrorKind::AccessDenied | ErrorKind::GuestSessionRefused | ErrorKind::SigningRequired
    )
}

fn push(list: &mut Listing, e: &DirectoryEntry) {
    if e.name == "." || e.name == ".." {
        return;
    }
    let kind = match (e.is_link(), e.is_directory) {
        (false, true) => Kind::Dir,
        (false, false) => Kind::File,
        (true, true) => Kind::LinkDir,
        (true, false) => Kind::LinkFile,
    };
    let hidden = e.name.starts_with('.') || e.attributes.contains(smb2::types::flags::FileAttributes::HIDDEN);
    list.push(e.name.as_bytes(), kind, hidden, Some((e.size, nanos(e.modified))));
}

pub fn nanos(t: smb2::pack::FileTime) -> i64 {
    t.to_system_time()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}
