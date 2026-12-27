// SPDX-License-Identifier: GPL-3.0-only

//! Packs and unpacks archives.
//!
//! - `zip.rs`: zip, written and read with all cores of the processor
//! - `seven.rs`: 7z
//! - `tar.rs`: tar with every kind of compression, and compressed single files
//! - `other.rs`: rar, iso, cab and more, with the library libarchive
//! - `unpack.rs`: writes unpacked files safely
//! - `source.rs`: finds the files to pack

pub mod other;
pub mod seven;
pub mod source;
pub mod tar;
pub mod unpack;
pub mod zip;

#[cfg(test)]
mod tests;

use std::{
    fmt,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use rusty_ui::lang::t;

pub use source::Sources;
pub use unpack::{Existing, Unpacker};

/// Something in an archive.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Item {
    /// With all folders, such as "photos/summer/1.jpg".
    pub name: String,
    pub folder: bool,
    pub size: u64,
    /// How large it is in the archive, if the format tells that.
    pub packed: Option<u64>,
    /// Seconds since 1970.
    pub modified: i64,
    pub encrypted: bool,
}

/// How far something is. A window or the terminal shows it.
#[derive(Default)]
pub struct Progress {
    /// In bytes.
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub current: Mutex<String>,
    pub cancelled: AtomicBool,
}

impl Progress {
    pub fn add(&self, bytes: usize) {
        self.done.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn part(&self) -> f32 {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return 0.0;
        }
        (self.done.load(Ordering::Relaxed) as f32 / total as f32).min(1.0)
    }

    pub fn now(&self, name: &str) -> Result<()> {
        self.check()?;
        if let Ok(mut current) = self.current.lock() {
            current.clear();
            current.push_str(name);
        }
        Ok(())
    }

    pub fn check(&self) -> io::Result<()> {
        match self.cancelled.load(Ordering::Relaxed) {
            true => Err(io::Error::new(
                io::ErrorKind::Interrupted,
                Cancelled.to_string(),
            )),
            false => Ok(()),
        }
    }
}

#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(t("Cancelled", "Zrušeno"))
    }
}

/// The archive can't be opened without a password, or this one is wrong.
#[derive(Debug, PartialEq)]
pub struct PasswordNeeded {
    pub wrong: bool,
}

impl fmt::Display for PasswordNeeded {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self.wrong {
            true => t("The password is wrong", "Heslo je špatné"),
            false => t(
                "This archive needs a password",
                "Tento archiv potřebuje heslo",
            ),
        })
    }
}

impl std::error::Error for PasswordNeeded {}

/// How something is compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    None,
    Gzip,
    Bzip2,
    Xz,
    Lzma,
    Zstd,
    Lz4,
    Brotli,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Zip,
    SevenZip,
    Tar(Filter),
    /// One compressed file, such as "notes.txt.gz".
    Single(Filter),
    /// Whatever else libarchive can read.
    Other,
}

/// The formats that can be written: the ending, and the format.
pub const WRITABLE: [(&str, Format); 14] = [
    ("zip", Format::Zip),
    ("7z", Format::SevenZip),
    ("tar.zst", Format::Tar(Filter::Zstd)),
    ("tar.gz", Format::Tar(Filter::Gzip)),
    ("tar.xz", Format::Tar(Filter::Xz)),
    ("tar.bz2", Format::Tar(Filter::Bzip2)),
    ("tar.lz4", Format::Tar(Filter::Lz4)),
    ("tar.br", Format::Tar(Filter::Brotli)),
    ("tar", Format::Tar(Filter::None)),
    ("gz", Format::Single(Filter::Gzip)),
    ("zst", Format::Single(Filter::Zstd)),
    ("xz", Format::Single(Filter::Xz)),
    ("bz2", Format::Single(Filter::Bzip2)),
    ("lz4", Format::Single(Filter::Lz4)),
];

/// Other endings that mean the same.
const OTHER_NAMES: [(&str, Format); 12] = [
    ("tgz", Format::Tar(Filter::Gzip)),
    ("tzst", Format::Tar(Filter::Zstd)),
    ("txz", Format::Tar(Filter::Xz)),
    ("tbz2", Format::Tar(Filter::Bzip2)),
    ("tbz", Format::Tar(Filter::Bzip2)),
    ("tlz", Format::Tar(Filter::Lzma)),
    ("tar.lzma", Format::Tar(Filter::Lzma)),
    ("lzma", Format::Single(Filter::Lzma)),
    ("br", Format::Single(Filter::Brotli)),
    ("jar", Format::Zip),
    ("cbz", Format::Zip),
    ("epub", Format::Zip),
];

impl Format {
    /// By the end of the name.
    pub fn of_name(name: &str) -> Option<Format> {
        let name = name.to_lowercase();
        let all = WRITABLE.iter().chain(&OTHER_NAMES);
        all.filter(|(end, _)| {
            let start = name.strip_suffix(end);
            start.is_some_and(|start| start.len() > 1 && start.ends_with('.'))
        })
        .max_by_key(|(end, _)| end.len())
        .map(|(_, format)| *format)
    }

    /// By the first bytes of the file, as names can be wrong.
    pub fn of_file(path: &Path) -> Result<Format> {
        let mut start = [0; 512];
        let mut file = File::open(path).with_context(|| path.display().to_string())?;
        let mut count = 0;
        while count < start.len() {
            match file.read(&mut start[count..])? {
                0 => break,
                more => count += more,
            }
        }
        let start = &start[..count];
        let named = Self::of_name(&strip_part(&path.to_string_lossy()));
        let filter = match start {
            [b'P', b'K', 3 | 5 | 7, ..] => return Ok(Format::Zip),
            [b'7', b'z', 0xbc, 0xaf, 0x27, 0x1c, ..] => return Ok(Format::SevenZip),
            [0x1f, 0x8b, ..] => Filter::Gzip,
            [b'B', b'Z', b'h', ..] => Filter::Bzip2,
            [0xfd, b'7', b'z', b'X', b'Z', 0, ..] => Filter::Xz,
            [0x28, 0xb5, 0x2f, 0xfd, ..] => Filter::Zstd,
            [0x04, 0x22, 0x4d, 0x18, ..] => Filter::Lz4,
            // A program that unpacks itself. Such a zip starts with the program.
            [b'M', b'Z', ..] if zip::is_zip(path) => return Ok(Format::Zip),
            _ if start.get(257..262) == Some(b"ustar") => return Ok(Format::Tar(Filter::None)),
            // These have no mark at the start.
            _ => match named {
                Some(Format::Tar(filter) | Format::Single(filter))
                    if matches!(filter, Filter::Lzma | Filter::Brotli | Filter::None) =>
                {
                    filter
                }
                Some(Format::Zip) if zip::is_zip(path) => return Ok(Format::Zip),
                _ => return Ok(Format::Other),
            },
        };
        Ok(match tar::holds_tar(path, filter) {
            true => Format::Tar(filter),
            false => Format::Single(filter),
        })
    }
}

/// "a.7z.001" is the first part of "a.7z".
fn strip_part(name: &str) -> String {
    name.strip_suffix(".001").unwrap_or(name).into()
}

/// The name of an archive without its ending, for a folder.
pub fn plain_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = strip_part(&name);
    let lower = name.to_lowercase();
    let ends = WRITABLE.iter().chain(&OTHER_NAMES).map(|(end, _)| *end);
    let end = ends
        .filter(|end| lower.ends_with(&format!(".{end}")))
        .map(str::len)
        .max();
    let start = match end {
        Some(length) => &name[..name.len() - length - 1],
        None => name
            .rsplit_once('.')
            .map_or(name.as_str(), |(start, _)| start),
    };
    // "film.part1.rar"
    let start = match start.rsplit_once(".part") {
        Some((start, number)) if number.parse::<u32>().is_ok() => start,
        _ => start,
    };
    match start.is_empty() {
        true => name,
        false => start.into(),
    }
}

/// From the settings. 0 means all.
static MOST_THREADS: AtomicUsize = AtomicUsize::new(0);

pub fn set_threads(most: usize) {
    MOST_THREADS.store(most, Ordering::Relaxed);
}

/// How many cores should work.
pub fn threads() -> usize {
    // The system takes its time to answer, so it's only asked once.
    static ALL: OnceLock<usize> = OnceLock::new();
    let all = *ALL.get_or_init(|| std::thread::available_parallelism().map_or(2, |all| all.get()));
    match MOST_THREADS.load(Ordering::Relaxed) {
        0 => all,
        most => all.min(most),
    }
}

/// Everything in the archive.
pub fn list(path: &Path, password: Option<&str>) -> Result<Vec<Item>> {
    match Format::of_file(path)? {
        Format::Zip => zip::list(path),
        Format::SevenZip => seven::list(path, password),
        Format::Tar(filter) => tar::list(path, filter),
        Format::Single(filter) => tar::list_single(path, filter),
        Format::Other => other::list(path, password),
    }
}

/// Unpacks everything that `unpacker` wants.
pub fn unpack(
    path: &Path,
    password: Option<&str>,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    match Format::of_file(path)? {
        Format::Zip => zip::unpack(path, password, unpacker, progress)?,
        Format::SevenZip => seven::unpack(path, password, unpacker, progress)?,
        Format::Tar(filter) => tar::unpack(path, filter, unpacker, progress)?,
        Format::Single(filter) => tar::unpack_single(path, filter, unpacker, progress)?,
        Format::Other => other::unpack(path, password, unpacker, progress)?,
    }
    unpacker.finish()
}

/// Unpacks into `folder`. If there is more than one thing in the archive, or if
/// it `always` should be so, everything goes into a new folder there. Returns
/// where it is now.
pub fn unpack_tidily(
    path: &Path,
    folder: &Path,
    always: bool,
    password: Option<&str>,
    wanted: (Vec<String>, &str),
    progress: &Progress,
) -> Result<(PathBuf, u64)> {
    let name = plain_name(path);
    // Nobody sees it until it is complete. That also saves reading the archive
    // twice only to find out what is in it.
    let hidden = free_name(&folder.join(format!(".{name}.rzip")));
    let unpacker = Unpacker::new(Some(hidden.clone()), Existing::KeepBoth).only(wanted.0, wanted.1);
    let result = unpack(path, password, &unpacker, progress);
    let count = unpacker.files.load(Ordering::Relaxed);
    let stopped = progress.cancelled.load(Ordering::Relaxed);
    let useless = |err: &anyhow::Error| stopped || count < 2 || err.is::<PasswordNeeded>();
    if !hidden.exists() {
        return result.map(|_| (folder.into(), count));
    }
    if result.as_ref().is_err_and(useless) {
        std::fs::remove_dir_all(&hidden)?;
        return result.map(|_| (folder.into(), 0));
    }
    let mut tops = std::fs::read_dir(&hidden)?;
    let target = match (tops.next(), tops.next()) {
        (Some(only), None) if !always => Some(folder.join(only?.file_name())),
        _ => None,
    };
    let target = match target.filter(|target| target.symlink_metadata().is_err()) {
        Some(target) => {
            let only = hidden.join(target.file_name().unwrap_or_default());
            std::fs::rename(only, &target)?;
            std::fs::remove_dir(&hidden)?;
            target
        }
        None => {
            let target = free_name(&folder.join(name));
            std::fs::rename(&hidden, &target)?;
            target
        }
    };
    match result {
        Ok(()) => Ok((target, count)),
        // Something could be saved from a damaged archive.
        Err(err) => Err(err.context(format!(
            "{} {}",
            t(
                "Only a part could be unpacked, to",
                "Rozbalit šla jen část, do"
            ),
            target.display()
        ))),
    }
}

/// The same name, or with a number if it is taken.
pub fn free_name(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let others = (2..).map(|number| path.with_file_name(format!("{name} {number}")));
    std::iter::once(path.to_path_buf())
        .chain(others)
        .find(|path| path.symlink_metadata().is_err())
        .unwrap_or_else(|| path.into())
}

/// How something should be packed.
#[derive(Clone, Debug)]
pub struct Packing {
    pub format: Format,
    /// 1 is fast, 9 is small.
    pub level: u32,
    pub password: Option<String>,
}

/// Packs files. A half-finished archive is removed again.
pub fn pack(sources: &Sources, to: &Path, packing: &Packing, progress: &Progress) -> Result<()> {
    if to.symlink_metadata().is_ok() {
        bail!(
            "{} {}",
            t("This exists already:", "Toto už existuje:"),
            to.display()
        );
    }
    if packing.password.is_some() && !matches!(packing.format, Format::Zip | Format::SevenZip) {
        bail!(t(
            "Only zip and 7z can have a password",
            "Heslo umí jen zip a 7z",
        ));
    }
    progress.total.store(sources.size(), Ordering::Relaxed);
    // It gets its real name once it is complete.
    let mut partly = to.as_os_str().to_owned();
    partly.push(".part");
    let partly = Path::new(&partly);
    let level = packing.level.clamp(1, 9);
    let result = match packing.format {
        Format::Zip => zip::pack(
            sources,
            partly,
            level,
            packing.password.as_deref(),
            progress,
        ),
        Format::SevenZip => seven::pack(
            sources,
            partly,
            level,
            packing.password.as_deref(),
            progress,
        ),
        Format::Tar(filter) => tar::pack(sources, partly, filter, level, progress),
        Format::Single(filter) => tar::pack_single(sources, partly, filter, level, progress),
        Format::Other => bail!(t(
            "This format can only be unpacked",
            "Tento formát lze jen rozbalit",
        )),
    };
    let result = result.and_then(|_| Ok(std::fs::rename(partly, to)?));
    if result.is_err() {
        let _ = std::fs::remove_file(partly);
    }
    result
}

/// Copies everything and counts it. Many formats already count what goes in.
pub fn copy(
    from: &mut dyn Read,
    to: &mut dyn io::Write,
    progress: Option<&Progress>,
) -> io::Result<u64> {
    let mut buffer = vec![0; 128 << 10];
    let mut all = 0;
    loop {
        let count = match from.read(&mut buffer) {
            Ok(0) => return Ok(all),
            Ok(count) => count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                // Either a signal, or the user wants to stop.
                if let Some(progress) = progress {
                    progress.check()?;
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        to.write_all(&buffer[..count])?;
        all += count as u64;
        if let Some(progress) = progress {
            progress.add(count);
            progress.check()?;
        }
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(Format::of_name("a.TAR.gz"), Some(Format::Tar(Filter::Gzip)));
        assert_eq!(Format::of_name("a.gz"), Some(Format::Single(Filter::Gzip)));
        assert_eq!(Format::of_name("a.tgz"), Some(Format::Tar(Filter::Gzip)));
        assert_eq!(Format::of_name("zip"), None);
        let plain = |name: &str| plain_name(Path::new(name));
        assert_eq!(plain("/x/a.b.tar.zst"), "a.b");
        assert_eq!(plain("film.part01.rar"), "film");
        assert_eq!(plain("disk.7z.001"), "disk");
        assert_eq!(plain(".zip"), ".zip");
    }
}
