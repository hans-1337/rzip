// SPDX-License-Identifier: GPL-3.0-only

//! The files that go into an archive.

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    File,
    Folder,
    /// Where it leads to.
    Link(PathBuf),
}

#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    /// How it is called in the archive. Folders don't end with "/".
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
    pub mode: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Sources(pub Vec<Source>);

impl Sources {
    /// All these files, and everything in these folders. `without` is the new
    /// archive itself, in case it is in one of them.
    pub fn find(paths: &[PathBuf], without: Option<&Path>) -> Result<Self> {
        let mut all = Vec::new();
        for path in paths {
            let path = std::path::absolute(path)?;
            let folder = path.parent().unwrap_or(Path::new("/")).to_path_buf();
            add(&path, &folder, without, &mut all).with_context(|| path.display().to_string())?;
        }
        Ok(Sources(all))
    }

    pub fn size(&self) -> u64 {
        self.0.iter().map(|source| source.size).sum()
    }
}

fn add(path: &Path, base: &Path, without: Option<&Path>, all: &mut Vec<Source>) -> Result<()> {
    if Some(path) == without {
        return Ok(());
    }
    let data = path.symlink_metadata()?;
    let kind = match data.file_type() {
        kind if kind.is_dir() => Kind::Folder,
        kind if kind.is_symlink() => Kind::Link(fs::read_link(path)?),
        kind if kind.is_file() => Kind::File,
        // Sockets and such have no content.
        _ => return Ok(()),
    };
    let name = path.strip_prefix(base).unwrap_or(path);
    all.push(Source {
        path: path.into(),
        name: name.to_string_lossy().into(),
        size: if kind == Kind::File { data.len() } else { 0 },
        modified: data.mtime(),
        mode: data.permissions().mode() & 0o7777,
        kind: kind.clone(),
    });
    if kind == Kind::Folder {
        let mut entries: Vec<PathBuf> = fs::read_dir(path)?
            .map(|entry| Ok(entry?.path()))
            .collect::<std::io::Result<_>>()?;
        entries.sort();
        for entry in entries {
            add(&entry, base, without, all).with_context(|| entry.display().to_string())?;
        }
    }
    Ok(())
}
