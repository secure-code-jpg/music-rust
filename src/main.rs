#![forbid(unsafe_code)]

mod audio;
mod decoder_protocol;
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

enum PendingPlayback {
    Navigate { index: usize, mode: Option<Mode> },
    Replay,
}

#[derive(Default)]
struct State {
    track: Option<PathBuf>,
    track_number: u64,
    queue: Vec<PathBuf>,
    queue_index: Option<usize>,
    pending: Option<PendingPlayback>,
    session: Option<Session>,
    duration_ms: Option<u64>,
    last_elapsed_ms: Option<u64>,
    chooser: Option<gio::Cancellable>,
}

impl State {
    fn navigation_index(&self) -> Option<usize> {
        match self.pending {
            Some(PendingPlayback::Navigate { index, .. }) => Some(index),
            _ => self.queue_index,
        }
    }

    fn next_index(&self) -> Option<usize> {
        let index = self.navigation_index().map_or(0, |index| index + 1);
        (index < self.queue.len()).then_some(index)
    }

    fn previous_index(&self) -> Option<usize> {
        self.navigation_index()?.checked_sub(1)
    }

    fn queued(&self) -> usize {
        self.queue.len() - self.queue_index.map_or(0, |index| index + 1)
    }

    fn select_track(&mut self, index: usize) -> PathBuf {
        self.queue_index = Some(index);
        self.queue[index].clone()
    }
}

struct Player {
    state: RefCell<State>,
    mpris: RefCell<Option<mpris::Service>>,
    volume: Arc<AtomicU16>,
    track_name: gtk::Label,
    status: gtk::Label,
    timeline: gtk::Scale,
    timeline_timer: RefCell<Option<glib::SourceId>>,
    play: gtk::Button,
    stop: gtk::Button,
    next_action: gio::SimpleAction,
    previous_action: gio::SimpleAction,
}

impl Player {
    fn start(self: &Rc<Self>, path: PathBuf, mode: Option<Mode>) {
        self.track_name.set_text(&display_name(&path));
        let mut state = self.state.borrow_mut();
        state.track_number = state.track_number.wrapping_add(1);
        state.track = Some(path.clone());
        state.duration_ms = None;
        state.last_elapsed_ms = None;
        let Some(mode) = mode else {
            drop(state);
            self.idle("Stopped");
            return;
        };
        let Ok((session, mut events)) = Session::start(path, Arc::clone(&self.volume), mode) else {
            drop(state);
            self.idle("Could not start the audio worker.");
            return;
        };
        state.session = Some(session);
        drop(state);
        self.refresh();
        self.start_timeline_timer();

        let player = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            while events.recv().await.is_ok() {
                let Some(player) = player.upgrade() else {
                    return;
                };
                player.refresh_progress();
            }
            if let Some(player) = player.upgrade() {
                player.finish_session();
            }
        });
    }

    fn start_timeline_timer(self: &Rc<Self>) {
        if self.mode() != Some(Mode::Playing) || self.timeline_timer.borrow().is_some() {
            return;
        }
        let player = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(100), move || {
            let Some(player) = player.upgrade() else {
                return glib::ControlFlow::Break;
            };
            player.refresh_progress();
            glib::ControlFlow::Continue
        });
        self.timeline_timer.replace(Some(timer));
    }

    fn stop_timeline_timer(&self) {
        if let Some(timer) = self.timeline_timer.take() {
            timer.remove();
        }
    }

    fn select(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            self.status
                .set_text("Choose audio files stored on this device.");
            return;
        }
        let mut state = self.state.borrow_mut();
        state.queue = paths;
        state.queue_index = None;
        drop(state);
        self.navigate(0, Some(Mode::Playing));
    }

    fn can_go_next(&self) -> bool {
        self.state.borrow().next_index().is_some()
    }

    fn can_go_previous(&self) -> bool {
        self.state.borrow().previous_index().is_some()
    }

    fn can_seek(&self) -> bool {
        self.state.borrow().session.as_ref().is_some_and(|session| {
            session.mode() != Mode::Stopping
                && !session.is_finished()
                && session.duration_ms().is_some()
        })
    }

    fn seek_to(&self, ms: u64) {
        if let Some(session) = &self.state.borrow().session {
            session.seek(ms);
        }
    }

    fn seek_relative(&self, ms: i64) {
        if let Some(session) = &self.state.borrow().session {
            session.seek_relative(ms);
        }
    }

    fn next(self: &Rc<Self>) {
        let index = self.state.borrow().next_index();
        if let Some(index) = index {
            self.navigate(index, self.navigation_mode());
        }
    }

    fn previous(self: &Rc<Self>) {
        let index = self.state.borrow().previous_index();
        if let Some(index) = index {
            self.navigate(index, self.navigation_mode());
        }
    }

    fn navigation_mode(&self) -> Option<Mode> {
        match self.state.borrow().pending {
            Some(PendingPlayback::Navigate { mode, .. }) => mode,
            Some(PendingPlayback::Replay) => Some(Mode::Playing),
            None => self.mode().filter(|mode| *mode != Mode::Stopping),
        }
    }

    fn navigate(self: &Rc<Self>, index: usize, mode: Option<Mode>) {
        let mut state = self.state.borrow_mut();
        if let Some(session) = &state.session {
            session.set_mode(Mode::Stopping);
            state.pending = Some(PendingPlayback::Navigate { index, mode });
            drop(state);
            self.stop_timeline_timer();
            self.refresh();
        } else {
            let path = state.select_track(index);
            drop(state);
            self.start(path, mode);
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
            .title("Open audio files")
            .modal(true)
            .accept_label("Open")
            .filters(&filters)
            .default_filter(&filter)
            .build();
        let cancellable = gio::Cancellable::new();
        self.state.borrow_mut().chooser = Some(cancellable.clone());
        let player = Rc::downgrade(self);
        chooser.open_multiple(Some(window), Some(&cancellable), move |result| {
            if let Some(player) = player.upgrade() {
                player.state.borrow_mut().chooser = None;
                match result {
                    Ok(files) => {
                        let paths = (0..files.n_items())
                            .filter_map(|index| {
                                files.item(index)?.downcast::<gio::File>().ok()?.path()
                            })
                            .collect();
                        player.select(paths);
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
                match &mut state.pending {
                    Some(PendingPlayback::Navigate { mode, .. }) => *mode = Some(Mode::Playing),
                    Some(PendingPlayback::Replay) => {}
                    None => state.pending = Some(PendingPlayback::Replay),
                }
            } else {
                session.set_mode(Mode::Playing);
            }
            drop(state);
            self.refresh();
            self.start_timeline_timer();
        } else if let Some(path) = state.track.clone() {
            drop(state);
            self.start(path, Some(Mode::Playing));
        }
    }

    fn pause(&self) {
        if let Some(session) = &self.state.borrow().session {
            session.set_mode(Mode::Paused);
        }
        self.stop_timeline_timer();
        self.refresh();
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
        state.pending = None;
        drop(state);
        self.stop_timeline_timer();
        self.refresh();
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

    fn finish_session(self: &Rc<Self>) {
        self.stop_timeline_timer();
        let mut state = self.state.borrow_mut();
        let Some(session) = state.session.take() else {
            return;
        };
        let stopped = session.mode() == Mode::Stopping;
        let result = session.finish();
        let next_track = match state.pending.take() {
            Some(PendingPlayback::Navigate { index, mode }) => {
                Some((state.select_track(index), mode))
            }
            Some(PendingPlayback::Replay) => {
                state.track.clone().map(|path| (path, Some(Mode::Playing)))
            }
            None if !stopped && result.is_ok() => state
                .next_index()
                .map(|index| (state.select_track(index), Some(Mode::Playing))),
            None => None,
        };
        drop(state);
        if let Some((path, mode)) = next_track {
            self.start(path, mode);
        } else {
            self.idle(if stopped {
                "Stopped"
            } else {
                result.err().unwrap_or("Finished")
            });
        }
    }

    fn refresh_progress(&self) {
        let mut state = self.state.borrow_mut();
        let duration = state.session.as_ref().and_then(Session::duration_ms);
        let seeked = state.session.as_ref().and_then(Session::take_seeked);
        let duration_changed = state.duration_ms != duration;
        state.duration_ms = duration;
        let elapsed = state.session.as_ref().and_then(Session::elapsed_ms);
        let previous_elapsed = std::mem::replace(&mut state.last_elapsed_ms, elapsed);
        let seconds = |ms: Option<u64>| ms.map(|ms| ms / 1_000);
        let status = if seconds(elapsed) != seconds(previous_elapsed) {
            state
                .session
                .as_ref()
                .map(|session| (session.mode(), state.queued()))
        } else {
            None
        };
        drop(state);
        if duration_changed {
            self.refresh();
        } else {
            if let Some((mode, queued)) = status {
                self.refresh_status(mode, elapsed, duration, queued);
            }
            if duration.is_some() && (elapsed != previous_elapsed || seeked.is_some()) {
                self.timeline.set_value(elapsed.unwrap_or_default() as f64);
            }
        }
        if let Some(ms) = seeked
            && let Some(service) = self.mpris.borrow().as_ref()
        {
            service.seeked(ms);
        }
    }

    fn idle(&self, text: &str) {
        let state = self.state.borrow();
        self.status
            .set_text(&status_with_queue(text.into(), state.queued()));
        self.play.set_label("Play");
        self.play.set_sensitive(state.track.is_some());
        self.stop.set_sensitive(false);
        self.timeline.set_sensitive(false);
        self.timeline.set_value(0.0);
        self.next_action.set_enabled(state.next_index().is_some());
        self.previous_action
            .set_enabled(state.previous_index().is_some());
        drop(state);
        self.notify_mpris();
    }

    fn refresh(&self) {
        let state = self.state.borrow();
        let Some(session) = &state.session else {
            drop(state);
            self.notify_mpris();
            return;
        };
        let mode = session.mode();
        let elapsed = session.elapsed_ms();
        self.refresh_status(mode, elapsed, state.duration_ms, state.queued());
        self.play.set_label(if mode == Mode::Playing {
            "Pause"
        } else {
            "Play"
        });
        self.play.set_sensitive(mode != Mode::Stopping);
        self.stop.set_sensitive(mode != Mode::Stopping);
        self.timeline
            .set_range(0.0, state.duration_ms.unwrap_or(1) as f64);
        self.timeline.set_value(elapsed.unwrap_or_default() as f64);
        self.timeline
            .set_sensitive(state.duration_ms.is_some() && mode != Mode::Stopping);
        self.next_action.set_enabled(state.next_index().is_some());
        self.previous_action
            .set_enabled(state.previous_index().is_some());
        drop(state);
        self.notify_mpris();
    }

    fn refresh_status(
        &self,
        mode: Mode,
        elapsed: Option<u64>,
        duration: Option<u64>,
        queued: usize,
    ) {
        let playback_time = |ms| {
            let position = timestamp(ms);
            match duration {
                Some(duration) => format!("{position} / {}", timestamp(duration)),
                None => position,
            }
        };
        let label = match (mode, elapsed) {
            (Mode::Stopping, _) => "Stopping…".into(),
            (Mode::Paused, Some(ms)) => format!("Paused · {}", playback_time(ms)),
            (Mode::Paused, None) => "Paused".into(),
            (Mode::Playing, Some(ms)) => format!("Playing · {}", playback_time(ms)),
            (Mode::Playing, None) => "Opening…".into(),
        };
        let label = status_with_queue(label, queued);
        if self.status.text() != label {
            self.status.set_text(&label);
        }
    }
}

fn status_with_queue(mut status: String, queued: usize) -> String {
    if queued != 0 {
        use std::fmt::Write;
        let _ = write!(status, " · {queued} queued");
    }
    status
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
        .label("Open audio files to begin")
        .xalign(0.0)
        .wrap(true)
        .css_classes(["dim-label"])
        .build();
    let timeline = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 1.0);
    timeline.set_draw_value(false);
    timeline.set_increments(10_000.0, 60_000.0);
    timeline.update_property(&[gtk::accessible::Property::Label("Playback position")]);
    timeline.set_tooltip_text(Some(
        "Seek through the track. Left and Right move by ten seconds.",
    ));
    let open = gtk::Button::with_mnemonic("_Open…");
    let play = gtk::Button::with_label("Play");
    let stop = gtk::Button::with_label("Stop");
    let previous = gtk::Button::with_label("Previous");
    let next = gtk::Button::with_label("Next");
    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    controls.append(&open);
    controls.append(&play);
    controls.append(&stop);
    controls.append(&previous);
    controls.append(&next);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(20);
    content.set_margin_bottom(20);
    content.set_margin_start(20);
    content.set_margin_end(20);
    controls.set_margin_top(8);
    content.append(&track_name);
    content.append(&status);
    content.append(&timeline);
    content.append(&controls);
    window.set_child(Some(&content));

    let player = Rc::new(Player {
        state: RefCell::default(),
        mpris: RefCell::default(),
        volume: Arc::new(AtomicU16::new(audio::UNITY_GAIN)),
        track_name,
        status,
        timeline,
        timeline_timer: RefCell::default(),
        play,
        stop,
        next_action: gio::SimpleAction::new("next", None),
        previous_action: gio::SimpleAction::new("previous", None),
    });
    player.idle("Open audio files to begin");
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
    for (action, button, shortcut, navigate) in [
        (
            &player.previous_action,
            &previous,
            "<Control>Left",
            Player::previous as fn(&Rc<Player>),
        ),
        (&player.next_action, &next, "<Control>Right", Player::next),
    ] {
        let player = Rc::downgrade(&player);
        action.connect_activate(move |_, _| {
            if let Some(player) = player.upgrade() {
                navigate(&player);
            }
        });
        window.add_action(action);
        let name = format!("win.{}", action.name());
        app.set_accels_for_action(&name, &[shortcut]);
        button.set_action_name(Some(&name));
    }
    player.timeline.connect_change_value({
        let player = Rc::downgrade(&player);
        move |_, _, position| {
            if let Some(player) = player.upgrade()
                && position.is_finite()
            {
                player.seek_to(position.round() as u64);
            }
            glib::Propagation::Proceed
        }
    });
    for (name, key, offset) in [
        ("seek-back", "Left", -10_000),
        ("seek-forward", "Right", 10_000),
    ] {
        let action = gio::SimpleAction::new(name, None);
        let player = Rc::downgrade(&player);
        action.connect_activate(move |_, _| {
            if let Some(player) = player.upgrade() {
                player.seek_relative(offset);
            }
        });
        window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), &[key]);
    }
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
