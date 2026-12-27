// SPDX-License-Identifier: GPL-3.0-only

//! Everything else: rar, iso, cab, lha, cpio, deb, rpm, xar and more.
//!
//! The library libarchive does the work. pacman and many other programs use it
//! too, so nearly every Linux has it. It is only loaded when it is needed, and
//! rzip runs without it as well.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_void},
    io::{self, Read},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr::null,
    sync::{OnceLock, atomic::Ordering},
};

use anyhow::{Result, anyhow, bail};
use libloading::Library;
use rusty_ui::lang::t;

use super::{Item, PasswordNeeded, Progress, Unpacker, plain_name};

type Archive = *mut c_void;
type Entry = *mut c_void;
type Text = *const c_char;

/// The functions of the library that are needed here.
macro_rules! functions {
    ($($name:ident: fn($($kind:ty),*) $(-> $back:ty)?,)*) => {
        struct Functions {
            $($name: unsafe extern "C" fn($($kind),*) $(-> $back)?,)*
            _library: Library,
        }

        impl Functions {
            fn load(library: Library) -> Result<Self, libloading::Error> {
                // SAFETY: The types are those of archive.h and archive_entry.h,
                // and the library stays open as long as the functions are used.
                unsafe {
                    Ok(Functions {
                        $($name: *library.get(concat!(stringify!($name), "\0").as_bytes())?,)*
                        _library: library,
                    })
                }
            }
        }
    };
}

functions! {
    archive_read_new: fn() -> Archive,
    archive_read_free: fn(Archive) -> c_int,
    archive_read_support_filter_all: fn(Archive) -> c_int,
    archive_read_support_format_all: fn(Archive) -> c_int,
    archive_read_support_format_raw: fn(Archive) -> c_int,
    archive_read_add_passphrase: fn(Archive, Text) -> c_int,
    archive_read_open_filenames: fn(Archive, *const Text, usize) -> c_int,
    archive_read_next_header: fn(Archive, *mut Entry) -> c_int,
    archive_read_data: fn(Archive, *mut c_void, usize) -> isize,
    archive_error_string: fn(Archive) -> Text,
    archive_filter_bytes: fn(Archive, c_int) -> i64,
    archive_filter_count: fn(Archive) -> c_int,
    archive_format: fn(Archive) -> c_int,
    archive_entry_pathname_utf8: fn(Entry) -> Text,
    archive_entry_pathname: fn(Entry) -> Text,
    archive_entry_symlink_utf8: fn(Entry) -> Text,
    archive_entry_symlink: fn(Entry) -> Text,
    archive_entry_hardlink_utf8: fn(Entry) -> Text,
    archive_entry_hardlink: fn(Entry) -> Text,
    archive_entry_size: fn(Entry) -> i64,
    archive_entry_mtime: fn(Entry) -> c_long,
    archive_entry_mode: fn(Entry) -> u32,
    archive_entry_is_encrypted: fn(Entry) -> c_int,
}

const END: c_int = 1;
/// Something small is wrong, but it goes on.
const WARN: c_int = -20;
const RAW: c_int = 0x90000;

unsafe extern "C" {
    fn setlocale(category: c_int, locale: Text) -> *mut c_char;
}

fn library() -> Result<&'static Functions> {
    static LIBRARY: OnceLock<Option<Functions>> = OnceLock::new();
    let load = || {
        // SAFETY: Names of files are UTF-8. This is called once, before the
        // library is used.
        unsafe { setlocale(0, c"C.UTF-8".as_ptr()) };
        let names = ["libarchive.so.13", "libarchive.so"];
        names.iter().find_map(|name| {
            // SAFETY: Loading libarchive runs nothing dangerous.
            let library = unsafe { Library::new(*name) }.ok()?;
            Functions::load(library).ok()
        })
    };
    LIBRARY.get_or_init(load).as_ref().ok_or_else(|| {
        anyhow!(t(
            "This format needs the package libarchive. Please install it.",
            "Tento formát potřebuje balíček libarchive. Nainstalujte ho prosím.",
        ))
    })
}

fn text(text: Text) -> Option<String> {
    // SAFETY: The library returns either nothing or a text that ends with 0.
    let text = (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) })?;
    Some(text.to_string_lossy().into_owned())
}

struct Reader {
    library: &'static Functions,
    archive: Archive,
    path: PathBuf,
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: It was created by `open` and is freed only here.
        unsafe { (self.library.archive_read_free)(self.archive) };
    }
}

/// All parts of a rar archive: "a.part1.rar", "a.part2.rar" or "a.rar", "a.r00".
fn parts(path: &Path) -> Vec<PathBuf> {
    let mut all = vec![path.to_path_buf()];
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let lower = name.to_lowercase();
    let Some(start) = lower.strip_suffix(".rar") else {
        return all;
    };
    let add = |all: &mut Vec<PathBuf>, name: String| {
        let next = path.with_file_name(name);
        let exists = next.exists();
        if exists {
            all.push(next);
        }
        exists
    };
    if let Some((start, number)) = start.rsplit_once(".part")
        && let Ok(first) = number.parse::<u32>()
    {
        let width = number.len();
        let begin = &name[..start.len() + 5];
        let end = &name[name.len() - 4..];
        for next in first + 1.. {
            if !add(&mut all, format!("{begin}{next:0width$}{end}")) {
                break;
            }
        }
    } else {
        for next in 0..1000 {
            let letter = (b'r' + (next / 100) as u8) as char;
            let begin = &name[..start.len()];
            if !add(&mut all, format!("{begin}.{letter}{:02}", next % 100)) {
                break;
            }
        }
    }
    all
}

/// What the library tells about a file.
struct Found {
    item: Item,
    mode: u32,
    symlink: Option<String>,
    hardlink: Option<String>,
}

impl Reader {
    fn open(path: &Path, password: Option<&str>) -> Result<Self> {
        let library = library()?;
        let names: Vec<CString> = parts(path)
            .iter()
            .map(|path| CString::new(path.as_os_str().as_bytes()))
            .collect::<Result<_, _>>()?;
        let mut list: Vec<Text> = names.iter().map(|name| name.as_ptr()).collect();
        list.push(null());
        // SAFETY: The texts live until the end of this function, and the library
        // copies what it needs. `archive` is checked before it is used.
        unsafe {
            let archive = (library.archive_read_new)();
            if archive.is_null() {
                bail!("libarchive: archive_read_new");
            }
            let reader = Reader {
                library,
                archive,
                path: path.into(),
            };
            (library.archive_read_support_filter_all)(archive);
            (library.archive_read_support_format_all)(archive);
            // For compressed files without an archive in them, such as "a.Z".
            (library.archive_read_support_format_raw)(archive);
            if let Some(password) = password {
                let password = CString::new(password)?;
                (library.archive_read_add_passphrase)(archive, password.as_ptr());
            }
            let result = (library.archive_read_open_filenames)(archive, list.as_ptr(), 128 << 10);
            match result < WARN {
                true => Err(reader.problem(password)),
                false => Ok(reader),
            }
        }
    }

    fn problem(&self, password: Option<&str>) -> anyhow::Error {
        // SAFETY: `archive` is valid as long as `self`.
        let problem = text(unsafe { (self.library.archive_error_string)(self.archive) });
        let problem = problem.unwrap_or_default();
        let lower = problem.to_lowercase();
        if lower.contains("passphrase") {
            let wrong = password.is_some();
            return PasswordNeeded { wrong }.into();
        }
        if lower.contains("encrypt") {
            return anyhow!(t(
                "Archives of this kind can't be unpacked when they have a password",
                "Archivy tohoto druhu s heslem neumím rozbalit",
            ));
        }
        if lower.contains("unrecognized") || problem.is_empty() {
            return not_an_archive();
        }
        anyhow!(problem)
    }

    fn next(&mut self, password: Option<&str>) -> Result<Option<Found>> {
        let library = self.library;
        let mut entry: Entry = std::ptr::null_mut();
        // SAFETY: `entry` is valid until the next call of this function, and
        // everything is copied out of it before.
        unsafe {
            match (library.archive_read_next_header)(self.archive, &mut entry) {
                END => return Ok(None),
                result if result < WARN => return Err(self.problem(password)),
                _ => {}
            }
            let raw = (library.archive_format)(self.archive) == RAW;
            if raw && (library.archive_filter_count)(self.archive) < 2 {
                // Any file can be "raw". That alone is no archive.
                return Err(not_an_archive());
            }
            let name = text((library.archive_entry_pathname_utf8)(entry))
                .or_else(|| text((library.archive_entry_pathname)(entry)))
                .unwrap_or_default();
            let name = match raw {
                true => plain_name(&self.path),
                false => name.strip_prefix("./").unwrap_or(&name).to_string(),
            };
            let mode = (library.archive_entry_mode)(entry);
            Ok(Some(Found {
                item: Item {
                    name: name.trim_end_matches('/').into(),
                    folder: mode & 0o170_000 == 0o040_000,
                    size: (library.archive_entry_size)(entry).max(0) as u64,
                    packed: None,
                    modified: (library.archive_entry_mtime)(entry) as i64,
                    encrypted: (library.archive_entry_is_encrypted)(entry) != 0,
                },
                mode,
                symlink: text((library.archive_entry_symlink_utf8)(entry))
                    .or_else(|| text((library.archive_entry_symlink)(entry))),
                hardlink: text((library.archive_entry_hardlink_utf8)(entry))
                    .or_else(|| text((library.archive_entry_hardlink)(entry))),
            }))
        }
    }

    /// How much of the archive was read.
    fn at(&self) -> u64 {
        // SAFETY: `archive` is valid as long as `self`.
        unsafe { (self.library.archive_filter_bytes)(self.archive, -1) }.max(0) as u64
    }
}

fn not_an_archive() -> anyhow::Error {
    anyhow!(t(
        "This is no archive, or it is damaged",
        "Toto není archiv, nebo je poškozený",
    ))
}

/// The content of the file that `next` found.
struct Content<'a> {
    reader: &'a Reader,
    progress: &'a Progress,
}

impl Read for Content<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.progress.cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::other(super::Cancelled.to_string()));
        }
        let reader = self.reader;
        // SAFETY: The library writes at most as many bytes as the buffer has.
        let count = unsafe {
            (reader.library.archive_read_data)(
                reader.archive,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        self.progress.done.store(reader.at(), Ordering::Relaxed);
        usize::try_from(count).map_err(|_| io::Error::other(Broken))
    }
}

/// The library knows the reason, `unpack` asks for it.
#[derive(Debug)]
struct Broken;

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(t("The archive is damaged", "Archiv je poškozený"))
    }
}

impl std::error::Error for Broken {}

pub fn list(path: &Path, password: Option<&str>) -> Result<Vec<Item>> {
    let mut reader = Reader::open(path, password)?;
    let mut items = Vec::new();
    while let Some(found) = reader.next(password)? {
        items.push(found.item);
    }
    Ok(items)
}

pub fn unpack(
    path: &Path,
    password: Option<&str>,
    unpacker: &Unpacker,
    progress: &Progress,
) -> Result<()> {
    let mut reader = Reader::open(path, password)?;
    let sizes = parts(path)
        .into_iter()
        .filter_map(|part| part.metadata().ok());
    let total = sizes.map(|data| data.len()).sum();
    progress.total.store(total, Ordering::Relaxed);
    while let Some(found) = reader.next(password)? {
        let Found { item, mode, .. } = found;
        progress.done.store(reader.at(), Ordering::Relaxed);
        if item.name.is_empty() || item.name == "." || !unpacker.wants(&item.name) {
            continue;
        }
        progress.now(&item.name)?;
        let rights = (mode & 0o777 != 0).then_some(mode);
        match (found.symlink, found.hardlink, mode & 0o170_000) {
            (_, Some(to), _) => {
                unpacker.link(&item.name, to.trim_start_matches("./"), true)?;
            }
            (Some(to), _, _) => unpacker.link(&item.name, &to, false)?,
            (_, _, 0o040_000) => unpacker.folder(&item.name, rights, item.modified)?,
            // Some formats don't tell what it is.
            (_, _, 0o100_000 | 0) => {
                let mut content = Content {
                    reader: &reader,
                    progress,
                };
                let written = unpacker.file(&item.name, rights, item.modified, &mut content, None);
                if let Err(err) = written {
                    let broken = err.chain().any(|err| {
                        let err = err.downcast_ref::<io::Error>();
                        err.and_then(io::Error::get_ref)
                            .is_some_and(|err| err.is::<Broken>())
                    });
                    return Err(match broken {
                        true => reader.problem(password).context(item.name),
                        false => err,
                    });
                }
            }
            // Devices and such.
            _ => {}
        }
    }
    Ok(())
}
