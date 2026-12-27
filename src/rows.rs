// SPDX-License-Identifier: GPL-3.0-only

//! What the list in the window shows: a folder on the disk, or one in an archive.

use std::{collections::HashMap, fs, os::unix::fs::MetadataExt, path::Path};

use anyhow::Result;

use crate::engine::{Format, Item};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    /// What is shown.
    pub name: String,
    /// The whole name in the archive, or the path on the disk.
    pub full: String,
    pub folder: bool,
    /// It can be opened like a folder.
    pub archive: bool,
    pub size: Option<u64>,
    pub packed: Option<u64>,
    pub modified: i64,
    pub encrypted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    Name,
    Modified,
    Packed,
    Size,
}

impl By {
    pub const ALL: [(By, &str); 4] = [
        (By::Name, "name"),
        (By::Modified, "modified"),
        (By::Packed, "packed"),
        (By::Size, "size"),
    ];
}

/// Names of files that rzip can unpack. The content isn't read for this.
pub fn is_archive(name: &str) -> bool {
    const OTHERS: &[&str] = &[
        "rar", "iso", "cab", "lha", "lzh", "deb", "rpm", "cpio", "ar", "xar", "warc", "z", "cbr",
        "apk", "xpi", "war", "001",
    ];
    // Documents are zips as well, but nobody wants to see them that way.
    let end = name.rsplit_once('.').map(|(_, end)| end.to_lowercase());
    let end = end.unwrap_or_default();
    end != "epub" && (Format::of_name(name).is_some() || OTHERS.contains(&end.as_str()))
}

pub fn of_folder(folder: &Path) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        // Where a link leads to matters more than the link.
        let data = entry.path().metadata().or_else(|_| entry.metadata());
        let Ok(data) = data else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        rows.push(Row {
            full: entry.path().to_string_lossy().into(),
            folder: data.is_dir(),
            archive: data.is_file() && is_archive(&name),
            size: data.is_file().then_some(data.len()),
            modified: data.mtime(),
            name,
            ..Default::default()
        });
    }
    Ok(rows)
}

/// The part of an archive below `inner`, which is empty or ends with "/".
/// Folders get the sizes of everything in them.
pub fn of_archive(items: &[Item], inner: &str) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let mut folders: HashMap<&str, usize> = HashMap::new();
    for item in items {
        let name = item.name.trim_start_matches("./").trim_start_matches('/');
        let Some(rest) = name.strip_prefix(inner).filter(|rest| !rest.is_empty()) else {
            continue;
        };
        let cut = item.name.len() - rest.len();
        let (top, deeper) = match rest.split_once('/') {
            Some((top, _)) => (top, true),
            None => (rest, false),
        };
        if !deeper && !item.folder {
            rows.push(Row {
                name: top.into(),
                full: item.name.clone(),
                size: Some(item.size),
                packed: item.packed,
                modified: item.modified,
                encrypted: item.encrypted,
                ..Default::default()
            });
            continue;
        }
        // Not every archive has an own entry for each folder.
        let index = *folders.entry(top).or_insert_with(|| {
            rows.push(Row {
                name: top.into(),
                full: item.name[..cut + top.len()].into(),
                folder: true,
                ..Default::default()
            });
            rows.len() - 1
        });
        let row = &mut rows[index];
        if deeper {
            row.size = Some(row.size.unwrap_or(0) + item.size);
            if let Some(packed) = item.packed {
                row.packed = Some(row.packed.unwrap_or(0) + packed);
            }
            row.encrypted |= item.encrypted;
        } else {
            row.modified = item.modified;
        }
    }
    rows
}

/// Everything in the archive whose name contains the text.
pub fn found(items: &[Item], text: &str) -> Vec<Row> {
    let text = text.to_lowercase();
    let end = |name: &str| name.rsplit('/').next().unwrap_or(name).to_string();
    let found = items
        .iter()
        .filter(|item| end(&item.name).to_lowercase().contains(&text));
    let rows = found.map(|item| Row {
        name: item.name.clone(),
        full: item.name.clone(),
        folder: item.folder,
        archive: false,
        size: (!item.folder).then_some(item.size),
        packed: item.packed,
        modified: item.modified,
        encrypted: item.encrypted,
    });
    rows.collect()
}

/// Folders come first. "file2" comes before "file10".
pub fn sort(rows: &mut [Row], by: By, backwards: bool) {
    rows.sort_by_cached_key(|row| natural(&row.name));
    match by {
        By::Name => {}
        By::Modified => rows.sort_by_key(|row| std::cmp::Reverse(row.modified)),
        By::Packed => rows.sort_by_key(|row| std::cmp::Reverse(row.packed)),
        By::Size => rows.sort_by_key(|row| std::cmp::Reverse(row.size)),
    }
    if backwards {
        rows.reverse();
    }
    rows.sort_by_key(|row| !row.folder);
}

/// Numbers get as many zeros as they need to be compared as text.
fn natural(name: &str) -> String {
    let mut key = String::with_capacity(name.len() + 16);
    let mut digits = String::new();
    for letter in name.to_lowercase().chars().chain(['\0']) {
        if letter.is_ascii_digit() {
            digits.push(letter);
            continue;
        }
        if !digits.is_empty() {
            key.push_str(&format!("{:0>20}", digits.trim_start_matches('0')));
            digits.clear();
        }
        key.push(letter);
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, folder: bool, size: u64) -> Item {
        Item {
            name: name.into(),
            folder,
            size,
            ..Default::default()
        }
    }

    #[test]
    fn folders_in_archives() {
        let items = [
            item("a/b/1.txt", false, 5),
            item("a/b/2.txt", false, 7),
            item("a", true, 0),
            item("top.txt", false, 1),
        ];
        let rows = of_archive(&items, "");
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].name.as_str(), rows[0].size), ("a", Some(12)));
        let rows = of_archive(&items, "a/");
        assert_eq!((rows[0].full.as_str(), rows[0].folder), ("a/b", true));
        assert_eq!(of_archive(&items, "a/b/").len(), 2);
        assert_eq!(found(&items, "TXT").len(), 3);
    }

    #[test]
    fn order() {
        let row = |name: &str, folder| Row {
            name: name.into(),
            folder,
            ..Default::default()
        };
        let mut rows = vec![row("f10", false), row("F2", false), row("z", true)];
        sort(&mut rows, By::Name, false);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["z", "F2", "f10"]);
    }

    #[test]
    fn archives_by_name() {
        assert!(is_archive("a.TAR.ZST") && is_archive("film.rar") && is_archive("a.7z"));
        assert!(!is_archive("a.docx") && !is_archive("book.epub") && !is_archive("zip"));
    }
}
