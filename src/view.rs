// SPDX-License-Identifier: GPL-3.0-only

//! Draws the window.

use std::{path::Path, sync::atomic::Ordering, time::Duration};

use chrono::{Local, TimeZone};
use rusty_ui::{
    canvas::Rect,
    lang::t,
    menu::{self, Chosen},
    rows::BAD,
    theme::with_opacity,
    ui::{Align, Button, Key, Kind, SMALL, TEXT, Ui},
    window::Win,
};

use crate::{
    app::{Over, PackForm, Place, Rzip, Task, show},
    engine::Format,
    rows::{By, Row},
    size_text,
};

const BAR: f32 = 46.0;
const ACTIONS: f32 = 44.0;
const HEADER: f32 = 30.0;
const STATUS: f32 = 28.0;

impl Rzip {
    pub fn draw_window(&mut self, ui: &mut Ui, win: &mut Win) {
        let mut area = win.area;
        ui.fill(area, 0.0, ui.theme.background);
        if let Some(mut settings) = self.settings.take() {
            let escape = ui.input.key == Some(Key::Escape);
            settings.draw(ui, area);
            let close = Rect::new(area.right() - 46.0, area.y + 14.0, 32.0, 32.0);
            let used = ui.memory.focus.is_some() || ui.memory.again;
            if ui.icon_button("close settings", close, "close") || (escape && !used) {
                ui.memory.again = true;
            } else {
                self.settings = Some(settings);
            }
            win.set_title(t("Settings of rzip", "Nastavení rzipu"));
            return;
        }
        if !self.quick {
            let mut cut = |height: f32| {
                let part = Rect::new(area.x, area.y, area.w, height);
                area.y += height;
                area.h -= height;
                part
            };
            let (bar, actions, header) = (cut(BAR), cut(ACTIONS), cut(HEADER));
            area.h -= STATUS;
            self.draw_status(ui, Rect::new(area.x, area.bottom(), area.w, STATUS));
            self.draw_rows(ui, win, area);
            self.draw_header(ui, header);
            self.draw_actions(ui, win, actions);
            self.draw_bar(ui, win, bar);
        }
        self.draw_job(ui, win.area);
        self.draw_over(ui, win);
        win.set_title(match &self.place {
            _ if self.quick => "rzip".into(),
            Place::Archive(archive) => name_of(&archive.path),
            Place::Folder(folder) => name_of(folder),
        });
    }

    /// Up, the path, the search and the menu.
    fn draw_bar(&mut self, ui: &mut Ui, win: &mut Win, bar: Rect) {
        let button = Rect::new(bar.x + 8.0, bar.y + 7.0, 32.0, 32.0);
        if ui.icon_button("up", button, "to-parent") {
            self.up();
            ui.memory.again = true;
        }
        let menu = Rect::new(bar.right() - 40.0, bar.y + 7.0, 32.0, 32.0);
        if ui.icon_button("menu", menu, "bars") {
            self.over = Some(Over::Menu(self.main_menu((menu.x, menu.bottom() + 4.0))));
            ui.memory.again = true;
        }
        let wide = (bar.w * 0.26).clamp(110.0, 220.0);
        let search = Rect::new(menu.x - wide - 6.0, bar.y + 7.0, wide, 32.0);
        self.draw_search(ui, search);
        let left = button.right() + 6.0;
        let path = Rect::new(left, bar.y + 7.0, search.x - left - 8.0, 32.0);
        match self.path_field.take() {
            Some(text) => self.draw_path_field(ui, win, path, text),
            None => self.draw_path(ui, path),
        }
    }

    fn draw_path(&mut self, ui: &mut Ui, area: Rect) {
        let response = ui.touch("path", area);
        let radius = ui.radius();
        ui.fill(area, radius, ui.theme.control);
        ui.highlight(area, radius, response);
        let inside = Rect::new(area.x + 34.0, area.y, area.w - 42.0, area.h);
        let (icon, before, name) = match &self.place {
            Place::Folder(folder) => {
                let before = folder.parent().map(shorter).unwrap_or_default();
                ("folder", before, name_of(folder))
            }
            Place::Archive(archive) => {
                let inner = archive.inner.trim_end_matches('/');
                let name = match inner.is_empty() {
                    true => name_of(&archive.path),
                    false => format!("{} / {}", name_of(&archive.path), inner.replace('/', " / ")),
                };
                ("archive", String::new(), name)
            }
        };
        ui.icon(
            icon,
            (area.x + 18.0, area.middle().1),
            15.0,
            ui.theme.text_dim,
        );
        // The end of the path matters, so the beginning goes first.
        let before = match before.is_empty() || before.ends_with('/') {
            true => before,
            false => format!("{before}/"),
        };
        let (dim, style) = (ui.dim(TEXT), ui.style(TEXT));
        let wide = ui.text_width(&before, dim);
        let rest = ui.text_width(&name, style);
        let start = match wide + rest < inside.w {
            true => {
                ui.text(inside, Align::Left, dim, &before);
                inside.x + wide
            }
            false => inside.x,
        };
        let place = Rect::new(start, inside.y, inside.right() - start, inside.h);
        ui.text(place, Align::Left, style, &name);
        if response.left() {
            let path = match &self.place {
                Place::Folder(folder) => folder.clone(),
                Place::Archive(archive) => archive.path.clone(),
            };
            self.path_field = Some(path.to_string_lossy().into());
            ui.memory.again = true;
        }
    }

    fn draw_path_field(&mut self, ui: &mut Ui, win: &mut Win, area: Rect, mut text: String) {
        let key = ui.input.key;
        if matches!(key, Some(Key::Escape | Key::Enter)) {
            ui.input.key = None;
        }
        if ui.memory.focus != Some(rusty_ui::ui::id("path field")) && ui.input.press.is_none() {
            ui.focus_field("path field");
        }
        ui.field("path field", area, &mut text, "", false, true);
        let outside = !area.contains(ui.memory.mouse.unwrap_or_default());
        if key == Some(Key::Enter) {
            self.go_to_typed(&text, win);
        } else if key != Some(Key::Escape) && !(ui.input.press.is_some() && outside) {
            self.path_field = Some(text);
            return;
        }
        ui.memory.focus = None;
        ui.memory.again = true;
    }

    fn draw_search(&mut self, ui: &mut Ui, area: Rect) {
        let id = rusty_ui::ui::id("search");
        let mut text = self.search.clone().unwrap_or_default();
        let focused = ui.memory.focus == Some(id);
        // Ctrl+F opened it.
        if self.search.as_ref().is_some_and(String::is_empty) && !focused {
            ui.focus_field("search");
        }
        let mut clear = false;
        match ui.input.key {
            Some(Key::Escape) if focused => clear = true,
            Some(Key::Enter | Key::Down) if focused => {
                ui.input.key = None;
                ui.memory.focus = None;
                ui.memory.again = true;
                self.select(0, false, false);
                if text.is_empty() {
                    self.search = None;
                }
            }
            _ => {}
        }
        let hint = t("Search", "Hledat");
        let changed = ui.field("search", area, &mut text, hint, false, false);
        let button = Rect::new(area.right() - 28.0, area.y + 4.0, 24.0, 24.0);
        if text.is_empty() {
            ui.icon("search", button.middle(), 14.0, ui.theme.text_dim);
        } else if ui.small_icon_button("clear search", button, "close") {
            clear = true;
        }
        if clear {
            self.search = None;
            ui.memory.focus = None;
            ui.memory.again = true;
            self.read_rows();
        } else if changed {
            self.search = Some(text);
            self.read_rows();
            ui.set_scroll("rows", 0.0);
        } else if text.is_empty() && ui.memory.focus != Some(id) {
            self.search = None;
        }
    }

    /// The row of large buttons.
    fn draw_actions(&mut self, ui: &mut Ui, win: &mut Win, area: Rect) {
        let some = !self.selected.is_empty();
        let archive = self.archive();
        let writable = archive.is_some_and(|archive| archive.writable);
        let inside = archive.is_some();
        let archives = self.chosen().iter().any(|row| row.archive);
        let extract = match (inside, some) {
            (true, true) => t("Extract selected", "Rozbalit vybrané"),
            (true, false) => t("Extract all", "Rozbalit vše"),
            _ => t("Extract", "Rozbalit"),
        };
        let mut buttons = vec![
            ("download", extract, "extract", inside || archives),
            (
                "folder",
                t("Extract to…", "Rozbalit do…"),
                "extract_to",
                inside || archives,
            ),
            ("check", t("Test", "Vyzkoušet"), "test", inside || archives),
        ];
        if inside {
            buttons.push((
                "trash",
                t("Remove", "Odstranit"),
                "remove",
                writable && some,
            ));
        } else {
            buttons.insert(0, ("archive", t("Pack", "Zabalit"), "pack", some));
        }
        let mut x = area.x + 10.0;
        // Only the icons, if there is no space for more.
        let style = ui.style(TEXT);
        let widths: Vec<f32> = (buttons.iter())
            .map(|(_, label, ..)| ui.text_width(label, style) + 44.0)
            .collect();
        let labels = widths.iter().sum::<f32>() + 40.0 < area.w;
        for ((icon, label, action, possible), wide) in buttons.into_iter().zip(widths) {
            let wide = if labels { wide } else { 40.0 };
            let place = Rect::new(x, area.y + 3.0, wide, 34.0);
            x += wide + 6.0;
            let main = possible
                && match inside {
                    true => action == "extract",
                    false => action == if archives { "extract" } else { "pack" },
                };
            let radius = ui.radius();
            let fill = if main {
                ui.theme.accent
            } else {
                ui.theme.control
            };
            ui.fill(place, radius, fill);
            let mut color = match (main, possible) {
                (true, _) => ui.theme.on_accent,
                (_, true) => ui.theme.text,
                _ => with_opacity(ui.theme.text, 0.3),
            };
            if possible {
                let response = ui.touch(("action", action), place);
                ui.highlight(place, radius, response);
                if response.left() {
                    self.act(action, win);
                    ui.memory.again = true;
                }
            }
            if !labels {
                ui.icon(icon, place.middle(), 16.0, color);
                continue;
            }
            ui.icon(icon, (place.x + 18.0, place.middle().1), 15.0, color);
            let text = Rect::new(place.x + 31.0, place.y, place.w - 33.0, place.h);
            let mut style = ui.style(TEXT);
            std::mem::swap(&mut style.color, &mut color);
            ui.text(text, Align::Left, style, label);
        }
    }

    /// Name, time, packed size, size.
    fn columns(&self, area: Rect) -> [Rect; 4] {
        let (time, packed, size) = match area.w > 480.0 {
            true => (136.0, 90.0, 90.0),
            false => (0.0, 0.0, 80.0),
        };
        let packed = if self.archive().is_some() {
            packed
        } else {
            0.0
        };
        let mut x = area.x;
        [area.w - time - packed - size, time, packed, size].map(|width| {
            let column = Rect::new(x, area.y, width, area.h);
            x += width;
            column
        })
    }

    fn draw_header(&mut self, ui: &mut Ui, area: Rect) {
        let place = Rect::new(area.x + 8.0, area.y, area.w - 16.0, area.h);
        let columns = self.columns(place);
        let (sorted, backwards) = self.order();
        let labels = [
            (By::Name, t("Name", "Název")),
            (By::Modified, t("Changed", "Změněno")),
            (By::Packed, t("Packed", "Zabaleno")),
            (By::Size, t("Size", "Velikost")),
        ];
        for (index, (by, label)) in labels.into_iter().enumerate() {
            let column = columns[index];
            if column.w < 1.0 {
                continue;
            }
            let response = ui.touch(("column", index), column);
            let button = Rect::new(column.x, column.y + 3.0, column.w - 2.0, column.h - 6.0);
            ui.highlight(button, 4.0, response);
            let style = ui.dim(SMALL);
            let inner = Rect::new(column.x + 10.0, column.y, column.w - 20.0, column.h);
            let align = if index > 1 { Align::Right } else { Align::Left };
            ui.text(inner, align, style, label);
            if sorted == by {
                let width = ui.text_width(label, style);
                let x = match index > 1 {
                    true => inner.right() - width - 12.0,
                    false => inner.x + width + 10.0,
                };
                let icon = if backwards { "down" } else { "up" };
                ui.icon(icon, (x, column.middle().1), 9.0, ui.theme.text_dim);
            }
            if response.left() {
                self.sort_by(by);
                ui.memory.again = true;
            }
        }
        let line = Rect::new(area.x, area.bottom() - 1.0, area.w, 1.0);
        ui.fill(line, 0.0, ui.theme.border);
    }

    fn draw_rows(&mut self, ui: &mut Ui, win: &mut Win, area: Rect) {
        let height = self.values.number("view.row_height").clamp(20.0, 60.0);
        let count = self.rows.len();
        self.fits = ((area.h - 8.0) / height).floor().max(1.0) as usize;
        if std::mem::take(&mut self.follow) {
            let top = 4.0 + self.current as f32 * height;
            ui.scroll_to("rows", area.h, top - 4.0, top + height + 4.0);
        }
        let ground = ui.touch("ground", area);
        let (press, clicks) = (ui.input.press, ui.input.clicks);
        let (ctrl, shift) = (ui.input.ctrl, ui.input.shift);
        let top = ui.begin_scroll("rows", area) + 4.0;
        // Only what can be seen, no matter how many there are.
        let first = ((area.y - top) / height).floor().max(0.0) as usize;
        let last = ((area.bottom() - top) / height).ceil().max(0.0) as usize;
        let mut open = None;
        let mut hit = false;
        for index in first.min(count)..last.min(count) {
            let row = self.rows[index].clone();
            let y = top + index as f32 * height;
            let frame = Rect::new(area.x + 8.0, y + 1.0, area.w - 16.0, height - 2.0);
            let response = ui.touch(("row", index), frame);
            let selected = self.selected.contains(&row.full);
            if response.hovered && press.is_some() {
                hit = true;
                match press {
                    Some(Button::Left) if clicks == 2 && !ctrl && !shift => open = Some(index),
                    Some(Button::Left) => self.select(index, ctrl, shift),
                    Some(Button::Right) => {
                        if !selected {
                            self.select(index, false, false);
                        }
                        let at = ui.memory.mouse.unwrap_or_default();
                        self.over = Some(Over::Menu(self.menu(at)));
                    }
                    _ => {}
                }
                self.follow = false;
                ui.memory.again = true;
            }
            let radius = ui.radius();
            if selected {
                ui.fill(frame, radius, with_opacity(ui.theme.accent, 0.22));
            }
            ui.highlight(frame, radius, response);
            if index == self.current && win.focused && !self.typing {
                ui.outline(frame, radius, with_opacity(ui.theme.accent, 0.7));
            }
            self.draw_row(ui, frame, &row);
        }
        ui.end_scroll(top + 4.0 + count as f32 * height);
        if count == 0 {
            let text = match (&self.search, &self.place) {
                (Some(text), _) if !text.is_empty() => t("Nothing was found", "Nic se nenašlo"),
                (_, Place::Folder(_)) => t("This folder is empty", "Tato složka je prázdná"),
                _ => t("This archive is empty", "Tento archiv je prázdný"),
            };
            let place = Rect::new(area.x + 20.0, area.y + area.h * 0.3, area.w - 40.0, 30.0);
            ui.text(place, Align::Center, ui.dim(TEXT + 1.0), text);
        }
        if !hit && ground.hovered && press.is_some() {
            self.selected.clear();
            if press == Some(Button::Right) {
                let at = ui.memory.mouse.unwrap_or_default();
                self.over = Some(Over::Menu(self.menu(at)));
            }
            ui.memory.again = true;
        }
        if let Some(index) = open {
            self.open_row(index, win);
            ui.memory.release();
            ui.memory.again = true;
        }
    }

    fn draw_row(&mut self, ui: &mut Ui, frame: Rect, row: &Row) {
        let [name, time, packed, size] = self.columns(frame);
        let icon = (frame.h - 6.0).clamp(14.0, 40.0);
        let middle = (name.x + 10.0 + icon / 2.0, frame.middle().1);
        ui.file_icon(&icons(row), row.folder, middle, icon);
        let start = name.x + 20.0 + icon;
        let room = if row.encrypted { 34.0 } else { 10.0 };
        let place = Rect::new(start, name.y, name.right() - start - room, name.h);
        ui.text(place, Align::Left, ui.style(TEXT), &row.name);
        if row.encrypted {
            let at = (name.right() - 18.0, frame.middle().1);
            ui.icon("lock", at, 13.0, ui.theme.text_dim);
        }
        let dim = ui.dim(SMALL + 0.5);
        let inner = |column: Rect| Rect::new(column.x + 10.0, column.y, column.w - 20.0, column.h);
        if time.w > 1.0 {
            ui.text(inner(time), Align::Left, dim, &time_text(row.modified));
        }
        if let Some(bytes) = row.packed.filter(|_| packed.w > 1.0) {
            ui.text(inner(packed), Align::Right, dim, &size_text(bytes));
        }
        if let Some(bytes) = row.size {
            ui.text(inner(size), Align::Right, dim, &size_text(bytes));
        }
    }

    fn draw_status(&mut self, ui: &mut Ui, area: Rect) {
        ui.fill(area, 0.0, ui.theme.frame);
        let place = Rect::new(area.x + 14.0, area.y, area.w - 28.0, area.h);
        if let Some((text, path)) = &self.message {
            ui.text(place, Align::Left, ui.style(SMALL), text);
            if let Some(path) = path {
                let label = t("Show", "Ukázat");
                let x = place.x + ui.text_width(text, ui.style(SMALL)) + 10.0;
                let button = Rect::new(x, area.y + 3.0, 64.0, area.h - 6.0);
                if ui.button("show", button, label, Kind::Normal) {
                    show(match path.is_dir() {
                        true => path,
                        false => path.parent().unwrap_or(path),
                    });
                }
            }
            return;
        }
        let chosen = self.chosen();
        let (rows, mut text) = match chosen.is_empty() {
            true => (self.rows.as_slice(), items(self.rows.len())),
            false => (
                chosen.as_slice(),
                format!("{} {}", chosen.len(), t("selected", "vybráno")),
            ),
        };
        let bytes: u64 = rows.iter().filter_map(|row| row.size).sum();
        if bytes > 0 {
            text += &format!(", {}", size_text(bytes));
        }
        ui.text(place, Align::Left, ui.dim(SMALL), &text);
        if let Place::Archive(archive) = &self.place {
            let all: u64 = archive.items.iter().map(|item| item.size).sum();
            let packed = archive.path.metadata().map_or(0, |data| data.len());
            let part = (packed as f64 / all.max(1) as f64 * 100.0).round();
            let mut text = format!("{} → {}", size_text(all), size_text(packed));
            if all > 0 && part < 1000.0 {
                text += &format!(" ({part} %)");
            }
            ui.text(place, Align::Right, ui.dim(SMALL), &text);
        }
    }

    /// How far the work is.
    fn draw_job(&mut self, ui: &mut Ui, area: Rect) {
        let Some(job) = &self.job else {
            return;
        };
        // Something short doesn't need to flicker by, but nothing else can be
        // done meanwhile.
        if !self.quick && job.started.elapsed() < Duration::from_millis(250) {
            ui.touch("behind the job", area);
            ui.input.key = None;
            return;
        }
        let (title, path) = match &job.task {
            Task::Open(path) => (t("Opening", "Otevírá se"), path),
            Task::Extract { archive, .. } => (t("Extracting", "Rozbaluje se"), archive),
            Task::Test(path) => (t("Testing", "Zkouší se"), path),
            Task::Pack { to, .. } => (t("Packing", "Balí se"), to),
            Task::Change { archive, .. } => (t("Changing", "Mění se"), archive),
            Task::Take { archive, .. } => (t("Extracting", "Rozbaluje se"), archive),
        };
        let place = menu::dialog(ui, area, &format!("{title} {}", name_of(path)), "", 100.0);
        let part = job.progress.part();
        let current = job.progress.current.lock().map(|name| name.clone());
        let line = Rect::new(place.x, place.y + 30.0, place.w, 20.0);
        ui.text(
            line,
            Align::Left,
            ui.dim(SMALL),
            &current.unwrap_or_default(),
        );
        let meter = Rect::new(place.x, place.y + 60.0, place.w, 6.0);
        ui.meter(meter, part, ui.theme.accent);
        let done = job.progress.done.load(Ordering::Relaxed);
        let total = job.progress.total.load(Ordering::Relaxed);
        let seconds = job.started.elapsed().as_secs_f32();
        let left = Rect::new(place.x, place.bottom() - 34.0, place.w - 120.0, 34.0);
        if total > 0 {
            let speed = size_text((done as f32 / seconds.max(0.01)) as u64);
            let mut text = format!("{:.0} %   {speed}/s", part * 100.0);
            if part > 0.03 && seconds > 1.5 {
                let rest = seconds / part * (1.0 - part);
                let left = t("left", "zbývá");
                text += &match rest < 90.0 {
                    true => format!("   {left} {rest:.0} s"),
                    false => format!("   {left} {:.0} min", rest / 60.0),
                };
            }
            ui.text(left, Align::Left, ui.dim(SMALL), &text);
        }
        let cancel = Rect::new(place.right() - 100.0, place.bottom() - 34.0, 100.0, 34.0);
        let escape = ui.input.key.take() == Some(Key::Escape);
        let label = t("Cancel", "Zrušit");
        if ui.button("cancel job", cancel, label, Kind::Normal) || escape {
            job.progress.cancelled.store(true, Ordering::Relaxed);
        }
    }

    // What lies over everything

    fn draw_over(&mut self, ui: &mut Ui, win: &mut Win) {
        let area = win.area;
        let cancel = t("Cancel", "Zrušit");
        match self.over.take() {
            None => return,
            Some(Over::Menu(mut menu)) => match menu.draw(ui, area) {
                Chosen::Open => self.over = Some(Over::Menu(menu)),
                Chosen::Closed => ui.memory.again = true,
                Chosen::Action(action) => {
                    self.act(action, win);
                    ui.memory.again = true;
                }
            },
            Some(Over::Problem(text)) => {
                let title = t("That didn't work", "To se nepovedlo");
                let answer = menu::question(ui, area, title, &text, &["OK"], false);
                if answer.is_none() {
                    self.over = Some(Over::Problem(text));
                }
            }
            Some(Over::Target(mut text)) => {
                let title = t("Extract to this folder", "Rozbalit do této složky");
                let extract = t("Extract", "Rozbalit");
                match menu::ask_text(ui, area, title, &mut text, extract, cancel) {
                    None => self.over = Some(Over::Target(text)),
                    Some(Some(text)) if !text.trim().is_empty() => {
                        let home = std::env::var("HOME").unwrap_or_default();
                        let text = match text.strip_prefix('~') {
                            Some(rest) => format!("{home}{rest}"),
                            None => text,
                        };
                        let target = self.folder().join(text);
                        self.extract(Some(target), win);
                    }
                    Some(_) => {}
                }
            }
            Some(Over::Remove(names)) => {
                let title = t("Remove from the archive?", "Odstranit z archivu?");
                let text = match names.as_slice() {
                    [one] => one.clone(),
                    several => items(several.len()),
                };
                let remove = t("Remove", "Odstranit");
                match menu::question(ui, area, title, &text, &[remove, cancel], true) {
                    None => self.over = Some(Over::Remove(names)),
                    Some(0) => {
                        if let Some(archive) = self.archive() {
                            let task = Task::Change {
                                archive: archive.path.clone(),
                                add: Vec::new(),
                                remove: names,
                            };
                            self.start(task, self.password(), win);
                        }
                    }
                    Some(_) => {}
                }
            }
            Some(Over::Password { text, wrong, then }) => {
                self.draw_password(ui, win, text, wrong, then);
            }
            Some(Over::Pack(form)) => self.draw_pack(ui, win, form),
        }
        // A window for only one job has nothing else to show.
        if self.quick && self.over.is_none() && self.job.is_none() {
            win.close();
        }
    }

    fn draw_password(
        &mut self,
        ui: &mut Ui,
        win: &mut Win,
        mut text: String,
        wrong: bool,
        then: Task,
    ) {
        let title = match wrong {
            true => t(
                "Wrong password, please try again",
                "Špatné heslo, zkuste to znovu",
            ),
            false => t(
                "This archive needs a password",
                "Tento archiv potřebuje heslo",
            ),
        };
        let place = menu::dialog(ui, win.area, title, "", 92.0);
        let key = ui.input.key;
        if matches!(key, Some(Key::Escape | Key::Enter)) {
            ui.input.key = None;
        }
        let field = Rect::new(place.x, place.bottom() - 84.0, place.w, 34.0);
        ui.field("password", field, &mut text, "", true, true);
        let (ok, cancel) = buttons(ui, place, t("Continue", "Pokračovat"));
        if cancel || key == Some(Key::Escape) {
            ui.memory.focus = None;
            ui.memory.again = true;
        } else if (ok || key == Some(Key::Enter)) && !text.is_empty() {
            ui.memory.focus = None;
            self.start(then, Some(text), win);
        } else {
            self.over = Some(Over::Password { text, wrong, then });
        }
    }

    fn draw_pack(&mut self, ui: &mut Ui, win: &mut Win, mut form: PackForm) {
        let title = match form.files.as_slice() {
            [one] => format!("{} {}", t("Pack", "Zabalit"), name_of(one)),
            files => format!("{} {}", t("Pack", "Zabalit"), items(files.len())),
        };
        let formats = form.formats();
        // The ones that are used most get a button, the others a list below.
        let format = formats[form.format.min(formats.len() - 1)].1;
        let secret = matches!(format, Format::Zip | Format::SevenZip);
        let lines = formats.len().div_ceil(5) as f32;
        let place = menu::dialog(ui, win.area, &title, "", 190.0 + lines * 36.0);
        let key = ui.input.key;
        if matches!(key, Some(Key::Escape | Key::Enter)) {
            ui.input.key = None;
        }
        let mut y = place.y + 34.0;
        let ending = format!(".{}", formats[form.format.min(formats.len() - 1)].0);
        let room = ui.text_width(&ending, ui.dim(TEXT)) + 12.0;
        let field = Rect::new(place.x, y, place.w - room, 34.0);
        if !std::mem::replace(&mut form.shown, true) {
            // So that typing replaces the suggestion.
            ui.focus_field("pack name");
        }
        let typing = ui.memory.focus == Some(rusty_ui::ui::id("pack password"));
        ui.field(
            "pack name",
            field,
            &mut form.name,
            t("Name", "Jméno"),
            false,
            !typing,
        );
        let end = Rect::new(field.right() + 8.0, y, room, 34.0);
        ui.text(end, Align::Left, ui.dim(TEXT), &ending);
        y += 44.0;
        let width = (place.w + 6.0) / 5.0;
        for (index, (end, _)) in formats.iter().enumerate() {
            let (column, line) = ((index % 5) as f32, (index / 5) as f32);
            let button = Rect::new(place.x + column * width, y + line * 36.0, width - 6.0, 30.0);
            let kind = match index == form.format {
                true => Kind::Accent,
                false => Kind::Normal,
            };
            if ui.button(("format", index), button, end, kind) {
                form.format = index;
                form.problem.clear();
                ui.memory.again = true;
            }
        }
        y += lines * 36.0 + 6.0;
        let label = Rect::new(place.x, y, place.w * 0.4, 28.0);
        let level = form.level.round();
        let hint = match level as u32 {
            1..=3 => t("fast", "rychlé"),
            4..=6 => t("balanced", "vyvážené"),
            _ => t("small", "malé"),
        };
        let text = format!("{} {level} – {hint}", t("Level", "Stupeň"));
        ui.text(label, Align::Left, ui.style(TEXT), &text);
        let slider = Rect::new(label.right(), y, place.w * 0.6, 28.0);
        let mut value = (form.level - 1.0) / 8.0;
        if ui.slider("level", slider, &mut value) {
            form.level = (value * 8.0).round() + 1.0;
        }
        y += 36.0;
        let field = Rect::new(place.x, y, place.w, 34.0);
        if secret {
            let hint = t("Password, if you want one", "Heslo, pokud ho chcete");
            ui.field(
                "pack password",
                field,
                &mut form.password,
                hint,
                true,
                false,
            );
        } else {
            let text = t(
                "Only zip and 7z can have a password.",
                "Heslo umí jen zip a 7z.",
            );
            ui.text(field, Align::Left, ui.dim(SMALL), text);
        }
        if !form.problem.is_empty() {
            let line = Rect::new(place.x, place.bottom() - 34.0, place.w - 210.0, 34.0);
            let mut style = ui.style(SMALL);
            style.color = BAD;
            for (index, text) in ui.lines(&form.problem, style, line.w, 2).iter().enumerate() {
                let line = Rect::new(line.x, line.y + 2.0 + index as f32 * 15.0, line.w, 15.0);
                ui.text(line, Align::Left, style, text);
            }
        }
        let (ok, cancel) = buttons(ui, place, t("Pack", "Zabalit"));
        if cancel || key == Some(Key::Escape) {
            ui.memory.focus = None;
        } else if ok || key == Some(Key::Enter) {
            ui.memory.focus = None;
            self.over = self.pack(form, win).map(Over::Pack);
        } else {
            self.over = Some(Over::Pack(form));
            return;
        }
        ui.memory.again = true;
    }
}

/// The two buttons at the bottom of a dialog: whether the first or "Cancel" was
/// clicked.
fn buttons(ui: &mut Ui, place: Rect, label: &str) -> (bool, bool) {
    let mut x = place.right();
    let mut used = [false; 2];
    for (index, label) in [t("Cancel", "Zrušit"), label].iter().enumerate() {
        let width = ui.text_width(label, ui.style(TEXT)) + 36.0;
        x -= width;
        let area = Rect::new(x, place.bottom() - 34.0, width, 34.0);
        let kind = if index == 1 {
            Kind::Accent
        } else {
            Kind::Normal
        };
        used[index] = ui.button(("dialog button", index), area, label, kind);
        x -= 10.0;
    }
    (used[1], used[0])
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "/".into(), |name| name.to_string_lossy().into())
}

/// With "~" for the own folder.
fn shorter(path: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Ok(rest) if !home.is_empty() && rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) if !home.is_empty() => format!("~/{}", rest.display()),
        _ => path.display().to_string(),
    }
}

fn time_text(seconds: i64) -> String {
    let time = Local.timestamp_opt(seconds, 0).earliest();
    let Some(time) = time.filter(|_| seconds > 0) else {
        return String::new();
    };
    let form = match rusty_ui::lang::is_czech() {
        true => "%-d. %-m. %Y %H:%M",
        false => "%Y-%m-%d %H:%M",
    };
    time.format(form).to_string()
}

/// Names of icons that would fit, the best first.
fn icons(row: &Row) -> Vec<String> {
    if row.folder {
        return vec!["folder".into()];
    }
    if row.archive || crate::rows::is_archive(&row.name) {
        return ["application-zip", "package-x-generic"]
            .map(String::from)
            .into();
    }
    let end = row.name.rsplit_once('.').map(|(_, end)| end.to_lowercase());
    let names: &[&str] = match end.unwrap_or_default().as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "avif" | "bmp" | "tif" | "tiff"
        | "ico" | "heic" => &["image-x-generic"],
        "mp3" | "ogg" | "opus" | "flac" | "wav" | "m4a" => &["audio-x-generic"],
        "mp4" | "mkv" | "webm" | "avi" | "mov" => &["video-x-generic"],
        "pdf" => &["application-pdf"],
        "html" | "htm" => &["text-html"],
        "doc" | "docx" | "odt" | "rtf" => &["x-office-document"],
        "xls" | "xlsx" | "ods" | "csv" => &["x-office-spreadsheet"],
        "ppt" | "pptx" | "odp" => &["x-office-presentation"],
        "ttf" | "otf" | "woff" | "woff2" => &["font-x-generic"],
        "exe" | "dll" | "so" | "bin" => &["application-x-executable"],
        "sh" | "py" | "rs" | "js" | "ts" | "c" | "cpp" | "h" | "java" | "go" | "css" | "json"
        | "toml" | "xml" | "yaml" | "yml" => &["text-x-script"],
        _ => &["text-plain"],
    };
    let names = names.iter().map(|name| name.to_string());
    names.chain(["text-x-generic".to_string()]).collect()
}

fn items(count: usize) -> String {
    match count {
        1 => t("1 item", "1 položka").into(),
        2..=4 => format!("{count} {}", t("items", "položky")),
        _ => format!("{count} {}", t("items", "položek")),
    }
}
