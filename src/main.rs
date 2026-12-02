#![forbid(unsafe_code)]

mod audio;
mod mpris;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use gtk::{gio, glib, prelude::*};

use audio::{Mode, Session};

const APP_ID: &str = "io.github.secure_code_jpg.PlainMusic";

#[derive(Default)]
struct State {
    track: Option<PathBuf>,
    track_number: u64,
    next_track: Option<PathBuf>,
    session: Option<Session>,
    chooser: Option<gio::Cancellable>,
}

struct Player {
    state: RefCell<State>,
    mpris: RefCell<Option<mpris::Service>>,
    volume: Arc<AtomicU16>,
    track_name: gtk::Label,
    status: gtk::Label,
    play: gtk::Button,
    stop: gtk::Button,
}

impl Player {
    fn start(self: &Rc<Self>, path: PathBuf) {
        self.track_name.set_text(&display_name(&path));
        let session = Session::start(path.clone(), Arc::clone(&self.volume));
        let mut state = self.state.borrow_mut();
        if state.track.as_ref() != Some(&path) {
            state.track_number = state.track_number.wrapping_add(1);
        }
        state.track = Some(path);
        match session {
            Ok(session) => state.session = Some(session),
            Err(_) => {
                drop(state);
                self.idle("Could not start the audio worker.");
                return;
            }
        }
        drop(state);
        self.refresh();
        self.notify_mpris();
        let player = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(player) = player.upgrade() else {
                return glib::ControlFlow::Break;
            };
            player.poll()
        });
    }

    fn select(self: &Rc<Self>, path: PathBuf) {
        let mut state = self.state.borrow_mut();
        if let Some(session) = &state.session {
            session.set_mode(Mode::Stopping);
            state.next_track = Some(path);
            drop(state);
            self.refresh();
            self.notify_mpris();
        } else {
            drop(state);
            self.start(path);
        }
    }

    fn choose(self: &Rc<Self>, window: &gtk::ApplicationWindow) {
        if self.state.borrow().chooser.is_some() {
            return;
        }

        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Audio files"));
        filter.add_mime_type("audio/mpeg");
        filter.add_mime_type("audio/flac");
        filter.add_mime_type("audio/ogg");
        filter.add_mime_type("audio/x-wav");
        for extension in ["mp3", "flac", "ogg", "oga", "wav"] {
            filter.add_suffix(extension);
        }
        let all_files = gtk::FileFilter::new();
        all_files.set_name(Some("All files"));
        all_files.add_pattern("*");

        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);
        filters.append(&all_files);
        let chooser = gtk::FileDialog::builder()
            .title("Open audio file")
            .modal(true)
            .accept_label("Open")
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let cancellable = gio::Cancellable::new();
        self.state.borrow_mut().chooser = Some(cancellable.clone());
        let player = Rc::downgrade(self);
        chooser.open(Some(window), Some(&cancellable), move |result| {
            if let Some(player) = player.upgrade() {
                player.state.borrow_mut().chooser = None;
                match result {
                    Ok(file) => {
                        if let Some(path) = file.path() {
                            player.select(path);
                        } else {
                            player
                                .status
                                .set_text("Choose an audio file stored on this device.");
                        }
                    }
                    Err(error) if error.matches(gtk::DialogError::Failed) => {
                        player.status.set_text("Could not open the file picker.");
                    }
                    Err(_) => {}
                }
            }
        });
    }

    fn mode(&self) -> Option<Mode> {
        self.state
            .borrow()
            .session
            .as_ref()
            .filter(|session| !session.is_finished())
            .map(Session::mode)
    }

    fn play(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        if let Some(session) = &state.session {
            if session.is_finished() || session.mode() == Mode::Stopping {
                if state.next_track.is_none() {
                    state.next_track = state.track.clone();
                }
            } else {
                session.set_mode(Mode::Playing);
            }
            drop(state);
            self.refresh();
            self.notify_mpris();
        } else if let Some(path) = state.track.clone() {
            drop(state);
            self.start(path);
        }
    }

    fn pause(&self) {
        if let Some(session) = &self.state.borrow().session {
            session.set_mode(Mode::Paused);
        }
        self.refresh();
        self.notify_mpris();
    }

    fn toggle(self: &Rc<Self>) {
        if self.mode() == Some(Mode::Playing) {
            self.pause();
        } else {
            self.play();
        }
    }

    fn stop(&self) {
        let mut state = self.state.borrow_mut();
        if let Some(session) = &state.session {
            session.set_mode(Mode::Stopping);
        }
        state.next_track = None;
        drop(state);
        self.refresh();
        self.notify_mpris();
    }

    fn volume(&self) -> f64 {
        f64::from(self.volume.load(Ordering::Relaxed)) / f64::from(audio::UNITY_GAIN)
    }

    fn set_volume(&self, value: f64) -> bool {
        if !value.is_finite() || value < 0.0 {
            return false;
        }
        let gain = (value.min(1.0) * f64::from(audio::UNITY_GAIN)).round() as u16;
        self.volume.store(gain, Ordering::Relaxed);
        self.notify_mpris();
        true
    }

    fn notify_mpris(&self) {
        if let Some(service) = self.mpris.borrow().as_ref() {
            service.update(self);
        }
    }

    fn poll(self: &Rc<Self>) -> glib::ControlFlow {
        let mut state = self.state.borrow_mut();
        if state.session.as_ref().is_some_and(Session::is_finished) {
            let session = state.session.take().unwrap();
            let stopped = session.mode() == Mode::Stopping;
            let result = session.finish();
            let next_track = state.next_track.take();
            drop(state);
            if let Some(path) = next_track {
                self.start(path);
            } else {
                self.idle(if stopped {
                    "Stopped"
                } else {
                    result.err().unwrap_or("Finished")
                });
            }
            glib::ControlFlow::Break
        } else {
            drop(state);
            self.refresh();
            glib::ControlFlow::Continue
        }
    }

    fn idle(&self, text: &str) {
        self.status.set_text(text);
        self.play.set_label("Play");
        self.play.set_sensitive(self.state.borrow().track.is_some());
        self.stop.set_sensitive(false);
        self.notify_mpris();
    }

    fn refresh(&self) {
        let state = self.state.borrow();
        let Some(session) = &state.session else {
            return;
        };
        let mode = session.mode();
        let elapsed = session.elapsed_ms();
        let label = match (mode, elapsed) {
            (Mode::Stopping, _) => "Stopping…".into(),
            (Mode::Paused, Some(ms)) => format!("Paused · {}", timestamp(ms)),
            (Mode::Paused, None) => "Paused".into(),
            (Mode::Playing, Some(ms)) => format!("Playing · {}", timestamp(ms)),
            (Mode::Playing, None) => "Opening…".into(),
        };
        if self.status.text() != label {
            self.status.set_text(&label);
        }
        self.play.set_label(if mode == Mode::Playing {
            "Pause"
        } else {
            "Play"
        });
        self.play.set_sensitive(mode != Mode::Stopping);
        self.stop.set_sensitive(mode != Mode::Stopping);
    }
}

fn display_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let safe: String = name
        .chars()
        .filter(|ch| {
            !ch.is_control() && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    if safe.trim().is_empty() {
        "Selected track".into()
    } else {
        safe
    }
}

fn timestamp(ms: u64) -> String {
    let seconds = ms / 1_000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn build_ui(app: &gtk::Application) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Plain Music")
        .default_width(420)
        .default_height(168)
        .build();
    let track_name = gtk::Label::builder()
        .label("No track selected")
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .xalign(0.0)
        .css_classes(["title-2"])
        .build();
    let status = gtk::Label::builder()
        .label("Open an audio file to begin")
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    let open = gtk::Button::with_mnemonic("_Open…");
    let play = gtk::Button::with_label("Play");
    let stop = gtk::Button::with_label("Stop");
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    controls.append(&open);
    controls.append(&play);
    controls.append(&stop);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);
    controls.set_margin_top(8);
    content.append(&track_name);
    content.append(&status);
    content.append(&controls);
    window.set_child(Some(&content));

    let player = Rc::new(Player {
        state: RefCell::default(),
        mpris: RefCell::default(),
        volume: Arc::new(AtomicU16::new(audio::UNITY_GAIN)),
        track_name,
        status,
        play,
        stop,
    });
    player.idle("Open an audio file to begin");
    if let Some(connection) = app.dbus_connection() {
        match mpris::Service::register(connection, &window, &player) {
            Ok(service) => player.mpris.replace(Some(service)),
            Err(error) => {
                eprintln!("Could not start KDE media controls: {error}");
                None
            }
        };
    }
    let open_action = gio::SimpleAction::new("open", None);
    open_action.connect_activate({
        let player = Rc::downgrade(&player);
        let window = window.downgrade();
        move |_, _| {
            if let (Some(player), Some(window)) = (player.upgrade(), window.upgrade()) {
                player.choose(&window);
            }
        }
    });
    window.add_action(&open_action);
    app.set_accels_for_action("win.open", &["<Control>o"]);
    open.set_action_name(Some("win.open"));
    player.play.connect_clicked({
        let player = Rc::downgrade(&player);
        move |_| {
            if let Some(player) = player.upgrade() {
                player.toggle();
            }
        }
    });
    player.stop.connect_clicked({
        let player = Rc::downgrade(&player);
        move |_| {
            if let Some(player) = player.upgrade() {
                player.stop();
            }
        }
    });
    window.connect_close_request(move |_| {
        player.stop();
        let chooser = player.state.borrow_mut().chooser.take();
        if let Some(chooser) = chooser {
            chooser.cancel();
        }
        glib::Propagation::Proceed
    });
    window.present();
}

fn main() -> glib::ExitCode {
    gtk::gdk::set_allowed_backends("wayland");
    let app = gtk::Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}
