// SPDX-License-Identifier: GPL-3.0-only

//! What the window does: which folder or archive is open, and the work that
//! goes on in the background. `view.rs` draws it.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::Result;
use rusty_ui::{
    app_settings::{AppSettings, ConfigFile, Values},
    clipboard,
    lang::t,
    look::Look,
    menu::{Item as Line, Menu},
    settings::SettingsPage,
    ui::{Key, Ui},
    window::{KeyPress, Pasted, Program, Waker, Win},
};

use crate::{
    engine::{
        self, Existing, Format, Item, Packing, PasswordNeeded, Progress, Sources, Unpacker,
        WRITABLE,
    },
    rows::{self, By, Row},
};

/// What the window should do right after it opened.
pub enum Start {
    Show(PathBuf),
    /// Asked by the file explorer. The window closes when it is done.
    Extract(Vec<PathBuf>),
    Compress(Vec<PathBuf>),
    Settings,
}

pub struct Archive {
    pub path: PathBuf,
    pub items: Vec<Item>,
    pub password: Option<String>,
    /// The open folder in it: empty, or it ends with "/".
    pub inner: String,
    /// Whether files can be added and removed.
    pub writable: bool,
}

pub enum Place {
    Folder(PathBuf),
    Archive(Box<Archive>),
}

/// Something that takes a while.
#[derive(Clone)]
pub enum Task {
    Open(PathBuf),
    Extract {
        archive: PathBuf,
        /// Empty means everything.
        wanted: Vec<String>,
        base: String,
        /// The user chose this folder.
        target: Option<PathBuf>,
    },
    Test(PathBuf),
    Pack {
        files: Vec<PathBuf>,
        to: PathBuf,
        packing: Packing,
    },
    Change {
        archive: PathBuf,
        add: Vec<PathBuf>,
        remove: Vec<String>,
    },
    /// Unpacks some files to open them, or to copy them somewhere else.
    Take {
        archive: PathBuf,
        wanted: Vec<String>,
        base: String,
        copy: bool,
    },
}

pub enum Done {
    Opened(Box<Archive>),
    Extracted(PathBuf, u64),
    Tested(u64),
    Packed(PathBuf),
    Changed,
    Taken(Vec<PathBuf>, bool),
}

pub struct Job {
    pub task: Task,
    pub progress: Arc<Progress>,
    pub started: Instant,
    password: Option<String>,
    result: Receiver<Result<Done>>,
}

/// The window for packing files.
pub struct PackForm {
    pub files: Vec<PathBuf>,
    pub folder: PathBuf,
    pub name: String,
    /// Which one of `formats`.
    pub format: usize,
    pub level: f32,
    pub password: String,
    pub problem: String,
    /// It was drawn already.
    pub shown: bool,
}

impl PackForm {
    /// Some formats can only hold one file.
    pub fn formats(&self) -> Vec<(&'static str, Format)> {
        let one = matches!(self.files.as_slice(), [file] if file.is_file());
        let all = WRITABLE.iter().copied();
        all.filter(|(_, format)| one || !matches!(format, Format::Single(_)))
            .collect()
    }
}

pub enum Over {
    Menu(Menu<&'static str>),
    Pack(PackForm),
    /// Where to unpack.
    Target(String),
    Password {
        text: String,
        wrong: bool,
        then: Task,
    },
    Remove(Vec<String>),
    Problem(String),
}

pub struct Rzip {
    pub description: AppSettings,
    pub values: Values,
    pub settings: Option<SettingsPage>,
    pub place: Place,
    pub rows: Vec<Row>,
    pub selected: HashSet<String>,
    pub current: usize,
    /// Where a selection with Shift starts.
    anchor: usize,
    /// Scroll to the current line.
    pub follow: bool,
    pub search: Option<String>,
    pub path_field: Option<String>,
    pub over: Option<Over>,
    pub job: Option<Job>,
    /// Shown at the bottom, and which file it is about.
    pub message: Option<(String, Option<PathBuf>)>,
    /// The window was only opened for this work.
    pub quick: bool,
    waiting: Vec<Task>,
    pub typing: bool,
    /// How many lines fit into the window.
    pub fits: usize,
    jump: (String, Option<Instant>),
    waker: Waker,
    /// Passwords that worked, for the next archive of the same kind.
    known: Vec<String>,
}

impl Rzip {
    pub fn new(description: AppSettings, start: Start, win: &mut Win) -> Result<Self> {
        let values = Values::read(&description);
        let here = std::env::current_dir().unwrap_or_else(|_| "/".into());
        let mut app = Rzip {
            values,
            description,
            settings: None,
            place: Place::Folder(here.clone()),
            rows: Vec::new(),
            selected: HashSet::new(),
            current: 0,
            anchor: 0,
            follow: false,
            search: None,
            path_field: None,
            over: None,
            job: None,
            message: None,
            quick: matches!(start, Start::Extract(_) | Start::Compress(_)),
            waiting: Vec::new(),
            typing: false,
            fits: 10,
            jump: (String::new(), None),
            waker: win.waker(),
            known: Vec::new(),
        };
        app.use_settings();
        clean_taken();
        match start {
            Start::Show(path) => app.open(path, win),
            Start::Extract(archives) => {
                let folder = |path: &Path| path.parent().map(Path::to_path_buf);
                app.waiting = archives
                    .into_iter()
                    .rev()
                    .map(|archive| Task::Extract {
                        target: folder(&archive).filter(|_| app.folder_mode() == "never"),
                        archive,
                        wanted: Vec::new(),
                        base: String::new(),
                    })
                    .collect();
                app.next(win);
            }
            Start::Compress(files) => app.ask_pack(files),
            Start::Settings => {
                app.read_rows();
                app.settings = Some(SettingsPage::new(app.description.clone()));
            }
        }
        Ok(app)
    }

    fn use_settings(&mut self) {
        engine::set_threads(self.values.number("performance.threads") as usize);
    }

    fn folder_mode(&self) -> &str {
        self.values.text("unpack.folder")
    }

    pub fn archive(&self) -> Option<&Archive> {
        match &self.place {
            Place::Archive(archive) => Some(archive),
            Place::Folder(_) => None,
        }
    }

    /// The folder on the disk that is open, or in which the archive is.
    pub fn folder(&self) -> &Path {
        match &self.place {
            Place::Folder(folder) => folder,
            Place::Archive(archive) => archive.path.parent().unwrap_or(Path::new("/")),
        }
    }

    // The list

    pub fn order(&self) -> (By, bool) {
        let name = self.values.text("view.sort");
        let by = By::ALL.iter().find(|(_, other)| *other == name);
        let by = by.map_or(By::Name, |(by, _)| *by);
        (by, self.values.on("view.backwards"))
    }

    /// Reads the list again. The line with the keyboard stays the same.
    pub fn read_rows(&mut self) {
        let current = self.rows.get(self.current).map(|row| row.full.clone());
        let search = self.search.clone().filter(|text| !text.is_empty());
        let mut rows = match &self.place {
            Place::Folder(folder) => match rows::of_folder(folder) {
                Ok(rows) => rows,
                Err(err) => {
                    self.message = Some((format!("{err}"), None));
                    Vec::new()
                }
            },
            Place::Archive(archive) => match &search {
                Some(text) => rows::found(&archive.items, text),
                None => rows::of_archive(&archive.items, &archive.inner),
            },
        };
        if let (Place::Folder(_), Some(text)) = (&self.place, &search) {
            let text = text.to_lowercase();
            rows.retain(|row| row.name.to_lowercase().contains(&text));
        }
        // In an archive, a hidden file would be easy to miss.
        if matches!(self.place, Place::Folder(_)) && !self.values.on("view.hidden") {
            rows.retain(|row| !row.name.starts_with('.'));
        }
        let (by, backwards) = self.order();
        rows::sort(&mut rows, by, backwards);
        self.rows = rows;
        self.selected
            .retain(|name| self.rows.iter().any(|row| row.full == *name));
        self.current = current.map_or(0, |name| self.index_of(&name));
        self.anchor = self.current;
    }

    fn index_of(&self, full: &str) -> usize {
        let index = self.rows.iter().position(|row| row.full == full);
        index.unwrap_or(0)
    }

    /// Shows a line after going somewhere.
    fn arrive(&mut self, from: Option<String>) {
        self.search = None;
        self.path_field = None;
        self.selected.clear();
        self.rows.clear();
        self.read_rows();
        self.current = from.as_deref().map_or(0, |from| self.index_of(from));
        self.anchor = self.current;
        if let Some(from) = from {
            self.selected.insert(from);
        }
        self.follow = true;
    }

    pub fn select(&mut self, index: usize, ctrl: bool, shift: bool) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let full = row.full.clone();
        if shift {
            self.selected.clear();
            let (from, to) = (self.anchor.min(index), self.anchor.max(index));
            let some = self.rows[from..=to].iter().map(|row| row.full.clone());
            self.selected.extend(some);
        } else if ctrl {
            if !self.selected.remove(&full) {
                self.selected.insert(full);
            }
            self.anchor = index;
        } else {
            self.selected.clear();
            self.selected.insert(full);
            self.anchor = index;
        }
        self.current = index;
        self.follow = true;
    }

    /// The selected ones in the order of the list.
    pub fn chosen(&self) -> Vec<Row> {
        let chosen = |row: &&Row| self.selected.contains(&row.full);
        self.rows.iter().filter(chosen).cloned().collect()
    }

    fn chosen_names(&self) -> Vec<String> {
        self.chosen().into_iter().map(|row| row.full).collect()
    }

    // Going around

    pub fn open(&mut self, path: PathBuf, win: &mut Win) {
        let path = std::path::absolute(&path).unwrap_or(path);
        if path.is_dir() {
            self.place = Place::Folder(path);
            return self.arrive(None);
        }
        // The folder is shown until the archive is read, and if it is none.
        if self.rows.is_empty() {
            self.place = Place::Folder(path.parent().unwrap_or(Path::new("/")).into());
            self.arrive(Some(path.to_string_lossy().into()));
        }
        self.start(Task::Open(path), None, win);
    }

    pub fn open_row(&mut self, index: usize, win: &mut Win) {
        let Some(row) = self.rows.get(index).cloned() else {
            return;
        };
        match &mut self.place {
            Place::Folder(_) if row.folder => {
                self.place = Place::Folder(row.full.into());
                self.arrive(None);
            }
            Place::Folder(_) if row.archive => self.open(row.full.into(), win),
            Place::Folder(_) => show(Path::new(&row.full)),
            Place::Archive(archive) if row.folder => {
                archive.inner = format!("{}/", row.full);
                self.arrive(None);
            }
            Place::Archive(archive) => {
                let task = Task::Take {
                    archive: archive.path.clone(),
                    base: parent_of(&row.full).into(),
                    wanted: vec![row.full],
                    copy: false,
                };
                let password = archive.password.clone();
                self.start(task, password, win);
            }
        }
    }

    pub fn up(&mut self) {
        match &mut self.place {
            Place::Archive(archive) if !archive.inner.is_empty() => {
                let from = archive.inner.trim_end_matches('/').to_string();
                archive.inner = parent_of(&from).into();
                self.arrive(Some(from));
            }
            Place::Archive(archive) => {
                let from = archive.path.to_string_lossy().into();
                self.place = Place::Folder(self.folder().into());
                self.arrive(Some(from));
            }
            Place::Folder(folder) => {
                let from = folder.to_string_lossy().into();
                if let Some(parent) = folder.parent() {
                    self.place = Place::Folder(parent.into());
                    self.arrive(Some(from));
                }
            }
        }
    }

    pub fn go_to_typed(&mut self, text: &str, win: &mut Win) {
        let path = match text.strip_prefix('~') {
            Some(rest) => {
                let home = std::env::var("HOME").unwrap_or_default();
                PathBuf::from(format!("{home}{rest}"))
            }
            None => self.folder().join(text),
        };
        self.path_field = None;
        match path.exists() {
            true => self.open(path, win),
            false => {
                let text = t("This doesn't exist:", "Toto neexistuje:");
                self.over = Some(Over::Problem(format!("{text} {}", path.display())));
            }
        }
    }

    // Work in the background

    /// Starts the next one that waits. A window for one job closes at the end.
    fn next(&mut self, win: &mut Win) {
        match self.waiting.pop() {
            Some(task) => {
                let password = self.known.last().cloned();
                self.start(task, password, win);
            }
            None if self.quick && self.over.is_none() => win.close(),
            None => {}
        }
    }

    pub fn start(&mut self, task: Task, password: Option<String>, win: &mut Win) {
        let progress = Arc::new(Progress::default());
        let (sender, result) = channel();
        let always = self.folder_mode() == "always";
        let existing = match self.values.text("unpack.existing") {
            "replace" => Existing::Replace,
            "skip" => Existing::Skip,
            _ => Existing::KeepBoth,
        };
        let work = Work {
            task: task.clone(),
            password: password.clone(),
            always,
            existing,
            progress: progress.clone(),
        };
        let waker = self.waker.clone();
        let send = move |sender: Sender<Result<Done>>| {
            let _ = sender.send(work.run());
            waker.wake();
        };
        thread::spawn(move || send(sender));
        self.message = None;
        self.job = Some(Job {
            task,
            progress,
            started: Instant::now(),
            password,
            result,
        });
        win.wake_in(Duration::from_millis(120));
    }

    /// Looks whether the work is done.
    fn collect(&mut self, win: &mut Win) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                return win.wake_in(Duration::from_millis(80));
            }
            Err(_) => Err(anyhow::anyhow!(t(
                "Something went wrong. The archive may be damaged.",
                "Něco se pokazilo. Archiv je možná poškozený.",
            ))),
        };
        let Some(job) = self.job.take() else {
            return;
        };
        match result {
            Ok(done) => {
                if let Some(password) = job.password.filter(|text| !self.known.contains(text)) {
                    self.known.push(password);
                }
                self.finished(done, job.started, win);
                self.next(win);
            }
            Err(_) if job.progress.cancelled.load(Ordering::Relaxed) => {
                self.waiting.clear();
                self.message = Some((t("Cancelled", "Zrušeno").into(), None));
                self.read_rows();
                self.next(win);
            }
            Err(err) => match err.downcast_ref::<PasswordNeeded>() {
                Some(needed) => {
                    self.over = Some(Over::Password {
                        text: String::new(),
                        // One that was only a guess isn't the user's mistake.
                        wrong: needed.wrong
                            && !self.known.contains(&job.password.unwrap_or_default()),
                        then: job.task,
                    });
                }
                None => {
                    self.over = Some(Over::Problem(format!("{err:#}")));
                    self.read_rows();
                }
            },
        }
        win.redraw();
    }

    fn finished(&mut self, done: Done, started: Instant, win: &mut Win) {
        let seconds = started.elapsed().as_secs_f32();
        let time = format!("{seconds:.1} s");
        match done {
            Done::Opened(archive) => {
                self.place = Place::Archive(archive);
                self.arrive(None);
            }
            Done::Extracted(to, count) => {
                let text = match count {
                    1 => t("1 file unpacked", "1 soubor rozbalen").into(),
                    count => format!("{count} {}", t("files unpacked", "souborů rozbaleno")),
                };
                if self.values.on("unpack.show") {
                    show(&to);
                }
                self.message = Some((format!("{text} ({time})"), Some(to)));
                self.read_rows();
            }
            Done::Tested(count) => {
                let text = t("Everything is all right", "Vše je v pořádku");
                let files = t("files", "souborů");
                self.message = Some((format!("{text} ({count} {files}, {time})"), None));
            }
            Done::Packed(path) => {
                let size = path.metadata().map_or(0, |data| data.len());
                let text = t("Packed to", "Zabaleno do");
                let size = crate::size_text(size);
                self.read_rows();
                let full = path.to_string_lossy().into_owned();
                if self.rows.iter().any(|row| row.full == full) {
                    self.current = self.index_of(&full);
                    self.anchor = self.current;
                    self.selected = HashSet::from([full]);
                    self.follow = true;
                }
                self.message = Some((format!("{text} {size} ({time})"), Some(path)));
            }
            Done::Changed => {
                let Place::Archive(archive) = &mut self.place else {
                    return;
                };
                match engine::list(&archive.path, archive.password.as_deref()) {
                    Ok(items) => archive.items = items,
                    Err(err) => self.over = Some(Over::Problem(format!("{err:#}"))),
                }
                self.read_rows();
            }
            Done::Taken(paths, true) => {
                win.copy(clipboard::files(&paths, false));
                let text = t(
                    "Copied. It can be pasted into a folder now.",
                    "Zkopírováno. Teď to jde vložit do složky.",
                );
                self.message = Some((text.into(), None));
            }
            Done::Taken(paths, false) => paths.iter().for_each(|path| show(path)),
        }
    }

    // What buttons, menus and shortcuts do

    pub fn password(&self) -> Option<String> {
        self.archive().and_then(|archive| archive.password.clone())
    }

    /// Whole archives in a folder, or the selected part of the open one.
    pub fn extract(&mut self, target: Option<PathBuf>, win: &mut Win) {
        let folder = (target.clone())
            .or_else(|| (self.folder_mode() == "never").then(|| self.folder().to_path_buf()));
        match &self.place {
            Place::Archive(archive) => {
                let task = Task::Extract {
                    archive: archive.path.clone(),
                    wanted: self.chosen_names(),
                    base: match self.search {
                        Some(_) => String::new(),
                        None => archive.inner.clone(),
                    },
                    target: folder,
                };
                self.start(task, self.password(), win);
            }
            Place::Folder(_) => {
                let archives = self.chosen().into_iter().filter(|row| row.archive).rev();
                let tasks = archives.map(|row| Task::Extract {
                    archive: row.full.into(),
                    wanted: Vec::new(),
                    base: String::new(),
                    target: folder.clone(),
                });
                self.waiting = tasks.collect();
                if !self.waiting.is_empty() {
                    self.next(win);
                }
            }
        }
    }

    pub fn ask_pack(&mut self, files: Vec<PathBuf>) {
        let Some(first) = files.first() else {
            return;
        };
        let folder = first.parent().unwrap_or(Path::new("/")).to_path_buf();
        let named = match files.len() {
            1 => first,
            _ => &folder,
        };
        let name = match files.len() {
            1 if first.is_file() => named.file_stem(),
            _ => named.file_name(),
        };
        let name = name.map_or(t("Archive", "Archiv").into(), |name| name.to_string_lossy());
        let mut form = PackForm {
            name: name.into_owned(),
            files,
            folder,
            format: 0,
            level: self.values.number("pack.level"),
            password: String::new(),
            problem: String::new(),
            shown: false,
        };
        let usual = self.values.text("pack.format");
        let formats = form.formats();
        form.format = (formats.iter().position(|(end, _)| *end == usual)).unwrap_or(0);
        self.over = Some(Over::Pack(form));
    }

    /// Returns the form if something is wrong with it.
    pub fn pack(&mut self, mut form: PackForm, win: &mut Win) -> Option<PackForm> {
        let formats = form.formats();
        let (end, format) = formats[form.format.min(formats.len() - 1)];
        let name = form.name.trim();
        if name.is_empty() || name.contains('/') {
            form.problem = t("Please enter a name", "Zadejte prosím jméno").into();
            return Some(form);
        }
        // "a.txt.gz" tells what it was before.
        let one = matches!(format, Format::Single(_));
        let name = match (one, form.files[0].extension()) {
            (true, Some(old)) => format!("{name}.{}", old.to_string_lossy()),
            _ => name.to_string(),
        };
        let to = form.folder.join(format!("{name}.{end}"));
        if to.symlink_metadata().is_ok() {
            form.problem = t(
                "There is a file with this name already",
                "Soubor s tímto jménem už existuje",
            )
            .into();
            return Some(form);
        }
        let password = matches!(format, Format::Zip | Format::SevenZip);
        let password = password
            .then_some(form.password)
            .filter(|text| !text.is_empty());
        let packing = Packing {
            format,
            level: form.level.round() as u32,
            password,
        };
        let task = Task::Pack {
            files: form.files,
            to,
            packing,
        };
        self.start(task, None, win);
        None
    }

    pub fn act(&mut self, action: &str, win: &mut Win) {
        match action {
            "open" => self.open_row(self.current, win),
            "extract" => self.extract(None, win),
            "extract_to" => {
                let any = self.rows.iter().any(|row| {
                    self.archive().is_some() || (row.archive && self.selected.contains(&row.full))
                });
                if any {
                    self.over = Some(Over::Target(format!("{}/", self.folder().display())));
                }
            }
            "pack" => {
                if matches!(self.place, Place::Folder(_)) {
                    let files = self.chosen_names().into_iter().map(PathBuf::from);
                    self.ask_pack(files.collect());
                }
            }
            "remove" => {
                let names = self.chosen_names();
                if !names.is_empty() && self.archive().is_some_and(|archive| archive.writable) {
                    self.over = Some(Over::Remove(names));
                }
            }
            "test" => {
                let path = match &self.place {
                    Place::Archive(archive) => Some(archive.path.clone()),
                    Place::Folder(_) => (self.chosen().into_iter())
                        .find(|row| row.archive)
                        .map(|row| row.full.into()),
                };
                if let Some(path) = path {
                    self.start(Task::Test(path), self.password(), win);
                }
            }
            "copy" => match &self.place {
                Place::Folder(_) => {
                    let paths = self.chosen_names().into_iter().map(PathBuf::from);
                    win.copy(clipboard::files(&paths.collect::<Vec<_>>(), false));
                }
                Place::Archive(archive) => {
                    let wanted = self.chosen_names();
                    if !wanted.is_empty() {
                        let task = Task::Take {
                            archive: archive.path.clone(),
                            wanted,
                            base: archive.inner.clone(),
                            copy: true,
                        };
                        self.start(task, self.password(), win);
                    }
                }
            },
            "paste" => win.paste(),
            "select_all" => {
                self.selected = self.rows.iter().map(|row| row.full.clone()).collect();
            }
            "search" => self.search = Some(self.search.clone().unwrap_or_default()),
            "path" => {
                let path = match &self.place {
                    Place::Folder(folder) => folder.clone(),
                    Place::Archive(archive) => archive.path.clone(),
                };
                self.path_field = Some(path.to_string_lossy().into());
            }
            "up" => self.up(),
            "refresh" => match &self.place {
                Place::Folder(_) => self.read_rows(),
                Place::Archive(archive) => {
                    let task = Task::Open(archive.path.clone());
                    self.start(task, self.password(), win);
                }
            },
            "hidden" => {
                let on = !self.values.on("view.hidden");
                self.set("view.hidden", on.into());
            }
            "settings" => {
                self.settings = match self.settings.take() {
                    Some(_) => None,
                    None => Some(SettingsPage::new(self.description.clone())),
                }
            }
            "close" => win.close(),
            _ => {}
        }
    }

    fn set(&mut self, key: &str, value: toml::Value) {
        ConfigFile::open(&self.description).set(key, value);
        self.changed();
    }

    pub fn sort_by(&mut self, by: By) {
        let (old, backwards) = self.order();
        let name = By::ALL.iter().find(|(other, _)| *other == by);
        let name = name.map_or("name", |(_, name)| name);
        self.set("view.backwards", (old == by && !backwards).into());
        self.set("view.sort", name.into());
    }

    fn changed(&mut self) {
        self.values = Values::read(&self.description);
        self.use_settings();
        self.read_rows();
    }

    pub fn menu(&self, at: (f32, f32)) -> Menu<&'static str> {
        let line = |icon, label: &str, action: &'static str| {
            Line::new(icon, label, action).keys(self.values.text(&format!("keys.{action}")))
        };
        let mut lines = Vec::new();
        let one = self.selected.len() == 1;
        let archives = self.chosen().iter().any(|row| row.archive);
        if one {
            lines.push(Line::new("none", t("Open", "Otevřít"), "open").keys("Return"));
        }
        if archives || self.archive().is_some() {
            lines.push(line("extract", t("Extract", "Rozbalit"), "extract"));
            lines.push(line("none", t("Extract to…", "Rozbalit do…"), "extract_to"));
            lines.push(line("check", t("Test", "Vyzkoušet"), "test"));
            lines.push(Line::line());
        }
        if self.archive().is_none() && !self.selected.is_empty() {
            lines.push(line("archive", t("Pack…", "Zabalit…"), "pack"));
        }
        if !self.selected.is_empty() {
            lines.push(line("copy", t("Copy", "Kopírovat"), "copy"));
        }
        lines.push(line(
            "paste",
            t("Add copied files", "Přidat zkopírované"),
            "paste",
        ));
        if self.archive().is_some_and(|archive| archive.writable) && !self.selected.is_empty() {
            lines.push(line("trash", t("Remove", "Odstranit"), "remove"));
        }
        lines.push(line(
            "list",
            t("Select everything", "Vybrat vše"),
            "select_all",
        ));
        Menu::new(at, lines)
    }

    pub fn main_menu(&self, at: (f32, f32)) -> Menu<&'static str> {
        let line = |icon, label: &str, action: &'static str| {
            Line::new(icon, label, action).keys(self.values.text(&format!("keys.{action}")))
        };
        let hidden = if self.values.on("view.hidden") {
            "check"
        } else {
            "none"
        };
        let lines = vec![
            line("refresh", t("Refresh", "Obnovit"), "refresh"),
            line("edit", t("Type a path", "Napsat cestu"), "path"),
            line(hidden, t("Hidden files", "Skryté soubory"), "hidden"),
            Line::line(),
            line("settings", t("Settings", "Nastavení"), "settings"),
        ];
        Menu::new(at, lines)
    }

    fn key_in_list(&mut self, key: &KeyPress, win: &mut Win) -> bool {
        let at = self.current;
        let last = self.rows.len().saturating_sub(1);
        let fresh = self.selected.is_empty() && at == 0;
        let to = match key.key {
            Some(Key::Down | Key::Up) if fresh && !key.shift => 0,
            Some(Key::Down) => (at + 1).min(last),
            Some(Key::Up) => at.saturating_sub(1),
            Some(Key::Home) => 0,
            Some(Key::End) => last,
            Some(Key::PageDown) => (at + self.fits).min(last),
            Some(Key::PageUp) => at.saturating_sub(self.fits),
            Some(Key::Enter | Key::Right) => {
                let folder = self
                    .rows
                    .get(at)
                    .is_some_and(|row| row.folder || row.archive);
                if key.key == Some(Key::Enter) || folder {
                    self.open_row(at, win);
                }
                return true;
            }
            Some(Key::Backspace | Key::Left) => {
                self.up();
                return true;
            }
            Some(Key::Escape) => {
                match self.search.is_some() {
                    true => {
                        self.search = None;
                        self.read_rows();
                    }
                    false => self.selected.clear(),
                }
                return true;
            }
            _ if key.text == " " => {
                self.select(at, true, false);
                return true;
            }
            _ if key.ctrl || key.alt || key.logo => return false,
            _ if key.text.is_empty() || key.text.chars().any(char::is_control) => return false,
            _ => {
                self.jump_to(&key.text);
                return true;
            }
        };
        match key.ctrl {
            // Only goes there, and Space selects.
            true => {
                self.current = to;
                self.follow = true;
            }
            false => self.select(to, false, key.shift),
        }
        true
    }

    /// Typed letters go to the next file that starts with them.
    fn jump_to(&mut self, text: &str) {
        let recent = |time: Instant| time.elapsed() < Duration::from_millis(900);
        if !self.jump.1.is_some_and(recent) {
            self.jump.0.clear();
        }
        self.jump.0.push_str(&text.to_lowercase());
        self.jump.1 = Some(Instant::now());
        let typed = self.jump.0.clone();
        let fits = |row: &Row| row.name.to_lowercase().starts_with(&typed);
        let from = self.current + usize::from(typed.chars().count() == 1);
        let count = self.rows.len();
        let mut places = (0..count).map(|index| (from + index) % count);
        if let Some(index) = places.find(|index| fits(&self.rows[*index])) {
            self.select(index, false, false);
        }
    }
}

/// "a/b/c" is in "a/b/".
fn parent_of(name: &str) -> &str {
    name.rfind('/').map_or("", |at| &name[..=at])
}

/// Opens something with the program that belongs to it.
pub fn show(path: &Path) {
    let program = match rows::is_archive(&path.to_string_lossy()) {
        true => std::env::current_exe().unwrap_or_else(|_| "rzip".into()),
        false => "xdg-open".into(),
    };
    match Command::new(program).arg(path).spawn() {
        // Waits for it, or a dead process would stay until rzip is closed.
        Ok(mut child) => drop(thread::spawn(move || child.wait())),
        Err(err) => eprintln!("Couldn't open {}: {err}", path.display()),
    }
}

/// Files that were only unpacked to look at them.
fn taken_folder() -> PathBuf {
    let cache = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|path| !path.is_empty());
    let home = std::env::var("HOME").unwrap_or_default();
    let cache = cache.map_or_else(|| PathBuf::from(home).join(".cache"), PathBuf::from);
    cache.join("rzip")
}

/// Removes those of yesterday. The newer ones may still be in use.
fn clean_taken() {
    thread::spawn(|| {
        for entry in fs::read_dir(taken_folder()).into_iter().flatten().flatten() {
            let age = entry.metadata().and_then(|data| data.modified()).ok();
            let age = age.and_then(|time| SystemTime::now().duration_since(time).ok());
            if age.is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    });
}

struct Work {
    task: Task,
    password: Option<String>,
    always: bool,
    existing: Existing,
    progress: Arc<Progress>,
}

impl Work {
    fn run(self) -> Result<Done> {
        let (password, progress) = (self.password.as_deref(), &*self.progress);
        match self.task {
            Task::Open(path) => {
                let items = engine::list(&path, password)?;
                Ok(Done::Opened(Box::new(Archive {
                    writable: Format::of_file(&path)? == Format::Zip,
                    path,
                    items,
                    password: self.password,
                    inner: String::new(),
                })))
            }
            Task::Extract {
                archive,
                wanted,
                base,
                target,
            } => {
                let Some(target) = target else {
                    let folder = archive.parent().unwrap_or(Path::new("/"));
                    let wanted = (wanted, base.as_str());
                    let always = self.always;
                    let (to, count) = engine::unpack_tidily(
                        &archive, folder, always, password, wanted, progress,
                    )?;
                    return Ok(Done::Extracted(to, count));
                };
                let unpacker =
                    Unpacker::new(Some(target.clone()), self.existing).only(wanted, &base);
                engine::unpack(&archive, password, &unpacker, progress)?;
                let count = unpacker.files.load(Ordering::Relaxed);
                Ok(Done::Extracted(target, count))
            }
            Task::Test(path) => {
                let unpacker = Unpacker::new(None, Existing::Skip);
                engine::unpack(&path, password, &unpacker, progress)?;
                Ok(Done::Tested(unpacker.files.load(Ordering::Relaxed)))
            }
            Task::Pack { files, to, packing } => {
                let sources = Sources::find(&files, Some(&to))?;
                engine::pack(&sources, &to, &packing, progress)?;
                Ok(Done::Packed(to))
            }
            Task::Change {
                archive,
                add,
                remove,
            } => {
                let sources = Sources::find(&add, Some(&archive))?;
                engine::zip::change(&archive, &sources, &remove, password, progress)?;
                Ok(Done::Changed)
            }
            Task::Take {
                archive,
                wanted,
                base,
                copy,
            } => {
                let folder = taken_folder();
                fs::create_dir_all(&folder)?;
                let folder = engine::free_name(&folder.join(engine::plain_name(&archive)));
                let unpacker =
                    Unpacker::new(Some(folder.clone()), Existing::KeepBoth).only(wanted, &base);
                engine::unpack(&archive, password, &unpacker, progress)?;
                let entries = fs::read_dir(&folder)?.flatten();
                Ok(Done::Taken(
                    entries.map(|entry| entry.path()).collect(),
                    copy,
                ))
            }
        }
    }
}

impl Program for Rzip {
    fn draw(&mut self, ui: &mut Ui, win: &mut Win) {
        self.draw_window(ui, win);
        self.typing = ui.memory.focus.is_some();
    }

    fn look(&self) -> Look {
        self.values.look()
    }

    fn key(&mut self, key: &KeyPress, win: &mut Win) -> bool {
        if self.over.is_some() || self.job.is_some() {
            return false;
        }
        let action = self.values.action(&key.shortcut).map(String::from);
        if self.settings.is_some() {
            if action.as_deref() == Some("settings") {
                self.act("settings", win);
                return true;
            }
            return false;
        }
        if self.typing {
            // These belong to the text field.
            let text = ["copy", "paste", "select_all", "remove"];
            let taken = action
                .as_deref()
                .is_none_or(|action| text.contains(&action));
            if taken || (!key.ctrl && !key.alt && key.key.is_some()) {
                return false;
            }
        }
        win.redraw();
        if let Some(action) = action {
            self.act(&action, win);
            return true;
        }
        if key.shortcut == "Menu" || key.shortcut == "Shift+F10" {
            let at = (win.area.w / 2.0, win.area.h / 3.0);
            self.over = Some(Over::Menu(self.menu(at).with_keyboard()));
            return true;
        }
        self.key_in_list(key, win)
    }

    fn pasted(&mut self, what: Pasted, win: &mut Win) {
        let Pasted::Files(files, _) = what else {
            return;
        };
        match &self.place {
            _ if files.is_empty() || self.job.is_some() => {}
            Place::Archive(archive) if archive.writable && archive.inner.is_empty() => {
                let task = Task::Change {
                    archive: archive.path.clone(),
                    add: files,
                    remove: Vec::new(),
                };
                self.start(task, self.password(), win);
            }
            Place::Archive(archive) => {
                let text = match archive.writable {
                    true => t(
                        "Files can only be added at the top of the archive",
                        "Přidávat lze jen na nejvyšší místo v archivu",
                    ),
                    false => t(
                        "Files can only be added to a zip",
                        "Přidávat lze jen do zipu",
                    ),
                };
                self.over = Some(Over::Problem(text.into()));
            }
            Place::Folder(folder) => {
                let folder = folder.clone();
                self.ask_pack(files);
                if let Some(Over::Pack(form)) = &mut self.over {
                    form.folder = folder;
                }
            }
        }
        win.redraw();
    }

    fn woken(&mut self, win: &mut Win) {
        self.collect(win);
        win.redraw();
    }

    fn settings_changed(&mut self, win: &mut Win) {
        self.changed();
        win.redraw();
    }

    fn focused(&mut self, focused: bool, win: &mut Win) {
        // Something may have changed in the folder meanwhile.
        if focused && matches!(self.place, Place::Folder(_)) && !self.quick {
            self.read_rows();
            win.redraw();
        }
    }

    fn may_close(&mut self, _: &mut Win) -> bool {
        // Half an archive is removed by the thread, so it needs a moment.
        if let Some(job) = &self.job {
            job.progress.cancelled.store(true, Ordering::Relaxed);
            let _ = job.result.recv_timeout(Duration::from_secs(5));
        }
        true
    }
}
