// SPDX-License-Identifier: GPL-3.0-only

//! zip archives.
//!
//! Every file in a zip is packed on its own, so all cores can work at the same
//! time. When packing, even a single large file is cut into parts for that. The
//! result is a normal zip that every other program can open.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write},
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc::channel,
    },
    thread,
};

use ::zip::{
    AesMode, CompressionMethod, ZipArchive, ZipWriter, extra_fields::ExtraField, read::ZipFile,
    result::ZipError, write::FullFileOptions,
};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{Datelike, Local, NaiveDate, TimeZone, Timelike};
use flate2::{Compress, Compression, FlushCompress, Status};
use rusty_ui::lang::t;

use super::{
    Item, PasswordNeeded, Progress, Sources, Unpacker, copy,
    source::{Kind, Source},
    threads,
};

/// A file that many threads read at the same time. It can also be cut into
/// several ones, such as "a.zip.001" and "a.zip.002".
#[derive(Clone)]
pub struct Shared {
    parts: Arc<Vec<(File, u64)>>,
    size: u64,
    at: u64,
    buffer: Vec<u8>,
    /// Where the buffer belongs to.
    start: u64,
}

impl Shared {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut parts = Vec::new();
        let add = |path: &Path, parts: &mut Vec<(File, u64)>| -> io::Result<()> {
            let file = File::open(path)?;
            let size = file.metadata()?.len();
            parts.push((file, size));
            Ok(())
        };
        add(path, &mut parts)?;
        if path.extension().is_some_and(|end| end == "001") {
            for number in 2..1000 {
                let next = path.with_extension(format!("{number:03}"));
                if !next.exists() {
                    break;
                }
                add(&next, &mut parts)?;
            }
        }
        Ok(Shared {
            size: parts.iter().map(|(_, size)| size).sum(),
            parts: Arc::new(parts),
            at: 0,
            buffer: Vec::new(),
            start: 0,
        })
    }

    fn read_at(&self, buffer: &mut [u8], mut at: u64) -> io::Result<usize> {
        for (file, size) in self.parts.iter() {
            if at < *size {
                return file.read_at(buffer, at);
            }
            at -= size;
        }
        Ok(0)
    }
}

impl Read for Shared {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let inside = |this: &Self| {
            let from = this.at.checked_sub(this.start)? as usize;
            (from < this.buffer.len()).then_some(from)
        };
        if inside(self).is_none() {
            if buffer.len() >= 64 << 10 {
                let count = self.read_at(buffer, self.at)?;
                self.at += count as u64;
                return Ok(count);
            }
            let mut fresh = std::mem::take(&mut self.buffer);
            fresh.resize(64 << 10, 0);
            let count = self.read_at(&mut fresh, self.at)?;
            fresh.truncate(count);
            self.buffer = fresh;
            self.start = self.at;
        }
        let Some(from) = inside(self) else {
            return Ok(0);
        };
        let count = buffer.len().min(self.buffer.len() - from);
        buffer[..count].copy_from_slice(&self.buffer[from..from + count]);
        self.at += count as u64;
        Ok(count)
    }
}

impl Seek for Shared {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(by) => self.size.checked_add_signed(by),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
        };
        self.at = at.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.at)
    }
}

pub fn is_zip(path: &Path) -> bool {
    Shared::open(path).is_ok_and(|file| ZipArchive::new(file).is_ok())
}

fn open(path: &Path) -> Result<ZipArchive<Shared>> {
    let file = Shared::open(path).with_context(|| path.display().to_string())?;
    Ok(ZipArchive::new(file)?)
}

/// Some programs on Windows write "\" between folders.
fn name_of(name: &str) -> String {
    let name = match name.contains('/') {
        true => name.to_string(),
        false => name.replace('\\', "/"),
    };
    name.trim_end_matches('/').into()
}

fn modified<R: Read>(file: &ZipFile<R>) -> i64 {
    let exact = file.extra_data_fields().find_map(|field| match field {
        ExtraField::ExtendedTimestamp(times) => times.mod_time(),
        _ => None,
    });
    // Every other second doesn't exist in the old way.
    exact.map_or_else(|| seconds(file.last_modified()), |time| time as i32 as i64)
}

fn seconds(time: Option<::zip::DateTime>) -> i64 {
    // The time in a zip is that of the clock on the wall.
    let time = time.and_then(|time| {
        NaiveDate::from_ymd_opt(time.year().into(), time.month().into(), time.day().into())?
            .and_hms_opt(
                time.hour().into(),
                time.minute().into(),
                time.second().into(),
            )
    });
    let time = time.and_then(|time| Local.from_local_datetime(&time).earliest());
    time.map_or(0, |time| time.timestamp())
}

pub fn list(path: &Path) -> Result<Vec<Item>> {
    let mut archive = open(path)?;
    let mut items = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        let file = archive.by_index_raw(index)?;
        let name = file.name()?;
        items.push(Item {
            folder: file.is_dir() || name.ends_with('\\'),
            name: name_of(&name),
            size: file.size(),
            packed: Some(file.compressed_size()),
            modified: modified(&file),
            encrypted: file.encrypted(),
        });
    }
    Ok(items)
}

/// Explains a problem, especially with passwords.
fn problem(err: ZipError, password: Option<&str>) -> anyhow::Error {
    match &err {
        ZipError::InvalidPassword => PasswordNeeded { wrong: true }.into(),
        ZipError::UnsupportedArchive(text) if text.to_lowercase().contains("password") => {
            let wrong = password.is_some();
            PasswordNeeded { wrong }.into()
        }
        _ => err.into(),
    }
}

pub fn unpack(
    path: &Path,
    password: Option<&str>,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    let mut archive = open(path)?;
    let mut wanted: Vec<(usize, u64)> = Vec::new();
    for index in 0..archive.len() {
        let file = archive.by_index_raw(index)?;
        let name = name_of(&file.name()?);
        if !unpacker.wants(&name) {
            continue;
        }
        if file.encrypted() && password.is_none() {
            return Err(PasswordNeeded { wrong: false }.into());
        }
        if file.is_dir() {
            unpacker.folder(&name, file.unix_mode(), modified(&file))?;
        } else {
            wanted.push((index, file.size()));
        }
    }
    let total = wanted.iter().map(|(_, size)| size).sum();
    progress.total.store(total, Ordering::Relaxed);
    // The largest ones first, so that no core has a long one left at the end.
    // But many files of the same size stay in the order on the disk.
    wanted.sort_by_key(|(_, size)| std::cmp::Reverse(size.checked_ilog2()));
    let next = AtomicUsize::new(0);
    let work = |mut archive: ZipArchive<Shared>| -> Result<()> {
        while let Some((index, _)) = wanted.get(next.fetch_add(1, Ordering::Relaxed)) {
            progress.check()?;
            let file = match password {
                Some(password) => archive.by_index_decrypt(*index, password.as_bytes()),
                None => archive.by_index(*index),
            };
            let mut file = file.map_err(|err| problem(err, password))?;
            let name = name_of(&file.name()?);
            progress.now(&name)?;
            let mode = file.unix_mode();
            let time = modified(&file);
            if file.is_symlink() {
                let mut target = String::new();
                (&mut file).take(4096).read_to_string(&mut target)?;
                unpacker.link(&name, &target, false)?;
                continue;
            }
            unpacker.file(&name, mode, time, &mut file, Some(progress))?;
        }
        Ok(())
    };
    let count = threads().min(wanted.len()).max(1);
    let results: Vec<Result<()>> = thread::scope(|scope| {
        let workers: Vec<_> = (0..count)
            .map(|_| {
                let archive = archive.clone();
                let (work, next) = (&work, &next);
                scope.spawn(move || {
                    let result = work(archive);
                    if result.is_err() {
                        // The others stop after their file.
                        next.store(usize::MAX / 2, Ordering::Relaxed);
                    }
                    result
                })
            })
            .collect();
        let done = workers.into_iter().map(|worker| worker.join());
        done.map(|result| result.unwrap_or_else(|_| Err(anyhow!("a thread ended"))))
            .collect()
    });
    results.into_iter().collect()
}

// Packing

/// These are packed already. Trying it again only takes time.
fn is_packed(name: &str) -> bool {
    const ENDS: &[&str] = &[
        "jpg", "jpeg", "png", "gif", "webp", "avif", "heic", "mp3", "m4a", "aac", "ogg", "opus",
        "flac", "mp4", "mkv", "webm", "mov", "avi", "zip", "7z", "rar", "gz", "xz", "bz2", "zst",
        "lz4", "br", "jar", "apk", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub", "woff2",
    ];
    let end = name.rsplit_once('.').map(|(_, end)| end.to_lowercase());
    end.is_some_and(|end| ENDS.contains(&end.as_str()))
}

/// Large enough that cutting costs nothing, small enough for a few in memory.
const PART: u64 = 1 << 20;

/// A part of a file for one core.
struct Part {
    source: usize,
    from: u64,
    size: u64,
    last: bool,
}

struct Packed {
    data: Vec<u8>,
    sum: crc32fast::Hasher,
    size: u64,
}

/// Lets the cores only work a little ahead, so the memory stays small.
struct Ahead {
    written: Mutex<usize>,
    more: Condvar,
}

pub fn pack(
    sources: &Sources,
    to: &Path,
    level: u32,
    password: Option<&str>,
    progress: &Progress,
) -> Result<()> {
    if let Some(password) = password {
        let mut archive = ZipWriter::new(BufWriter::new(File::create(to)?));
        add_encrypted(&mut archive, sources, level, Some(password), progress)?;
        archive.finish()?.flush()?;
        return Ok(());
    }
    let mut parts = Vec::new();
    for (index, source) in sources.0.iter().enumerate() {
        let mut from = 0;
        loop {
            let size = PART.min(source.size - from);
            let last = from + size == source.size;
            parts.push(Part {
                source: index,
                from,
                size,
                last,
            });
            from += size;
            if last {
                break;
            }
        }
    }
    let next = AtomicUsize::new(0);
    let window = threads() * 4;
    let ahead = Ahead {
        written: Mutex::new(0),
        more: Condvar::new(),
    };
    let (sender, finished) = channel::<(usize, Result<Packed>)>();
    thread::scope(|scope| {
        for _ in 0..threads().min(parts.len()) {
            let (parts, next, ahead, sender) = (&parts, &next, &ahead, sender.clone());
            scope.spawn(move || {
                let mut open: Option<(usize, File)> = None;
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(part) = parts.get(index) else { return };
                    // Waits until it is nearly its turn.
                    if let Ok(written) = ahead.written.lock() {
                        let wait = |written: &mut usize| index >= written.saturating_add(window);
                        drop(ahead.more.wait_while(written, wait));
                    }
                    let packed = pack_part(&sources.0[part.source], part, level, &mut open);
                    if sender.send((index, packed)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        let result = write_parts(sources, &parts, to, &finished, &ahead, progress);
        // Nobody waits any longer.
        next.store(usize::MAX / 2, Ordering::Relaxed);
        if let Ok(mut written) = ahead.written.lock() {
            *written = usize::MAX / 2;
        }
        ahead.more.notify_all();
        drop(finished);
        result
    })
}

fn pack_part(
    source: &Source,
    part: &Part,
    level: u32,
    open: &mut Option<(usize, File)>,
) -> Result<Packed> {
    let mut sum = crc32fast::Hasher::new();
    if let Kind::Link(target) = &source.kind {
        // The content of a link is where it leads.
        let data = target.to_string_lossy().into_owned().into_bytes();
        sum.update(&data);
        let size = data.len() as u64;
        return Ok(Packed { data, sum, size });
    }
    if source.kind == Kind::Folder || part.size == 0 {
        return Ok(Packed {
            data: Vec::new(),
            sum,
            size: 0,
        });
    }
    if open.as_ref().is_none_or(|(index, _)| *index != part.source) {
        let file = File::open(&source.path).with_context(|| source.path.display().to_string())?;
        *open = Some((part.source, file));
    }
    let Some((_, file)) = open else {
        bail!("no file")
    };
    let mut content = vec![0; part.size as usize];
    file.read_exact_at(&mut content, part.from)
        .with_context(|| source.path.display().to_string())?;
    sum.update(&content);
    let size = part.size;
    if is_packed(&source.name) {
        return Ok(Packed {
            data: content,
            sum,
            size,
        });
    }
    let mut data = Vec::with_capacity(content.len() / 2 + 1024);
    let mut packer = Compress::new(Compression::new(level), false);
    // Every part but the last one ends open, so that the next can follow.
    let end = match part.last {
        true => FlushCompress::Finish,
        false => FlushCompress::Sync,
    };
    loop {
        let from = packer.total_in() as usize;
        let status = packer.compress_vec(&content[from..], &mut data, end)?;
        let all = packer.total_in() == size;
        if status == Status::StreamEnd || (!part.last && all && data.len() < data.capacity()) {
            break;
        }
        data.reserve(64 << 10);
    }
    // Something that can't get smaller is stored as it is.
    if part.last && part.from == 0 && data.len() >= content.len() {
        data = content;
    }
    Ok(Packed { data, sum, size })
}

/// What the list at the end of the archive says about a file.
struct Written {
    sum: u32,
    packed: u64,
    size: u64,
    at: u64,
    stored: bool,
}

fn write_parts(
    sources: &Sources,
    parts: &[Part],
    to: &Path,
    finished: &std::sync::mpsc::Receiver<(usize, Result<Packed>)>,
    ahead: &Ahead,
    progress: &Progress,
) -> Result<()> {
    let mut to = BufWriter::with_capacity(1 << 20, File::create(to)?);
    let mut at = 0u64;
    let mut waiting: HashMap<usize, Packed> = HashMap::new();
    let mut all: Vec<Written> = Vec::with_capacity(sources.0.len());
    let mut now: Option<(crc32fast::Hasher, Written)> = None;
    for (index, part) in parts.iter().enumerate() {
        let packed = loop {
            if let Some(packed) = waiting.remove(&index) {
                break packed;
            }
            let (other, packed) = finished.recv()?;
            waiting.insert(other, packed?);
        };
        if let Ok(mut written) = ahead.written.lock() {
            *written = index;
            ahead.more.notify_all();
        }
        let source = &sources.0[part.source];
        let (sum, file) = match &mut now {
            Some((sum, file)) => {
                sum.combine(&packed.sum);
                (sum, file)
            }
            None => {
                progress.now(&source.name)?;
                let stored = source.kind != Kind::File
                    || is_packed(&source.name)
                    || packed.data.len() as u64 == packed.size;
                let file = Written {
                    sum: 0,
                    packed: 0,
                    size: 0,
                    at,
                    stored,
                };
                // The sizes are only known at the end, so this is only a place
                // for now, unless it is the only part.
                let file = match part.last {
                    true => Written {
                        sum: packed.sum.clone().finalize(),
                        packed: packed.data.len() as u64,
                        size: packed.size,
                        ..file
                    },
                    false => file,
                };
                let start = local_header(source, &file);
                to.write_all(&start)?;
                at += start.len() as u64;
                let (sum, file) = now.insert((
                    packed.sum.clone(),
                    Written {
                        packed: 0,
                        size: 0,
                        ..file
                    },
                ));
                (sum, file)
            }
        };
        to.write_all(&packed.data)?;
        at += packed.data.len() as u64;
        file.packed += packed.data.len() as u64;
        file.size += packed.size;
        progress.add(packed.size as usize);
        progress.check()?;
        if part.last {
            file.sum = sum.clone().finalize();
            if part.from > 0 {
                let start = local_header(source, file);
                to.seek(SeekFrom::Start(file.at))?;
                to.write_all(&start)?;
                to.seek(SeekFrom::Start(at))?;
            }
            all.extend(now.take().map(|(_, file)| file));
        }
    }
    let list = at;
    for (source, file) in sources.0.iter().zip(&all) {
        let entry = central_header(source, file);
        to.write_all(&entry)?;
        at += entry.len() as u64;
    }
    to.write_all(&end(all.len() as u64, list, at - list))?;
    to.flush()?;
    Ok(())
}

/// Files that could be larger than 4 GB need more space for the numbers.
fn is_large(source: &Source) -> bool {
    source.size >= 0xf000_0000
}

/// The name in the archive. Folders end with "/".
fn full_name(source: &Source) -> String {
    match source.kind {
        Kind::Folder => format!("{}/", source.name),
        _ => source.name.clone(),
    }
}

/// The time in the way of the eighties: the day and the time in 16 bits each.
fn old_time(seconds: i64) -> (u16, u16) {
    let time = Local
        .timestamp_opt(seconds, 0)
        .earliest()
        .unwrap_or_default();
    let year = time.year();
    if !(1980..2108).contains(&year) {
        return (0, 1 << 5 | 1);
    }
    (
        (time.hour() << 11 | time.minute() << 5 | time.second() / 2) as u16,
        (((year - 1980) as u32) << 9 | time.month() << 5 | time.day()) as u16,
    )
}

/// The exact time.
fn exact_time(seconds: i64) -> Vec<u8> {
    let seconds = i32::try_from(seconds).unwrap_or(0);
    let mut extra = vec![b'U', b'T', 5, 0, 1];
    extra.extend(seconds.to_le_bytes());
    extra
}

/// What both kinds of headers have in the middle.
fn common(source: &Source, file: &Written, large: bool) -> Vec<u8> {
    let (time, day) = old_time(source.modified);
    let mut data = Vec::new();
    // Names are always UTF-8.
    data.extend((1u16 << 11).to_le_bytes());
    data.extend(if file.stored { 0u16 } else { 8 }.to_le_bytes());
    data.extend(time.to_le_bytes());
    data.extend(day.to_le_bytes());
    data.extend(file.sum.to_le_bytes());
    for size in [file.packed, file.size] {
        let size = if large { u32::MAX } else { size as u32 };
        data.extend(size.to_le_bytes());
    }
    data.extend((full_name(source).len() as u16).to_le_bytes());
    data
}

fn local_header(source: &Source, file: &Written) -> Vec<u8> {
    let large = is_large(source);
    let mut extra = exact_time(source.modified);
    if large {
        extra.extend([1, 0, 16, 0]);
        extra.extend(file.size.to_le_bytes());
        extra.extend(file.packed.to_le_bytes());
    }
    let mut data = b"PK\x03\x04".to_vec();
    data.extend(if large { 45u16 } else { 20 }.to_le_bytes());
    data.extend(common(source, file, large));
    data.extend((extra.len() as u16).to_le_bytes());
    data.extend(full_name(source).as_bytes());
    data.extend(extra);
    data
}

fn central_header(source: &Source, file: &Written) -> Vec<u8> {
    let large = is_large(source);
    let far = file.at >= u32::MAX as u64;
    let mut numbers = Vec::new();
    if large {
        numbers.extend(file.size.to_le_bytes());
        numbers.extend(file.packed.to_le_bytes());
    }
    if far {
        numbers.extend(file.at.to_le_bytes());
    }
    let mut extra = exact_time(source.modified);
    if !numbers.is_empty() {
        extra.extend([1, 0, numbers.len() as u8, 0]);
        extra.extend(numbers);
    }
    let kind: u32 = match source.kind {
        Kind::File => 0o100_000,
        Kind::Folder => 0o040_000,
        Kind::Link(_) => 0o120_000,
    };
    let mut rights = (kind | source.mode) << 16;
    if source.kind == Kind::Folder {
        // What Windows calls a folder.
        rights |= 0x10;
    }
    let version = if large || far { 45u8 } else { 20 };
    let mut data = b"PK\x01\x02".to_vec();
    // Made on Unix, so others know what the rights mean.
    data.extend([version, 3, version, 0]);
    data.extend(common(source, file, large));
    data.extend((extra.len() as u16).to_le_bytes());
    // No comment, first disk, nothing special.
    data.extend([0; 6]);
    data.extend(rights.to_le_bytes());
    let at = if far { u32::MAX } else { file.at as u32 };
    data.extend(at.to_le_bytes());
    data.extend(full_name(source).as_bytes());
    data.extend(extra);
    data
}

/// The very end: how many files there are, and where the list is.
fn end(count: u64, list: u64, size: u64) -> Vec<u8> {
    let mut data = Vec::new();
    let large = count >= 0xffff || list + size >= u32::MAX as u64;
    if large {
        data.extend(b"PK\x06\x06");
        data.extend(44u64.to_le_bytes());
        data.extend([45, 3, 45, 0]);
        data.extend([0; 8]);
        for number in [count, count, size, list] {
            data.extend(number.to_le_bytes());
        }
        data.extend(b"PK\x06\x07");
        data.extend([0; 4]);
        data.extend((list + size).to_le_bytes());
        data.extend(1u32.to_le_bytes());
    }
    let short = |number: u64| if large { u16::MAX } else { number as u16 };
    let long = |number: u64| if large { u32::MAX } else { number as u32 };
    data.extend(b"PK\x05\x06");
    data.extend([0; 4]);
    data.extend(short(count).to_le_bytes());
    data.extend(short(count).to_le_bytes());
    data.extend(long(size).to_le_bytes());
    data.extend(long(list).to_le_bytes());
    data.extend([0; 2]);
    data
}

// With a password, and changing an archive

fn options(source: &Source, level: u32) -> FullFileOptions<'static, 'static> {
    let method = match is_packed(&source.name) {
        true => CompressionMethod::Stored,
        false => CompressionMethod::Deflated,
    };
    let (time, day) = old_time(source.modified);
    let time = ::zip::DateTime::try_from_msdos(day, time).unwrap_or_default();
    let exact = u32::try_from(source.modified).ok();
    let options = FullFileOptions::default()
        .compression_method(method)
        .compression_level((method == CompressionMethod::Deflated).then_some(level as i64))
        .unix_permissions(source.mode)
        .last_modified_time(time)
        .large_file(is_large(source));
    // Without this, the time is only a second off.
    let precise = options.clone().with_extended_timestamp(exact, None, None);
    precise.unwrap_or(options)
}

/// Adds files with the password, if there is one.
fn add_encrypted(
    archive: &mut ZipWriter<BufWriter<File>>,
    sources: &Sources,
    level: u32,
    password: Option<&str>,
    progress: &Progress,
) -> Result<()> {
    fn secret<'a>(
        options: FullFileOptions<'static, 'static>,
        password: Option<&'a str>,
    ) -> FullFileOptions<'a, 'static> {
        match password {
            Some(password) => options.with_aes_encryption(AesMode::Aes256, password),
            None => options,
        }
    }
    let options = |source: &Source| secret(options(source, level), password);
    // Many small ones at the same time, and large ones without using memory.
    let mut from = 0;
    while from < sources.0.len() {
        progress.check()?;
        let small = |source: &Source| source.kind == Kind::File && source.size < 64 << 20;
        let some = sources.0[from..].iter().take(threads() * 4);
        let count = some.take_while(|source| small(source)).count();
        if count > 0 {
            let some = &sources.0[from..from + count];
            from += count;
            progress.now(&some[0].name)?;
            let next = AtomicUsize::new(0);
            let prepared = Mutex::new(Vec::new());
            thread::scope(|scope| {
                for _ in 0..threads().min(count) {
                    scope.spawn(|| {
                        while let Some(source) = some.get(next.fetch_add(1, Ordering::Relaxed)) {
                            let file = small_archive(source, options(source));
                            progress.add(source.size as usize);
                            if let Ok(mut prepared) = prepared.lock() {
                                prepared.push((source.name.clone(), file));
                            }
                        }
                    });
                }
            });
            let mut prepared = prepared.into_inner().unwrap_or_default();
            prepared.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, file) in prepared {
                let mut file = ZipArchive::new(Cursor::new(file.with_context(|| name)?))?;
                archive.raw_copy_file(file.by_index_raw(0)?)?;
            }
            continue;
        }
        let source = &sources.0[from];
        from += 1;
        progress.now(&source.name)?;
        match &source.kind {
            Kind::Folder => archive.add_directory(&*source.name, options_plain(source))?,
            Kind::Link(target) => {
                let target = target.to_string_lossy();
                archive.add_symlink(&*source.name, &*target, options_plain(source))?;
            }
            Kind::File => {
                archive.start_file(&*source.name, options(source))?;
                copy(&mut File::open(&source.path)?, archive, Some(progress))?;
            }
        }
    }
    Ok(())
}

/// An archive in memory with only this file. Every core can make one.
fn small_archive(source: &Source, options: FullFileOptions<'_, 'static>) -> Result<Vec<u8>> {
    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    archive.start_file(&*source.name, options)?;
    io::copy(&mut File::open(&source.path)?, &mut archive)?;
    Ok(archive.finish()?.into_inner())
}

fn options_plain(source: &Source) -> FullFileOptions<'static, 'static> {
    options(source, 6)
}

/// Adds files to an archive and removes others, without packing the rest again.
/// Files with the same name are replaced.
pub fn change(
    path: &Path,
    add: &Sources,
    remove: &[String],
    password: Option<&str>,
    progress: &Progress,
) -> Result<()> {
    let mut old = open(path)?;
    let partly = PathBuf::from(format!("{}.part", path.display()));
    let result = (|| {
        let mut new = ZipWriter::new(BufWriter::new(File::create(&partly)?));
        progress.total.store(add.size(), Ordering::Relaxed);
        let gone = Unpacker::new(None, super::Existing::Skip).only(remove.to_vec(), "");
        for index in 0..old.len() {
            let file = old.by_index_raw(index)?;
            let name = name_of(&file.name()?);
            let replaced = add.0.iter().any(|source| source.name == name);
            if replaced || (!remove.is_empty() && gone.wants(&name)) {
                continue;
            }
            progress.check()?;
            new.raw_copy_file(file)?;
        }
        add_encrypted(&mut new, add, 6, password, progress)?;
        new.finish()?.flush()?;
        std::fs::set_permissions(&partly, path.metadata()?.permissions())?;
        Ok(std::fs::rename(&partly, path)?)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partly);
    }
    result.map_err(|err: anyhow::Error| err.context(t("Nothing was changed", "Nic se nezměnilo")))
}
