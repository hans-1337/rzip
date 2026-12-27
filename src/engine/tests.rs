// SPDX-License-Identifier: GPL-3.0-only

//! Packs a folder in every format, unpacks it, and compares.

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
};

use super::*;

/// A new empty folder, removed at the end.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rzip-test-{}-{number}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Folder(path)
    }
    fn at(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Text that gets smaller, and bytes that don't.
fn text(size: usize) -> Vec<u8> {
    let mut number = 7u64;
    let mut data = Vec::with_capacity(size + 32);
    while data.len() < size {
        number = number.wrapping_mul(6364136223846793005).wrapping_add(1);
        data.extend(format!("line {} ěš\n", number >> 54).bytes());
    }
    data.truncate(size);
    data
}

fn noise(size: usize) -> Vec<u8> {
    let mut number = 3u64;
    let step = |_| {
        number = number.wrapping_mul(6364136223846793005).wrapping_add(11);
        (number >> 56) as u8
    };
    (0..size).map(step).collect()
}

/// A folder with everything that can be difficult.
fn example(folder: &Folder) -> PathBuf {
    let top = folder.at("příklad");
    fs::create_dir_all(top.join("deep/deeper")).unwrap();
    fs::create_dir(top.join("empty")).unwrap();
    fs::write(top.join("nothing.txt"), "").unwrap();
    fs::write(top.join("small.txt"), "Ahoj\n").unwrap();
    // More than one part, for the cores.
    fs::write(top.join("large.txt"), text(5_300_000)).unwrap();
    fs::write(top.join("deep/noise"), noise(2_100_000)).unwrap();
    fs::write(top.join("deep/exact.txt"), text(2 << 20)).unwrap();
    fs::write(top.join("deep/deeper/pic.jpg"), noise(1_200_000)).unwrap();
    for number in 0..40 {
        fs::write(top.join(format!("deep/{number}.txt")), text(number * 100)).unwrap();
    }
    fs::write(top.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(top.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("small.txt", top.join("link")).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    let file = fs::File::options()
        .write(true)
        .open(top.join("small.txt"))
        .unwrap();
    file.set_modified(old).unwrap();
    top
}

fn files(folder: &Path) -> Vec<Source> {
    Sources::find(&[folder.to_path_buf()], None).unwrap().0
}

use super::source::{Kind, Source};

fn assert_same(a: &Path, b: &Path) {
    let (one, two) = (files(a), files(b));
    let names = |list: &[Source]| list.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&one), names(&two));
    for (one, two) in one.iter().zip(&two) {
        assert_eq!(one.kind, two.kind, "{}", one.name);
        if one.kind == Kind::File {
            let same = fs::read(&one.path).unwrap() == fs::read(&two.path).unwrap();
            assert!(same, "{} is different", one.name);
            // On a CD, nothing can be written.
            let mode = |source: &Source| source.mode & 0o555;
            assert_eq!(mode(one), mode(two), "{}", one.name);
        }
        if !matches!(one.kind, Kind::Link(_)) {
            assert_eq!(one.modified, two.modified, "{}", two.path.display());
        }
    }
}

fn pack_all(files: &[PathBuf], to: &Path, level: u32, password: Option<&str>) {
    let packing = Packing {
        format: Format::of_name(&to.to_string_lossy()).unwrap(),
        level,
        password: password.map(String::from),
    };
    let sources = Sources::find(files, None).unwrap();
    pack(&sources, to, &packing, &Progress::default()).unwrap();
}

fn unpack_all(archive: &Path, to: &Path, password: Option<&str>) -> Result<()> {
    let unpacker = Unpacker::new(Some(to.into()), Existing::KeepBoth);
    unpack(archive, password, &unpacker, &Progress::default())
}

fn there_and_back(end: &str, password: Option<&str>) {
    let folder = Folder::new();
    let top = example(&folder);
    let archive = folder.at(&format!("a.{end}"));
    pack_all(std::slice::from_ref(&top), &archive, 4, password);
    let count = list(&archive, password).unwrap().len();
    assert_eq!(count, files(&top).len());
    unpack_all(&archive, &folder.at("out"), password).unwrap();
    assert_same(&top, &folder.at("out/příklad"));
}

#[test]
fn zip_there_and_back() {
    there_and_back("zip", None);
}
#[test]
fn zip_with_password() {
    there_and_back("zip", Some("tajné heslo"));
}
#[test]
fn seven_zip_there_and_back() {
    there_and_back("7z", None);
}
#[test]
fn seven_zip_with_password() {
    there_and_back("7z", Some("tajné heslo"));
}
#[test]
fn tar_there_and_back() {
    for end in ["tar", "tar.gz", "tar.zst", "tar.lz4"] {
        there_and_back(end, None);
    }
}
#[test]
fn slower_tar_there_and_back() {
    for end in ["tar.xz", "tar.bz2", "tar.br"] {
        there_and_back(end, None);
    }
}

#[test]
fn single_files() {
    let folder = Folder::new();
    let file = folder.at("a.txt");
    fs::write(&file, text(3_000_000)).unwrap();
    for end in ["gz", "bz2", "xz", "zst", "lz4"] {
        let archive = folder.at(&format!("a.txt.{end}"));
        pack_all(std::slice::from_ref(&file), &archive, 5, None);
        assert_eq!(list(&archive, None).unwrap()[0].name, "a.txt");
        let out = folder.at(end);
        unpack_all(&archive, &out, None).unwrap();
        assert!(fs::read(out.join("a.txt")).unwrap() == fs::read(&file).unwrap());
    }
}

#[test]
fn wrong_passwords() {
    let folder = Folder::new();
    let file = folder.at("a.txt");
    fs::write(&file, "secret").unwrap();
    for end in ["zip", "7z"] {
        let archive = folder.at(&format!("a.{end}"));
        pack_all(std::slice::from_ref(&file), &archive, 5, Some("right"));
        for (password, wrong) in [(None, false), (Some("no"), true)] {
            let out = folder.at("out");
            let err = unpack_all(&archive, &out, password).unwrap_err();
            let needed = err.downcast_ref::<PasswordNeeded>();
            assert_eq!(needed, Some(&PasswordNeeded { wrong }), "{end}: {err:#}");
            assert!(!out.join("a.txt").exists());
        }
    }
}

/// Other programs have to understand the archives, too.
#[test]
fn other_programs_read_them() {
    let folder = Folder::new();
    let top = example(&folder);
    for (end, program) in [
        ("zip", "bsdtar"),
        ("7z", "bsdtar"),
        ("tar.gz", "tar"),
        ("tar.xz", "tar"),
    ] {
        let archive = folder.at(&format!("a.{end}"));
        pack_all(std::slice::from_ref(&top), &archive, 2, None);
        let out = folder.at(end);
        fs::create_dir(&out).unwrap();
        let mut command = Command::new(program);
        command
            .env("LC_ALL", "C.UTF-8")
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&out);
        let Ok(result) = command.output() else {
            continue;
        };
        assert!(
            result.status.success(),
            "{end}: {:?}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_same(&top, &out.join("příklad"));
    }
}

#[test]
fn reads_with_libarchive() {
    let folder = Folder::new();
    let top = example(&folder);
    for (end, format) in [("cpio", "newc"), ("xar", "xar"), ("iso", "iso9660")] {
        let archive = folder.at(&format!("a.{end}"));
        let mut command = Command::new("bsdtar");
        command.env("LC_ALL", "C.UTF-8").arg("--format").arg(format);
        command
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(&folder.0)
            .arg("příklad");
        if !command.status().is_ok_and(|status| status.success()) {
            continue;
        }
        assert_eq!(Format::of_file(&archive).unwrap(), Format::Other);
        let out = folder.at(end);
        unpack_all(&archive, &out, None).unwrap();
        assert_same(&top, &out.join("příklad"));
    }
    // Any other file is no archive.
    assert!(list(&top.join("large.txt"), None).is_err());
}

#[test]
fn changes_a_zip() {
    let folder = Folder::new();
    let top = example(&folder);
    let archive = folder.at("a.zip");
    pack_all(std::slice::from_ref(&top), &archive, 5, None);
    let new = folder.at("new.txt");
    fs::write(&new, "new").unwrap();
    let add = Sources::find(std::slice::from_ref(&new), None).unwrap();
    let remove = ["příklad/deep".to_string()];
    zip::change(&archive, &add, &remove, None, &Progress::default()).unwrap();
    let names: Vec<String> = list(&archive, None)
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert!(names.contains(&"new.txt".into()) && names.contains(&"příklad/large.txt".into()));
    assert!(!names.iter().any(|name| name.starts_with("příklad/deep")));
    // Adding it again replaces it.
    fs::write(&new, "newer").unwrap();
    zip::change(&archive, &add, &[], None, &Progress::default()).unwrap();
    assert_eq!(list(&archive, None).unwrap().len(), names.len());
    unpack_all(&archive, &folder.at("out"), None).unwrap();
    assert_eq!(fs::read(folder.at("out/new.txt")).unwrap(), b"newer");
}

#[test]
fn tidy_folders() {
    let folder = Folder::new();
    let top = example(&folder);
    let one = folder.at("one.zip");
    pack_all(std::slice::from_ref(&top), &one, 1, None);
    let two = folder.at("two.zip");
    pack_all(&[top.join("small.txt"), top.join("run.sh")], &two, 1, None);
    let out = folder.at("out");
    let tidy = |archive: &Path, always| {
        let nothing = (Vec::new(), "");
        unpack_tidily(archive, &out, always, None, nothing, &Progress::default())
            .unwrap()
            .0
    };
    fs::create_dir(&out).unwrap();
    assert_eq!(tidy(&one, false), out.join("příklad"));
    // The second time, the name is taken.
    assert_eq!(tidy(&one, false), out.join("one"));
    assert_eq!(tidy(&one, true), out.join("one 2"));
    assert_eq!(tidy(&two, false), out.join("two"));
    assert_eq!(fs::read_dir(&out).unwrap().count(), 4);
}

#[test]
fn only_some_files() {
    let folder = Folder::new();
    let top = example(&folder);
    for end in ["zip", "7z", "tar.gz"] {
        let archive = folder.at(&format!("a.{end}"));
        pack_all(std::slice::from_ref(&top), &archive, 1, None);
        let out = folder.at(end);
        let wanted = vec![
            "příklad/deep/deeper".to_string(),
            "příklad/small.txt".into(),
        ];
        let unpacker = Unpacker::new(Some(out.clone()), Existing::Skip).only(wanted, "příklad/");
        unpack(&archive, None, &unpacker, &Progress::default()).unwrap();
        assert!(out.join("deeper/pic.jpg").is_file() || out.join("deep/deeper/pic.jpg").is_file());
        assert!(out.join("small.txt").is_file());
        assert!(!out.join("large.txt").exists());
    }
}

#[test]
fn stays_in_its_folder() {
    let folder = Folder::new();
    let out = folder.at("out");
    let bad = |name: &str| {
        let unpacker = Unpacker::new(Some(out.clone()), Existing::Replace);
        unpacker.small_file(name, 0o644, 0, b"bad")
    };
    assert!(bad("../evil").is_err() && bad("a/../../evil").is_err());
    // Begins at the folder, not at the top of the disk.
    bad("/etc/evil").unwrap();
    assert!(out.join("etc/evil").is_file() && !folder.at("evil").exists());
    // Through a link that is already there.
    symlink(&folder.0, out.join("way")).unwrap();
    assert!(bad("way/evil").is_err() && !folder.at("evil").exists());
    // And through one that is in the archive itself.
    let unpacker = Unpacker::new(Some(out.clone()), Existing::Replace);
    unpacker
        .link("door", &folder.0.to_string_lossy(), false)
        .unwrap();
    unpacker.small_file("door/evil", 0o644, 0, b"bad").unwrap();
    unpacker.finish().unwrap();
    assert!(!folder.at("evil").exists());
}

#[test]
fn existing_files() {
    let folder = Folder::new();
    let write = |existing, text: &str| {
        let unpacker = Unpacker::new(Some(folder.0.clone()), existing);
        unpacker
            .small_file("a.txt", 0o644, 0, text.as_bytes())
            .unwrap();
    };
    let read = |name: &str| fs::read_to_string(folder.at(name)).unwrap();
    write(Existing::Skip, "1");
    write(Existing::Skip, "2");
    assert_eq!(read("a.txt"), "1");
    write(Existing::KeepBoth, "3");
    write(Existing::KeepBoth, "4");
    assert_eq!((read("a 2.txt"), read("a 3.txt")), ("3".into(), "4".into()));
    write(Existing::Replace, "5");
    assert_eq!(read("a.txt"), "5");
}

#[test]
fn broken_archives() {
    let folder = Folder::new();
    let top = example(&folder);
    for end in ["zip", "7z", "tar.gz", "tar.zst", "tar.xz"] {
        let archive = folder.at(&format!("a.{end}"));
        pack_all(std::slice::from_ref(&top), &archive, 1, None);
        // In the middle, where the content is.
        let mut data = fs::read(&archive).unwrap();
        let middle = data.len() / 2;
        data[middle..middle + 2000].fill(0x55);
        fs::write(&archive, data).unwrap();
        let unpacker = Unpacker::new(None, Existing::Skip);
        let result = unpack(&archive, None, &unpacker, &Progress::default());
        assert!(result.is_err(), "{end} seems all right");
    }
}

#[test]
fn stops() {
    let folder = Folder::new();
    let top = example(&folder);
    for (end, _) in &WRITABLE[..8] {
        let to = folder.at(&format!("a.{end}"));
        let progress = Progress::default();
        progress.cancelled.store(true, Ordering::Relaxed);
        let packing = Packing {
            format: Format::of_name(&to.to_string_lossy()).unwrap(),
            level: 5,
            password: None,
        };
        let sources = Sources::find(std::slice::from_ref(&top), None).unwrap();
        assert!(pack(&sources, &to, &packing, &progress).is_err(), "{end}");
        assert_eq!(fs::read_dir(&folder.0).unwrap().count(), 1, "{end}");
    }
    let _ = top.metadata().unwrap().mtime();
}
