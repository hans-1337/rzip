// SPDX-License-Identifier: GPL-3.0-only

//! The settings of an app, described in a small file.
//!
//! The app makes its own settings page from it. The Settings of Rusty Desktop
//! read the same file from /usr/share/rusty-desktop/apps and show it as well, so
//! both always have the same settings. For example `rex.toml`:
//!
//! ```toml
//! command = "rex"                 # only shown if this is installed
//! name = "rex"
//! icon = "terminal"               # one of the line icons
//! config = "rex/config.toml"      # below ~/.config
//!
//! [[pages]]
//! name = ["Personalization", "Přizpůsobení"]     # English, Czech
//!
//! [[pages.rows]]
//! kind = "slider"
//! key = "look.font_size"          # the name in the config file
//! name = ["Font size", "Velikost písma"]
//! default = 13
//! from = 6
//! to = 32
//! step = 1
//! ```
//!
//! The kinds of rows are in `Kind`. A change goes into the config file right
//! away, everything else in it stays as it was.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use toml::{Table, Value};

use crate::{
    files::{config_home, write},
    lang::is_czech,
    look::{Look, Own},
};

/// The same text in English and in Czech. One for both is enough, too.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Text {
    #[default]
    None,
    One(String),
    Both(Vec<String>),
}

impl Text {
    pub fn get(&self) -> &str {
        match self {
            Text::None => "",
            Text::One(text) => text,
            Text::Both(texts) => {
                let czech = texts.get(1).filter(|_| is_czech());
                czech.or(texts.first()).map_or("", String::as_str)
            }
        }
    }

    /// In both languages, for searching.
    pub fn all(&self) -> Vec<&str> {
        match self {
            Text::None => Vec::new(),
            Text::One(text) => vec![text],
            Text::Both(texts) => texts.iter().map(String::as_str).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct AppSettings {
    pub command: String,
    pub name: String,
    #[serde(default)]
    pub icon: String,
    pub config: String,
    #[serde(default)]
    pub pages: Vec<Page>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Page {
    pub name: Text,
    #[serde(default)]
    pub rows: Vec<Row>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Row {
    pub kind: Kind,
    /// Like "look.font_size": the part of the file, and the name in it.
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub name: Text,
    #[serde(default)]
    pub help: Text,
    /// What the app does without this setting.
    pub default: Option<Value>,
    /// For a slider.
    #[serde(default)]
    pub from: f32,
    #[serde(default)]
    pub to: f32,
    #[serde(default)]
    pub step: f32,
    /// What can be chosen, as it is in the file, and how it is called.
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub labels: Vec<Text>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Starts a new group of rows.
    Title,
    /// An explanation.
    Text,
    Switch,
    Slider,
    /// A few choices next to each other.
    Choice,
    /// Many choices, in a list that opens.
    List,
    /// Something to type in.
    Input,
    /// Like "#4cc2ff". Empty means: like the desktop.
    Color,
    /// A keyboard shortcut like "Ctrl+Shift+T".
    Keys,
}

/// Reads a description. They are a part of the program, so mistakes in them show
/// up in its tests.
pub fn read(text: &str) -> Result<AppSettings, toml::de::Error> {
    toml::from_str(text)
}

/// All settings as they are now: from the file of the user, or else the default
/// in the description. That's why the description has to know every setting.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Values(HashMap<String, Value>);

impl Values {
    pub fn read(app: &AppSettings) -> Self {
        let file = ConfigFile::at(config_home().join(&app.config));
        if file.is_broken() {
            eprintln!("{} has a mistake, so it isn't used", file.path().display());
        }
        Self::new(app, &file)
    }

    fn new(app: &AppSettings, file: &ConfigFile) -> Self {
        let rows = app.pages.iter().flat_map(|page| &page.rows);
        let values = rows.filter_map(|row| {
            let same_kind = |value: &Value| match &row.default {
                Some(Value::Float(_) | Value::Integer(_)) => value.is_integer() || value.is_float(),
                Some(default) => default.same_type(value),
                None => true,
            };
            let own = file.get(&row.key).filter(|value| same_kind(value));
            Some((row.key.clone(), own.or(row.default.as_ref())?.clone()))
        });
        Values(values.collect())
    }

    fn get(&self, key: &str) -> Option<&Value> {
        let value = self.0.get(key);
        debug_assert!(value.is_some(), "{key} isn't in the description");
        value
    }

    /// The keys for an action, for menus. Not every action has some.
    pub fn keys(&self, action: &str) -> &str {
        let value = self.0.get(&format!("keys.{action}"));
        value.and_then(Value::as_str).unwrap_or("")
    }

    pub fn on(&self, key: &str) -> bool {
        self.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn number(&self, key: &str) -> f32 {
        match self.get(key) {
            Some(Value::Float(number)) => *number as f32,
            Some(Value::Integer(number)) => *number as f32,
            _ => 0.0,
        }
    }

    pub fn text(&self, key: &str) -> &str {
        self.get(key).and_then(Value::as_str).unwrap_or("")
    }

    /// The name of the setting below `keys` with this shortcut: "new_tab" for
    /// "keys.new_tab".
    pub fn action(&self, shortcut: &str) -> Option<&str> {
        if shortcut.is_empty() {
            return None;
        }
        let mut keys = self.0.iter();
        let (key, _) =
            keys.find(|(key, value)| key.starts_with("keys.") && value.as_str() == Some(shortcut))?;
        key.strip_prefix("keys.")
    }

    /// The colors, the font and the language.
    pub fn look(&self) -> Look {
        let text = |key: &str| {
            let value = self.0.get(key).and_then(Value::as_str);
            value.unwrap_or_default().to_string()
        };
        Look::read(&Own {
            theme: text("look.theme"),
            accent: text("look.accent"),
            font: text("look.font"),
            language: text("look.language"),
        })
    }
}

/// The config file of an app. Changes single settings, the others stay.
pub struct ConfigFile {
    path: PathBuf,
    /// `None` if there is a mistake in it. Then it is better not to touch it.
    table: Option<Table>,
}

impl ConfigFile {
    pub fn open(app: &AppSettings) -> Self {
        Self::at(config_home().join(&app.config))
    }

    pub fn at(path: PathBuf) -> Self {
        let table = match fs::read_to_string(&path) {
            Ok(text) => text.parse().ok(),
            Err(_) => Some(Table::new()),
        };
        ConfigFile { path, table }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_broken(&self) -> bool {
        self.table.is_none()
    }

    fn get(&self, key: &str) -> Option<&Value> {
        let mut parts = key.split('.');
        let mut value = self.table.as_ref()?.get(parts.next()?)?;
        for part in parts {
            value = value.get(part)?;
        }
        Some(value)
    }

    /// The setting, or what is used without it.
    pub fn value(&self, row: &Row) -> Option<Value> {
        self.get(&row.key).or(row.default.as_ref()).cloned()
    }

    pub fn is_on(&self, row: &Row) -> bool {
        (self.value(row)).is_some_and(|value| value.as_bool() == Some(true))
    }

    pub fn number(&self, row: &Row) -> f32 {
        match self.value(row) {
            Some(Value::Float(number)) => number as f32,
            Some(Value::Integer(number)) => number as f32,
            _ => row.from,
        }
    }

    pub fn text(&self, row: &Row) -> String {
        match self.value(row) {
            Some(Value::String(text)) => text,
            Some(value) => value.to_string(),
            None => String::new(),
        }
    }

    pub fn set(&mut self, key: &str, value: Value) {
        let Some(mut table) = self.table.as_mut() else {
            return;
        };
        let (path, name) = key.rsplit_once('.').unwrap_or(("", key));
        for part in path.split('.').filter(|part| !part.is_empty()) {
            let below = table.entry(part).or_insert_with(|| Table::new().into());
            match below {
                Value::Table(below) => table = below,
                _ => return eprintln!("{key} is something else in this file"),
            }
        }
        table.insert(name.into(), value);
        let text = self.table.as_ref().map(Table::to_string);
        if let Err(err) = write(&self.path, &text.unwrap_or_default()) {
            eprintln!("Couldn't save {}: {err}", self.path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let app = read(
            "command = 'a'\nname = 'a'\nconfig = 'a.toml'\n[[pages]]\nname = 'x'\n\
             [[pages.rows]]\nkind = 'slider'\nkey = 'look.size'\ndefault = 13\n\
             [[pages.rows]]\nkind = 'keys'\nkey = 'keys.new'\ndefault = 'Ctrl+T'\n\
             [[pages.rows]]\nkind = 'switch'\nkey = 'bell'\ndefault = true\n",
        )
        .unwrap();
        let file = |text: &str| ConfigFile {
            path: PathBuf::new(),
            table: text.parse().ok(),
        };
        let values = Values::new(&app, &file("bell = 'what?'\n[look]\nsize = 14.5"));
        assert_eq!(values.number("look.size"), 14.5);
        // Something else than a switch can't be used.
        assert!(values.on("bell"));
        assert_eq!(values.action("Ctrl+T"), Some("new"));
        assert_eq!(values.action(""), None);
        // A file with a mistake is like none at all.
        assert_eq!(
            Values::new(&app, &file("a = = 1")).number("look.size"),
            13.0
        );
    }
}
