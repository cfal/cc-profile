//! Last resort for an unmapped UUID. Only names and metadata are inspected.
use crate::{
    paths,
    saved_files::{dir_at, entries, open_home},
    store::{Config, configs},
    types::Result,
};
use rusqlite::Connection;
use rustix::fs::{AtFlags, FileType, fstat, statat};
use std::{
    collections::HashSet,
    io,
    os::fd::OwnedFd,
    path::Path,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

const WORKERS: usize = 4;
const MAX_DEPTH: usize = 64;
// Leave room in the five-second launcher deadline for admission and a Codex recheck.
const SEARCH_BUDGET: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Found(i64),
    Missing,
    Unavailable,
    Changed,
    Limit,
}

// An existing config directory can contain another registered profile. Never
// count that profile's files as belonging to its parent, even across tools.
#[derive(PartialEq, Eq)]
pub(crate) struct Registry {
    profiles: Vec<Config>,
    roots: HashSet<(u64, u64)>,
}

impl Registry {
    pub(crate) fn read(db: &Connection, tool: &str) -> Result<Self> {
        let roots = db
            .prepare_cached("SELECT dev,ino FROM configs")?
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self {
            profiles: configs(db, tool)?,
            roots,
        })
    }

    pub(crate) fn search(self, id: Uuid) -> Proof {
        let search = Search::new(id, &self.roots);
        // Stop all walks at the first match or incomplete read. No SQL lock
        // is held while visiting the trees.
        std::thread::scope(|scope| {
            for _ in 1..self.profiles.len().min(WORKERS) {
                if std::thread::Builder::new()
                    .spawn_scoped(scope, || search.worker(&self.profiles))
                    .is_err()
                {
                    break; // The calling thread can always drain the queue.
                }
            }
            search.worker(&self.profiles);
        });
        let outcome = search.result.into_inner().unwrap_or(Outcome::Missing);
        Proof {
            registry: self,
            outcome,
        }
    }
}

/// A caller's unmanaged home can veto a missing-thread reply, but can
/// never establish an owner. An incomplete walk also vetoes the reply.
pub fn codex_home_missing(home: &Path, id: Uuid) -> bool {
    let dir = match open_home(home) {
        Ok(dir) => dir,
        Err(e) => return e.kind() == io::ErrorKind::NotFound,
    };
    matches!(
        Search::new(id, &HashSet::new()).walk(&dir, true, 0, false),
        Ok(false)
    )
}

pub(crate) struct Proof {
    registry: Registry,
    outcome: Outcome,
}

impl Proof {
    pub(crate) fn resolve(&self, db: &Connection, tool: &str) -> Result<Outcome> {
        Ok(if Registry::read(db, tool)? == self.registry {
            self.outcome
        } else {
            Outcome::Changed
        })
    }
}

struct Search<'a> {
    roots: &'a HashSet<(u64, u64)>,
    id: Uuid,
    needle: String,
    end: Instant,
    result: OnceLock<Outcome>,
    next: AtomicUsize,
}

impl<'a> Search<'a> {
    fn new(id: Uuid, roots: &'a HashSet<(u64, u64)>) -> Self {
        Self {
            roots,
            id,
            needle: id.to_string(),
            end: Instant::now() + SEARCH_BUDGET,
            result: OnceLock::new(),
            next: AtomicUsize::new(0),
        }
    }

    fn worker(&self, profiles: &[Config]) {
        while self.result.get().is_none() {
            let Some(c) = profiles.get(self.next.fetch_add(1, Ordering::Relaxed)) else {
                return;
            };
            let outcome = match self.profile(c) {
                Ok(false) => continue,
                Ok(true) => Outcome::Found(c.id),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => Outcome::Limit,
                Err(_) => Outcome::Unavailable,
            };
            let _ = self.result.set(outcome);
        }
    }

    fn profile(&self, c: &Config) -> io::Result<bool> {
        let fd = open_home(&c.home)?;
        if !c.matches_open_home(&fd) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.walk(&fd, c.tool == "codex", 0, false)
    }

    fn walk(
        &self,
        dir: &OwnedFd,
        codex: bool,
        depth: usize,
        matched_dir: bool,
    ) -> io::Result<bool> {
        if depth > MAX_DEPTH {
            return Err(io::ErrorKind::TimedOut.into());
        }
        for entry in entries(dir)? {
            if self.result.get().is_some() {
                return Ok(false);
            }
            if Instant::now() >= self.end {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let entry = entry?;
            let name = entry.file_name();
            let raw = name.to_bytes();
            if matches!(raw, b"." | b".." | b"debug") {
                continue;
            }
            let matches = raw
                .windows(self.needle.len())
                .any(|part| part.eq_ignore_ascii_case(self.needle.as_bytes()));
            if entry.file_type() == FileType::RegularFile && !matches && !matched_dir {
                continue;
            }
            let meta = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            match FileType::from_raw_mode(meta.st_mode) {
                FileType::Directory => {
                    if self.roots.contains(&(meta.st_dev, meta.st_ino)) {
                        continue;
                    }
                    let child = dir_at(dir, name)?;
                    let opened = fstat(&child)?;
                    if (opened.st_dev, opened.st_ino) != (meta.st_dev, meta.st_ino) {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if matched_dir
                        || self.walk(
                            &child,
                            codex,
                            depth + 1,
                            matches && meta.st_uid == paths::uid(),
                        )?
                    {
                        return Ok(true);
                    }
                }
                FileType::RegularFile if meta.st_uid == paths::uid() && meta.st_nlink == 1 => {
                    // In a recognized rollout the optional second UUID is a generation.
                    if matched_dir
                        || (matches
                            && meta.st_size > 0
                            && (!codex
                                || crate::rollout::thread(raw).is_none_or(|id| id == self.id)))
                    {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    }
}
