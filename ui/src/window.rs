// SPDX-License-Identifier: GPL-3.0-only

//! The window of a program.
//!
//! A program is something that implements `Program`. `run` opens its window and
//! calls `draw` whenever something changed, never more often than the screen can
//! show it. What the program wants from the window goes through `Win`.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, Region},
    delegate_compositor, delegate_keyboard, delegate_output, delegate_pointer,
    delegate_primary_selection, delegate_registry, delegate_seat, delegate_shm, delegate_xdg_shell,
    delegate_xdg_window,
    output::{OutputHandler, OutputState},
    primary_selection::{
        PrimarySelectionManagerState,
        device::{PrimarySelectionDevice, PrimarySelectionDeviceHandler},
        selection::{PrimarySelectionSource, PrimarySelectionSourceHandler},
    },
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            channel::{self, Sender, channel},
            timer::{TimeoutAction, Timer},
        },
        calloop_wayland_source::WaylandSource,
        client::{
            Connection, Proxy, QueueHandle,
            globals::registry_queue_init,
            protocol::{
                wl_keyboard::WlKeyboard,
                wl_output::{Transform, WlOutput},
                wl_pointer::WlPointer,
                wl_seat::WlSeat,
                wl_surface::WlSurface,
                wl_touch::WlTouch,
            },
        },
        protocols::wp::primary_selection::zv1::client::{
            zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1,
            zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
        },
        protocols::xdg::shell::client::xdg_toplevel::ResizeEdge,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{
            BTN_MIDDLE, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler, slot::SlotPool},
};

pub use smithay_client_toolkit::seat::{keyboard, pointer::CursorIcon};

use crate::{
    canvas::{Fonts, Rect},
    clipboard::Clipboard,
    files, handle_clipboard, handle_touch,
    icons::Icons,
    lang,
    look::Look,
    theme::Theme,
    touch::{self, Touch, Touched},
    ui::{Align, Button, Input, Key, Memory, Painter, TEXT, Ui},
    wayland::{Screen, button, key, scroll, shortcut, watch_folder},
};

/// What a window needs to know before it opens.
pub struct Options {
    /// The name of the ".desktop" file. Also the folder of the settings.
    pub id: &'static str,
    pub title: String,
    pub size: (u32, u32),
    pub smallest: (u32, u32),
}

pub trait Program: 'static {
    /// Paints all of `win.area` and handles what the user does there.
    fn draw(&mut self, ui: &mut Ui, win: &mut Win);

    /// How it should look now. This is asked again after settings changed.
    fn look(&self) -> Look;

    /// A key was pressed. Return true if it was used, so no control gets it.
    fn key(&mut self, _key: &KeyPress, _win: &mut Win) -> bool {
        false
    }

    fn pasted(&mut self, _what: Pasted, _win: &mut Win) {}

    /// Somebody called `Waker::wake`, or `Win::wake_in` is over.
    fn woken(&mut self, _win: &mut Win) {}

    /// The settings of the app or of the desktop changed.
    fn settings_changed(&mut self, _win: &mut Win) {}

    /// The window gets or loses the keyboard.
    fn focused(&mut self, _focused: bool, _win: &mut Win) {}

    /// The user wants to close the window.
    fn may_close(&mut self, _win: &mut Win) -> bool {
        true
    }

    /// Whether something behind the window can be seen through it.
    fn see_through(&self) -> bool {
        false
    }
}

pub struct KeyPress {
    pub sym: Keysym,
    /// Which key on the keyboard, no matter what the layout says. 2 to 10 are
    /// the ones for 1 to 9.
    pub code: u32,
    /// Like "Ctrl+Shift+T", see `shortcut` in wayland.rs.
    pub shortcut: String,
    pub key: Option<Key>,
    /// What it types. With Ctrl, that is a control character.
    pub text: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The Windows key.
    pub logo: bool,
}

pub enum Pasted {
    Text(String),
    /// Files, and whether they should be moved.
    Files(Vec<PathBuf>, bool),
}

/// Wakes the window up from another thread.
#[derive(Clone)]
pub struct Waker {
    sender: Sender<()>,
    /// It was called already and nobody looked yet.
    pending: Arc<AtomicBool>,
}

impl Waker {
    pub fn wake(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.sender.send(());
        }
    }
}

enum Todo {
    Close,
    Title(String),
    Copy(Vec<(&'static str, Vec<u8>)>),
    /// What is selected, for the middle mouse button.
    Select(String),
    Paste,
    PasteSelected,
    Wake(Duration),
    Maximize,
    Fullscreen(bool),
}

/// The program's side of the window.
pub struct Win {
    /// Where the program may draw.
    pub area: Rect,
    pub focused: bool,
    pub fullscreen: bool,
    waker: Waker,
    todo: Vec<Todo>,
    cursor: CursorIcon,
    redraw: bool,
}

impl Win {
    /// Draws again soon. After keys and clicks, that happens anyway.
    pub fn redraw(&mut self) {
        self.redraw = true;
    }
    pub fn waker(&self) -> Waker {
        self.waker.clone()
    }
    /// Calls `Program::woken` later. A new time replaces the old one.
    pub fn wake_in(&mut self, time: Duration) {
        self.todo.push(Todo::Wake(time));
    }
    /// Closes the window without asking `may_close`.
    pub fn close(&mut self) {
        self.todo.push(Todo::Close);
    }
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.todo.push(Todo::Title(title.into()));
    }
    pub fn copy_text(&mut self, text: impl Into<String>) {
        let text = text.into().into_bytes();
        let kinds = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        self.copy(kinds.map(|kind| (kind, text.clone())).to_vec());
    }
    /// See `clipboard::files` for files.
    pub fn copy(&mut self, content: Vec<(&'static str, Vec<u8>)>) {
        self.todo.push(Todo::Copy(content));
    }
    pub fn select_text(&mut self, text: impl Into<String>) {
        self.todo.push(Todo::Select(text.into()));
    }
    /// `Program::pasted` gets it.
    pub fn paste(&mut self) {
        self.todo.push(Todo::Paste);
    }
    pub fn paste_selected(&mut self) {
        self.todo.push(Todo::PasteSelected);
    }
    /// The shape of the mouse pointer, until the next time something is drawn.
    pub fn set_cursor(&mut self, cursor: CursorIcon) {
        self.cursor = cursor;
    }
    pub fn toggle_maximized(&mut self) {
        self.todo.push(Todo::Maximize);
    }
    pub fn set_fullscreen(&mut self, on: bool) {
        self.fullscreen = on;
        self.todo.push(Todo::Fullscreen(on));
    }
}

/// Opens the window and stays here until it is closed.
pub fn run<P: Program>(options: Options, make: impl FnOnce(&mut Win) -> Result<P>) -> Result<()> {
    let connection = Connection::connect_to_env().context("No Wayland desktop is running")?;
    let (globals, queue) = registry_queue_init::<Shell>(&connection)?;
    let qh = queue.handle();
    let mut events = EventLoop::<Shell>::try_new()?;
    let handle = events.handle();

    let (sender, wakes) = channel();
    let mut win = Win {
        area: Rect::default(),
        focused: false,
        fullscreen: false,
        waker: Waker {
            sender,
            pending: Arc::default(),
        },
        todo: Vec::new(),
        cursor: CursorIcon::Default,
        redraw: false,
    };
    let program = make(&mut win)?;
    let look = program.look();
    lang::set_czech(look.czech);

    let compositor = CompositorState::bind(&globals, &qh)?;
    let shell = XdgShell::bind(&globals, &qh)?;
    let surface = compositor.create_surface(&qh);
    let window = shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title(options.title.clone());
    window.set_app_id(options.id);
    window.set_min_size(Some(options.smallest));
    window.commit();

    let shm = Shm::bind(&globals, &qh)?;
    let mut shell = Shell {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        pool: SlotPool::new((options.size.0 * options.size.1 * 4) as usize, &shm)?,
        shm,
        clipboard: Clipboard::new(&globals, &qh),
        primary: PrimarySelectionManagerState::bind(&globals, &qh).ok(),
        primary_device: None,
        selected: None,
        compositor,
        connection: connection.clone(),
        qh: qh.clone(),
        events: handle.clone(),
        painter: Some(painter(&look)?),
        look,
        window,
        title: options.title.clone(),
        options,
        size: (0, 0),
        scale: 1.0,
        own_frame: false,
        maximized: false,
        memory: Memory::default(),
        screen: Screen::default(),
        picture: None,
        waiting: false,
        needs_draw: false,
        pointer: None,
        shape: None,
        seat: None,
        touch: Touch::default(),
        keyboard: None,
        modifiers: Modifiers::default(),
        serial: 0,
        click: None,
        timer: None,
        closed: false,
        ask_to_close: false,
        program: Some(Box::new(program)),
        win: Some(win),
    };

    WaylandSource::new(connection, queue)
        .insert(events.handle())
        .map_err(|err| err.error)?;
    handle
        .insert_source(wakes, |event, _, shell| {
            if let channel::Event::Msg(()) = event {
                shell.with(|program, win, _| {
                    win.waker.pending.store(false, Ordering::Release);
                    program.woken(win);
                });
            }
        })
        .map_err(|err| err.error)?;
    let own = files::config_home().join(shell.options.id);
    let desktop = files::config_home().join("desktop");
    std::fs::create_dir_all(&own)?;
    for folder in [own, desktop] {
        if folder.is_dir()
            && let Err(err) = watch_folder(&handle, &folder, Shell::settings_changed)
        {
            eprintln!("Couldn't watch the settings: {err}");
        }
    }

    shell.do_todo();
    while !shell.closed {
        // The desktop tells when the next picture can come, but not after one
        // that looked the same as the last one.
        let soon = shell.needs_draw && !shell.waiting;
        events.dispatch(soon.then_some(Duration::from_millis(2)), &mut shell)?;
        shell.present();
    }
    Ok(())
}

fn painter(look: &Look) -> Result<Painter> {
    Ok(Painter {
        fonts: Fonts::new(&look.font)?,
        icons: Icons::new(&look.icon_theme),
    })
}

struct Shell {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    shm: Shm,
    pool: SlotPool,
    clipboard: Clipboard,
    primary: Option<PrimarySelectionManagerState>,
    primary_device: Option<PrimarySelectionDevice>,
    selected: Option<(PrimarySelectionSource, Arc<String>)>,
    compositor: CompositorState,
    connection: Connection,
    qh: QueueHandle<Self>,
    events: LoopHandle<'static, Self>,
    /// These are only taken out while they are used.
    painter: Option<Painter>,
    program: Option<Box<dyn Program>>,
    win: Option<Win>,

    look: Look,
    options: Options,
    title: String,
    window: Window,
    /// Zero until the window manager tells us.
    size: (u32, u32),
    scale: f32,
    /// The window manager draws no title bar, so we do.
    own_frame: bool,
    maximized: bool,
    memory: Memory,
    screen: Screen,
    /// Drawn, but not on the screen yet.
    picture: Option<tiny_skia::Pixmap>,
    /// The screen isn't ready for another picture yet.
    waiting: bool,
    needs_draw: bool,
    pointer: Option<ThemedPointer>,
    /// The shape that the mouse pointer has now.
    shape: Option<CursorIcon>,
    seat: Option<WlSeat>,
    touch: Touch,
    keyboard: Option<WlKeyboard>,
    modifiers: Modifiers,
    /// The number of the last key or click.
    serial: u32,
    /// When and where the last click was, and how many there were in a row.
    click: Option<(Instant, (f64, f64), u32)>,
    timer: Option<RegistrationToken>,
    closed: bool,
    /// The button of our own title bar was used.
    ask_to_close: bool,
}

/// The height of our own title bar, for desktops that have none.
const TITLE_BAR: f32 = 34.0;

impl Shell {
    /// Lets the program do something, and then what it asked for.
    fn with<T>(
        &mut self,
        call: impl FnOnce(&mut dyn Program, &mut Win, &Memory) -> T,
    ) -> Option<T> {
        let mut program = self.program.take()?;
        let result = self.win.as_mut().map(|win| {
            let result = call(program.as_mut(), win, &self.memory);
            self.needs_draw |= std::mem::take(&mut win.redraw);
            result
        });
        self.program = Some(program);
        self.do_todo();
        result
    }

    fn do_todo(&mut self) {
        let todo = self.win.as_mut().map(|win| std::mem::take(&mut win.todo));
        for todo in todo.into_iter().flatten() {
            match todo {
                Todo::Close => self.closed = true,
                Todo::Title(title) => {
                    if title != self.title {
                        self.window.set_title(title.clone());
                        self.title = title;
                        self.needs_draw |= self.own_frame;
                    }
                }
                Todo::Copy(content) => self.clipboard.copy(&self.qh, self.serial, content),
                Todo::Select(text) => {
                    if let (Some(primary), Some(device)) = (&self.primary, &self.primary_device) {
                        let kinds = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
                        let source = primary.create_selection_source(&self.qh, kinds);
                        source.set_selection(device, self.serial);
                        self.selected = Some((source, Arc::new(text)));
                    }
                }
                Todo::Paste => self.paste(),
                Todo::PasteSelected => self.paste_selected(),
                Todo::Wake(time) => {
                    if let Some(timer) = self.timer.take() {
                        self.events.remove(timer);
                    }
                    let timer = Timer::from_duration(time);
                    let timer = self.events.insert_source(timer, |_, _, shell| {
                        shell.timer = None;
                        shell.with(|program, win, _| program.woken(win));
                        TimeoutAction::Drop
                    });
                    self.timer = timer.ok();
                }
                Todo::Maximize if self.maximized => self.window.unset_maximized(),
                Todo::Maximize => self.window.set_maximized(),
                Todo::Fullscreen(true) => self.window.set_fullscreen(None),
                Todo::Fullscreen(false) => self.window.unset_fullscreen(),
            }
        }
    }

    fn paste(&mut self) {
        if self.clipboard.has_files() {
            self.clipboard
                .paste_files(&self.events, |shell, files, cut| {
                    shell.got(Pasted::Files(files, cut));
                });
            return;
        }
        let kinds = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        self.clipboard.paste(&self.events, &kinds, |shell, text| {
            shell.got(Pasted::Text(String::from_utf8_lossy(&text).into_owned()));
        });
    }

    fn got(&mut self, what: Pasted) {
        self.needs_draw = true;
        match what {
            // A text field that is in use gets it.
            Pasted::Text(text) if self.memory.focus.is_some() => self.run(Input {
                text: text.replace('\n', " "),
                ..Default::default()
            }),
            what => {
                self.with(|program, win, _| program.pasted(what, win));
            }
        }
    }

    fn paste_selected(&mut self) {
        // Our own text doesn't need to go around.
        if let Some((_, text)) = &self.selected {
            let text = text.to_string();
            return self.got(Pasted::Text(text));
        }
        let offer =
            (self.primary_device.as_ref()).and_then(|device| device.data().selection_offer());
        let Some(offer) = offer else { return };
        let kinds = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        let kind = offer.with_mime_types(|has| {
            let known = |kind: &&&str| has.iter().any(|other| other == **kind);
            kinds.iter().find(known).map(|kind| kind.to_string())
        });
        let Some(Ok(mut pipe)) = kind.map(|kind| offer.receive(kind)) else {
            return;
        };
        let (sender, finished) = channel();
        let added = self.events.insert_source(finished, |event, _, shell| {
            if let channel::Event::Msg(text) = event {
                shell.got(Pasted::Text(text));
            }
        });
        if added.is_ok() {
            std::thread::spawn(move || {
                let mut text = Vec::new();
                if std::io::Read::read_to_end(&mut pipe, &mut text).is_ok() {
                    let _ = sender.send(String::from_utf8_lossy(&text).into_owned());
                }
            });
        }
    }

    fn settings_changed(&mut self) {
        self.with(|program, win, _| program.settings_changed(win));
        let Some(look) = self.program.as_ref().map(|program| program.look()) else {
            return;
        };
        if look != self.look {
            lang::set_czech(look.czech);
            match painter(&look) {
                Ok(painter) => self.painter = Some(painter),
                Err(err) => eprintln!("Couldn't use this font: {err}"),
            }
            self.look = look;
        }
        self.needs_draw = true;
    }

    /// Runs the program with an input, until nothing changes anymore.
    fn run(&mut self, mut input: Input) {
        if self.size.0 == 0 {
            return;
        }
        input.shift = self.modifiers.shift;
        input.ctrl = self.modifiers.ctrl;
        input.alt = self.modifiers.alt;
        let size = (self.size.0 as f32, self.size.1 as f32);
        // Usually once, or twice when the first run changed something.
        for _ in 0..6 {
            self.needs_draw = false;
            let (Some(mut painter), Some(mut program), Some(mut win)) =
                (self.painter.take(), self.program.take(), self.win.take())
            else {
                return;
            };
            let mut memory = std::mem::take(&mut self.memory);
            if let Some(picture) = self.picture.take() {
                memory.spare = Some(picture);
            }
            let held = Input {
                shift: input.shift,
                ctrl: input.ctrl,
                alt: input.alt,
                ..Default::default()
            };
            let theme = Theme::new(&self.look);
            let input = std::mem::replace(&mut input, held);
            let mut ui = Ui::new(&mut painter, &mut memory, theme, input, size, self.scale);
            win.area = Rect::new(0.0, 0.0, size.0, size.1);
            win.cursor = CursorIcon::Default;
            if self.own_frame && !win.fullscreen {
                self.title_bar(&mut ui, &mut win);
            }
            program.draw(&mut ui, &mut win);
            if self.own_frame && !self.maximized && !win.fullscreen {
                let edge = ui.theme.border;
                ui.outline(Rect::new(0.0, 0.0, size.0, size.1), 0.0, edge);
            }
            self.picture = Some(ui.finish());
            if let Some(text) = memory.copied.take() {
                win.copy_text(text);
            }
            let again = memory.again || std::mem::take(&mut win.redraw);
            self.memory = memory;
            self.painter = Some(painter);
            self.program = Some(program);
            self.win = Some(win);
            self.do_todo();
            if !again {
                break;
            }
        }
        let shape = self.win.as_ref().map(|win| win.cursor);
        self.set_shape(shape.unwrap_or_default());
    }

    fn set_shape(&mut self, shape: CursorIcon) {
        if self.shape != Some(shape)
            && self.memory.mouse.is_some()
            && let Some(pointer) = &self.pointer
            && pointer.set_cursor(&self.connection, shape).is_ok()
        {
            self.shape = Some(shape);
        }
    }

    /// Puts what was drawn on the screen, if that is ready for it.
    fn present(&mut self) {
        if self.waiting {
            return;
        }
        if self.needs_draw {
            self.run(Input::default());
        }
        if let Some(picture) = self.picture.take() {
            let surface = self.window.wl_surface();
            self.waiting = self.screen.show(
                &mut self.pool,
                &self.shm,
                &self.qh,
                surface,
                picture,
                self.scale,
                &mut self.memory.spare,
            );
            self.needs_draw |= self.memory.moving;
        }
    }

    /// For desktops where windows draw it themselves, such as GNOME.
    fn title_bar(&mut self, ui: &mut Ui, win: &mut Win) {
        let bar = Rect::new(0.0, 0.0, win.area.w, TITLE_BAR);
        ui.fill(bar, 0.0, ui.theme.frame);
        let grip = Rect::new(0.0, 0.0, bar.w - 3.0 * 44.0, bar.h);
        let response = ui.touch("title bar", grip);
        if let Some(seat) = &self.seat {
            if response.hovered && ui.input.press == Some(Button::Left) {
                match ui.input.clicks {
                    2 => win.toggle_maximized(),
                    _ => {
                        self.window.move_(seat, self.serial);
                        ui.memory.release();
                    }
                }
            } else if response.right() {
                let (x, y) = ui.memory.mouse.unwrap_or_default();
                (self.window).show_window_menu(seat, self.serial, (x as i32, y as i32));
            }
        }
        let title = Rect::new(14.0, 0.0, grip.w - 20.0, bar.h);
        ui.text(title, Align::Left, ui.style(TEXT), &self.title);
        let place = |index: f32| Rect::new(grip.w + index * 44.0, 0.0, 44.0, bar.h);
        if ui.small_icon_button("minimize", place(0.0), "minus") {
            self.window.set_minimized();
        }
        if ui.small_icon_button("maximize", place(1.0), "maximize") {
            win.toggle_maximized();
        }
        if ui.small_icon_button("close", place(2.0), "close") {
            self.ask_to_close = true;
        }
        win.area.y += TITLE_BAR;
        win.area.h -= TITLE_BAR;
    }

    /// The edge of the window at this place, if we have to handle that.
    fn edge(&self, (x, y): (f64, f64)) -> Option<(ResizeEdge, CursorIcon)> {
        if !self.own_frame || self.maximized {
            return None;
        }
        let (width, height) = (self.size.0 as f64, self.size.1 as f64);
        let near = |distance: f64| distance < 5.0;
        let (left, right) = (near(x), near(width - x));
        let (top, bottom) = (near(y), near(height - y));
        Some(match (left, right, top, bottom) {
            (true, _, true, _) => (ResizeEdge::TopLeft, CursorIcon::NwseResize),
            (_, true, _, true) => (ResizeEdge::BottomRight, CursorIcon::NwseResize),
            (_, true, true, _) => (ResizeEdge::TopRight, CursorIcon::NeswResize),
            (true, _, _, true) => (ResizeEdge::BottomLeft, CursorIcon::NeswResize),
            (true, ..) => (ResizeEdge::Left, CursorIcon::EwResize),
            (_, true, ..) => (ResizeEdge::Right, CursorIcon::EwResize),
            (_, _, true, _) => (ResizeEdge::Top, CursorIcon::NsResize),
            (_, _, _, true) => (ResizeEdge::Bottom, CursorIcon::NsResize),
            _ => return None,
        })
    }

    fn key(&mut self, event: &KeyEvent) {
        let shortcut = shortcut(event, &self.modifiers);
        let (named, text) = key(event, self.modifiers.ctrl || self.modifiers.logo);
        let press = KeyPress {
            sym: event.keysym,
            code: event.raw_code,
            shortcut: shortcut.clone().unwrap_or_default(),
            key: named,
            text: event.utf8.clone().unwrap_or_default(),
            ctrl: self.modifiers.ctrl,
            alt: self.modifiers.alt,
            shift: self.modifiers.shift,
            logo: self.modifiers.logo,
        };
        let used = self.with(|program, win, _| program.key(&press, win));
        if used == Some(true) || self.closed {
            return;
        }
        if self.memory.focus.is_some() && shortcut.as_deref() == Some("Ctrl+V") {
            return self.paste();
        }
        if named.is_some() || !text.is_empty() || shortcut.is_some() {
            self.run(Input {
                key: named,
                text,
                shortcut,
                ..Default::default()
            });
        }
    }

    fn close(&mut self) {
        if self.with(|program, win, _| program.may_close(win)) != Some(false) {
            self.closed = true;
        }
        self.needs_draw = true;
    }
}

impl WindowHandler for Shell {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.close();
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        let (width, height) = configure.new_size;
        let size = |new: Option<std::num::NonZeroU32>, old: u32, default: u32| match (new, old) {
            (Some(new), _) => new.get(),
            (None, 0) => default,
            (None, old) => old,
        };
        self.size = (
            size(width, self.size.0, self.options.size.0),
            size(height, self.size.1, self.options.size.1),
        );
        self.maximized = configure.is_maximized();
        self.own_frame = configure.decoration_mode == DecorationMode::Client;
        if let Some(win) = &mut self.win {
            win.fullscreen = configure.is_fullscreen();
        }
        // What is behind doesn't need to be drawn, unless one can see it.
        let clear = (self.program.as_ref()).is_some_and(|program| program.see_through());
        let region = Region::new(&self.compositor).ok().filter(|_| !clear);
        if let Some(region) = &region {
            region.add(0, 0, self.size.0 as i32, self.size.1 as i32);
        }
        let region = region.as_ref().map(|region| region.wl_region());
        self.window.wl_surface().set_opaque_region(region);
        self.waiting = false;
        self.needs_draw = true;
    }
}

impl Touched for Shell {
    fn touch(&mut self) -> &mut Touch {
        &mut self.touch
    }

    fn loop_handle(&self) -> LoopHandle<'static, Self> {
        self.events.clone()
    }

    fn memory(&mut self, _: &WlSurface) -> Option<&mut Memory> {
        Some(&mut self.memory)
    }

    /// Also for a finger, which works like a mouse.
    fn mouse_event(&mut self, event: &PointerEvent) {
        let position = match event.kind {
            PointerEventKind::Leave { .. } => None,
            _ => Some((event.position.0 as f32, event.position.1 as f32)),
        };
        if let PointerEventKind::Enter { .. } = event.kind {
            self.shape = None;
        }
        self.needs_draw |= self.memory.move_mouse(position) || self.memory.moving;
        let mut input = Input::default();
        match &event.kind {
            PointerEventKind::Press {
                button: code,
                serial,
                ..
            } => {
                self.serial = *serial;
                if let (Some((edge, _)), Some(seat)) = (self.edge(event.position), &self.seat) {
                    self.window.resize(seat, *serial, edge);
                    return;
                }
                input.press = button(*code);
                let near =
                    |(x, y): (f64, f64)| (event.position.0 - x).hypot(event.position.1 - y) < 6.0;
                let count = match self.click {
                    Some((when, place, count))
                        if when.elapsed() < Duration::from_millis(400) && near(place) =>
                    {
                        count % 3 + 1
                    }
                    _ => 1,
                };
                self.click = Some((Instant::now(), event.position, count));
                input.clicks = count;
            }
            PointerEventKind::Release {
                button: code,
                serial,
                ..
            } => {
                self.serial = *serial;
                input.release = button(*code);
                if *code == BTN_MIDDLE && self.memory.focus.is_some() {
                    self.paste_selected();
                }
            }
            PointerEventKind::Axis { vertical, .. } => {
                let (pixels, wheel) = scroll(vertical);
                self.memory.scroll(pixels, wheel);
                self.needs_draw |= pixels != 0.0;
            }
            PointerEventKind::Enter { .. } => {
                let shape = self.win.as_ref().map(|win| win.cursor);
                self.set_shape(shape.unwrap_or_default());
            }
            PointerEventKind::Motion { .. } => {
                if let Some((_, shape)) = self.edge(event.position) {
                    self.set_shape(shape);
                } else if self.own_frame && !self.needs_draw {
                    let shape = self.win.as_ref().map(|win| win.cursor);
                    self.set_shape(shape.unwrap_or_default());
                }
            }
            _ => {}
        }
        if input.press.is_some() || input.release.is_some() {
            self.run(input);
            if std::mem::take(&mut self.ask_to_close) {
                self.close();
            }
        }
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if event.surface == *self.window.wl_surface() {
                self.mouse_event(event);
            }
        }
    }
}

impl KeyboardHandler for Shell {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.serial = serial;
        self.with(|program, win, _| {
            win.focused = true;
            program.focused(true, win);
        });
        self.needs_draw = true;
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: &WlSurface,
        _: u32,
    ) {
        self.modifiers = Modifiers::default();
        self.with(|program, win, _| {
            win.focused = false;
            program.focused(false, win);
        });
        self.needs_draw = true;
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.serial = serial;
        self.key(&event);
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.key(&event);
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        _: RawModifiers,
        _: u32,
    ) {
        self.modifiers = modifiers;
    }
}

impl CompositorHandler for Shell {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        scale: i32,
    ) {
        self.scale = scale.max(1) as f32;
        self.needs_draw = true;
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: Transform,
    ) {
    }

    /// The screen is ready for another picture.
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlSurface, _: u32) {
        self.waiting = false;
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlSurface,
        _: &WlOutput,
    ) {
    }
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: WlSeat,
        capability: Capability,
    ) {
        self.seat.get_or_insert_with(|| seat.clone());
        self.clipboard.add_seat(qh, &seat);
        if self.primary_device.is_none() {
            let primary = self.primary.as_ref();
            self.primary_device = primary.map(|primary| primary.get_selection_device(qh, &seat));
        }
        match capability {
            Capability::Pointer if self.pointer.is_none() => {
                let surface = self.compositor.create_surface(qh);
                let theme = ThemeSpec::System;
                let shm = self.shm.wl_shm();
                let pointer = (self.seats).get_pointer_with_theme(qh, &seat, shm, surface, theme);
                self.pointer = pointer.ok();
            }
            Capability::Touch if self.touch.device.is_none() => {
                self.touch.device = self.seats.get_touch(qh, &seat).ok();
            }
            Capability::Keyboard if self.keyboard.is_none() => {
                let repeat = Box::new(|shell: &mut Shell, _: &WlKeyboard, event| shell.key(&event));
                let events = self.events.clone();
                let seats = &mut self.seats;
                self.keyboard = seats
                    .get_keyboard_with_repeat(qh, &seat, None, events, repeat)
                    .ok();
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Pointer => {
                self.pointer = None;
                self.needs_draw |= self.memory.move_mouse(None);
            }
            Capability::Touch => {
                touch::cancel(self);
                if let Some(device) = self.touch.device.take() {
                    device.release();
                }
            }
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboard.take() {
                    keyboard.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlSeat) {}
}

impl PrimarySelectionDeviceHandler for Shell {
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpPrimarySelectionDeviceV1,
    ) {
    }
}

impl PrimarySelectionSourceHandler for Shell {
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &ZwpPrimarySelectionSourceV1,
        _: String,
        mut pipe: smithay_client_toolkit::data_device_manager::WritePipe,
    ) {
        if let Some((_, text)) = &self.selected {
            let text = text.clone();
            std::thread::spawn(move || {
                let _ = std::io::Write::write_all(&mut pipe, text.as_bytes());
            });
        }
    }

    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &ZwpPrimarySelectionSourceV1,
    ) {
        if (self.selected.as_ref()).is_some_and(|(ours, _)| ours.inner().id() == source.id()) {
            self.selected = None;
        }
    }
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: WlOutput) {}
}

impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(Shell);
delegate_keyboard!(Shell);
delegate_output!(Shell);
delegate_pointer!(Shell);
delegate_primary_selection!(Shell);
delegate_registry!(Shell);
delegate_seat!(Shell);
delegate_shm!(Shell);
delegate_xdg_shell!(Shell);
delegate_xdg_window!(Shell);
handle_touch!(Shell);
handle_clipboard!(Shell);
