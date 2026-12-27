// SPDX-License-Identifier: GPL-3.0-only

//! Color schemes of the terminal. To add one, add a line to `SCHEMES`.

use crate::theme::{Color, parse};

#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    pub background: Color,
    pub text: Color,
    pub cursor: Color,
    /// Black, red, green, yellow, blue, magenta, cyan, white, then the same
    /// brighter.
    pub colors: [Color; 16],
}

/// The name for the settings, the name for people, then background, text,
/// cursor and the 16 colors.
const SCHEMES: [(&str, &str, &str); 11] = [
    (
        "rusty-dark",
        "Rusty Dark",
        "121215 e6e6ea f4f4f6 2a2a31 f2616f 5fc98a e5c07b 5aa9f8 c58af9 4fc4cf c9c9d1 6b6b76 ff8592 83e0a7 f5d798 86c3ff dcaeff 7fe0e8 ffffff",
    ),
    (
        "rusty-light",
        "Rusty Light",
        "fbfbfd 24242a 1a1a1a 24242a c42b3c 1f7a43 8a6100 0a62c2 8536b8 0b7382 8a8a94 5c5c66 db4a5a 2c9656 a87800 2f7fe0 a04fd4 188e9f b9b9c2",
    ),
    (
        "dracula",
        "Dracula",
        "282a36 f8f8f2 f8f8f2 21222c ff5555 50fa7b f1fa8c bd93f9 ff79c6 8be9fd f8f8f2 6272a4 ff6e6e 69ff94 ffffa5 d6acff ff92df a4ffff ffffff",
    ),
    (
        "nord",
        "Nord",
        "2e3440 d8dee9 d8dee9 3b4252 bf616a a3be8c ebcb8b 81a1c1 b48ead 88c0d0 e5e9f0 616e88 bf616a a3be8c ebcb8b 81a1c1 b48ead 8fbcbb eceff4",
    ),
    (
        "gruvbox-dark",
        "Gruvbox Dark",
        "282828 ebdbb2 ebdbb2 282828 cc241d 98971a d79921 458588 b16286 689d6a a89984 928374 fb4934 b8bb26 fabd2f 83a598 d3869b 8ec07c ebdbb2",
    ),
    (
        "gruvbox-light",
        "Gruvbox Light",
        "fbf1c7 3c3836 3c3836 3c3836 cc241d 98971a d79921 458588 b16286 689d6a 7c6f64 928374 9d0006 79740e b57614 076678 8f3f71 427b58 d5c4a1",
    ),
    (
        "solarized-dark",
        "Solarized Dark",
        "002b36 93a1a1 93a1a1 073642 dc322f 859900 b58900 268bd2 d33682 2aa198 eee8d5 586e75 cb4b16 859900 b58900 839496 6c71c4 93a1a1 fdf6e3",
    ),
    (
        "solarized-light",
        "Solarized Light",
        "fdf6e3 586e75 586e75 073642 dc322f 859900 b58900 268bd2 d33682 2aa198 93a1a1 839496 cb4b16 859900 b58900 268bd2 6c71c4 2aa198 657b83",
    ),
    (
        "tokyo-night",
        "Tokyo Night",
        "1a1b26 c0caf5 c0caf5 15161e f7768e 9ece6a e0af68 7aa2f7 bb9af7 7dcfff a9b1d6 545c7e f7768e 9ece6a e0af68 7aa2f7 bb9af7 7dcfff c0caf5",
    ),
    (
        "catppuccin",
        "Catppuccin Mocha",
        "1e1e2e cdd6f4 f5e0dc 45475a f38ba8 a6e3a1 f9e2af 89b4fa f5c2e7 94e2d5 bac2de 6c7086 f38ba8 a6e3a1 f9e2af 89b4fa f5c2e7 94e2d5 a6adc8",
    ),
    (
        "black",
        "Black",
        "000000 ffffff ffffff 1c1c1c ff5f5f 5fd75f ffd75f 5fafff d787ff 5fd7d7 d0d0d0 767676 ff8787 87ff87 ffff87 87d7ff ffafff 87ffff ffffff",
    ),
];

impl Palette {
    /// "auto" follows the light or dark mode.
    pub fn new(name: &str, dark: bool) -> Self {
        let auto = if dark { "rusty-dark" } else { "rusty-light" };
        let find = |wanted: &str| SCHEMES.iter().find(|(name, ..)| *name == wanted);
        let (_, _, colors) = find(name).or(find(auto)).unwrap_or(&SCHEMES[0]);
        let mut colors = colors
            .split(' ')
            .map(|color| parse(&format!("#{color}")).unwrap_or([255; 4]));
        let mut next = || colors.next().unwrap_or([255; 4]);
        Palette {
            background: next(),
            text: next(),
            cursor: next(),
            colors: std::array::from_fn(|_| next()),
        }
    }

    pub fn names() -> impl Iterator<Item = (&'static str, &'static str)> {
        SCHEMES.iter().map(|(name, label, _)| (*name, *label))
    }

    /// The other 240 colors that programs can use by their number.
    pub fn indexed(&self, index: u8) -> Color {
        match index {
            0..16 => self.colors[index as usize],
            16..232 => {
                let index = index - 16;
                let part = |part: u8| if part == 0 { 0 } else { part * 40 + 55 };
                [part(index / 36), part(index / 6 % 6), part(index % 6), 255]
            }
            _ => {
                let gray = (index - 232) * 10 + 8;
                [gray, gray, gray, 255]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes_are_complete() {
        for (name, _, colors) in SCHEMES {
            assert_eq!(colors.split(' ').count(), 19, "{name}");
            for color in colors.split(' ') {
                assert!(parse(&format!("#{color}")).is_some(), "{name} {color}");
            }
        }
        let palette = Palette::new("nothing", false);
        assert_eq!(palette, Palette::new("rusty-light", true));
        assert_eq!(palette.indexed(16), [0, 0, 0, 255]);
        assert_eq!(palette.indexed(231), [255, 255, 255, 255]);
        assert_eq!(palette.indexed(196), [255, 0, 0, 255]);
        assert_eq!(palette.indexed(255), [238, 238, 238, 255]);
    }
}
