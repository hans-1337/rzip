// SPDX-License-Identifier: GPL-3.0-only

//! A terminal as a part of a window.
//!
//! The library `alacritty_terminal` understands what programs write, and keeps
//! the lines. This file starts the program, draws the lines, and turns keys and
//! the mouse into what programs expect.
//!
//! Drawing is quick because a line is only drawn again if something in it is
//! different from the last time.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::HashMap,
    fs,
    os::fd::OwnedFd,
    path::PathBuf,
    process::ExitStatus,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::Duration,
};

use alacritty_terminal::{
    event::{Event, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    grid::{Dimensions, Scroll},
    index::{Boundary, Column, Direction, Line, Point, Side},
    selection::{Selection, SelectionType},
    sync::FairMutex,
    term::{
        ClipboardType, Config, Term, TermMode,
        cell::{Cell as TermCell, Flags},
        color::Colors,
        point_to_viewport,
        search::RegexSearch,
        viewport_to_point,
    },
    tty,
    vte::ansi::{Color as TermColor, CursorShape, CursorStyle, NamedColor, Rgb},
};
use anyhow::Result;
use smithay_client_toolkit::seat::keyboard::Keysym;
use tiny_skia::Pixmap;

pub use crate::palette::Palette;
use crate::{
    canvas::{Cell, Fonts, Rect},
    theme::{Color, mix, with_opacity},
    ui::{Button, Ui, WHEEL_STEP},
    window::{CursorIcon, KeyPress, Waker, Win},
};

pub struct Options {
    /// The program and its arguments. Without it, the shell of the user.
    pub command: Option<(String, Vec<String>)>,
    pub folder: Option<PathBuf>,
    pub env: HashMap<String, String>,
    /// How many lines can be scrolled back.
    pub history: usize,
}

/// The fonts are shared by all terminals of a window.
pub struct Faces {
    normal: Fonts,
    /// Only loaded when something is written in it.
    italic: Option<Fonts>,
    family: String,
}

impl Faces {
    pub fn new(family: &str) -> Result<Rc<RefCell<Self>>> {
        Ok(Rc::new(RefCell::new(Faces {
            normal: Fonts::new(family)?,
            italic: None,
            family: family.into(),
        })))
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    fn face(&mut self, italic: bool) -> &mut Fonts {
        if italic && self.italic.is_none() {
            self.italic = Fonts::new(&format!("{}:italic", self.family)).ok();
        }
        match &mut self.italic {
            Some(font) if italic => font,
            _ => &mut self.normal,
        }
    }
}

#[derive(Clone)]
pub struct Style {
    pub faces: Rc<RefCell<Faces>>,
    pub size: f32,
    /// 1.0 is what the font wants.
    pub line_height: f32,
    pub palette: Palette,
    /// Of the background.
    pub opacity: f32,
    pub padding: f32,
    pub cursor: Cursor,
    pub blink: bool,
    /// Bold text in one of the first 8 colors gets the brighter one.
    pub bold_is_bright: bool,
    /// Selecting something copies it.
    pub copy_selected: bool,
    /// Lines per step of the mouse wheel.
    pub wheel_lines: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cursor {
    Block,
    Line,
    Underline,
}

#[derive(Clone)]
struct Listener {
    sender: Sender<Event>,
    /// There is something new to draw.
    fresh: Arc<AtomicBool>,
    waker: Waker,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup => self.fresh.store(true, Ordering::Release),
            event => drop(self.sender.send(event)),
        }
        self.waker.wake();
    }
}

/// What a program did that others may want to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Happened {
    Title,
    Bell,
    /// The program ended. See `Terminal::ended`.
    Ended,
}

/// One place of the screen as it looks.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    char: char,
    text: Color,
    back: Color,
    style: u8,
    /// Of the underline.
    line: Color,
}

const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const UNDERLINE: u8 = 4;
const STRIKE: u8 = 8;
const CURL: u8 = 16;
const DOUBLE: u8 = 32;
/// The right half of a wide character is not drawn.
const WIDE: u8 = 64;

#[derive(Clone, Copy, PartialEq)]
struct Size {
    columns: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.columns
    }
}

pub struct Terminal {
    term: Arc<FairMutex<Term<Listener>>>,
    sender: EventLoopSender,
    events: Receiver<Event>,
    fresh: Arc<AtomicBool>,
    pub style: Style,
    title: String,
    /// The process of the shell, and the terminal device.
    process: u32,
    device: Option<OwnedFd>,
    ended: Option<Option<ExitStatus>>,
    history: usize,

    size: Size,
    cell: Cell,
    scale: f32,
    picture: Option<Pixmap>,
    /// What is on the picture.
    lines: Vec<Vec<Look>>,
    /// The mouse selects text, or a program watches it.
    selecting: bool,
    reported: Option<(Button, Point<usize>)>,
    /// What is left of a scroll step.
    step: f32,
    blink_off: bool,
    /// The web address below the mouse while Ctrl is held down.
    link: Option<(Point, Point, String)>,
}

impl Terminal {
    pub fn new(options: Options, style: Style, waker: Waker) -> Result<Self> {
        let (sender, events) = mpsc::channel();
        let fresh = Arc::new(AtomicBool::new(true));
        let listener = Listener {
            sender,
            fresh: fresh.clone(),
            waker,
        };
        let size = Size {
            columns: 80,
            lines: 24,
        };
        let term = Term::new(config(options.history, &style), &size, listener.clone());
        let term = Arc::new(FairMutex::new(term));
        let mut env = options.env;
        for (name, value) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor")] {
            env.entry(name.into()).or_insert_with(|| value.into());
        }
        let pty = tty::Options {
            shell: (options.command).map(|(program, args)| tty::Shell::new(program, args)),
            working_directory: options.folder.filter(|folder| folder.is_dir()),
            drain_on_exit: true,
            env,
        };
        let window = WindowSize {
            num_lines: size.lines as u16,
            num_cols: size.columns as u16,
            cell_width: 8,
            cell_height: 16,
        };
        let pty = tty::new(&pty, window, 0)?;
        let process = pty.child().id();
        let device = pty.file().try_clone().ok().map(OwnedFd::from);
        let events_loop = EventLoop::new(term.clone(), listener, pty, true, false)?;
        let sender = events_loop.channel();
        events_loop.spawn();
        Ok(Terminal {
            term,
            sender,
            events,
            fresh,
            style,
            title: String::new(),
            process,
            device,
            ended: None,
            history: options.history,
            size,
            cell: Cell {
                width: 8.0,
                height: 16.0,
                baseline: 12.0,
            },
            scale: 0.0,
            picture: None,
            lines: Vec::new(),
            selecting: false,
            reported: None,
            step: 0.0,
            blink_off: false,
            link: None,
        })
    }

    pub fn set_style(&mut self, style: Style, history: usize) {
        self.style = style;
        self.history = history;
        self.scale = 0.0;
        self.term.lock().set_options(config(history, &self.style));
    }

    /// Call this when the window was woken up. Tells whether there is something
    /// new to draw, and what happened.
    pub fn update(&mut self, win: &mut Win) -> (bool, Vec<Happened>) {
        let mut happened = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Title(title) => {
                    self.title = title;
                    happened.push(Happened::Title);
                }
                Event::ResetTitle => {
                    self.title.clear();
                    happened.push(Happened::Title);
                }
                Event::ClipboardStore(ClipboardType::Clipboard, text) => win.copy_text(text),
                Event::ClipboardStore(ClipboardType::Selection, text) => win.select_text(text),
                // Nothing may read the clipboard without being asked.
                Event::ClipboardLoad(..) => {}
                Event::ColorRequest(index, answer) => {
                    let color = {
                        let term = self.term.lock();
                        term.colors()[index].map(from_rgb)
                    };
                    let color = color.unwrap_or_else(|| self.basic(index));
                    let [r, g, b, _] = color;
                    self.write(answer(Rgb { r, g, b }).into_bytes());
                }
                Event::PtyWrite(text) => self.write(text.into_bytes()),
                Event::TextAreaSizeRequest(answer) => {
                    let text = answer(self.window_size());
                    self.write(text.into_bytes());
                }
                Event::Bell => happened.push(Happened::Bell),
                Event::ChildExit(status) => self.ended = Some(Some(status)),
                Event::Exit => {
                    self.ended.get_or_insert(None);
                    happened.push(Happened::Ended);
                }
                Event::MouseCursorDirty | Event::CursorBlinkingChange | Event::Wakeup => {}
            }
        }
        (self.fresh.swap(false, Ordering::AcqRel), happened)
    }

    /// How the program ended, if it did.
    pub fn ended(&self) -> Option<Option<ExitStatus>> {
        self.ended
    }

    /// What the program calls itself.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The process that has the terminal now: the shell, or what runs in it.
    fn foreground(&self) -> Option<u32> {
        let device = self.device.as_ref()?;
        let group = rustix::termios::tcgetpgrp(device).ok()?;
        Some(group.as_raw_nonzero().get() as u32)
    }

    /// The folder that the program is in.
    pub fn folder(&self) -> Option<PathBuf> {
        let of = |process: u32| fs::read_link(format!("/proc/{process}/cwd")).ok();
        self.foreground().and_then(of).or_else(|| of(self.process))
    }

    /// The name of a program that runs in the shell.
    pub fn running(&self) -> Option<String> {
        let process = self.foreground().filter(|id| *id != self.process)?;
        let name = fs::read_to_string(format!("/proc/{process}/comm")).ok()?;
        Some(name.trim().into())
    }

    /// Sends something to the program as if it was typed.
    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.sender.send(Msg::Input(bytes.into()));
    }

    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.size.lines as u16,
            num_cols: self.size.columns as u16,
            cell_width: self.cell.width as u16,
            cell_height: self.cell.height as u16,
        }
    }

    // Colors

    fn basic(&self, index: usize) -> Color {
        let palette = &self.style.palette;
        match index {
            0..=255 => palette.indexed(index as u8),
            257 => palette.background,
            258 => palette.cursor,
            _ => palette.text,
        }
    }

    // Drawing

    /// Fits the terminal into the area. Its size is always a whole number of
    /// characters.
    fn fit(&mut self, area: Rect, scale: f32) {
        let size = self.style.size * scale;
        if self.scale != scale {
            let mut cell = self.style.faces.borrow().normal.cell(size);
            let height = (cell.height * self.style.line_height).round().max(1.0);
            cell.baseline += ((height - cell.height) / 2.0).round();
            cell.height = height;
            self.cell = cell;
            self.scale = scale;
            self.picture = None;
        }
        let pad = 2.0 * self.style.padding;
        let count = |length: f32, cell: f32| ((length - pad).max(0.0) * scale / cell) as usize;
        let new = Size {
            columns: count(area.w, self.cell.width).clamp(2, 2000),
            lines: count(area.h, self.cell.height).clamp(1, 1000),
        };
        if new != self.size {
            self.size = new;
            self.picture = None;
            self.term.lock().resize(new);
        }
        if self.picture.is_none() {
            let _ = self.sender.send(Msg::Resize(self.window_size()));
            let width = self.size.columns as u32 * self.cell.width as u32;
            let height = self.size.lines as u32 * self.cell.height as u32;
            self.picture = Pixmap::new(width.max(1), height.max(1));
            self.lines = vec![Vec::new(); self.size.lines];
        }
    }

    /// How every place of the screen has to look now.
    fn looks(&self, focused: bool) -> Vec<Vec<Look>> {
        let palette = &self.style.palette;
        let term = self.term.lock();
        let content = term.renderable_content();
        let colors = content.colors;
        let back = colors[NamedColor::Background].map_or(palette.background, from_rgb);
        let empty = Look {
            char: ' ',
            text: palette.text,
            back,
            style: 0,
            line: palette.text,
        };
        let mut lines: Vec<Vec<Look>> =
            vec![Vec::with_capacity(self.size.columns); self.size.lines];
        let selected_back = mix(back, palette.colors[4], 0.45);
        let offset = content.display_offset;
        for cell in content.display_iter {
            let Some(place) = point_to_viewport(offset, cell.point) else {
                continue;
            };
            let Some(line) = lines.get_mut(place.line) else {
                continue;
            };
            let mut look = self.look(cell.cell, colors, back);
            if content
                .selection
                .is_some_and(|range| range.contains(cell.point))
            {
                look.back = selected_back;
            }
            if let Some((start, end, _)) = &self.link
                && (*start..=*end).contains(&cell.point)
            {
                look.style |= UNDERLINE;
                look.line = look.text;
            }
            line.push(look);
        }
        // Lines at the end of the history can be missing for a moment.
        for line in &mut lines {
            line.resize(self.size.columns, empty);
        }

        let cursor = content.cursor;
        let hidden = cursor.shape == CursorShape::Hidden || (self.blink_off && focused);
        if !hidden
            && self.ended.is_none()
            && let Some(place) = point_to_viewport(offset, cursor.point)
            && let Some(look) =
                (lines.get_mut(place.line)).and_then(|line| line.get_mut(place.column.0))
            && focused
            && cursor.shape == CursorShape::Block
        {
            let color = colors[NamedColor::Cursor].map_or(palette.cursor, from_rgb);
            look.text = if look.back == color {
                look.text
            } else {
                look.back
            };
            look.back = color;
        }
        lines
    }

    fn look(&self, cell: &TermCell, colors: &Colors, back: Color) -> Look {
        let palette = &self.style.palette;
        let flags = cell.flags;
        let get = |color: TermColor, bold: bool| match color {
            TermColor::Spec(color) => from_rgb(color),
            TermColor::Indexed(index) => {
                let index = match index {
                    0..8 if bold => index + 8,
                    _ => index,
                };
                colors[index as usize].map_or_else(|| palette.indexed(index), from_rgb)
            }
            TermColor::Named(name) => {
                let index = match name as usize {
                    index @ 0..8 if bold => index + 8,
                    index => index,
                };
                let own = colors[index].map(from_rgb);
                own.unwrap_or_else(|| match name {
                    NamedColor::Background => back,
                    // Darker versions of the first 8.
                    _ if (259..267).contains(&index) => mix(palette.colors[index - 259], back, 0.4),
                    _ => self.basic(index),
                })
            }
        };
        let bold = flags.contains(Flags::BOLD);
        let mut text = get(cell.fg, bold && self.style.bold_is_bright);
        let mut behind = get(cell.bg, false);
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut text, &mut behind);
        }
        if flags.contains(Flags::DIM) {
            text = mix(text, behind, 0.4);
        }
        let line = cell
            .underline_color()
            .map_or(text, |color| get(color, false));
        if flags.contains(Flags::HIDDEN) {
            text = behind;
        }
        let mut style = 0;
        for (flag, bit) in [
            (Flags::BOLD, BOLD),
            (Flags::ITALIC, ITALIC),
            (Flags::STRIKEOUT, STRIKE),
            (Flags::UNDERCURL, CURL),
            (Flags::DOUBLE_UNDERLINE, DOUBLE),
            (Flags::WIDE_CHAR_SPACER, WIDE),
        ] {
            if flags.contains(flag) {
                style |= bit;
            }
        }
        let simple = Flags::UNDERLINE | Flags::DOTTED_UNDERLINE | Flags::DASHED_UNDERLINE;
        if flags.intersects(simple) {
            style |= UNDERLINE;
        }
        let hidden = flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
        Look {
            char: if hidden || cell.c.is_control() {
                ' '
            } else {
                cell.c
            },
            text,
            back: behind,
            style,
            line,
        }
    }

    pub fn draw(&mut self, ui: &mut Ui, win: &mut Win, name: usize, area: Rect, focused: bool) {
        let scale = ui.scale();
        self.fit(area, scale);
        self.mouse(ui, win, name, area);

        let lines = self.looks(focused);
        let opacity = self.style.opacity;
        let size = self.style.size * scale;
        if let Some(picture) = &mut self.picture {
            let faces = &mut *self.style.faces.borrow_mut();
            let width = picture.width() as usize;
            let row = width * self.cell.height as usize * 4;
            let rows = picture.data_mut().chunks_exact_mut(row);
            let back = self.style.palette.background;
            for ((new, old), pixels) in lines.iter().zip(&mut self.lines).zip(rows) {
                if new != old {
                    draw_line(pixels, width, new, faces, self.cell, size, back, opacity);
                    old.clone_from(new);
                }
            }
        }
        let place = self.place(area, scale);
        let background = with_opacity(self.style.palette.background, opacity);
        ui.clear(area, background);
        if let Some(picture) = &self.picture {
            ui.replace(place.x, place.y, picture);
        }
        self.draw_cursor(ui, place, focused);
        self.draw_scrollbar(ui, name, area);

        let blinks = self.style.blink && focused && self.ended.is_none();
        if blinks {
            win.wake_in(Duration::from_millis(530));
        } else {
            self.blink_off = false;
        }
    }

    /// Call this when `Win::wake_in` is over.
    pub fn blink(&mut self, win: &mut Win) {
        if self.style.blink {
            self.blink_off = !self.blink_off;
            win.redraw();
        }
    }

    /// Where the first character is.
    fn place(&self, area: Rect, scale: f32) -> Rect {
        let pixel = |value: f32| (value * scale).round() / scale;
        Rect::new(
            pixel(area.x + self.style.padding),
            pixel(area.y + self.style.padding),
            self.size.columns as f32 * self.cell.width / scale,
            self.size.lines as f32 * self.cell.height / scale,
        )
    }

    /// The shapes that are drawn over the text. The full block is a part of it.
    fn draw_cursor(&self, ui: &mut Ui, place: Rect, focused: bool) {
        let (cursor, offset, color) = {
            let term = self.term.lock();
            let content = term.renderable_content();
            let color = content.colors[NamedColor::Cursor];
            let color = color.map_or(self.style.palette.cursor, from_rgb);
            (content.cursor, content.display_offset, color)
        };
        let hidden = cursor.shape == CursorShape::Hidden || (self.blink_off && focused);
        let at = point_to_viewport(offset, cursor.point).filter(|at| at.line < self.size.lines);
        let Some(at) = at.filter(|_| !hidden && self.ended.is_none()) else {
            return;
        };
        let (width, height) = (self.cell.width / self.scale, self.cell.height / self.scale);
        let x = place.x + at.column.0 as f32 * width;
        let y = place.y + at.line as f32 * height;
        let cell = Rect::new(x, y, width, height);
        match cursor.shape {
            _ if !focused => ui.outline(cell, 0.0, color),
            CursorShape::Beam => ui.fill(Rect { w: 2.0, ..cell }, 0.0, color),
            CursorShape::Underline => {
                ui.fill(Rect::new(x, y + height - 2.0, width, 2.0), 0.0, color);
            }
            _ => {}
        }
    }

    fn draw_scrollbar(&mut self, ui: &mut Ui, name: usize, area: Rect) {
        let mut term = self.term.lock();
        let (offset, history) = (term.grid().display_offset(), term.grid().history_size());
        if history == 0 {
            return;
        }
        let strip = Rect::new(area.right() - 10.0, area.y, 10.0, area.h);
        let response = ui.touch(("terminal scrollbar", name), strip);
        if offset == 0 && !response.hovered && !response.held {
            return;
        }
        let all = (history + self.size.lines) as f32;
        let length = (area.h * self.size.lines as f32 / all).max(24.0);
        let way = area.h - length;
        if let (true, Some((_, y))) = (response.held, ui.memory.mouse) {
            let part = ((y - area.y - length / 2.0) / way).clamp(0.0, 1.0);
            let wanted = ((1.0 - part) * history as f32).round() as i32;
            term.scroll_display(Scroll::Delta(wanted - offset as i32));
            ui.memory.again |= wanted != offset as i32;
        }
        let y = area.y + way * (1.0 - offset as f32 / history as f32);
        let width = if response.hovered || response.held {
            6.0
        } else {
            3.0
        };
        let bar = Rect::new(area.right() - width - 2.0, y, width, length);
        ui.fill(bar, width / 2.0, with_opacity(self.style.palette.text, 0.4));
    }

    // The mouse

    /// The character below the mouse, and which half of it.
    fn at_mouse(&self, ui: &Ui, area: Rect) -> Option<(Point<usize>, Side, f32)> {
        let (x, y) = ui.memory.mouse?;
        let place = self.place(area, self.scale);
        let column = (x - place.x) * self.scale / self.cell.width;
        let line = (y - place.y) * self.scale / self.cell.height;
        let side = match column.fract() > 0.5 || column >= self.size.columns as f32 {
            true => Side::Right,
            false => Side::Left,
        };
        let limit = |value: f32, count: usize| (value.max(0.0) as usize).min(count - 1);
        let point = Point::new(
            limit(line, self.size.lines),
            Column(limit(column, self.size.columns)),
        );
        Some((point, side, line))
    }

    fn mouse(&mut self, ui: &mut Ui, win: &mut Win, name: usize, area: Rect) {
        let response = ui.touch(("terminal", name), area);
        let mode = *self.term.lock().mode();
        // With Shift, the mouse always belongs to us.
        let theirs = mode.intersects(TermMode::MOUSE_MODE) && !ui.input.shift;
        let Some((point, side, line)) = self.at_mouse(ui, area) else {
            return;
        };
        if response.hovered {
            if !theirs {
                win.set_cursor(CursorIcon::Text);
            }
            self.wheel(ui, point, mode, theirs);
        }
        self.find_link(ui, win, point, response.hovered && !theirs);

        let pressed = ui.input.press.filter(|_| response.hovered);
        if theirs || self.reported.is_some() {
            self.report(ui, pressed, point, mode);
            return;
        }
        let offset = self.term.lock().grid().display_offset();
        let at = viewport_to_point(offset, point);
        match pressed {
            Some(Button::Left) if self.link.is_some() => {}
            Some(Button::Left) if ui.input.shift && self.has_selection() => {
                if let Some(selection) = &mut self.term.lock().selection {
                    selection.update(at, side);
                }
                self.selecting = true;
            }
            Some(Button::Left) => {
                let kind = match ui.input.clicks {
                    2 => SelectionType::Semantic,
                    3 => SelectionType::Lines,
                    _ if ui.input.ctrl || ui.input.alt => SelectionType::Block,
                    _ => SelectionType::Simple,
                };
                self.term.lock().selection = Some(Selection::new(kind, at, side));
                self.selecting = true;
            }
            Some(Button::Middle) => win.paste_selected(),
            _ => {}
        }
        if response.left()
            && let Some((.., address)) = &self.link
        {
            open(address);
        }
        if self.selecting && (response.held || response.clicked.is_some()) {
            let mut term = self.term.lock();
            // Beyond the edge, it scrolls.
            let way = match line {
                line if line < 0.0 => 1,
                line if line >= self.size.lines as f32 => -1,
                _ => 0,
            };
            if way != 0 && response.held {
                term.scroll_display(Scroll::Delta(way));
                ui.memory.moving = true;
            }
            let at = viewport_to_point(term.grid().display_offset(), point);
            if let Some(selection) = &mut term.selection {
                selection.update(at, side);
            }
        }
        if self.selecting && ui.input.release == Some(Button::Left) {
            self.selecting = false;
            let text = self.selected_text();
            match text {
                Some(text) => {
                    if self.style.copy_selected {
                        win.copy_text(text.clone());
                    }
                    win.select_text(text);
                }
                None => self.term.lock().selection = None,
            }
        }
    }

    fn wheel(&mut self, ui: &mut Ui, point: Point<usize>, mode: TermMode, theirs: bool) {
        let pixels = std::mem::take(&mut ui.input.scroll);
        if pixels == 0.0 {
            return;
        }
        let height = self.cell.height / self.scale;
        self.step += match ui.input.wheel {
            true => pixels / WHEEL_STEP * self.style.wheel_lines,
            false => pixels / height,
        };
        let lines = self.step.trunc() as i32;
        self.step -= lines as f32;
        if lines == 0 {
            return;
        }
        let up = lines < 0;
        if theirs {
            let button = if up { 64 } else { 65 };
            for _ in 0..lines.abs() {
                self.send_mouse(button, point, mode, true, ui);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Programs like `less` know no mouse, but arrow keys.
            let start = if mode.contains(TermMode::APP_CURSOR) {
                "\x1bO"
            } else {
                "\x1b["
            };
            let key = format!("{start}{}", if up { 'A' } else { 'B' });
            self.write(key.repeat(lines.unsigned_abs() as usize).into_bytes());
        } else {
            self.term.lock().scroll_display(Scroll::Delta(-lines));
        }
    }

    /// Tells a program what the mouse does.
    fn report(&mut self, ui: &Ui, pressed: Option<Button>, point: Point<usize>, mode: TermMode) {
        let code = |button| match button {
            Button::Left => 0,
            Button::Middle => 1,
            Button::Right => 2,
        };
        if let Some(button) = pressed {
            self.send_mouse(code(button), point, mode, true, ui);
            self.reported = Some((button, point));
        } else if let Some((button, last)) = self.reported {
            let moves = TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION;
            if last != point && mode.intersects(moves) {
                self.send_mouse(code(button) + 32, point, mode, true, ui);
                self.reported = Some((button, point));
            }
        }
        if let Some((button, _)) = self.reported
            && ui.input.release == Some(button)
        {
            self.send_mouse(code(button), point, mode, false, ui);
            self.reported = None;
        }
    }

    fn send_mouse(&self, code: u8, at: Point<usize>, mode: TermMode, down: bool, ui: &Ui) {
        let held = ui.input.shift as u8 * 4 + ui.input.alt as u8 * 8 + ui.input.ctrl as u8 * 16;
        let code = code + held;
        let (column, line) = (at.column.0 + 1, at.line + 1);
        if mode.contains(TermMode::SGR_MOUSE) {
            let end = if down { 'M' } else { 'm' };
            self.write(format!("\x1b[<{code};{column};{line}{end}").into_bytes());
        } else if column < 224 && line < 224 {
            let code = if down { code } else { 3 + held };
            let bytes = [32 + code, 32 + column as u8, 32 + line as u8];
            self.write([b"\x1b[M".as_slice(), &bytes].concat());
        }
    }

    fn find_link(&mut self, ui: &mut Ui, win: &mut Win, point: Point<usize>, hovered: bool) {
        if !(hovered && ui.input.ctrl) || self.selecting {
            self.link = None;
            return;
        }
        let term = self.term.lock();
        let at = viewport_to_point(term.grid().display_offset(), point);
        let link = link_at(&term, at);
        drop(term);
        if link.is_some() {
            win.set_cursor(CursorIcon::Pointer);
        }
        self.link = link;
    }

    // Selected text, scrolling and searching

    pub fn has_selection(&self) -> bool {
        self.selected_text().is_some()
    }

    pub fn selected_text(&self) -> Option<String> {
        let text = self.term.lock().selection_to_string();
        text.filter(|text| !text.is_empty())
    }

    pub fn select_all(&mut self) {
        let mut term = self.term.lock();
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
    }

    pub fn unselect(&mut self) {
        self.term.lock().selection = None;
    }

    /// Whether the program can tell pasted text from typed one. Shells don't run
    /// it right away then.
    pub fn takes_pastes(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn paste(&mut self, text: &str) {
        self.term.lock().scroll_display(Scroll::Bottom);
        let text = match self.takes_pastes() {
            // The text must not be able to end the paste itself.
            true => format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")),
            false => text.replace("\r\n", "\r").replace('\n', "\r"),
        };
        self.write(text.into_bytes());
    }

    /// Positive is up.
    pub fn scroll(&mut self, lines: i32) {
        self.term.lock().scroll_display(Scroll::Delta(lines));
    }

    pub fn scroll_page(&mut self, up: bool) {
        let page = self.size.lines as i32 - 1;
        self.scroll(if up { page } else { -page });
    }

    pub fn scroll_to_end(&mut self, top: bool) {
        let end = if top { Scroll::Top } else { Scroll::Bottom };
        self.term.lock().scroll_display(end);
    }

    /// Forgets the lines that were scrolled away.
    pub fn clear_history(&mut self) {
        self.term.lock().grid_mut().clear_history();
    }

    /// Selects the next place where this text is. `up` goes to older lines.
    /// Returns whether there is one.
    pub fn search(&mut self, text: &str, up: bool) -> bool {
        // Capital letters only matter if there are some.
        let mut pattern = String::new();
        for char in text.chars() {
            if "\\.+*?()|[]{}^$#&-~".contains(char) {
                pattern.push('\\');
            }
            pattern.push(char);
        }
        let Ok(mut pattern) = RegexSearch::new(&pattern) else {
            return false;
        };
        let mut term = self.term.lock();
        let range = (term.selection.as_ref()).and_then(|selection| selection.to_range(&term));
        let end = Point::new(term.bottommost_line(), term.last_column());
        let (from, direction) = match (range, up) {
            (Some(range), true) => (range.start.sub(&*term, Boundary::None, 1), Direction::Left),
            (Some(range), false) => (range.end.add(&*term, Boundary::None, 1), Direction::Right),
            (None, true) => (end, Direction::Left),
            (None, false) => (Point::new(term.topmost_line(), Column(0)), Direction::Right),
        };
        let side = if up { Side::Right } else { Side::Left };
        let found = term.search_next(&mut pattern, from, direction, side, None);
        if let Some(found) = &found {
            let mut selection = Selection::new(SelectionType::Simple, *found.start(), Side::Left);
            selection.update(*found.end(), Side::Right);
            term.selection = Some(selection);
            term.scroll_to_point(*found.start());
        }
        found.is_some()
    }

    /// Everything that is in the terminal, for tests and for saving it.
    pub fn all_text(&self) -> String {
        let term = self.term.lock();
        let start = Point::new(term.topmost_line(), Column(0));
        let end = Point::new(term.bottommost_line(), term.last_column());
        term.bounds_to_string(start, end)
    }

    // The keyboard

    /// Sends a key to the program. False if it means nothing there.
    pub fn key(&mut self, key: &KeyPress) -> bool {
        let mode = *self.term.lock().mode();
        let Some(bytes) = encode(key, mode) else {
            return false;
        };
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.blink_off = false;
        self.write(bytes);
        true
    }

    pub fn focus(&mut self, focused: bool) {
        if self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write(if focused { b"\x1b[I" } else { b"\x1b[O" }.as_slice());
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

fn config(history: usize, style: &Style) -> Config {
    Config {
        scrolling_history: history,
        default_cursor_style: CursorStyle {
            shape: match style.cursor {
                Cursor::Block => CursorShape::Block,
                Cursor::Line => CursorShape::Beam,
                Cursor::Underline => CursorShape::Underline,
            },
            blinking: style.blink,
        },
        ..Default::default()
    }
}

fn from_rgb(color: Rgb) -> Color {
    [color.r, color.g, color.b, 255]
}

/// Opens a web address or a file with the program for it.
pub fn open(address: &str) {
    use std::process::{Command, Stdio};
    let started = Command::new("xdg-open")
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match started {
        // Somebody has to wait for it, or it stays as a "zombie".
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(err) => eprintln!("Couldn't open {address}: {err}"),
    }
}

/// The web address at a place, and where it starts and ends.
fn link_at<T>(term: &Term<T>, at: Point) -> Option<(Point, Point, String)> {
    let grid = term.grid();
    if let Some(link) = grid[at].hyperlink() {
        let same = |point: Point| grid[point].hyperlink().as_ref() == Some(&link);
        let (mut start, mut end) = (at, at);
        while start.column.0 > 0 && same(Point::new(at.line, start.column - 1)) {
            start.column -= 1;
        }
        while end.column < term.last_column() && same(Point::new(at.line, end.column + 1)) {
            end.column += 1;
        }
        return Some((start, end, link.uri().to_string()));
    }
    // A long address goes on in the next line.
    let (start, end) = (term.line_search_left(at), term.line_search_right(at));
    let columns = term.columns();
    let mut text = Vec::new();
    let mut line = start.line;
    while line <= end.line {
        text.extend((0..columns).map(|column| grid[Point::new(line, Column(column))].c));
        line += 1;
    }
    let place = (at.line - start.line).0 as usize * columns + at.column.0;
    let (from, to) = address(&text, place)?;
    let point = |index: usize| {
        Point::new(
            start.line + Line((index / columns) as i32),
            Column(index % columns),
        )
    };
    Some((point(from), point(to - 1), text[from..to].iter().collect()))
}

/// Finds a web address around a place in a text.
fn address(text: &[char], place: usize) -> Option<(usize, usize)> {
    let allowed = |char: &char| !char.is_whitespace() && !"<>\"'`{}|\\^".contains(*char);
    if !allowed(text.get(place)?) {
        return None;
    }
    let mut from = place;
    while from > 0 && allowed(&text[from - 1]) {
        from -= 1;
    }
    let mut to = place + 1;
    while to < text.len() && allowed(&text[to]) {
        to += 1;
    }
    let word: String = text[from..to].iter().collect();
    let kinds = ["https://", "http://", "file://", "mailto:"];
    let start = kinds.iter().filter_map(|kind| word.find(kind)).min()?;
    from += word[..start].chars().count();
    // A sentence goes on after the address.
    while to > from + 1 && ".,;:!?)]".contains(text[to - 1]) {
        let open = text[from..to].iter().filter(|char| **char == '(').count();
        let closed = text[from..to].iter().filter(|char| **char == ')').count();
        if text[to - 1] == ')' && open >= closed {
            break;
        }
        to -= 1;
    }
    (from <= place && place < to).then_some((from, to))
}

/// What programs expect when a key is pressed, the way xterm does it.
fn encode(key: &KeyPress, mode: TermMode) -> Option<Vec<u8>> {
    if key.logo {
        return None;
    }
    let held = key.shift as u8 + key.alt as u8 * 2 + key.ctrl as u8 * 4;
    let app = mode.contains(TermMode::APP_CURSOR);
    // With another key held down, its number is added.
    let letter = |end: char| match held {
        0 if app => format!("\x1bO{end}"),
        0 => format!("\x1b[{end}"),
        _ => format!("\x1b[1;{}{end}", held + 1),
    };
    let number = |number: u8| match held {
        0 => format!("\x1b[{number}~"),
        _ => format!("\x1b[{number};{}~", held + 1),
    };
    let function = |end: char| match held {
        0 => format!("\x1bO{end}"),
        _ => format!("\x1b[1;{}{end}", held + 1),
    };
    let text = match key.sym {
        Keysym::Up | Keysym::KP_Up => letter('A'),
        Keysym::Down | Keysym::KP_Down => letter('B'),
        Keysym::Right | Keysym::KP_Right => letter('C'),
        Keysym::Left | Keysym::KP_Left => letter('D'),
        Keysym::Home | Keysym::KP_Home => letter('H'),
        Keysym::End | Keysym::KP_End => letter('F'),
        Keysym::Insert | Keysym::KP_Insert => number(2),
        Keysym::Delete | Keysym::KP_Delete => number(3),
        Keysym::Page_Up | Keysym::KP_Page_Up => number(5),
        Keysym::Page_Down | Keysym::KP_Page_Down => number(6),
        Keysym::F1 => function('P'),
        Keysym::F2 => function('Q'),
        Keysym::F3 => function('R'),
        Keysym::F4 => function('S'),
        Keysym::F5 => number(15),
        Keysym::F6 => number(17),
        Keysym::F7 => number(18),
        Keysym::F8 => number(19),
        Keysym::F9 => number(20),
        Keysym::F10 => number(21),
        Keysym::F11 => number(23),
        Keysym::F12 => number(24),
        Keysym::ISO_Left_Tab => "\x1b[Z".into(),
        Keysym::Tab if key.shift => "\x1b[Z".into(),
        Keysym::BackSpace => {
            let start = if key.alt { "\x1b" } else { "" };
            let code = if key.ctrl { '\x08' } else { '\x7f' };
            format!("{start}{code}")
        }
        Keysym::Return | Keysym::KP_Enter if key.alt => "\x1b\r".into(),
        Keysym::Return | Keysym::KP_Enter => "\r".into(),
        _ if key.text.is_empty() => return None,
        _ if key.alt => format!("\x1b{}", key.text),
        _ => key.text.clone(),
    };
    Some(text.into_bytes())
}

// Drawing one line

#[allow(clippy::too_many_arguments)]
fn draw_line(
    pixels: &mut [u8],
    width: usize,
    line: &[Look],
    faces: &mut Faces,
    cell: Cell,
    size: f32,
    normal: Color,
    opacity: f32,
) {
    let (cell_w, cell_h) = (cell.width as usize, cell.height as usize);
    // The backgrounds first, a letter may reach into the next place.
    for (index, look) in line.iter().enumerate() {
        let mut color = look.back;
        if color == normal {
            color[3] = (opacity * 255.0) as u8;
        }
        fill(pixels, width, index * cell_w, 0, cell_w, cell_h, color);
    }
    let bounds = (width as i32, cell_h as i32);
    let baseline = cell.baseline as i32;
    let thick = (size / 14.0).round().max(1.0) as usize;
    for (index, look) in line.iter().enumerate() {
        let x = index * cell_w;
        if look.char != ' ' && !boxes(pixels, width, x, (cell_w, cell_h), thick, look) {
            let bold = look.style & BOLD != 0;
            let font = faces.face(look.style & ITALIC != 0);
            font.draw_char(
                pixels, bounds, look.char, bold, size, x as i32, baseline, look.text,
            );
        }
        let below = (cell.baseline as usize + thick + 1).min(cell_h - thick);
        if look.style & (UNDERLINE | DOUBLE) != 0 {
            fill(pixels, width, x, below, cell_w, thick, look.line);
        }
        if look.style & DOUBLE != 0 {
            let second = (below + 2 * thick).min(cell_h - thick);
            fill(pixels, width, x, second, cell_w, thick, look.line);
        }
        if look.style & CURL != 0 {
            for part in 0..cell_w {
                let wave = (part as f32 / cell_w as f32 * std::f32::consts::TAU).sin();
                let y = (below as f32 + wave * thick as f32).round() as usize;
                let y = y.min(cell_h - thick);
                fill(pixels, width, x + part, y, 1, thick, look.line);
            }
        }
        if look.style & STRIKE != 0 {
            let middle = (cell.baseline * 0.68) as usize;
            fill(pixels, width, x, middle, cell_w, thick, look.text);
        }
    }
}

/// Fills a part of a line. Nothing below it stays.
fn fill(pixels: &mut [u8], width: usize, x: usize, y: usize, w: usize, h: usize, color: Color) {
    let [red, green, blue, opacity] = color;
    let part = |value: u8| (value as u32 * opacity as u32 / 255) as u8;
    let color = [part(red), part(green), part(blue), opacity];
    let right = (x + w).min(width);
    for row in pixels.chunks_exact_mut(width * 4).skip(y).take(h) {
        for pixel in row[x.min(right) * 4..right * 4].chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
    }
}

/// Lines and blocks that have to touch the next place without a gap. Fonts
/// can't do that at every size. Returns false for all other characters.
fn boxes(
    pixels: &mut [u8],
    width: usize,
    x: usize,
    (w, h): (usize, usize),
    thick: usize,
    look: &Look,
) -> bool {
    let color = look.text;
    let mut fill = |left: usize, top: usize, w: usize, h: usize, color: Color| {
        fill(pixels, width, x + left, top, w, h, color);
    };
    let code = look.char as u32;
    match code {
        // Parts of a block, from the bottom and from the left.
        0x2580 => fill(0, 0, w, h / 2, color),
        0x2581..=0x2588 => {
            let part = (h * (code - 0x2580) as usize + 4) / 8;
            fill(0, h - part, w, part, color);
        }
        0x2589..=0x258f => fill(0, 0, (w * (0x2590 - code) as usize + 4) / 8, h, color),
        0x2590 => fill(w / 2, 0, w - w / 2, h, color),
        0x2591..=0x2593 => {
            let amount = (code - 0x2590) as f32 * 0.25;
            fill(0, 0, w, h, mix(look.back, color, amount));
        }
        0x2594 => fill(0, 0, w, h.div_ceil(8), color),
        0x2595 => fill(w - w.div_ceil(8), 0, w.div_ceil(8), h, color),
        0x2596..=0x259f => {
            // Which quarters are filled: 1 upper left, 2 upper right, 4 lower
            // left, 8 lower right.
            let quarters = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14][(code - 0x2596) as usize];
            for (bit, left, top) in [(1, 0, 0), (2, w / 2, 0), (4, 0, h / 2), (8, w / 2, h / 2)] {
                if quarters & bit != 0 {
                    let right = if left == 0 { w / 2 } else { w - w / 2 };
                    let bottom = if top == 0 { h / 2 } else { h - h / 2 };
                    fill(left, top, right, bottom, color);
                }
            }
        }
        _ => {
            // Lines from the middle: up, right, down, left. 1 is thin, 2 thick,
            // 3 double.
            let Some(arms) = arms(look.char) else {
                return false;
            };
            let double = arms.contains(&3);
            let gap = thick.max(1);
            let (middle_x, middle_y) = ((w - thick) / 2, (h - thick) / 2);
            for (side, kind) in arms.into_iter().enumerate() {
                if kind == 0 {
                    continue;
                }
                let line = if kind == 2 { thick * 2 } else { thick };
                let shifts: &[isize] = match kind {
                    3 => &[-1, 1],
                    _ => &[0],
                };
                for shift in shifts {
                    let shift = shift * (gap as isize + thick as isize / 2);
                    let at = |middle: usize| {
                        (middle as isize + shift - (line - thick) as isize / 2).max(0) as usize
                    };
                    // The lines overlap in the middle, so corners are closed.
                    let over = if double { gap + thick } else { line };
                    match side {
                        0 => fill(at(middle_x), 0, line, middle_y + over, color),
                        2 => {
                            let top = middle_y.saturating_sub(over - thick);
                            fill(at(middle_x), top, line, h - top, color);
                        }
                        3 => fill(0, at(middle_y), (middle_x + over).min(w), line, color),
                        _ => {
                            let left = middle_x.saturating_sub(over - thick);
                            fill(left, at(middle_y), w - left, line, color);
                        }
                    }
                }
            }
        }
    }
    true
}

/// Which ways the lines of a character go: up, right, down, left.
fn arms(char: char) -> Option<[u8; 4]> {
    Some(match char {
        '─' | '╌' | '┄' | '┈' => [0, 1, 0, 1],
        '━' | '╍' | '┅' | '┉' => [0, 2, 0, 2],
        '│' | '╎' | '┆' | '┊' => [1, 0, 1, 0],
        '┃' | '╏' | '┇' | '┋' => [2, 0, 2, 0],
        '┌' => [0, 1, 1, 0],
        '┐' => [0, 0, 1, 1],
        '└' => [1, 1, 0, 0],
        '┘' => [1, 0, 0, 1],
        '├' => [1, 1, 1, 0],
        '┤' => [1, 0, 1, 1],
        '┬' => [0, 1, 1, 1],
        '┴' => [1, 1, 0, 1],
        '┼' => [1, 1, 1, 1],
        '┏' => [0, 2, 2, 0],
        '┓' => [0, 0, 2, 2],
        '┗' => [2, 2, 0, 0],
        '┛' => [2, 0, 0, 2],
        '┣' => [2, 2, 2, 0],
        '┫' => [2, 0, 2, 2],
        '┳' => [0, 2, 2, 2],
        '┻' => [2, 2, 0, 2],
        '╋' => [2, 2, 2, 2],
        '═' => [0, 3, 0, 3],
        '║' => [3, 0, 3, 0],
        '╔' => [0, 3, 3, 0],
        '╗' => [0, 0, 3, 3],
        '╚' => [3, 3, 0, 0],
        '╝' => [3, 0, 0, 3],
        '╠' => [3, 3, 3, 0],
        '╣' => [3, 0, 3, 3],
        '╦' => [0, 3, 3, 3],
        '╩' => [3, 3, 0, 3],
        '╬' => [3, 3, 3, 3],
        '╴' => [0, 0, 0, 1],
        '╵' => [1, 0, 0, 0],
        '╶' => [0, 1, 0, 0],
        '╷' => [0, 0, 1, 0],
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(sym: Keysym, text: &str, held: &str) -> KeyPress {
        KeyPress {
            sym,
            code: 0,
            shortcut: String::new(),
            key: None,
            text: text.into(),
            ctrl: held.contains('c'),
            alt: held.contains('a'),
            shift: held.contains('s'),
            logo: false,
        }
    }

    #[test]
    fn keys() {
        let send = |sym, text: &str, held: &str| {
            let bytes = encode(&press(sym, text, held), TermMode::NONE);
            bytes.map(|bytes| String::from_utf8(bytes).unwrap())
        };
        let is = |text: &str| Some(text.to_string());
        assert_eq!(send(Keysym::a, "ž", ""), is("ž"));
        assert_eq!(send(Keysym::c, "\x03", "c"), is("\x03"));
        assert_eq!(send(Keysym::b, "b", "a"), is("\x1bb"));
        assert_eq!(send(Keysym::Up, "", ""), is("\x1b[A"));
        assert_eq!(send(Keysym::Right, "", "c"), is("\x1b[1;5C"));
        assert_eq!(send(Keysym::Delete, "\x7f", ""), is("\x1b[3~"));
        assert_eq!(send(Keysym::BackSpace, "\x08", ""), is("\x7f"));
        assert_eq!(send(Keysym::F5, "", "s"), is("\x1b[15;2~"));
        assert_eq!(send(Keysym::Shift_L, "", "s"), None);
        let app = encode(&press(Keysym::Up, "", ""), TermMode::APP_CURSOR);
        assert_eq!(app, Some(b"\x1bOA".to_vec()));
    }

    #[test]
    fn addresses() {
        let find = |text: &str, place: usize| {
            let chars: Vec<char> = text.chars().collect();
            address(&chars, place).map(|(from, to)| chars[from..to].iter().collect::<String>())
        };
        let text = "see (https://a.org/b_(c)). ok";
        assert_eq!(find(text, 10).as_deref(), Some("https://a.org/b_(c)"));
        assert_eq!(find(text, 1), None);
        assert_eq!(find("x=http://a.b,", 5).as_deref(), Some("http://a.b"));
        assert_eq!(find("x=http://a.b,", 0), None);
    }

    #[test]
    fn lines_touch_the_edges() {
        let look = |char| Look {
            char,
            text: [255; 4],
            back: [0, 0, 0, 255],
            style: 0,
            line: [255; 4],
        };
        let (w, h) = (9, 18);
        let draw = |char| {
            let mut pixels = vec![0; w * h * 4];
            assert!(boxes(&mut pixels, w, 0, (w, h), 1, &look(char)), "{char}");
            move |x: usize, y: usize| pixels[(y * w + x) * 4] > 0
        };
        let cross = draw('┼');
        assert!(cross(0, 8) && cross(8, 8) && cross(4, 0) && cross(4, 17));
        let corner = draw('┌');
        assert!(corner(8, 8) && corner(4, 17) && !corner(4, 0) && !corner(0, 8));
        let full = draw('█');
        assert!(full(0, 0) && full(8, 17));
        let half = draw('▄');
        assert!(!half(0, 0) && half(0, 17));
        assert!(!boxes(&mut [0; 9 * 18 * 4], w, 0, (w, h), 1, &look('a')));
    }
}
