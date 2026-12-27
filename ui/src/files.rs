// SPDX-License-Identifier: GPL-3.0-only

//! Small things about files.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

/// Usually ~/.config
pub fn config_home() -> PathBuf {
    folder("XDG_CONFIG_HOME", ".config")
}

/// Usually ~/.local/share
pub fn data_home() -> PathBuf {
    folder("XDG_DATA_HOME", ".local/share")
}

/// Usually ~/.local/state
pub fn state_home() -> PathBuf {
    folder("XDG_STATE_HOME", ".local/state")
}

fn folder(variable: &str, default: &str) -> PathBuf {
    env::var_os(variable)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(env::home_dir()?.join(default)))
        .unwrap_or_else(|| "/tmp".into())
}

/// Writes a file in one step, so nobody ever reads half of it. Leaves it alone
/// if nothing would change.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    // The file may be a link to somewhere else, which should stay one.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.into());
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}", std::process::id()));
    fs::write(&temporary, text)?;
    fs::rename(&temporary, path)
}

/// Whether a command can be started. A path is looked at directly.
pub fn installed(command: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|about| about.is_file() && about.permissions().mode() & 0o111 != 0)
    };
    match command {
        "" => false,
        _ if command.contains('/') => runs(Path::new(command)),
        _ => env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .any(|folder| runs(&folder.join(command))),
    }
}

/// The path as it is written in a web address: "/a b" becomes "/a%20b".
pub fn escaped(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut text = String::new();
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                text.push(*byte as char);
            }
            _ => text.push_str(&format!("%{byte:02X}")),
        }
    }
    text
}

pub fn unescaped(text: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let bytes = text.as_bytes();
    let mut path = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let code = (bytes[index] == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|code| u8::from_str_radix(code, 16).ok());
        path.push(code.unwrap_or(bytes[index]));
        index += if code.is_some() { 3 } else { 1 };
    }
    PathBuf::from(std::ffi::OsString::from_vec(path))
}
