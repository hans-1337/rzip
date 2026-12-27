// SPDX-License-Identifier: GPL-3.0-only

//! Colors, fonts and the language.
//!
//! On Rusty Desktop, an app looks like the desktop. Its own settings can change
//! that, and everywhere else there are good defaults.

use std::{env, fs};

use serde::{Deserialize, Serialize};

use crate::{files, theme};

#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub dark: bool,
    pub accent: String,
    pub font: String,
    pub icon_theme: String,
    /// How round corners are, in pixels.
    pub corners: f32,
    pub czech: bool,
}

/// What an app can choose for itself. Everything that is empty or "auto" comes
/// from the desktop.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Own {
    /// "auto", "dark" or "light"
    pub theme: String,
    /// Like "#4cc2ff".
    pub accent: String,
    pub font: String,
    /// "auto", "english" or "czech"
    pub language: String,
}

impl Default for Own {
    fn default() -> Self {
        Own {
            theme: "auto".into(),
            accent: String::new(),
            font: String::new(),
            language: "auto".into(),
        }
    }
}

impl Look {
    pub fn read(own: &Own) -> Self {
        let file = files::config_home().join("desktop/settings.toml");
        let mut look = Self::of_desktop(&fs::read_to_string(file).unwrap_or_default());
        match own.theme.as_str() {
            "dark" => look.dark = true,
            "light" => look.dark = false,
            _ => {}
        }
        if theme::parse(&own.accent).is_some() {
            look.accent = own.accent.clone();
        }
        if !own.font.is_empty() {
            look.font = own.font.clone();
        }
        match own.language.as_str() {
            "czech" => look.czech = true,
            "english" => look.czech = false,
            _ => {}
        }
        look
    }

    /// From the settings of Rusty Desktop.
    fn of_desktop(settings: &str) -> Self {
        let all: toml::Table = settings.parse().unwrap_or_default();
        let look = all.get("look");
        let text = |name: &str, default: &str| {
            let text = look.and_then(|look| look.get(name)?.as_str());
            text.filter(|text| !text.is_empty())
                .unwrap_or(default)
                .to_string()
        };
        let corners = look.and_then(|look| {
            let corners = look.get("corners")?;
            corners
                .as_float()
                .or(corners.as_integer().map(|number| number as f64))
        });
        let language = all.get("language").and_then(|name| name.as_str());
        Look {
            dark: look
                .and_then(|look| look.get("dark")?.as_bool())
                .unwrap_or(true),
            accent: text("accent", "#4cc2ff"),
            font: text("font", "sans"),
            icon_theme: text("icon_theme", "breeze-dark"),
            corners: corners.unwrap_or(8.0) as f32,
            czech: match language {
                Some(language) => language == "czech",
                None => env::var("LC_ALL")
                    .or(env::var("LANG"))
                    .is_ok_and(|lang| lang.starts_with("cs")),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_the_desktop() {
        let look = Look::of_desktop(
            "language = 'czech'\n[look]\ndark = false\naccent = '#107010'\ncorners = 4\nfont = ''",
        );
        assert!(look.czech && !look.dark);
        assert_eq!((look.accent.as_str(), look.corners), ("#107010", 4.0));
        assert_eq!(look.font, "sans");
        // Without the desktop, or with a mistake in its settings.
        assert!(Look::of_desktop("").dark && Look::of_desktop("a = = 1").dark);
    }
}
