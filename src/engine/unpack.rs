// SPDX-License-Identifier: GPL-3.0-only

//! Writes unpacked files.
//!
//! An archive from the internet could try to write somewhere else, with names
//! such as "../../.bashrc" or with links. None of that gets past this file.

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use rusty_ui::lang::t;

use super::{Progress, copy};

/// What happens to a file that is there already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    /// The new one gets another name.
    KeepBoth,
    Replace,
    Skip,
}

pub struct Unpacker {
    /// `None` only checks whether everything can be read.
    target: Option<PathBuf>,
    pub existing: Existing,
    /// Only these, and everything in them. Empty means everything.
    wanted: Vec<String>,
    /// This part of the names is left out.
    base: String,
    /// Folders that are known to be real folders.
    safe: Mutex<HashSet<PathBuf>>,
    /// Links are made last, so nothing can be written through them.
    links: Mutex<Vec<(PathBuf, PathBuf, bool)>>,
    /// Folders get their time and rights last, too.
    folders: Mutex<Vec<(PathBuf, u32, i64)>>,
    pub files: AtomicU64,
}

impl Unpacker {
    pub fn new(target: Option<PathBuf>, existing: Existing) -> Self {
        Unpacker {
            target,
            existing,
            wanted: Vec::new(),
            base: String::new(),
            safe: Mutex::default(),
            links: Mutex::default(),
            folders: Mutex::default(),
            files: AtomicU64::new(0),
        }
    }

    /// Only these files and folders. Their names are written without `base`,
    /// the folder that is open in the window.
    pub fn only(mut self, wanted: Vec<String>, base: &str) -> Self {
        self.wanted = wanted;
        self.base = base.into();
        self
    }

    pub fn wants(&self, name: &str) -> bool {
        let name = name.trim_end_matches('/');
        self.wanted.is_empty()
            || self.wanted.iter().any(|wanted| {
                name.strip_prefix(wanted.trim_end_matches('/'))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            })
    }

    /// Where something goes. `None` if it is only a test.
    fn place(&self, name: &str) -> Result<Option<PathBuf>> {
        let Some(target) = &self.target else {
            return Ok(None);
        };
        let short = name.strip_prefix(&self.base).unwrap_or(name);
        let mut path = target.clone();
        for part in Path::new(short).components() {
            match part {
                Component::Normal(part) => path.push(part),
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
                Component::ParentDir => bail!(
                    "{} {name}",
                    t(
                        "This archive wants to write outside of its folder:",
                        "Tento archiv chce zapisovat mimo svou složku:",
                    )
                ),
            }
        }
        Ok(Some(path))
    }

    /// Creates a folder, and checks that none of its parents is a link.
    fn make_folder(&self, folder: &Path) -> Result<()> {
        let Some(target) = &self.target else {
            return Ok(());
        };
        if self.is_safe(folder) {
            return Ok(());
        }
        if folder != target
            && let Some(parent) = folder.parent()
        {
            self.make_folder(parent)?;
        }
        match folder == target {
            true => fs::create_dir_all(folder)?,
            false => match fs::create_dir(folder) {
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if !folder.symlink_metadata()?.is_dir() {
                        bail!(
                            "{} {}",
                            t("This is no folder:", "Toto není složka:"),
                            folder.display()
                        );
                    }
                }
                result => result.with_context(|| folder.display().to_string())?,
            },
        }
        if let Ok(mut safe) = self.safe.lock() {
            safe.insert(folder.into());
        }
        Ok(())
    }

    fn is_safe(&self, folder: &Path) -> bool {
        self.safe.lock().is_ok_and(|safe| safe.contains(folder))
    }

    pub fn folder(&self, name: &str, mode: Option<u32>, modified: i64) -> Result<()> {
        if let Some(path) = self.place(name)? {
            self.make_folder(&path)?;
            if let Ok(mut folders) = self.folders.lock() {
                folders.push((path, mode.unwrap_or(0o755), modified));
            }
        }
        Ok(())
    }

    /// Creates an empty file to write into. `None` if it should be skipped.
    fn create(&self, path: &Path, mode: u32) -> Result<Option<(PathBuf, File)>> {
        if let Some(parent) = path.parent() {
            self.make_folder(parent)?;
        }
        let wanted = path;
        let mut path = path.to_path_buf();
        for number in 2.. {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode & 0o777 | 0o200)
                .open(&path);
            match file {
                Ok(file) => return Ok(Some((path, file))),
                Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(err).with_context(|| path.display().to_string());
                }
                Err(_) => match self.existing {
                    Existing::Skip => return Ok(None),
                    // Removed first, as it could be a link to another place.
                    Existing::Replace if number == 2 => {
                        fs::remove_file(&path).with_context(|| path.display().to_string())?;
                    }
                    _ => {
                        let name = wanted.file_name().unwrap_or_default();
                        path.set_file_name(numbered(&name.to_string_lossy(), number));
                    }
                },
            }
        }
        unreachable!("there is always another number")
    }

    /// Writes a file. `counted` is for formats that don't count the bytes on
    /// their own.
    pub fn file(
        &self,
        name: &str,
        mode: Option<u32>,
        modified: i64,
        content: &mut dyn Read,
        counted: Option<&Progress>,
    ) -> Result<()> {
        self.files.fetch_add(1, Ordering::Relaxed);
        let Some(path) = self.place(name)? else {
            copy(content, &mut io::sink(), counted).with_context(|| name.to_string())?;
            return Ok(());
        };
        let mode = mode.unwrap_or(0o644);
        let Some((path, mut file)) = self.create(&path, mode)? else {
            copy(content, &mut io::sink(), counted)?;
            return Ok(());
        };
        if let Err(err) = copy(content, &mut file, counted) {
            // Half a file is of no use.
            let _ = fs::remove_file(&path);
            return Err(err).with_context(|| name.to_string());
        }
        self.complete(file, mode, modified);
        Ok(())
    }

    /// The same for a small file that is in memory already.
    pub fn small_file(&self, name: &str, mode: u32, modified: i64, content: &[u8]) -> Result<()> {
        self.files.fetch_add(1, Ordering::Relaxed);
        if let Some(path) = self.place(name)?
            && let Some((path, mut file)) = self.create(&path, mode)?
        {
            (file.write_all(content)).with_context(|| path.display().to_string())?;
            self.complete(file, mode, modified);
        }
        Ok(())
    }

    fn complete(&self, file: File, mode: u32, modified: i64) {
        // Never with the rights of another user.
        if mode & 0o200 == 0 {
            let _ = file.set_permissions(fs::Permissions::from_mode(mode & 0o777));
        }
        if let Some(time) = time(modified) {
            let _ = file.set_modified(time);
        }
    }

    /// A link, or a second name (`hard`) of a file in the same archive.
    pub fn link(&self, name: &str, to: &str, hard: bool) -> Result<()> {
        if let Some(path) = self.place(name)? {
            let to = match hard {
                true => match self.place(to)? {
                    Some(to) => to,
                    None => return Ok(()),
                },
                false => PathBuf::from(to),
            };
            if let Some(parent) = path.parent() {
                self.make_folder(parent)?;
            }
            if let Ok(mut links) = self.links.lock() {
                links.push((path, to, hard));
            }
        }
        Ok(())
    }

    /// Everything that has to wait for all files.
    pub fn finish(&self) -> Result<()> {
        let links = self
            .links
            .lock()
            .map(|mut links| std::mem::take(&mut *links));
        // Second names first: afterwards, there are links that lead somewhere.
        let mut links = links.unwrap_or_default();
        links.sort_by_key(|(_, _, hard)| !hard);
        for (path, to, hard) in links {
            if path.symlink_metadata().is_ok() {
                match self.existing {
                    Existing::Replace if !path.is_dir() || path.is_symlink() => {
                        fs::remove_file(&path)?;
                    }
                    _ => continue,
                }
            }
            match hard {
                true => fs::hard_link(&to, &path),
                false => std::os::unix::fs::symlink(&to, &path),
            }
            .with_context(|| path.display().to_string())?;
        }
        let folders = self.folders.lock().map(|mut all| std::mem::take(&mut *all));
        // The deepest ones first, as writing into a folder changes its time.
        for (path, mode, modified) in folders.unwrap_or_default().into_iter().rev() {
            // A folder that can't be opened would only cause trouble.
            let mode = mode & 0o777 | 0o700;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(mode));
            if let (Some(time), Ok(folder)) = (time(modified), File::open(&path)) {
                let _ = folder.set_modified(time);
            }
        }
        Ok(())
    }
}

fn numbered(name: &str, number: u32) -> String {
    match name.rfind('.').filter(|dot| *dot > 0) {
        Some(dot) => format!("{} {number}{}", &name[..dot], &name[dot..]),
        None => format!("{name} {number}"),
    }
}

fn time(seconds: i64) -> Option<SystemTime> {
    let seconds = u64::try_from(seconds).ok().filter(|seconds| *seconds > 0)?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}
