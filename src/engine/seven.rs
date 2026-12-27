// SPDX-License-Identifier: GPL-3.0-only

//! 7z archives.

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use anyhow::{Result, anyhow};
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveWriter, BlockDecoder, Error, NtTime, Password, SourceReader,
    encoder_options::{AesEncoderOptions, Lzma2Options},
};

use super::{
    Item, PasswordNeeded, Progress, Sources, Unpacker,
    source::{Kind, Source},
    threads,
    zip::Shared,
};

/// The rights of a file on Unix are kept in the upper half of those of Windows.
const HAS_RIGHTS: u32 = 0x8000;
const IS_FOLDER: u32 = 0x10;

fn secret(password: Option<&str>) -> Password {
    password.map_or_else(Password::empty, Password::from)
}

/// Explains a problem, especially with passwords.
fn problem(err: Error, password: Option<&str>) -> anyhow::Error {
    let wrong = password.is_some();
    match err {
        Error::PasswordRequired => PasswordNeeded { wrong }.into(),
        Error::MaybeBadPassword(_) => PasswordNeeded { wrong }.into(),
        // With a wrong password, everything looks broken.
        Error::ChecksumVerificationFailed | Error::NextHeaderCrcMismatch if wrong => {
            PasswordNeeded { wrong }.into()
        }
        Error::Io(err, _) => err.into(),
        err => anyhow!("{err}"),
    }
}

fn read(path: &Path, password: Option<&str>, secret: &Password) -> Result<(Shared, Archive)> {
    let mut file = Shared::open(path)?;
    let archive = Archive::read(&mut file, secret);
    Ok((file, archive.map_err(|err| problem(err, password))?))
}

/// The 7z format counts in 100 nanoseconds since 1601.
const TO_1970: i64 = 11_644_473_600;

fn seconds(entry: &ArchiveEntry) -> i64 {
    match entry.has_last_modified_date {
        true => (u64::from(entry.last_modified_date) / 10_000_000) as i64 - TO_1970,
        false => 0,
    }
}

fn mode(entry: &ArchiveEntry) -> Option<u32> {
    let rights = entry.windows_attributes;
    (entry.has_windows_attributes && rights & HAS_RIGHTS != 0).then_some(rights >> 16)
}

fn name_of(entry: &ArchiveEntry) -> String {
    entry.name.replace('\\', "/").trim_end_matches('/').into()
}

pub fn list(path: &Path, password: Option<&str>) -> Result<Vec<Item>> {
    let (_, archive) = read(path, password, &secret(password))?;
    let files = archive.files.iter().enumerate();
    Ok(files
        .map(|(index, entry)| Item {
            name: name_of(entry),
            folder: entry.is_directory,
            size: entry.size,
            // Several files are packed together, so none has an own size.
            packed: (entry.compressed_size > 0).then_some(entry.compressed_size),
            modified: seconds(entry),
            encrypted: archive.is_file_encrypted(index),
        })
        .collect())
}

pub fn unpack(
    path: &Path,
    password: Option<&str>,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    // It remembers its key. Making one is slow on purpose, against guessing.
    let secret = secret(password);
    let (file, archive) = read(path, password, &secret)?;
    let encrypted = (0..archive.files.len()).any(|index| archive.is_file_encrypted(index));
    if encrypted && password.is_none() {
        return Err(PasswordNeeded { wrong: false }.into());
    }
    let wanted = |entry: &ArchiveEntry| unpacker.wants(&name_of(entry));
    let sizes = archive.files.iter().map(|entry| entry.size);
    progress.total.store(sizes.sum(), Ordering::Relaxed);
    // Every block can be unpacked on its own.
    let next = AtomicUsize::new(0);
    let blocks = archive.blocks.len();
    let workers = threads().min(blocks).max(1);
    let inside = (threads() / workers).max(1) as u32;
    let work = |mut file: Shared| -> Result<()> {
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= blocks {
                return Ok(());
            }
            let block = BlockDecoder::new(inside, index, &archive, &secret, &mut file);
            // Nothing in it is needed.
            if !block.entries().iter().any(wanted) {
                continue;
            }
            let mut failed = None;
            let result =
                block.for_each_entries(&mut |entry: &ArchiveEntry, from: &mut dyn Read| {
                    let done = match wanted(entry) {
                        true => write(entry, from, unpacker, progress),
                        // The files behind it need it to be unpacked.
                        false => progress.check().map_err(Into::into).and_then(|_| {
                            super::copy(from, &mut io::sink(), Some(progress))?;
                            Ok(())
                        }),
                    };
                    match done {
                        Ok(()) => Ok(true),
                        Err(err) => {
                            failed = Some(err);
                            Err(Error::Other("stopped".into()))
                        }
                    }
                });
            if let Err(err) = result {
                next.store(usize::MAX / 2, Ordering::Relaxed);
                let broken = |err: &anyhow::Error| {
                    let kind = err.downcast_ref::<io::Error>().map(io::Error::kind);
                    matches!(
                        kind,
                        Some(io::ErrorKind::InvalidData | io::ErrorKind::Other)
                    )
                };
                return Err(match failed {
                    Some(err) if password.is_some() && broken(&err) => {
                        PasswordNeeded { wrong: true }.into()
                    }
                    Some(err) => err,
                    None => problem(err, password),
                });
            }
        }
    };
    thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|_| {
                let (file, work) = (file.clone(), &work);
                scope.spawn(move || work(file))
            })
            .collect();
        let done = workers.into_iter().map(|worker| worker.join());
        done.map(|result| result.unwrap_or_else(|_| Err(anyhow!("a thread ended"))))
            .collect::<Result<()>>()
    })?;
    // Folders and empty files are in no block.
    for (index, entry) in archive.files.iter().enumerate() {
        if archive.stream_map.file_block_index[index].is_none() && wanted(entry) {
            write(entry, &mut io::empty(), unpacker, progress)?;
        }
    }
    Ok(())
}

fn write(
    entry: &ArchiveEntry,
    from: &mut dyn Read,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    let name = name_of(entry);
    progress.now(&name)?;
    let (mode, modified) = (mode(entry), seconds(entry));
    if entry.is_directory {
        return unpacker.folder(&name, mode, modified);
    }
    if mode.is_some_and(|mode| mode & 0o170_000 == 0o120_000) {
        let mut target = String::new();
        from.take(4096).read_to_string(&mut target)?;
        return unpacker.link(&name, &target, false);
    }
    unpacker.file(&name, mode, modified, from, Some(progress))
}

fn entry(source: &Source) -> ArchiveEntry {
    let (kind, special) = match source.kind {
        Kind::File => (0o100_000, 0x20),
        Kind::Folder => (0o040_000, IS_FOLDER),
        Kind::Link(_) => (0o120_000, 0x400),
    };
    let folder = source.kind == Kind::Folder;
    let modified = (source.modified + TO_1970).max(0) as u64 * 10_000_000;
    ArchiveEntry {
        name: source.name.clone(),
        has_stream: !folder,
        is_directory: folder,
        has_last_modified_date: true,
        last_modified_date: NtTime::from(modified),
        has_windows_attributes: true,
        windows_attributes: (kind | source.mode) << 16 | HAS_RIGHTS | special,
        ..Default::default()
    }
}

/// Opens a file only when its turn comes, as there could be thousands.
enum Content {
    Closed(std::path::PathBuf),
    Open(io::BufReader<File>),
    Text(io::Cursor<Vec<u8>>),
}

impl Read for Content {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Content::Closed(path) = self {
            *self = Content::Open(io::BufReader::with_capacity(256 << 10, File::open(path)?));
        }
        match self {
            Content::Open(file) => {
                let count = file.read(buffer)?;
                if count == 0 {
                    *self = Content::Text(io::Cursor::default());
                }
                Ok(count)
            }
            Content::Text(text) => text.read(buffer),
            Content::Closed(_) => Ok(0),
        }
    }
}

pub fn pack(
    sources: &Sources,
    to: &Path,
    level: u32,
    password: Option<&str>,
    progress: &Progress,
) -> Result<()> {
    let mut archive = ArchiveWriter::create(to).map_err(|err| anyhow!("{err}"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut options = Lzma2Options::from_level_mt(level, threads() as u32, 16 << 20);
    options.set_cancellation(stop.clone());
    options.set_progress(counter.clone());
    let mut methods = Vec::new();
    if let Some(password) = password {
        let options = AesEncoderOptions::new(Password::from(password));
        methods.push(options.into());
        // Not even the names can be read without it.
        archive.set_encrypt_header(true);
    }
    methods.push(options.into());
    archive.set_content_methods(methods);

    let (empty, full): (Vec<&Source>, Vec<&Source>) = (sources.0.iter())
        .partition(|source| source.size == 0 && !matches!(source.kind, Kind::Link(_)));
    // First, so that their times aren't changed by what comes into them.
    for source in empty {
        let mut entry = entry(source);
        entry.has_stream = false;
        archive
            .push_archive_entry::<&[u8]>(entry, None)
            .map_err(|err| anyhow!("{err}"))?;
    }
    let entries = full.iter().map(|source| entry(source)).collect();
    let content = full.iter().map(|source| match &source.kind {
        Kind::Link(target) => {
            let target = target.to_string_lossy().into_owned();
            Content::Text(io::Cursor::new(target.into_bytes()))
        }
        _ => Content::Closed(source.path.clone()),
    });
    let content: Vec<SourceReader<Content>> = content.map(SourceReader::new).collect();
    let finished = AtomicBool::new(false);
    let result = thread::scope(|scope| {
        // Passes on how far it is, and whether it should stop.
        scope.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                thread::sleep(std::time::Duration::from_millis(50));
                let done = counter.load(Ordering::Relaxed);
                progress.done.store(done, Ordering::Relaxed);
                stop.store(
                    progress.cancelled.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
            }
        });
        let result = match full.is_empty() {
            true => Ok(()),
            false => archive.push_archive_entries(entries, content).map(|_| ()),
        };
        finished.store(true, Ordering::Relaxed);
        result
    });
    progress.check()?;
    result.map_err(|err| anyhow!("{err}"))?;
    archive.finish()?;
    Ok(())
}
