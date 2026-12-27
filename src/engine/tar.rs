// SPDX-License-Identifier: GPL-3.0-only

//! tar archives with every kind of compression, and single compressed files.
//!
//! Unpacking, reading the archive and writing the files happen at the same time
//! in different threads.

use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    sync::{
        Mutex,
        atomic::Ordering,
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
};

use anyhow::{Context, Result, bail};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use rusty_ui::lang::t;

use super::{Filter, Item, Progress, Sources, Unpacker, copy, plain_name, source::Kind, threads};

/// Unpacks one kind of compression.
fn decoder<'a>(from: impl Read + Send + 'a, filter: Filter) -> Result<Box<dyn Read + Send + 'a>> {
    let from = BufReader::with_capacity(1 << 20, from);
    Ok(match filter {
        Filter::None => Box::new(from),
        Filter::Gzip => Box::new(MultiGzDecoder::new(from)),
        Filter::Bzip2 => Box::new(bzip2::bufread::MultiBzDecoder::new(from)),
        Filter::Xz => Box::new(Streams {
            decoder: Some(xz_decoder(from)?),
        }),
        Filter::Lzma => {
            let stream = liblzma::stream::Stream::new_lzma_decoder(u64::MAX)?;
            Box::new(liblzma::bufread::XzDecoder::new_stream(from, stream))
        }
        Filter::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::with_buffer(from)?;
            // Also what was packed with --long.
            decoder.window_log_max(31)?;
            Box::new(decoder)
        }
        Filter::Lz4 => Box::new(lz4_flex::frame::FrameDecoder::new(from)),
        Filter::Brotli => Box::new(brotli::Decompressor::new(from, 1 << 16)),
    })
}

type XzDecoder<R> = liblzma::bufread::XzDecoder<R>;

/// Files that were packed with several cores can be unpacked so, too.
fn xz_decoder<R: io::BufRead>(from: R) -> io::Result<XzDecoder<R>> {
    let stream = liblzma::stream::MtStreamBuilder::new()
        .threads(threads() as u32)
        .memlimit_threading(1 << 30)
        .memlimit_stop(u64::MAX)
        .decoder()?;
    Ok(XzDecoder::new_stream(from, stream))
}

/// An xz file can have several parts after each other.
struct Streams<R> {
    decoder: Option<XzDecoder<R>>,
}

impl<R: io::BufRead> Read for Streams<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while let Some(decoder) = &mut self.decoder {
            let count = decoder.read(buffer)?;
            if count > 0 || buffer.is_empty() {
                return Ok(count);
            }
            let Some(mut from) = self.decoder.take().map(XzDecoder::into_inner) else {
                break;
            };
            // There can be zeros between the parts.
            loop {
                let more = from.fill_buf()?;
                let zeros = more.iter().take_while(|byte| **byte == 0).count();
                if zeros == 0 {
                    break;
                }
                from.consume(zeros);
            }
            if !from.fill_buf()?.is_empty() {
                self.decoder = Some(xz_decoder(from)?);
            }
        }
        Ok(0)
    }
}

/// Counts how much of the archive was read.
struct Counted<'a, R> {
    from: R,
    progress: &'a Progress,
}

impl<R: Read> Read for Counted<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.progress.cancelled.load(Ordering::Relaxed) {
            // Not "interrupted", as many readers would just try again.
            return Err(io::Error::other(super::Cancelled.to_string()));
        }
        let count = self.from.read(buffer)?;
        self.progress.add(count);
        Ok(count)
    }
}

/// Reads what another thread unpacks.
struct Ahead {
    parts: Receiver<io::Result<Vec<u8>>>,
    part: Vec<u8>,
    at: usize,
}

impl Read for Ahead {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.at == self.part.len() {
            match self.parts.recv() {
                Ok(part) => {
                    self.part = part?;
                    self.at = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let count = buffer.len().min(self.part.len() - self.at);
        buffer[..count].copy_from_slice(&self.part[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

fn read_ahead(mut from: Box<dyn Read + Send + '_>, sender: SyncSender<io::Result<Vec<u8>>>) {
    loop {
        let mut part = vec![0; 512 << 10];
        let mut count = 0;
        while count < part.len() {
            match from.read(&mut part[count..]) {
                Ok(0) => break,
                Ok(more) => count += more,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    let _ = sender.send(Err(err));
                    return;
                }
            }
        }
        part.truncate(count);
        if count == 0 || sender.send(Ok(part)).is_err() {
            return;
        }
    }
}

/// Whether there is a tar archive in this compressed file.
pub fn holds_tar(path: &Path, filter: Filter) -> bool {
    let start = File::open(path).ok().and_then(|file| {
        let mut start = Vec::new();
        let decoder = decoder(file, filter).ok()?;
        decoder.take(512).read_to_end(&mut start).ok()?;
        Some(start)
    });
    let Some(start) = start.filter(|start| start.len() == 512) else {
        // An empty tar archive is shorter, and an old one has no mark.
        return false;
    };
    if &start[257..262] == b"ustar" {
        return true;
    }
    // Very old ones have at least a sum of the header.
    let sum = std::str::from_utf8(&start[148..156]).unwrap_or_default();
    let sum = u32::from_str_radix(sum.trim_matches(['\0', ' ']), 8);
    let real = (start.iter().enumerate())
        .map(|(index, byte)| match index {
            148..156 => b' ' as u32,
            _ => *byte as u32,
        })
        .sum::<u32>();
    start[0] != 0 && sum == Ok(real)
}

pub fn list(path: &Path, filter: Filter) -> Result<Vec<Item>> {
    let mut archive = tar::Archive::new(decoder(File::open(path)?, filter)?);
    let mut items = Vec::new();
    for entry in archive.entries()? {
        let entry = entry?;
        let header = entry.header();
        items.push(Item {
            name: name_of(&entry),
            folder: header.entry_type().is_dir(),
            size: entry.size(),
            modified: header.mtime().unwrap_or(0) as i64,
            ..Default::default()
        });
    }
    Ok(items)
}

fn name_of<R: Read>(entry: &tar::Entry<R>) -> String {
    let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
    let name = name.strip_prefix("./").unwrap_or(&name);
    name.trim_end_matches('/').into()
}

/// A small file on its way to the disk.
struct Small {
    name: String,
    mode: u32,
    modified: i64,
    content: Vec<u8>,
}

pub fn unpack(path: &Path, filter: Filter, unpacker: &Unpacker, progress: &Progress) -> Result<()> {
    let file = File::open(path)?;
    progress
        .total
        .store(file.metadata()?.len(), Ordering::Relaxed);
    let from = decoder(
        Counted {
            from: file,
            progress,
        },
        filter,
    )?;
    let (sender, parts) = sync_channel(16);
    let (small, waiting) = sync_channel::<Small>(256);
    let waiting = Mutex::new(waiting);
    let problem = Mutex::new(None);
    thread::scope(|scope| {
        scope.spawn(move || read_ahead(from, sender));
        // Creating thousands of small files takes longer than unpacking them.
        for _ in 0..threads().clamp(2, 6) - 1 {
            scope.spawn(|| {
                loop {
                    let next = waiting.lock().map(|waiting| waiting.recv());
                    let Ok(Ok(file)) = next else { return };
                    let written =
                        unpacker.small_file(&file.name, file.mode, file.modified, &file.content);
                    if let (Err(err), Ok(mut problem)) = (written, problem.lock()) {
                        problem.get_or_insert(err);
                    }
                }
            });
        }
        let ahead = Ahead {
            parts,
            part: Vec::new(),
            at: 0,
        };
        let result = read_entries(ahead, unpacker, progress, &small, &problem);
        // This ends the other threads.
        drop(small);
        result
    })?;
    match problem.into_inner().ok().flatten() {
        Some(problem) => Err(problem),
        None => Ok(()),
    }
}

fn read_entries(
    ahead: Ahead,
    unpacker: &Unpacker,
    progress: &Progress,
    small: &SyncSender<Small>,
    problem: &Mutex<Option<anyhow::Error>>,
) -> Result<()> {
    let mut archive = tar::Archive::new(ahead);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let name = name_of(&entry);
        if name.is_empty() || !unpacker.wants(&name) {
            continue;
        }
        if problem.lock().is_ok_and(|problem| problem.is_some()) {
            return Ok(());
        }
        progress.now(&name)?;
        let header = entry.header();
        let mode = header.mode().unwrap_or(0o644);
        let modified = header.mtime().unwrap_or(0) as i64;
        let kind = header.entry_type();
        let link = entry.link_name_bytes();
        let link = link.map(|link| String::from_utf8_lossy(&link).into_owned());
        match (kind, link) {
            (kind, _) if kind.is_dir() => unpacker.folder(&name, Some(mode), modified)?,
            (tar::EntryType::Symlink, Some(link)) => unpacker.link(&name, &link, false)?,
            (tar::EntryType::Link, Some(link)) => {
                unpacker.link(&name, link.trim_start_matches("./"), true)?;
            }
            (kind, _) if kind.is_file() || kind.is_contiguous() || kind.is_gnu_sparse() => {
                if entry.size() > 1 << 20 {
                    unpacker.file(&name, Some(mode), modified, &mut entry, None)?;
                    continue;
                }
                let mut content = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut content)?;
                let _ = small.send(Small {
                    name,
                    mode,
                    modified,
                    content,
                });
            }
            // Devices and such don't belong into archives of normal people.
            _ => {}
        }
    }
    Ok(())
}

// Packing

type Encoder<'a> = Box<dyn Finish + 'a>;

/// A compressor has to be told that nothing more comes.
trait Finish: Write {
    fn end(self: Box<Self>) -> Result<()>;
}

macro_rules! finish {
    ($kind:ty, $this:ident => $end:expr) => {
        impl<W: Write + Send> Finish for $kind {
            fn end(self: Box<Self>) -> Result<()> {
                let $this = *self;
                $end;
                Ok(())
            }
        }
    };
}

finish!(BufWriter<W>, this => { let mut this = this; this.flush()? });
finish!(zstd::Encoder<'_, W>, this => this.finish()?.flush()?);
finish!(liblzma::write::XzEncoder<W>, this => this.finish()?.flush()?);
finish!(lz4_flex::frame::FrameEncoder<W>, this => this.finish()?.flush()?);
finish!(brotli::CompressorWriter<W>, this => this.into_inner().flush()?);

fn encoder<'a>(to: impl Write + Send + 'a, filter: Filter, level: u32) -> Result<Encoder<'a>> {
    let to = BufWriter::with_capacity(1 << 20, to);
    let threads = threads() as u32;
    Ok(match filter {
        Filter::None => Box::new(to),
        Filter::Gzip | Filter::Bzip2 => Box::new(Parallel::new(to, filter, level)),
        Filter::Xz | Filter::Lzma => {
            let stream = liblzma::stream::MtStreamBuilder::new()
                .threads(threads)
                .preset(level)
                .check(liblzma::stream::Check::Crc64)
                .encoder()?;
            Box::new(liblzma::write::XzEncoder::new_stream(to, stream))
        }
        Filter::Zstd => {
            // From 1 to 9 becomes 1 to 19, the useful range.
            let level = [1, 1, 2, 3, 5, 7, 10, 13, 16, 19][level as usize];
            let mut encoder = zstd::Encoder::new(to, level)?;
            encoder.multithread(threads)?;
            encoder.include_checksum(true)?;
            Box::new(encoder)
        }
        Filter::Lz4 => Box::new(lz4_flex::frame::FrameEncoder::new(to)),
        Filter::Brotli => Box::new(brotli::CompressorWriter::new(to, 1 << 16, level + 2, 24)),
    })
}

/// gzip and bzip2 only know one core. But several packed parts after each other
/// are also one valid file, so every core can work on its own part.
struct Parallel<W: Write> {
    to: Option<W>,
    filter: Filter,
    level: u32,
    /// How much is packed in one round, a part for every core.
    size: usize,
    /// Not enough for a round yet.
    waiting: Vec<u8>,
}

/// bzip2 can't look back further than this anyway, and gzip far less.
const PART: usize = 900_000;

impl<W: Write> Parallel<W> {
    fn new(to: W, filter: Filter, level: u32) -> Self {
        let size = PART * threads();
        Parallel {
            to: Some(to),
            filter,
            level,
            size,
            waiting: Vec::with_capacity(size),
        }
    }

    fn round(&mut self) -> io::Result<()> {
        let (filter, level) = (self.filter, self.level);
        let parts: Vec<io::Result<Vec<u8>>> = thread::scope(|scope| {
            let workers: Vec<_> = (self.waiting.chunks(PART))
                .map(|part| scope.spawn(move || pack_part(part, filter, level)))
                .collect();
            let broken = || Err(io::Error::other("a thread ended"));
            let done = workers.into_iter().map(|worker| worker.join());
            done.map(|part| part.unwrap_or_else(|_| broken())).collect()
        });
        self.waiting.clear();
        if let Some(to) = &mut self.to {
            for part in parts {
                to.write_all(&part?)?;
            }
        }
        Ok(())
    }
}

fn pack_part(part: &[u8], filter: Filter, level: u32) -> io::Result<Vec<u8>> {
    let packed = Vec::with_capacity(part.len() / 2);
    if filter == Filter::Bzip2 {
        let mut encoder = bzip2::write::BzEncoder::new(packed, bzip2::Compression::new(level));
        encoder.write_all(part)?;
        return encoder.finish();
    }
    let mut encoder = GzEncoder::new(packed, Compression::new(level));
    encoder.write_all(part)?;
    encoder.finish()
}

impl<W: Write> Write for Parallel<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = self.size - self.waiting.len();
        let count = data.len().min(room);
        self.waiting.extend_from_slice(&data[..count]);
        if count == room {
            self.round()?;
        }
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write + Send> Finish for Parallel<W> {
    fn end(mut self: Box<Self>) -> Result<()> {
        self.round()?;
        if let Some(mut to) = self.to.take() {
            to.flush()?;
        }
        Ok(())
    }
}

pub fn pack(
    sources: &Sources,
    to: &Path,
    filter: Filter,
    level: u32,
    progress: &Progress,
) -> Result<()> {
    let mut archive = tar::Builder::new(encoder(File::create(to)?, filter, level)?);
    for source in &sources.0 {
        progress.now(&source.name)?;
        let mut header = tar::Header::new_gnu();
        header.set_mode(source.mode);
        header.set_mtime(source.modified.max(0) as u64);
        header.set_size(source.size);
        match &source.kind {
            Kind::Folder => {
                header.set_entry_type(tar::EntryType::Directory);
                let name = format!("{}/", source.name);
                archive.append_data(&mut header, name, io::empty())?;
            }
            Kind::Link(target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                archive.append_link(&mut header, &source.name, target)?;
            }
            Kind::File => {
                header.set_entry_type(tar::EntryType::Regular);
                let file =
                    File::open(&source.path).with_context(|| source.path.display().to_string())?;
                // Exactly as much as announced, even if somebody writes into it.
                let content = Exactly {
                    from: BufReader::with_capacity(256 << 10, file),
                    left: source.size,
                };
                let content = Counted {
                    from: content,
                    progress,
                };
                archive.append_data(&mut header, &source.name, content)?;
            }
        }
    }
    archive.into_inner()?.end()
}

/// Cuts off what is too much, and fills up what is missing.
struct Exactly<R> {
    from: R,
    left: u64,
}

impl<R: Read> Read for Exactly<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let most = buffer.len().min(self.left.try_into().unwrap_or(usize::MAX));
        if most == 0 {
            return Ok(0);
        }
        let count = match self.from.read(&mut buffer[..most])? {
            0 => {
                buffer[..most].fill(0);
                most
            }
            count => count,
        };
        self.left -= count as u64;
        Ok(count)
    }
}

// One compressed file

pub fn list_single(path: &Path, filter: Filter) -> Result<Vec<Item>> {
    let data = path.metadata()?;
    // The unpacked size isn't written anywhere in most of them.
    let size = match data.len() < 64 << 20 {
        true => copy(
            &mut decoder(File::open(path)?, filter)?,
            &mut io::sink(),
            None,
        )?,
        false => 0,
    };
    Ok(vec![Item {
        name: plain_name(path),
        size,
        packed: Some(data.len()),
        modified: modified(&data),
        ..Default::default()
    }])
}

fn modified(data: &std::fs::Metadata) -> i64 {
    std::os::unix::fs::MetadataExt::mtime(data)
}

pub fn unpack_single(
    path: &Path,
    filter: Filter,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    let file = File::open(path)?;
    let data = file.metadata()?;
    progress.total.store(data.len(), Ordering::Relaxed);
    let name = plain_name(path);
    progress.now(&name)?;
    let mut from = decoder(
        Counted {
            from: file,
            progress,
        },
        filter,
    )?;
    unpacker.file(&name, None, modified(&data), &mut from, None)
}

pub fn pack_single(
    sources: &Sources,
    to: &Path,
    filter: Filter,
    level: u32,
    progress: &Progress,
) -> Result<()> {
    let [source] = sources.0.as_slice() else {
        bail!(t(
            "This format can only hold one file. Use tar for more.",
            "Tento formát pojme jen jeden soubor. Pro více použijte tar.",
        ));
    };
    if source.kind != Kind::File {
        bail!(t("This is no file", "Toto není soubor"));
    }
    progress.now(&source.name)?;
    let mut encoder = encoder(File::create(to)?, filter, level)?;
    let mut from = Counted {
        from: File::open(&source.path)?,
        progress,
    };
    copy(&mut from, &mut encoder, None)?;
    encoder.end()
}
