//! Messages from background threads to the main loop.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::listing::{Listing, Sort};
use crate::loc::{Loc, SmbLoc};

pub struct Loaded {
    pub loc: Loc,
    /// The request this answers.
    pub ticket: u64,
    pub listing: Arc<Listing>,
    pub order: Vec<u32>,
    pub sort: Sort,
    /// False while there is more to come.
    pub complete: bool,
}

pub enum Msg {
    Loaded(Loaded),
    LoadFailed {
        loc: Loc,
        ticket: u64,
        error: String,
        gone: bool,
    },
    Sorted {
        listing: Arc<Listing>,
        order: Vec<u32>,
        sort: Sort,
    },
    /// The server wants a login. `failed` is true if one was tried.
    Login {
        at: SmbLoc,
        ticket: u64,
        failed: bool,
    },
    /// Something in this directory changed.
    Changed(Loc),
    /// Only what is already on the screen changed, such as sizes.
    Redraw,
    /// A file operation ended. `focus` is the name to put the cursor on.
    Done {
        text: String,
        error: bool,
        focus: Option<(Loc, Vec<u8>)>,
        touched: Vec<Loc>,
    },
    Pasted(String),
}

#[derive(Clone)]
pub struct Tx {
    tx: Sender<Msg>,
    wake: Arc<OwnedFd>,
}

pub struct Rx {
    rx: Mutex<Receiver<Msg>>,
    wake: Arc<OwnedFd>,
}

pub fn channel() -> (Tx, Rx) {
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    assert!(fd >= 0, "eventfd: {}", std::io::Error::last_os_error());
    let wake = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let (tx, rx) = mpsc::channel();
    (Tx { tx, wake: wake.clone() }, Rx { rx: Mutex::new(rx), wake })
}

impl Tx {
    pub fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            let one = 1u64;
            unsafe { libc::write(self.wake.as_raw_fd(), (&raw const one).cast(), 8) };
        }
    }
}

impl Rx {
    pub fn fd(&self) -> RawFd {
        self.wake.as_raw_fd()
    }

    /// Takes every waiting message.
    pub fn drain(&self) -> Vec<Msg> {
        let mut count = 0u64;
        unsafe { libc::read(self.wake.as_raw_fd(), (&raw mut count).cast(), 8) };
        self.rx.lock().unwrap().try_iter().collect()
    }

    pub fn wait(&self, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        self.rx.lock().unwrap().recv_timeout(timeout)
    }
}
