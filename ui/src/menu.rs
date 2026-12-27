// SPDX-License-Identifier: GPL-3.0-only

//! Menus and questions that lie over the content of a window. All of them can be
//! used with the keyboard: arrows, Enter and Escape.
//!
//! Draw them last, so they are on top.

use crate::{
    canvas::Rect,
    rows::BAD,
    ui::{Align, Button, Key, Kind, SMALL, TEXT, Ui},
};

pub struct Item<T> {
    pub icon: &'static str,
    pub label: String,
    /// The keys that do the same, only shown.
    pub keys: String,
    /// `None` makes a line between two groups.
    pub action: Option<T>,
}

impl<T> Item<T> {
    pub fn new(icon: &'static str, label: &str, action: T) -> Self {
        Item {
            icon,
            label: label.into(),
            keys: String::new(),
            action: Some(action),
        }
    }

    pub fn keys(mut self, keys: &str) -> Self {
        self.keys = readable(keys);
        self
    }

    pub fn line() -> Self {
        Item {
            icon: "",
            label: String::new(),
            keys: String::new(),
            action: None,
        }
    }
}

pub struct Menu<T> {
    at: (f32, f32),
    items: Vec<Item<T>>,
    /// The one that the keyboard is on.
    selected: Option<usize>,
}

pub enum Chosen<T> {
    /// Nothing yet.
    Open,
    Closed,
    Action(T),
}

const LINE: f32 = 32.0;

impl<T: Clone> Menu<T> {
    pub fn new(at: (f32, f32), items: Vec<Item<T>>) -> Self {
        Menu {
            at,
            items,
            selected: None,
        }
    }

    /// Selects the first line, for a menu that was opened with the keyboard.
    pub fn with_keyboard(mut self) -> Self {
        self.selected = self.items.iter().position(|item| item.action.is_some());
        self
    }

    /// Stays inside of `area`.
    pub fn draw(&mut self, ui: &mut Ui, area: Rect) -> Chosen<T> {
        // Clicks somewhere else only close it.
        ui.touch("outside of the menu", area);
        let mut width: f32 = 160.0;
        for item in &self.items {
            let keys = match item.keys.is_empty() {
                true => 0.0,
                false => ui.text_width(&item.keys, ui.dim(SMALL)) + 28.0,
            };
            width = width.max(ui.text_width(&item.label, ui.style(TEXT)) + keys + 64.0);
        }
        let heights = |item: &Item<T>| if item.action.is_some() { LINE } else { 9.0 };
        let height = self.items.iter().map(heights).sum::<f32>() + 8.0;
        let x = self.at.0.min(area.right() - width - 6.0).max(area.x + 6.0);
        let y = match self.at.1 + height > area.bottom() - 6.0 {
            // It opens upwards if there is no space below.
            true => (self.at.1 - height).max(area.y + 6.0),
            false => self.at.1,
        };
        let frame = Rect::new(x.round(), y.round(), width.round(), height);
        shadow(ui, frame);
        ui.touch("menu", frame);

        let count = self.items.len();
        let next = |from: usize, step: usize| {
            (1..=count)
                .map(|distance| (from + distance * step) % count)
                .find(|index| self.items[*index].action.is_some())
        };
        match ui.input.key.take() {
            Some(Key::Escape) => return Chosen::Closed,
            Some(Key::Down | Key::Tab) if count > 0 => {
                self.selected = next(self.selected.unwrap_or(count - 1), 1);
            }
            Some(Key::Up) if count > 0 => {
                self.selected = next(self.selected.unwrap_or(0), count - 1);
            }
            Some(Key::Enter) => {
                let item = self.selected.and_then(|index| self.items.get(index));
                if let Some(action) = item.and_then(|item| item.action.clone()) {
                    return Chosen::Action(action);
                }
            }
            _ => {}
        }
        ui.input.text.clear();
        ui.input.shortcut = None;

        // All labels start at the same place, also those without an icon.
        let any_icon = self.items.iter().any(|item| !item.icon.is_empty());
        let mut y = frame.y + 4.0;
        let mut chosen = Chosen::Open;
        for (index, item) in self.items.iter().enumerate() {
            let Some(action) = &item.action else {
                let line = Rect::new(frame.x + 10.0, y + 4.0, frame.w - 20.0, 1.0);
                ui.fill(line, 0.0, ui.theme.border);
                y += 9.0;
                continue;
            };
            let line = Rect::new(frame.x + 4.0, y, frame.w - 8.0, LINE);
            let icon = match item.icon {
                "" if any_icon => Some("none"),
                "" => None,
                icon => Some(icon),
            };
            let selected = self.selected == Some(index);
            if selected {
                ui.fill(line, ui.radius(), ui.theme.hover);
            }
            if ui
                .line(("menu", index), line, icon, &item.label, false)
                .left()
            {
                chosen = Chosen::Action(action.clone());
            }
            let keys = Rect::new(line.x, line.y, line.w - 12.0, line.h);
            ui.text(keys, Align::Right, ui.dim(SMALL), &item.keys);
            y += LINE;
        }
        let outside = (ui.memory.mouse).is_some_and(|mouse| !frame.contains(mouse));
        if ui.input.press.is_some() && outside {
            return Chosen::Closed;
        }
        chosen
    }
}

/// The background of something that floats over the rest.
pub fn shadow(ui: &mut Ui, area: Rect) {
    let radius = ui.theme.corners;
    for (size, dark) in [(8.0, 8), (5.0, 14), (2.0, 24)] {
        let shadow = Rect::new(
            area.x - size,
            area.y - size + 3.0,
            area.w + 2.0 * size,
            area.h + 2.0 * size,
        );
        ui.fill(shadow, radius + size, [0, 0, 0, dark]);
    }
    let color = ui.theme.card;
    ui.fill(area, radius, color);
    ui.outline(area, radius, ui.theme.border);
}

/// A question in the middle of the window. Returns the button that was used,
/// and the last one for Escape. `dangerous` makes the first one red.
pub fn question(
    ui: &mut Ui,
    area: Rect,
    title: &str,
    text: &str,
    buttons: &[&str],
    dangerous: bool,
) -> Option<usize> {
    let place = dialog(ui, area, title, text, 56.0);
    let selected = ui.memory_number("question") as usize % buttons.len().max(1);
    let last = buttons.len() - 1;
    match ui.input.key.take() {
        Some(Key::Escape) => return done(ui, last),
        Some(Key::Enter) => return done(ui, selected),
        Some(Key::Left) => ui.remember_number("question", selected.saturating_sub(1) as f32),
        Some(Key::Right | Key::Tab) => {
            ui.remember_number("question", ((selected + 1) % buttons.len()) as f32);
        }
        _ => {}
    }
    let mut x = place.right();
    let mut used = None;
    for (index, label) in buttons.iter().enumerate().rev() {
        let width = ui.text_width(label, ui.style(TEXT)) + 36.0;
        x -= width;
        let button = Rect::new(x, place.bottom() - 34.0, width, 34.0);
        let kind = if index == 0 {
            Kind::Accent
        } else {
            Kind::Normal
        };
        if index == 0 && dangerous {
            let accent = std::mem::replace(&mut ui.theme.accent, BAD);
            let text = std::mem::replace(&mut ui.theme.on_accent, [255; 4]);
            if ui.button(("answer", index), button, label, kind) {
                used = Some(index);
            }
            ui.theme.accent = accent;
            ui.theme.on_accent = text;
        } else if ui.button(("answer", index), button, label, kind) {
            used = Some(index);
        }
        if index == selected {
            ui.ring(
                button.inset(-3.0),
                ui.radius() + 3.0,
                1.0,
                ui.theme.text_dim,
            );
        }
        x -= 10.0;
    }
    used.and_then(|used| done(ui, used))
}

fn done(ui: &mut Ui, button: usize) -> Option<usize> {
    ui.remember_number("question", 0.0);
    ui.memory.again = true;
    Some(button)
}

/// Asks for a text, such as a new name. `Some(None)` means that it was closed.
pub fn ask_text(
    ui: &mut Ui,
    area: Rect,
    title: &str,
    text: &mut String,
    button: &str,
    cancel: &str,
) -> Option<Option<String>> {
    let place = dialog(ui, area, title, "", 92.0);
    let key = ui.input.key;
    if matches!(key, Some(Key::Escape | Key::Enter)) {
        ui.input.key = None;
    }
    let field = Rect::new(place.x, place.bottom() - 84.0, place.w, 34.0);
    ui.field("asked text", field, text, "", false, true);
    let mut x = place.right();
    let mut answer = match key {
        Some(Key::Escape) => Some(None),
        Some(Key::Enter) => Some(Some(text.clone())),
        _ => None,
    };
    for (index, label) in [cancel, button].iter().enumerate() {
        let width = ui.text_width(label, ui.style(TEXT)) + 36.0;
        x -= width;
        let area = Rect::new(x, place.bottom() - 34.0, width, 34.0);
        let kind = if index == 1 {
            Kind::Accent
        } else {
            Kind::Normal
        };
        if ui.button(("asked", index), area, label, kind) {
            answer = Some((index == 1).then(|| text.clone()));
        }
        x -= 10.0;
    }
    if answer.is_some() {
        ui.memory.focus = None;
        ui.memory.again = true;
    }
    answer
}

/// Makes everything else darker. Returns the place for the content, below which
/// `more` pixels are free.
pub fn dialog(ui: &mut Ui, area: Rect, title: &str, text: &str, more: f32) -> Rect {
    ui.touch("behind the question", area);
    ui.fill(area, 0.0, [0, 0, 0, 90]);
    let width = (area.w - 40.0).min(420.0);
    let inner = width - 48.0;
    let lines = ui.lines(text, ui.style(TEXT), inner, 12);
    let height = 24.0 + 30.0 + lines.len() as f32 * 20.0 + more + 20.0;
    let x = area.x + (area.w - width) / 2.0;
    let y = area.y + ((area.h - height) * 0.4).max(0.0);
    let frame = Rect::new(x.round(), y.round(), width, height.round());
    shadow(ui, frame);
    ui.touch("question", frame);
    let place = Rect::new(frame.x + 24.0, frame.y + 22.0, inner, frame.h - 44.0);
    let line = Rect::new(place.x, place.y, inner, 24.0);
    ui.text(line, Align::Left, ui.bold(15.0), title);
    for (index, line) in lines.iter().enumerate() {
        let y = place.y + 32.0 + index as f32 * 20.0;
        let color = ui.dim(TEXT);
        ui.text(Rect::new(place.x, y, inner, 20.0), Align::Left, color, line);
    }
    place
}

/// Whether the right mouse button was pressed on something, or the menu key.
pub fn wants_menu(ui: &Ui, area: Rect) -> Option<(f32, f32)> {
    let mouse = ui.memory.mouse.filter(|mouse| area.contains(*mouse));
    mouse.filter(|_| ui.input.press == Some(Button::Right))
}

/// "Ctrl+comma" as it is written on the key: "Ctrl+,".
pub fn readable(keys: &str) -> String {
    let (held, last) = match keys.rsplit_once('+') {
        Some((held, last)) => (format!("{held}+"), last),
        None => (String::new(), keys),
    };
    let last = match last {
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "backslash" => "\\",
        "plus" => "+",
        "minus" => "-",
        "equal" => "=",
        "grave" => "`",
        "Page_Up" => "PgUp",
        "Page_Down" => "PgDn",
        "Return" => "Enter",
        last => last,
    };
    format!("{held}{last}")
}
