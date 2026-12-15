//! Wayland-only UI. egui produces meshes; the software backend rasterizes them
//! into a softbuffer shared-memory surface. The GLib worker owns playback state.
use std::{
    num::NonZeroU32,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Instant,
};

use egui_software_backend::{BufferMutRef, ColorFieldOrder, EguiSoftwareRender};
use futures_channel::mpsc;
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy, OwnedDisplayHandle},
    platform::wayland::WindowAttributesExtWayland,
    window::{Window, WindowId},
};

use crate::{APP_ID, Mode, Player, View};

enum Command {
    Open,
    Toggle,
    Stop,
    Previous,
    Next,
    Seek(u64),
    Relative(i64),
    Visible(bool),
}

enum Event {
    Repaint(Instant),
    Quit,
}

struct Desktop {
    window: Option<Rc<Window>>,
    display: softbuffer::Context<OwnedDisplayHandle>,
    surface: Option<softbuffer::Surface<OwnedDisplayHandle, Rc<Window>>>,
    context: egui::Context,
    input: Option<egui_winit::State>,
    renderer: EguiSoftwareRender,
    view: Arc<Mutex<View>>,
    commands: mpsc::Sender<Command>,
    next_repaint: Option<Instant>,
    occluded: bool,
    visible: bool,
    error: Option<String>,
    fatal: Option<String>,
}

impl Desktop {
    fn send(&mut self, command: Command) {
        if self.commands.try_send(command).is_err() {
            self.error = Some("Player is busy or unavailable.".into());
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        }
    }

    fn update_visibility(&mut self) {
        let visible = !self.occluded && self.window.as_ref().is_some_and(|window| {
            let size = window.inner_size();
            size.width > 0 && size.height > 0
        });
        if self.visible != visible {
            self.visible = visible;
            self.send(Command::Visible(visible));
        }
        if visible {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else {
            self.next_repaint = None;
        }
    }

    fn paint(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let Some(window) = self.window.clone() else { return Ok(()) };
        let Some(surface) = self.surface.as_mut() else { return Ok(()) };
        let Some(input) = self.input.as_mut() else { return Ok(()) };
        if !self.visible {
            return Ok(());
        }
        let size = window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        // Bound the allocation even if the compositor supplies an extreme size.
        if u64::from(width.get()) * u64::from(height.get()) > 16_777_216 {
            return Err("Window is too large for the software renderer".into());
        }

        let view = self.view.lock().expect("view lock").clone();
        let mut actions = Vec::new();
        let output = self.context.run_ui(input.take_egui_input(&window), |ui| {
            // egui may perform multiple layout passes. Dispatch actions only after
            // the final pass, outside the render closure.
            actions.clear();
            egui::CentralPanel::default().show_inside(ui, |ui| {
                controls(ui, &view, self.error.as_deref(), &mut actions);
            });
        });
        input.handle_platform_output(&window, output.platform_output);
        let primitives = self.context.tessellate(output.shapes, output.pixels_per_point);
        surface.resize(width, height)?;
        let mut buffer = surface.buffer_mut()?;
        buffer.fill(0);
        self.renderer.render(
            &mut BufferMutRef::new(
                bytemuck::cast_slice_mut(&mut buffer),
                width.get() as usize,
                height.get() as usize,
            ),
            &primitives,
            &output.textures_delta,
            output.pixels_per_point,
        );
        window.pre_present_notify();
        buffer.present()?;
        for command in actions {
            self.send(command);
        }
        Ok(())
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: impl std::fmt::Display) {
        self.fatal = Some(error.to_string());
        event_loop.exit();
    }
}

impl ApplicationHandler<Event> for Desktop {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("Plain Music")
            .with_name(APP_ID, APP_ID)
            .with_inner_size(LogicalSize::new(420.0, 168.0))
            .with_min_inner_size(LogicalSize::new(340.0, 150.0));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Rc::new(window),
            Err(error) => return self.fail(event_loop, error),
        };
        let surface = match softbuffer::Surface::new(&self.display, window.clone()) {
            Ok(surface) => surface,
            Err(error) => return self.fail(event_loop, error),
        };
        self.input = Some(egui_winit::State::new(
            self.context.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        ));
        self.surface = Some(surface);
        self.window = Some(window);
        self.update_visibility();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        match event {
            Event::Quit => event_loop.exit(),
            Event::Repaint(at) if self.visible => {
                self.next_repaint = Some(self.next_repaint.map_or(at, |old| old.min(at)));
            }
            Event::Repaint(_) => {}
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else { return };
        if id != window.id() {
            return;
        }
        if let Some(input) = &mut self.input {
            let response = input.on_window_event(&window, &event);
            if response.repaint && self.visible {
                window.request_redraw();
            }
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                self.update_visibility();
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.update_visibility();
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = self.paint() {
                    self.fail(event_loop, error);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(at) = self.next_repaint {
            if at <= Instant::now() {
                self.next_repaint = None;
                if self.visible {
                    if let Some(window) = &self.window {
                        window.request_redraw();
                    }
                }
            }
        }
        event_loop.set_control_flow(match self.next_repaint {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }
}

fn controls(ui: &mut egui::Ui, view: &View, error: Option<&str>, actions: &mut Vec<Command>) {
    ui.heading(&view.track_name);
    ui.label(error.unwrap_or(&view.status));
    let mut elapsed = view.elapsed.min(view.duration.unwrap_or(1));
    let duration = view.duration.unwrap_or(1).max(1);
    if ui.add_enabled(view.can_seek, egui::Slider::new(&mut elapsed, 0..=duration).show_value(false)).changed() {
        actions.push(Command::Seek(elapsed));
    }
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(!view.choosing, egui::Button::new("Open…")).clicked() {
            actions.push(Command::Open);
        }
        let label = if view.mode == Some(Mode::Playing) { "Pause" } else { "Play" };
        if ui.add_enabled(view.can_play, egui::Button::new(label)).clicked() {
            actions.push(Command::Toggle);
        }
        if ui.add_enabled(view.can_stop, egui::Button::new("Stop")).clicked() {
            actions.push(Command::Stop);
        }
        if ui.add_enabled(view.can_previous, egui::Button::new("Previous")).clicked() {
            actions.push(Command::Previous);
        }
        if ui.add_enabled(view.can_next, egui::Button::new("Next")).clicked() {
            actions.push(Command::Next);
        }
    });
    ui.input_mut(|input| {
        use egui::{Key, Modifiers};
        if !view.choosing && input.consume_key(Modifiers::CTRL, Key::O) {
            actions.push(Command::Open);
        }
        if view.can_previous && input.consume_key(Modifiers::CTRL, Key::ArrowLeft) {
            actions.push(Command::Previous);
        }
        if view.can_next && input.consume_key(Modifiers::CTRL, Key::ArrowRight) {
            actions.push(Command::Next);
        }
        if view.can_seek && input.consume_key(Modifiers::NONE, Key::ArrowLeft) {
            actions.push(Command::Relative(-10_000));
        }
        if view.can_seek && input.consume_key(Modifiers::NONE, Key::ArrowRight) {
            actions.push(Command::Relative(10_000));
        }
    });
}

fn playback_worker(
    context: egui::Context,
    view: Arc<Mutex<View>>,
    mut commands: mpsc::Receiver<Command>,
    proxy: EventLoopProxy<Event>,
) {
    let main_context = glib::MainContext::default();
    let result = main_context.with_thread_default(|| {
        let main_loop = glib::MainLoop::new(Some(&main_context), false);
        let player = Player::new(context, view);
        player.set_visible(false);
        match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
            .and_then(|bus| crate::mpris::Service::register(bus, &player))
        {
            Ok(service) => { player.mpris.replace(Some(service)); }
            Err(error) => eprintln!("Could not start media controls: {error}"),
        }
        let quit = main_loop.clone();
        main_context.spawn_local(async move {
            while let Ok(command) = commands.recv().await {
                match command {
                    Command::Open => player.choose(),
                    Command::Toggle => player.toggle(),
                    Command::Stop => player.stop(),
                    Command::Previous => player.previous(),
                    Command::Next => player.next(),
                    Command::Seek(ms) => player.seek_to(ms),
                    Command::Relative(ms) => player.seek_relative(ms),
                    Command::Visible(visible) => player.set_visible(visible),
                }
            }
            player.stop();
            quit.quit();
        });
        main_loop.run();
    });
    if let Err(error) = result {
        eprintln!("Playback event loop: {error}");
        let _ = proxy.send_event(Event::Quit);
    }
}

pub(super) fn run() -> Result<(), Box<dyn std::error::Error>> {
    let event_loop = EventLoop::<Event>::with_user_event().build()?;
    let display = softbuffer::Context::new(event_loop.owned_display_handle())?;
    let context = egui::Context::default();
    let proxy = event_loop.create_proxy();
    let wake = proxy.clone();
    context.set_request_repaint_callback(move |request| {
        if let Some(at) = Instant::now().checked_add(request.delay) {
            let _ = wake.send_event(Event::Repaint(at));
        }
    });
    let view = Arc::new(Mutex::new(View::default()));
    let (commands, receiver) = mpsc::channel(64);
    let worker_context = context.clone();
    let worker_view = view.clone();
    let worker = std::thread::Builder::new().name("music-control".into()).spawn(move || {
        playback_worker(worker_context, worker_view, receiver, proxy);
    })?;
    let mut desktop = Desktop {
        window: None,
        display,
        surface: None,
        context,
        input: None,
        renderer: EguiSoftwareRender::new(ColorFieldOrder::Bgra),
        view,
        commands,
        next_repaint: None,
        occluded: false,
        visible: false,
        error: None,
        fatal: None,
    };
    let result = event_loop.run_app(&mut desktop);
    let fatal = desktop.fatal.take();
    drop(desktop); // closing the command channel stops the GLib worker
    worker.join().map_err(|_| "Playback control thread panicked")?;
    result?;
    if let Some(error) = fatal {
        return Err(error.into());
    }
    Ok(())
}
