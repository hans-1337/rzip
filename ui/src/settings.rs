// SPDX-License-Identifier: GPL-3.0-only

//! The settings page of an app, made from its description. See
//! `app_settings.rs`.

use std::collections::HashMap;

use crate::{
    app_settings::{AppSettings, ConfigFile, Kind, Row, Text},
    canvas::Rect,
    files::config_home,
    lang::t,
    rows::Rows,
    theme::{ACCENTS, parse},
    ui::{Align, Key, SMALL, Ui, id},
};

/// Wide windows show the pages on the left.
const SIDE: f32 = 200.0;

pub struct SettingsPage {
    app: AppSettings,
    page: usize,
    /// What is typed, by the field.
    texts: HashMap<u64, String>,
}

impl SettingsPage {
    pub fn new(app: AppSettings) -> Self {
        SettingsPage {
            app,
            page: 0,
            texts: HashMap::new(),
        }
    }

    pub fn open(&mut self, page: usize) {
        self.page = page.min(self.app.pages.len().saturating_sub(1));
        self.texts.clear();
    }

    /// Changes go into the config file right away.
    pub fn draw(&mut self, ui: &mut Ui, area: Rect) {
        ui.fill(area, 0.0, ui.theme.background);
        let wide = area.w > 620.0;
        let mut content = area;
        if wide {
            let side = Rect::new(area.x, area.y, SIDE, area.h);
            ui.fill(side, 0.0, ui.theme.frame);
            for (index, page) in self.app.pages.iter().enumerate() {
                let y = area.y + 14.0 + index as f32 * 38.0;
                let line = Rect::new(area.x + 10.0, y, SIDE - 20.0, 34.0);
                let name = page.name.get();
                let selected = index == self.page;
                if (ui.line(("settings page", index), line, None, name, selected)).left() {
                    self.page = index;
                    self.texts.clear();
                    ui.memory.scroll_to_top();
                    ui.memory.again = true;
                }
            }
            content.x += SIDE;
            content.w -= SIDE;
        }
        let mut top = ui.begin_scroll(("settings", self.page), content);
        let width = (content.w - 48.0).min(720.0);
        let x = content.x + (content.w - width) / 2.0;
        if !wide {
            let names: Vec<&str> = self.app.pages.iter().map(|page| page.name.get()).collect();
            let choices = Rect::new(x, top + 14.0, width, 34.0);
            ui.choices("settings pages", choices, &names, &mut self.page);
            top += 48.0;
        }
        let Some(page) = self.app.pages.get(self.page).cloned() else {
            return ui.end_scroll(top);
        };
        let title = Rect::new(x + 2.0, top + 16.0, width, 34.0);
        ui.text(title, Align::Left, ui.bold(20.0), page.name.get());
        let mut rows = Rows::new(self.page, x, width, top + 62.0);

        let mut file = ConfigFile::at(config_home().join(&self.app.config));
        if file.is_broken() {
            let text = t(
                "This file has a mistake, so nothing can be changed here:",
                "V tomto souboru je chyba, proto tu nejde nic měnit:",
            );
            rows.problem(ui, &format!("{text} {}", file.path().display()));
        } else {
            for (index, row) in page.rows.iter().enumerate() {
                self.row(ui, &mut rows, &mut file, index, row);
            }
            rows.close(ui);
            let used = t("Everything is saved in", "Všechno se ukládá do");
            let used = format!("{used} {}", file.path().display());
            rows.y += ui.paragraph(x + 2.0, rows.y, width, ui.dim(SMALL), &used);
        }
        ui.end_scroll(rows.y + 24.0);
    }

    fn row(
        &mut self,
        ui: &mut Ui,
        rows: &mut Rows,
        file: &mut ConfigFile,
        index: usize,
        row: &Row,
    ) {
        let (name, help) = (row.name.get(), row.help.get());
        match row.kind {
            Kind::Title => rows.title(ui, name),
            Kind::Text => rows.text(ui, name),
            Kind::Switch => {
                let mut on = file.is_on(row);
                if rows.switch(ui, name, help, &mut on) {
                    file.set(&row.key, on.into());
                }
            }
            Kind::Slider => {
                let step = if row.step > 0.0 { row.step } else { 1.0 };
                let old = file.number(row);
                let mut value = old;
                rows.slider(ui, name, (row.from, row.to), step, &mut value);
                if value != old {
                    // Whole numbers stay whole, others get no long tail.
                    file.set(
                        &row.key,
                        match step.fract() == 0.0 {
                            true => (value.round() as i64).into(),
                            false => ((value as f64 * 100.0).round() / 100.0).into(),
                        },
                    );
                    ui.memory.again = true;
                }
            }
            Kind::Choice | Kind::List => {
                let current = file.text(row);
                let mut chosen = (row.values.iter())
                    .position(|value| *value == current)
                    .unwrap_or(usize::MAX);
                let labels: Vec<String> = (row.values.iter().enumerate())
                    .map(|(index, value)| {
                        let label = row.labels.get(index).map_or("", Text::get);
                        if label.is_empty() { value } else { label }.to_string()
                    })
                    .collect();
                let changed = if row.kind == Kind::List {
                    rows.select_with(ui, name, help, &labels, &mut chosen)
                } else {
                    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
                    rows.choices(ui, name, help, &labels, &mut chosen)
                };
                if changed && let Some(value) = row.values.get(chosen) {
                    file.set(&row.key, value.clone().into());
                    ui.memory.again = true;
                }
            }
            Kind::Input => {
                let field = id(("field", name, ""));
                let mut text = self.typed(ui, field, || file.text(row));
                if rows.input(ui, name, help, "", &mut text, false) {
                    // A number stays a number.
                    let number = row.default.as_ref().is_some_and(|value| value.is_integer());
                    match text.trim().parse::<i64>() {
                        Ok(value) if number => file.set(&row.key, value.into()),
                        _ if number => {}
                        _ => file.set(&row.key, text.clone().into()),
                    }
                }
                self.texts.insert(field, text);
            }
            Kind::Color => self.color(ui, rows, file, index, row),
            Kind::Keys => {
                if let Some(keys) = rows.keys(ui, index, name, help, &file.text(row)) {
                    file.set(&row.key, keys.into());
                    ui.memory.again = true;
                }
            }
        }
    }

    fn color(
        &mut self,
        ui: &mut Ui,
        rows: &mut Rows,
        file: &mut ConfigFile,
        index: usize,
        row: &Row,
    ) {
        let current = file.text(row);
        let area = rows.row(ui, row.name.get(), row.help.get(), 392.0);
        let mut chosen = None;
        for (place, accent) in ACCENTS.iter().enumerate() {
            let circle = Rect::new(
                area.x + place as f32 * 28.0,
                area.middle().1 - 11.0,
                22.0,
                22.0,
            );
            // They would be below the text field in a small window.
            if circle.right() > area.right() - 108.0 {
                break;
            }
            let selected = current == *accent;
            let response = ui.touch(("color", index, place), circle);
            ui.fill(circle, 11.0, parse(accent).unwrap_or([0; 4]));
            if selected {
                ui.ring(circle.inset(-3.0), 14.0, 2.0, ui.theme.text);
            } else if response.hovered {
                ui.ring(circle.inset(-3.0), 14.0, 1.0, ui.theme.text_dim);
            }
            if response.left() {
                // A second click goes back to that of the desktop.
                chosen = Some(if selected { "" } else { *accent }.to_string());
            }
        }
        let field = Rect::new(area.right() - 104.0, area.middle().1 - 15.0, 104.0, 30.0);
        let name = ("color text", index);
        let mut text = self.typed(ui, id(name), || current.clone());
        let hint = t("automatic", "automaticky");
        if ui.field(name, field, &mut text, hint, false, false)
            && (text.is_empty() || parse(&text).is_some())
        {
            chosen = Some(text.clone());
        }
        self.texts.insert(id(name), text);
        if let Some(chosen) = chosen {
            file.set(&row.key, chosen.into());
            ui.memory.again = true;
        }
    }

    /// What is being typed, or else what is in the file.
    fn typed(&self, ui: &Ui, field: u64, saved: impl Fn() -> String) -> String {
        let focused = ui.memory.focus == Some(field) && ui.input.key != Some(Key::Escape);
        let typed = self.texts.get(&field).filter(|_| focused);
        typed.cloned().unwrap_or_else(saved)
    }
}
