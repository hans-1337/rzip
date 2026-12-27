// SPDX-License-Identifier: GPL-3.0-only

//! rzip in the terminal.

use std::{
    io::{IsTerminal, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use chrono::{Local, TimeZone};
use rusty_ui::lang::t;

use crate::{
    engine::{self, Existing, Format, Packing, PasswordNeeded, Progress, Sources, Unpacker},
    size_text,
};

const HELP: (&str, &str) = (
    "rzip packs and unpacks archives

  rzip                          opens the window
  rzip ARCHIVE                  shows an archive in the window

  rzip a ARCHIVE FILES...       packs files; adds them if it is an existing zip
  rzip x ARCHIVE [NAMES...]     unpacks, everything or only some files
  rzip l ARCHIVE                lists what is inside
  rzip t ARCHIVE                tests whether everything is all right
  rzip d ARCHIVE.zip NAMES...   removes files from a zip
  rzip formats                  shows all formats

Options:
  -o FOLDER     where to unpack; otherwise a folder with the name of the archive,
                if there is more than one thing in it
  -p PASSWORD   the password. With -p alone, rzip asks for it
  -l 1-9        1 is the fastest, 9 the smallest; otherwise 5
  -f FORMAT     the format, if the name of the archive doesn't tell it
  -y            replaces existing files
  -s            skips existing files
  -q            says nothing",
    "rzip balí a rozbaluje archivy

  rzip                          otevře okno
  rzip ARCHIV                   ukáže archiv v okně

  rzip a ARCHIV SOUBORY...      zabalí soubory; do existujícího zipu je přidá
  rzip x ARCHIV [JMÉNA...]      rozbalí vše, nebo jen některé soubory
  rzip l ARCHIV                 vypíše obsah
  rzip t ARCHIV                 vyzkouší, zda je vše v pořádku
  rzip d ARCHIV.zip JMÉNA...    odstraní soubory ze zipu
  rzip formats                  vypíše všechny formáty

Volby:
  -o SLOŽKA     kam rozbalit; jinak do složky se jménem archivu,
                pokud je v něm více věcí
  -p HESLO      heslo. Po samotném -p se rzip zeptá
  -l 1-9        1 je nejrychlejší, 9 nejmenší; jinak 5
  -f FORMÁT     formát, pokud ho neprozradí jméno archivu
  -y            nahradí existující soubory
  -s            přeskočí existující soubory
  -q            nic nevypisuje",
);

#[derive(Debug, Default, PartialEq)]
struct Options {
    names: Vec<String>,
    target: Option<PathBuf>,
    /// Empty means that rzip should ask.
    password: Option<String>,
    level: Option<u32>,
    format: Option<String>,
    replace: bool,
    skip: bool,
    quiet: bool,
}

/// `-ofolder` and `-o folder` both work, as people know the first one from 7z.
fn options(args: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut args = args.iter().peekable();
    while let Some(arg) = args.next() {
        let Some(letter) = arg.strip_prefix('-').and_then(|rest| rest.chars().next()) else {
            options.names.push(arg.clone());
            continue;
        };
        if arg == "--" {
            options.names.extend(args.cloned());
            break;
        }
        let joined = arg[1 + letter.len_utf8()..].to_string();
        let mut value = |what: &str| match joined.is_empty() {
            false => Ok(joined.clone()),
            true => args.next().cloned().with_context(|| what.to_string()),
        };
        match letter {
            'o' => {
                options.target = Some(value(t("-o needs a folder", "-o potřebuje složku"))?.into())
            }
            // A password after a space could also be a name, so it has to be joined.
            'p' => options.password = Some(joined),
            'l' | 'm' => {
                let level = value(t("-l needs a number", "-l potřebuje číslo"))?;
                let level = level.trim_start_matches("x=").parse().ok();
                let level = level.filter(|level| (1..=9).contains(level));
                options.level = Some(
                    level
                        .with_context(|| t("The level goes from 1 to 9", "Stupeň je od 1 do 9"))?,
                );
            }
            'f' => options.format = Some(value(t("-f needs a format", "-f potřebuje formát"))?),
            'y' => options.replace = true,
            's' => options.skip = true,
            'q' => options.quiet = true,
            _ => bail!("{} {arg}", t("Unknown option:", "Neznámá volba:")),
        }
    }
    Ok(options)
}

/// Runs a command. `None` if this is none, and a window should open instead.
pub fn run(args: &[String]) -> Option<Result<()>> {
    let (command, rest) = args.split_first()?;
    Some(match command.as_str() {
        "a" | "c" | "add" => options(rest).and_then(add),
        "x" | "e" | "extract" => options(rest).and_then(extract),
        "l" | "list" => options(rest).and_then(list),
        "t" | "test" => options(rest).and_then(test),
        "d" | "delete" => options(rest).and_then(delete),
        "formats" => {
            formats();
            Ok(())
        }
        "-h" | "--help" | "help" => {
            println!("{}", t(HELP.0, HELP.1));
            Ok(())
        }
        "-V" | "--version" => {
            println!("rzip {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => return None,
    })
}

fn formats() {
    let writable: Vec<&str> = engine::WRITABLE.iter().map(|(end, _)| *end).collect();
    println!("{}", t("Packs and unpacks:", "Balí a rozbaluje:"));
    println!("  {}", writable.join(" "));
    println!("{}", t("Unpacks:", "Rozbaluje:"));
    println!("  jar epub cbz apk docx xlsx odt lzma br 7z.001 zip.001");
    println!("  rar cbr iso cab lha lzh deb rpm cpio ar xar pkg warc Z lz lzo");
}

fn archive(options: &Options) -> Result<PathBuf> {
    let name = options.names.first();
    let name = name.with_context(|| t("Which archive?", "Který archiv?"))?;
    Ok(PathBuf::from(name))
}

/// Asks for a password without showing it.
fn ask_password() -> Result<String> {
    use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
    let input = std::io::stdin();
    eprint!("{} ", t("Password:", "Heslo:"));
    let normal = tcgetattr(&input).ok();
    if let Some(mut hidden) = normal.clone() {
        hidden.local_modes.remove(LocalModes::ECHO);
        let _ = tcsetattr(&input, OptionalActions::Now, &hidden);
    }
    let mut password = String::new();
    let result = input.read_line(&mut password);
    if let Some(normal) = normal {
        let _ = tcsetattr(&input, OptionalActions::Now, &normal);
    }
    eprintln!();
    result?;
    Ok(password.trim_end_matches(['\n', '\r']).into())
}

/// Tries something, and asks for the password if it turns out to be needed.
fn with_password<T>(
    options: &Options,
    mut work: impl FnMut(Option<&str>) -> Result<T>,
) -> Result<T> {
    let mut password = match options.password.as_deref() {
        Some("") => Some(ask_password()?),
        other => other.map(String::from),
    };
    for _ in 0..3 {
        match work(password.as_deref()) {
            Err(err) if err.is::<PasswordNeeded>() && std::io::stdin().is_terminal() => {
                eprintln!("{err}");
                password = Some(ask_password()?);
            }
            result => return result,
        }
    }
    work(password.as_deref())
}

/// Works, and shows in the terminal how far it is.
fn show<T: Send>(
    quiet: bool,
    progress: &Progress,
    work: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    if quiet || !std::io::stderr().is_terminal() {
        return work();
    }
    let finished = Arc::new(AtomicBool::new(false));
    thread::scope(|scope| {
        let ended = finished.clone();
        let shower = scope.spawn(move || {
            let mut shown = false;
            let mut wait = Instant::now() + Duration::from_millis(300);
            while !ended.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));
                if Instant::now() < wait {
                    continue;
                }
                wait = Instant::now() + Duration::from_millis(100);
                shown = true;
                let part = progress.part();
                let bar = "█".repeat((part * 30.0) as usize);
                let name = progress.current.lock().map(|name| name.clone());
                let name: String = name.unwrap_or_default().chars().take(40).collect();
                eprint!("\r\x1b[K{bar:░<30} {:3.0} %  {name}", part * 100.0);
                let _ = std::io::stderr().flush();
            }
            if shown {
                eprint!("\r\x1b[K");
            }
        });
        let result = work();
        finished.store(true, Ordering::Relaxed);
        let _ = shower.join();
        result
    })
}

fn seconds(since: Instant) -> String {
    format!("{:.1} s", since.elapsed().as_secs_f32())
}

fn add(options: Options) -> Result<()> {
    let path = std::path::absolute(archive(&options)?)?;
    let files: Vec<PathBuf> = options.names[1..].iter().map(PathBuf::from).collect();
    if files.is_empty() {
        bail!(t("Which files should be packed?", "Které soubory zabalit?"));
    }
    let started = Instant::now();
    let sources = Sources::find(&files, Some(&path))?;
    let password = match options.password.as_deref() {
        Some("") => Some(ask_password()?),
        other => other.map(String::from),
    };
    let progress = Progress::default();
    if path.exists() {
        if Format::of_file(&path)? != Format::Zip {
            bail!(t(
                "Files can only be added to a zip. Please choose a new name.",
                "Přidávat lze jen do zipu. Zvolte prosím nové jméno.",
            ));
        }
        show(options.quiet, &progress, || {
            engine::zip::change(&path, &sources, &[], password.as_deref(), &progress)
        })?;
    } else {
        let name = match &options.format {
            Some(format) => format!("a.{}", format.trim_start_matches('.')),
            None => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
        };
        let format = Format::of_name(&name).with_context(|| {
            t(
                "Which format? The name should end with .zip, .7z, .tar.zst or so.",
                "Jaký formát? Jméno by mělo končit na .zip, .7z, .tar.zst a podobně.",
            )
        })?;
        let packing = Packing {
            format,
            level: options.level.unwrap_or(5),
            password,
        };
        show(options.quiet, &progress, || {
            engine::pack(&sources, &path, &packing, &progress)
        })?;
    }
    if !options.quiet {
        println!(
            "{}: {} → {} ({})",
            path.display(),
            size_text(sources.size()),
            size_text(path.metadata()?.len()),
            seconds(started)
        );
    }
    Ok(())
}

fn existing(options: &Options) -> Existing {
    match (options.replace, options.skip) {
        (true, _) => Existing::Replace,
        (_, true) => Existing::Skip,
        _ => Existing::KeepBoth,
    }
}

fn extract(options: Options) -> Result<()> {
    let path = archive(&options)?;
    let wanted = &options.names[1..];
    let started = Instant::now();
    let progress = Progress::default();
    let (target, count) = with_password(&options, |password| {
        show(options.quiet, &progress, || match &options.target {
            Some(target) => {
                let unpacker = Unpacker::new(Some(target.clone()), existing(&options))
                    .only(wanted.to_vec(), "");
                engine::unpack(&path, password, &unpacker, &progress)?;
                Ok((target.clone(), unpacker.files.load(Ordering::Relaxed)))
            }
            None => {
                let here = std::env::current_dir()?;
                let wanted = (wanted.to_vec(), "");
                engine::unpack_tidily(&path, &here, false, password, wanted, &progress)
            }
        })
    })?;
    if !wanted.is_empty() && count == 0 {
        bail!(t(
            "Nothing with this name found",
            "Nic s tímto jménem jsem nenašel"
        ));
    }
    if !options.quiet {
        println!(
            "{} {} → {} ({})",
            count,
            t("files", "souborů"),
            target.display(),
            seconds(started)
        );
    }
    Ok(())
}

fn list(options: Options) -> Result<()> {
    let path = archive(&options)?;
    let items = with_password(&options, |password| engine::list(&path, password))?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for item in &items {
        let time = Local.timestamp_opt(item.modified, 0).earliest();
        let time = time.filter(|_| item.modified > 0);
        let time = time.map_or(String::new(), |time| {
            time.format("%Y-%m-%d %H:%M").to_string()
        });
        let size = match item.folder {
            true => String::new(),
            false => size_text(item.size),
        };
        let lock = if item.encrypted { " 🔒" } else { "" };
        let slash = if item.folder { "/" } else { "" };
        // "rzip l | head" ends early. That is no problem.
        if writeln!(out, "{time:16}  {size:>10}  {}{slash}{lock}", item.name).is_err() {
            return Ok(());
        }
    }
    let files = items.iter().filter(|item| !item.folder);
    let size = files.clone().map(|item| item.size).sum();
    let _ = writeln!(
        out,
        "\n{} {}, {}",
        files.count(),
        t("files", "souborů"),
        size_text(size)
    );
    Ok(())
}

fn test(options: Options) -> Result<()> {
    let path = archive(&options)?;
    let progress = Progress::default();
    let count = with_password(&options, |password| {
        let unpacker = Unpacker::new(None, Existing::Skip);
        show(options.quiet, &progress, || {
            engine::unpack(&path, password, &unpacker, &progress)
        })?;
        Ok(unpacker.files.load(Ordering::Relaxed))
    })?;
    if !options.quiet {
        println!(
            "{} ({count} {})",
            t("Everything is all right", "Vše je v pořádku"),
            t("files", "souborů")
        );
    }
    Ok(())
}

fn delete(options: Options) -> Result<()> {
    let path = std::path::absolute(archive(&options)?)?;
    if Format::of_file(&path)? != Format::Zip {
        bail!(t(
            "Files can only be removed from a zip",
            "Odstraňovat lze jen ze zipu",
        ));
    }
    let names = &options.names[1..];
    if names.is_empty() {
        bail!(t(
            "Which files should be removed?",
            "Které soubory odstranit?"
        ));
    }
    let progress = Progress::default();
    engine::zip::change(&path, &Sources::default(), names, None, &progress)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_options() {
        let args = ["a.7z", "-l9", "-o", "out", "-psecret", "b", "--", "-c"].map(String::from);
        let options = options(&args).unwrap();
        assert_eq!(options.names, ["a.7z", "b", "-c"]);
        assert_eq!(options.level, Some(9));
        assert_eq!(options.target, Some("out".into()));
        assert_eq!(options.password.as_deref(), Some("secret"));
    }

    #[test]
    fn refuses_wrong_options() {
        assert!(options(&["-l0".into()]).is_err());
        assert!(options(&["-o".into()]).is_err());
        assert!(options(&["-w".into()]).is_err());
    }
}
