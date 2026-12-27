// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::io::IsTerminal;
use std::io::Write;
use std::io::stdout;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Weak;

use parking_lot::Mutex;
use parking_lot::RwLock;

use crate::config::config;
use crate::eprintln;

static CURRENT_PAGER: RwLock<Weak<Mutex<PagerProcess>>> = RwLock::new(Weak::new());

#[derive(Clone)]
pub struct Pager {
    process: Option<Arc<Mutex<PagerProcess>>>,
}

struct PagerProcess {
    child: Child,
}

pub struct PagerWithBackup<W: Write> {
    pager: Pager,
    backup: W,
}

impl Default for Pager {
    fn default() -> Self {
        Self::new()
    }
}

impl Pager {
    pub fn new() -> Self {
        Self::make_current(PagerProcess::new())
    }

    /// Makes `process` the pager that the print macros write to, until the returned pager and
    /// its clones are dropped. With no process, they write to their backup streams.
    fn make_current(process: Option<PagerProcess>) -> Self {
        let pager = Pager {
            process: process.map(|pd| Arc::new(Mutex::new(pd))),
        };
        #[cfg(debug_assertions)]
        if CURRENT_PAGER.read().strong_count() > 0 {
            eprintln!("[ERROR] Pager created when pager already exists");
        }
        *CURRENT_PAGER.write() = pager.process.as_ref().map_or_default(Arc::downgrade);
        pager
    }

    pub fn with_backup_stream<W: Write>(self, stream: W) -> PagerWithBackup<W> {
        PagerWithBackup {
            pager: self,
            backup: stream,
        }
    }
}

impl PagerProcess {
    pub fn new() -> Option<Self> {
        let child = if !stdout().is_terminal() {
            None
        } else {
            let config = config();
            let mut pager_config = config.pager.split_ascii_whitespace();
            if let Some(pager_target) = pager_config.next() {
                let mut cmd = Command::new(pager_target);
                cmd.args(pager_config);
                Some(cmd)
            } else {
                None
            }
            .and_then(|mut cmd| cmd.stdin(Stdio::piped()).spawn().ok())
        };

        child.map(|child| PagerProcess { child })
    }

    fn stdin(&self) -> std::io::Result<&ChildStdin> {
        match &self.child.stdin {
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Pager process stdin not available",
            )),
            Some(stdin) => Ok(stdin),
        }
    }
}

impl Write for PagerProcess {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stdin()?.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stdin()?.flush()
    }
}

impl Drop for PagerProcess {
    fn drop(&mut self) {
        match self.child.wait() {
            Ok(_) => {}
            Err(err) => {
                eprintln!("Failed to wait on pager: {err}");
            }
        }
    }
}

impl<W: Write> Write for PagerWithBackup<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(data) = self.pager.process.as_ref() {
            data.lock().write(buf)
        } else {
            self.backup.write(buf)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(data) = self.pager.process.as_ref() {
            data.lock().flush()
        } else {
            self.backup.flush()
        }
    }
}

pub fn get_current_pager() -> Pager {
    Pager {
        process: CURRENT_PAGER.read().upgrade(),
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use std::process::Child;

    use super::Pager;
    use super::PagerProcess;

    impl Pager {
        /// Makes `child` the current pager, as `Pager::new` makes the configured pager current,
        /// so that the print macros write to its stdin.
        pub fn from_child(child: Child) -> Self {
            Self::make_current(Some(PagerProcess { child }))
        }
    }
}
