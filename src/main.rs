// SPDX-License-Identifier: GPL-3.0-only

//! rzip packs and unpacks archives, in a window and in the terminal.
//!
//! - `engine`: reads and writes the formats
//! - `cli.rs`: the commands for the terminal
//! - `app.rs`: what the window does
//! - `view.rs`: draws the window
//! - `rows.rs`: the list of files in it
//! - `share/rusty-desktop/apps/rzip.toml`: all settings and their defaults
//! - the folder `ui`: what all Rusty apps share

mod app;
mod cli;
mod engine;
mod rows;
mod view;

use std::path::PathBuf;

use anyhow::Result;
use rusty_ui::{
    app_settings::{self, AppSettings, Values},
    files::unescaped,
    window::{self, Options},
};

use app::Start;

const DESCRIPTION: &str = include_str!("../share/rusty-desktop/apps/rzip.toml");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = app_settings::read(DESCRIPTION)
        .map_err(Into::into)
        .and_then(|description| start(description, &args));
    if let Err(err) = result {
        eprintln!("rzip: {err:#}");
        std::process::exit(1);
    }
}

fn start(description: AppSettings, args: &[String]) -> Result<()> {
    let values = Values::read(&description);
    rusty_ui::lang::set_czech(values.look().czech);
    engine::set_threads(values.number("performance.threads") as usize);
    if let Some(result) = cli::run(args) {
        return result;
    }
    let start = read(args)?;
    let quick = matches!(start, Start::Extract(_) | Start::Compress(_));
    let options = Options {
        id: "rzip",
        title: "rzip".into(),
        size: if quick { (500, 430) } else { (860, 560) },
        smallest: (420, 260),
    };
    window::run(options, |win| app::Rzip::new(description, start, win))
}

/// What the window should show.
fn read(args: &[String]) -> Result<Start> {
    let path = |text: &String| match text.strip_prefix("file://") {
        Some(path) => unescaped(path),
        None => std::path::absolute(text).unwrap_or_else(|_| text.into()),
    };
    let paths = |args: &[String]| args.iter().map(path).collect::<Vec<PathBuf>>();
    Ok(match args {
        [first, rest @ ..] if first == "--extract" && !rest.is_empty() => {
            Start::Extract(paths(rest))
        }
        [first, rest @ ..] if first == "--compress" && !rest.is_empty() => {
            Start::Compress(paths(rest))
        }
        [first] if first == "--settings" => Start::Settings,
        [first, ..] if first.starts_with('-') => {
            anyhow::bail!("{first}? `rzip --help`")
        }
        [first, ..] => Start::Show(path(first)),
        [] => Start::Show(std::env::current_dir().unwrap_or_else(|_| "/".into())),
    })
}

/// "3.4 MB"
pub fn size_text(size: u64) -> String {
    const UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    let digits = if unit > 0 && value < 100.0 { 1 } else { 0 };
    let text = format!("{value:.digits$} {}", UNITS[unit]);
    match rusty_ui::lang::is_czech() {
        true => text.replace('.', ","),
        false => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_can_be_read() {
        assert_eq!(app_settings::read(DESCRIPTION).unwrap().pages.len(), 4);
    }

    #[test]
    fn sizes() {
        assert_eq!(size_text(999), "999 B");
        assert_eq!(size_text(1_500_000), "1.5 MB");
    }

    #[test]
    fn arguments() {
        let read = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            read(&args)
        };
        assert!(
            matches!(read(&["--extract", "/a.zip"]), Ok(Start::Extract(list)) if list.len() == 1)
        );
        assert!(
            matches!(read(&["file:///a%20b.zip"]), Ok(Start::Show(path)) if path == PathBuf::from("/a b.zip"))
        );
        assert!(read(&["--what"]).is_err());
    }
}
