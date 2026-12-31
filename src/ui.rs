use std::{cell::Cell, error::Error, num::NonZeroU32, os::fd::AsRawFd, rc::Rc, time::Duration};

use egui::{Button, Color32, Key, Modifiers, RichText, Slider, Ui, ViewportId, vec2};
use gio::{glib, prelude::*};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoop},
    platform::{
        pump_events::{EventLoopExtPumpEvents, PumpStatus},
        wayland::{EventLoopBuilderExtWayland, WindowAttributesExtWayland},
    },
    window::{Window, WindowId},
};

use crate::{
    APP_ID, MAX_SELECTION_ITEMS, Mode, Player, audio, portal::Pick, queue::Source, render::Atlas,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const BACKGROUND: Color32 = Color32::from_rgb(24, 27, 33);
const ACCENT: Color32 = Color32::from_rgb(112, 221, 193);

pub(super) fn run() -> Result<()> {
    let args = std::env::args_os().skip(1);
    if args.len() > MAX_SELECTION_ITEMS {
        return Err("Choose at most 2,048 files at a time.".into());
    }
    // %F supplies paths, including document-portal paths and non-UTF-8 names.
    let files: Vec<_> = args.map(gio::File::for_commandline_arg).collect();
    if files.iter().any(|file| !file.has_uri_scheme("file")) {
        return Err("Choose local audio files.".into());
    }
    let app = gio::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    app.register(gio::Cancellable::NONE)?;
    if app.is_remote() {
        if files.is_empty() {
            app.activate();
        } else {
            app.open(&files, "");
        }
        if let Some(bus) = app.dbus_connection() {
            bus.flush_sync(gio::Cancellable::NONE)?;
        }
        return Ok(());
    }

    let mut events = EventLoop::builder().with_wayland().build()?;
    let mut handler = Handler {
        app,
        files,
        view: None,
        error: None,
    };
    // On Linux winit exposes the pollable event loop. Sleep in GLib for
    // Wayland, D-Bus, audio notifications or a single scheduled repaint.
    let watch = glib_unix::unix_fd_add_local(events.as_raw_fd(), glib::IOCondition::IN, |_, _| {
        glib::ControlFlow::Continue
    });
    let context = glib::MainContext::default();
    while let PumpStatus::Continue = events.pump_app_events(Some(Duration::ZERO), &mut handler) {
        context.iteration(true);
    }
    watch.remove();
    if let Some(view) = handler.view {
        view.player.stop();
    }
    handler.error.map_or(Ok(()), Err)
}

struct Handler {
    app: gio::Application,
    files: Vec<gio::File>,
    view: Option<View>,
    error: Option<Box<dyn Error>>,
}

impl ApplicationHandler for Handler {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if self.view.is_none() {
            match View::new(events, &self.app) {
                Ok(view) => {
                    if !self.files.is_empty() {
                        view.player.open_files(&std::mem::take(&mut self.files));
                    }
                    self.view = Some(view);
                }
                Err(error) => {
                    self.error = Some(error);
                    events.exit();
                }
            }
        }
    }

    fn window_event(&mut self, events: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(view) = &mut self.view else { return };
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => events.exit(),
            WindowEvent::RedrawRequested => {
                if let Err(error) = view.draw() {
                    self.error = Some(error);
                    events.exit();
                }
            }
            _ => {
                if view.input.on_window_event(&view.window, &event).repaint {
                    view.window.request_redraw();
                }
            }
        }
    }
}

struct View {
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    window: Rc<Window>,
    player: Rc<Player>,
    bus: Option<gio::DBusConnection>,
    input: egui_winit::State,
    atlas: Atlas,
    timer: Rc<Cell<Option<glib::SourceId>>>,
}

impl View {
    fn new(events: &ActiveEventLoop, app: &gio::Application) -> Result<Self> {
        let attributes = Window::default_attributes()
            .with_title("Plain Music")
            .with_name(APP_ID, APP_ID)
            .with_inner_size(LogicalSize::new(420, 168))
            .with_min_inner_size(LogicalSize::new(370, 162));
        let window = Rc::new(events.create_window(attributes)?);
        let context = softbuffer::Context::new(Rc::clone(&window))?;
        let surface = softbuffer::Surface::new(&context, Rc::clone(&window))?;
        let ctx = egui::Context::default();
        ctx.set_theme(egui::Theme::Dark);
        ctx.global_style_mut(|style| {
            style.animation_time = 0.0;
            style.visuals.selection.bg_fill = ACCENT;
            style.visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(43, 48, 57);
            style.visuals.widgets.inactive.fg_stroke.color = Color32::from_rgb(227, 231, 238);
        });
        let input = egui_winit::State::new(
            ctx,
            ViewportId::ROOT,
            &*window,
            Some(window.scale_factor() as f32),
            window.theme(),
            Some(2048),
        );
        let bus = app.dbus_connection();
        let player = Player::new(Rc::downgrade(&window), bus.clone());
        let weak = Rc::downgrade(&player);
        app.connect_open(move |_, files, _| {
            if let Some(player) = weak.upgrade() {
                player.open_files(files);
                player.raise();
            }
        });
        let weak = Rc::downgrade(&player);
        app.connect_activate(move |_| {
            if let Some(player) = weak.upgrade() {
                player.raise();
            }
        });
        window.request_redraw();
        Ok(Self {
            surface,
            window,
            player,
            bus,
            input,
            atlas: Atlas::default(),
            timer: Rc::default(),
        })
    }

    fn draw(&mut self) -> Result<()> {
        if let Some(source) = self.timer.take() {
            source.remove();
        }
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        // Limit shared memory even if the compositor sends a huge configure.
        if w.get()
            .checked_mul(h.get())
            .is_none_or(|n| n > 16 * 1024 * 1024)
        {
            return Err("Window exceeds the software buffer limit".into());
        }
        self.surface.resize(w, h)?;
        let raw = self.input.take_egui_input(&self.window);
        let ctx = self.input.egui_ctx();
        let output = ctx.run_ui(raw, |ui| self.player.controls(ui, self.bus.as_ref()));
        let mut delay = output.viewport_output[&ViewportId::ROOT].repaint_delay;
        if self.player.timeline_active() {
            delay = delay.min(Duration::from_secs(1));
        }
        let meshes = ctx.tessellate(output.shapes, output.pixels_per_point);
        self.input
            .handle_platform_output(&self.window, output.platform_output);
        self.atlas.update(output.textures_delta);
        let mut buffer = self.surface.buffer_mut()?;
        buffer.fill(u32::from_be_bytes([
            0,
            BACKGROUND.r(),
            BACKGROUND.g(),
            BACKGROUND.b(),
        ]));
        self.atlas.paint(
            &mut buffer,
            w.get() as usize,
            &meshes,
            output.pixels_per_point,
        );
        // winit holds the next redraw until Wayland delivers a frame callback.
        // When hidden, the one-shot timer expires without scheduling another.
        self.window.pre_present_notify();
        buffer.present()?;
        if delay.is_zero() {
            self.window.request_redraw();
        } else if delay.as_millis() <= u32::MAX as u128 {
            let timer = Rc::downgrade(&self.timer);
            let window = Rc::downgrade(&self.window);
            self.timer
                .set(Some(glib::timeout_add_local_once(delay, move || {
                    if let (Some(timer), Some(window)) = (timer.upgrade(), window.upgrade()) {
                        timer.take();
                        window.request_redraw();
                    }
                })));
        }
        Ok(())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
    }
}

impl Player {
    fn open_files(self: &Rc<Self>, files: &[gio::File]) {
        self.playlists.take();
        match Source::desktop(files) {
            Ok(source) => {
                // A late response from an earlier picker must not replace this queue.
                self.chooser.take();
                self.load(source);
            }
            Err(message) => {
                self.error.set(Some(message));
                self.redraw();
            }
        }
    }

    pub(super) fn timeline_active(&self) -> bool {
        let state = self.state.borrow();
        self.playlists.borrow().is_none()
            && state.pending.is_none()
            && state.mode() == Some(Mode::Playing)
    }

    fn controls(self: &Rc<Self>, ui: &mut Ui, bus: Option<&gio::DBusConnection>) {
        if self.playlists.borrow().is_some() {
            self.playlist_controls(ui);
            return;
        }
        // Consume repeats too so holding Space cannot activate focused buttons.
        let space = ui.input_mut(|input| {
            let first = input.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: Key::Space,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if *modifiers == Modifiers::NONE
                )
            });
            input.consume_key(Modifiers::NONE, Key::Space) && first
        });
        let pressed = |mods, key| ui.input_mut(|i| i.consume_key(mods, key));
        if pressed(Modifiers::NONE, Key::OpenCurlyBracket)
            || pressed(Modifiers::SHIFT, Key::OpenBracket)
        {
            self.set_speed(self.speed() - 1);
        } else if pressed(Modifiers::NONE, Key::CloseCurlyBracket)
            || pressed(Modifiers::SHIFT, Key::CloseBracket)
        {
            self.set_speed(self.speed() + 1);
        } else if pressed(Modifiers::NONE, Key::Backspace) {
            self.set_speed(audio::NORMAL_SPEED);
        }
        if pressed(Modifiers::CTRL | Modifiers::SHIFT, Key::O) {
            self.choose(bus, Pick::Folder);
        } else if pressed(Modifiers::CTRL, Key::O) || pressed(Modifiers::ALT, Key::O) {
            self.choose(bus, Pick::Files);
        }
        if pressed(Modifiers::CTRL, Key::ArrowLeft) {
            self.previous();
        } else if pressed(Modifiers::CTRL, Key::ArrowRight) {
            self.next();
        } else if pressed(Modifiers::NONE, Key::ArrowLeft) {
            self.seek_relative(-10_000);
        } else if pressed(Modifiers::NONE, Key::ArrowRight) {
            self.seek_relative(10_000);
        }

        egui::Frame::NONE.inner_margin(18).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 7.0);
            ui.add_space(((ui.available_height() - 125.0) * 0.5).max(0.0));
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 242.0).max(0.0);
                ui.allocate_ui_with_layout(
                    vec2(width, 30.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(width);
                        let title = self.track_name.borrow();
                        ui.add(
                            egui::Label::new(RichText::new(title.as_str()).size(20.0).strong())
                                .truncate(),
                        );
                    },
                );
                if ui
                    .add_enabled(
                        !self.busy(),
                        Button::new("Playlists").min_size(vec2(78.0, 30.0)),
                    )
                    .clicked()
                {
                    self.show_playlists();
                }
                if ui
                    .add_enabled(
                        !self.busy(),
                        Button::new("Folder…").min_size(vec2(76.0, 30.0)),
                    )
                    .on_hover_text("Open folder (Ctrl+Shift+O)")
                    .clicked()
                {
                    self.choose(bus, Pick::Folder);
                }
                if ui
                    .add_enabled(
                        !self.busy(),
                        Button::new("Open…").min_size(vec2(64.0, 30.0)),
                    )
                    .on_hover_text("Open audio files (Ctrl+O)")
                    .clicked()
                {
                    self.choose(bus, Pick::Files);
                }
            });
            if let Some(error) = self.error.get() {
                if ui
                    .button(RichText::new(error).color(Color32::LIGHT_RED))
                    .on_hover_text("Dismiss")
                    .clicked()
                {
                    self.error.set(None);
                }
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(self.status_text()).color(Color32::from_rgb(174, 183, 198)),
                    )
                    .truncate(),
                )
                .on_hover_text("Use { and } to change speed by 0.1×. Backspace resets to 1×.");
            }
            let (mut elapsed, duration, has_track) = {
                let state = self.state.borrow();
                (
                    state
                        .session
                        .as_ref()
                        .and_then(crate::Session::elapsed_ms)
                        .unwrap_or(0),
                    state.duration_ms.unwrap_or(1),
                    state.track.is_some(),
                )
            };
            ui.spacing_mut().slider_width = ui.available_width();
            if ui
                .add_enabled(
                    self.can_seek(),
                    Slider::new(&mut elapsed, 0..=duration)
                        .show_value(false)
                        .trailing_fill(true),
                )
                .on_hover_text("Seek with Left or Right by ten seconds")
                .changed()
            {
                self.seek_to(elapsed);
            }
            ui.add_space(3.0);
            ui.horizontal(|ui| {
                let size = vec2(((ui.available_width() - 24.0) / 4.0).max(0.0), 34.0);
                let playing = self.mode() == Some(Mode::Playing);
                let label = if playing { "Pause" } else { "Play" };
                if ui
                    .add_enabled(
                        self.can_go_previous(),
                        Button::new("Previous").min_size(size),
                    )
                    .clicked()
                {
                    self.previous();
                }
                if ui
                    .add_enabled(
                        has_track,
                        Button::new(RichText::new(label).strong().color(BACKGROUND))
                            .fill(ACCENT)
                            .min_size(size),
                    )
                    .on_hover_text("Play or pause (Space)")
                    .clicked()
                    || (space && has_track)
                {
                    self.toggle();
                }
                if ui
                    .add_enabled(
                        self.mode().is_some() || self.loading(),
                        Button::new("Stop").min_size(size),
                    )
                    .clicked()
                {
                    self.stop();
                }
                if ui
                    .add_enabled(self.can_go_next(), Button::new("Next").min_size(size))
                    .clicked()
                {
                    self.next();
                }
            });
        });
    }
}
