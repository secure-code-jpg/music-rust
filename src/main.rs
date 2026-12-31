#![forbid(unsafe_code)]

mod audio;
mod decoder_protocol;
#[cfg(test)]
mod desktop_tests;
mod mpris;
mod playlists;
mod portal;
mod queue;
mod render;
mod ui;

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::Ordering},
};

use gio::glib;
use winit::window::{UserAttentionType, Window};

use audio::{Mode, PlaybackError, Session};

const APP_ID: &str = "io.github.secure_code_jpg.PlainMusic";

const MAX_SELECTION_ITEMS: usize = 2048;
const MAX_QUEUE_PATH_BYTES: usize = 4 * 1024 * 1024;

// A requested track beyond the loaded prefix must never be used as a queue index.
struct Advance {
    index: usize,
    mode: Option<Mode>,
}

enum PendingPlayback {
    Navigate { index: usize, mode: Option<Mode> },
    Replay(Mode),
}

#[derive(Default)]
struct State {
    track: Option<PathBuf>,
    track_number: u64,
    queue: Arc<Vec<PathBuf>>,
    queue_index: Option<usize>,
    skipped: usize,
    filling: bool,
    waiting: Option<Advance>,
    pending: Option<PendingPlayback>,
    session: Option<Session>,
    duration_ms: Option<u64>,
}

impl State {
    // Controls follow the destination while the outgoing worker shuts down.
    fn mode(&self) -> Option<Mode> {
        match self.pending {
            Some(PendingPlayback::Navigate { mode, .. }) => mode,
            Some(PendingPlayback::Replay(mode)) => Some(mode),
            None => self
                .session
                .as_ref()
                .filter(|session| !session.is_finished())
                .map(Session::mode)
                .filter(|mode| *mode != Mode::Stopping),
        }
    }

    fn navigate(&mut self, index: usize, mode: Option<Mode>) -> Option<PathBuf> {
        self.waiting = None;
        if let Some(session) = &self.session {
            session.set_mode(Mode::Stopping);
            self.pending = Some(PendingPlayback::Navigate { index, mode });
            None
        } else {
            Some(self.select_track(index))
        }
    }

    fn play(&mut self) -> Option<PathBuf> {
        if let Some(advance) = &mut self.waiting {
            advance.mode = Some(Mode::Playing);
        }
        let Some(session) = &self.session else {
            return self.track.clone();
        };
        match &mut self.pending {
            Some(PendingPlayback::Navigate { mode, .. }) => *mode = Some(Mode::Playing),
            Some(PendingPlayback::Replay(mode)) => *mode = Mode::Playing,
            None if session.is_finished() || session.mode() == Mode::Stopping => {
                self.pending = Some(PendingPlayback::Replay(Mode::Playing));
            }
            None => session.set_mode(Mode::Playing),
        }
        None
    }

    fn pause(&mut self) {
        if let Some(advance) = &mut self.waiting {
            advance.mode = Some(Mode::Paused);
        }
        match &mut self.pending {
            Some(PendingPlayback::Navigate { mode, .. }) => {
                if mode.is_some() {
                    *mode = Some(Mode::Paused);
                }
            }
            Some(PendingPlayback::Replay(mode)) => *mode = Mode::Paused,
            None => {
                if let Some(session) = &self.session {
                    session.set_mode(Mode::Paused);
                }
            }
        }
    }

    fn stop(&mut self) {
        self.pending = None;
        if let Some(session) = &self.session {
            session.set_mode(Mode::Stopping);
        }
    }

    fn navigation_index(&self) -> Option<usize> {
        match self.pending {
            Some(PendingPlayback::Navigate { index, .. }) => Some(index),
            _ => self.queue_index,
        }
    }

    fn next_target(&self) -> usize {
        self.waiting
            .as_ref()
            .map_or(self.queue.len(), |w| w.index + 1)
    }

    fn next_index(&self) -> Option<usize> {
        let index = self.navigation_index().map_or(0, |index| index + 1);
        (self.waiting.is_none() && index < self.queue.len()).then_some(index)
    }

    fn previous_index(&self) -> Option<usize> {
        self.navigation_index()?.checked_sub(1)
    }

    fn queued(&self) -> usize {
        self.queue.len() - self.navigation_index().map_or(0, |index| index + 1)
    }

    fn select_track(&mut self, index: usize) -> PathBuf {
        self.queue_index = Some(index);
        self.queue[index].clone()
    }

    fn after_track(&mut self, mode: Mode, result: Result<(), PlaybackError>) -> Option<PathBuf> {
        if mode == Mode::Stopping || matches!(result, Err(PlaybackError::Player(_))) {
            return None;
        }
        let next = self.next_index();
        if result.is_err() && (next.is_some() || self.filling) {
            self.skipped = self.skipped.saturating_add(1);
        }
        // The first file can fail before the next batch has reached the UI.
        if self.filling && next.is_none() && self.waiting.is_none() {
            self.waiting = Some(Advance {
                index: self.queue.len(),
                mode: Some(mode),
            });
        }
        next.map(|index| self.select_track(index))
    }
}

struct Player {
    state: RefCell<State>,
    mpris: RefCell<Option<mpris::Service>>,
    settings: Arc<audio::Settings>,
    window: std::rc::Weak<Window>,
    track_name: RefCell<String>,
    status: Cell<&'static str>,
    error: Cell<Option<&'static str>>,
    chooser: RefCell<Option<portal::Request>>,
    loader: RefCell<queue::Loader>,
    storage_busy: Cell<bool>,
    playlists: RefCell<Option<playlists::Panel>>,
}

impl Player {
    fn new(window: std::rc::Weak<Window>, bus: Option<gio::DBusConnection>) -> Rc<Self> {
        let player = Rc::new(Self {
            state: RefCell::default(),
            mpris: RefCell::default(),
            settings: Arc::default(),
            window,
            track_name: RefCell::new("No track selected".into()),
            status: Cell::new("Open audio files or a folder to begin"),
            error: Cell::default(),
            chooser: RefCell::default(),
            loader: RefCell::default(),
            storage_busy: Cell::default(),
            playlists: RefCell::default(),
        });
        if let Some(bus) = bus {
            match mpris::Service::register(bus, &player) {
                Ok(service) => *player.mpris.borrow_mut() = Some(service),
                Err(error) => eprintln!("Could not start KDE media controls: {error}"),
            }
        }
        player
    }

    fn raise(&self) {
        if let Some(window) = self.window.upgrade() {
            window.request_user_attention(Some(UserAttentionType::Informational));
            window.request_redraw();
        }
    }

    fn redraw(&self) {
        if let Some(window) = self.window.upgrade() {
            window.request_redraw();
        }
    }

    fn start(self: &Rc<Self>, path: PathBuf, mode: Option<Mode>) {
        self.track_name.replace(display_name(&path));
        let mut state = self.state.borrow_mut();
        state.track_number = state.track_number.wrapping_add(1);
        state.track = Some(path.clone());
        state.duration_ms = None;
        let Some(mode) = mode else {
            drop(state);
            self.idle("Stopped");
            return;
        };
        let Ok((session, mut events)) = Session::start(path, Arc::clone(&self.settings), mode)
        else {
            drop(state);
            self.idle("Could not start the audio worker.");
            return;
        };
        state.session = Some(session);
        drop(state);
        self.refresh();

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

    fn can_go_next(&self) -> bool {
        let state = self.state.borrow();
        state.next_index().is_some() || state.filling && state.next_target() < MAX_SELECTION_ITEMS
    }

    fn can_go_previous(&self) -> bool {
        let state = self.state.borrow();
        state.waiting.is_some() || state.previous_index().is_some()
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
        let mut state = self.state.borrow_mut();
        if let Some(index) = state.next_index() {
            drop(state);
            self.navigate(index, self.mode());
        } else if state.filling && state.next_target() < MAX_SELECTION_ITEMS {
            state.waiting = Some(Advance {
                index: state.next_target(),
                mode: state
                    .waiting
                    .as_ref()
                    .map_or_else(|| state.mode(), |w| w.mode),
            });
            drop(state);
            self.refresh();
        }
    }

    fn previous(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        if let Some(mut advance) = state.waiting.take() {
            advance.index = advance.index.saturating_sub(1);
            if advance.index >= state.queue.len() {
                state.waiting = Some(advance);
            } else if state.navigation_index() != Some(advance.index) {
                drop(state);
                self.navigate(advance.index, advance.mode);
                return;
            }
            drop(state);
            self.refresh();
        } else if let Some(index) = state.previous_index() {
            drop(state);
            self.navigate(index, self.mode());
        }
    }

    fn navigate(self: &Rc<Self>, index: usize, mode: Option<Mode>) {
        let path = self.state.borrow_mut().navigate(index, mode);
        if let Some(path) = path {
            self.start(path, mode);
        } else {
            self.refresh();
        }
    }

    fn mode(&self) -> Option<Mode> {
        self.state.borrow().mode()
    }

    fn play(self: &Rc<Self>) {
        let path = self.state.borrow_mut().play();
        if let Some(path) = path {
            self.start(path, Some(Mode::Playing));
        } else {
            self.refresh();
        }
    }

    fn pause(&self) {
        self.state.borrow_mut().pause();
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
        self.cancel_load();
        self.state.borrow_mut().stop();
        self.refresh();
    }

    fn volume(&self) -> f64 {
        f64::from(self.settings.volume.load(Ordering::Relaxed)) / f64::from(audio::UNITY_GAIN)
    }

    fn set_volume(&self, value: f64) -> bool {
        let Some(gain) = volume_gain(value) else {
            return false;
        };
        if self.settings.volume.load(Ordering::Relaxed) != gain {
            self.settings.volume.store(gain, Ordering::Relaxed);
            self.notify_mpris();
        }
        true
    }

    fn speed(&self) -> u8 {
        self.settings.speed.load(Ordering::Relaxed)
    }

    fn set_speed(&self, speed: u8) {
        let speed = speed.clamp(audio::MIN_SPEED, audio::MAX_SPEED);
        if speed != self.speed() {
            self.settings.speed.store(speed, Ordering::Relaxed);
            self.refresh();
        }
    }

    fn notify_mpris(&self) {
        if let Some(service) = self.mpris.borrow().as_ref() {
            service.update(self);
        }
    }

    fn finish_session(self: &Rc<Self>) {
        let mut state = self.state.borrow_mut();
        let Some(session) = state.session.take() else {
            return;
        };
        let mode = session.mode();
        let result = session.finish();
        let next_track = match state.pending.take() {
            Some(PendingPlayback::Navigate { index, mode }) => {
                Some((state.select_track(index), mode))
            }
            Some(PendingPlayback::Replay(mode)) => {
                state.track.clone().map(|path| (path, Some(mode)))
            }
            None => state
                .after_track(mode, result)
                .map(|path| (path, Some(mode))),
        };
        drop(state);
        if let Some((path, mode)) = next_track {
            self.start(path, mode);
        } else {
            self.idle(match result {
                _ if mode == Mode::Stopping => "Stopped",
                Ok(()) => "Finished",
                Err(PlaybackError::Track(message) | PlaybackError::Player(message)) => message,
            });
        }
    }

    fn refresh_progress(&self) {
        let mut state = self.state.borrow_mut();
        if state.pending.is_some() {
            return;
        }
        let duration = state.session.as_ref().and_then(Session::duration_ms);
        let seeked = state.session.as_ref().and_then(Session::take_seeked);
        let duration_changed = state.duration_ms != duration;
        state.duration_ms = duration;
        drop(state);
        if duration_changed {
            self.notify_mpris();
        }
        self.redraw();
        if let Some(ms) = seeked
            && let Some(service) = self.mpris.borrow().as_ref()
        {
            service.seeked(ms);
        }
    }

    fn idle(&self, text: &'static str) {
        self.status.set(text);
        self.refresh();
    }

    fn refresh(&self) {
        self.redraw();
        self.notify_mpris();
    }

    fn status_text(&self) -> String {
        use std::fmt::Write;

        let state = self.state.borrow();
        let mut status = String::with_capacity(64);
        let speed = self.speed();
        if speed != audio::NORMAL_SPEED {
            let _ = write!(status, "{:.1}× · ", audio::rate(speed));
        }
        if let Some(session) = &state.session {
            let mode = state.mode().unwrap_or(Mode::Stopping);
            let elapsed = if state.pending.is_none() && mode != Mode::Stopping {
                session.elapsed_ms()
            } else {
                None
            };
            status.push_str(match mode {
                Mode::Stopping => "Stopping…",
                Mode::Paused => "Paused",
                Mode::Playing if elapsed.is_some() => "Playing",
                Mode::Playing => "Opening…",
            });
            if let Some(ms) = elapsed {
                let mut append_time = |separator: &str, ms: u64| {
                    let seconds = ms / 1_000;
                    let _ = write!(status, "{separator}{}:{:02}", seconds / 60, seconds % 60);
                };
                append_time(" · ", ms);
                if let Some(duration) = state.duration_ms {
                    append_time(" / ", duration);
                }
            }
        } else {
            status.push_str(self.status.get());
        }
        let queued = state.queued();
        if queued != 0 {
            let _ = write!(status, " · {queued} queued");
        }
        if state.skipped != 0 {
            let _ = write!(status, " · {} skipped", state.skipped);
        }
        status
    }
}

fn display_name(path: &Path) -> String {
    // Keep layout work bounded for malformed paths in saved playlists.
    let bytes = path.file_name().unwrap_or_default().as_encoded_bytes();
    let name = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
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

fn volume_gain(value: f64) -> Option<u16> {
    value
        .is_finite()
        .then(|| (value.clamp(0.0, 1.0) * f64::from(audio::UNITY_GAIN)).round() as u16)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    ui::run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second_track(mode: Option<Mode>) -> State {
        State {
            queue: Arc::new(
                ["first", "second", "third", "fourth"]
                    .map(PathBuf::from)
                    .into(),
            ),
            queue_index: Some(1),
            track: Some("second".into()),
            session: mode.map(Session::without_worker),
            ..State::default()
        }
    }

    #[test]
    fn skip_only_failed_tracks_and_never_wrap() {
        let mut state = second_track(None);
        let bad = Err(PlaybackError::Track("bad track"));
        let player = Err(PlaybackError::Player("output lost"));
        assert_eq!(state.after_track(Mode::Playing, player), None);
        assert_eq!(state.after_track(Mode::Stopping, bad), None);
        assert_eq!(state.after_track(Mode::Playing, bad), Some("third".into()));
        assert_eq!(state.after_track(Mode::Playing, bad), Some("fourth".into()));
        assert_eq!(state.after_track(Mode::Playing, bad), None);
        assert_eq!(state.skipped, 2);

        state.filling = true;
        assert_eq!(state.after_track(Mode::Paused, bad), None);
        assert!(matches!(
            state.waiting,
            Some(Advance {
                index: 4,
                mode: Some(Mode::Paused)
            })
        ));
    }

    #[test]
    fn volume_clamps_finite_values_and_rejects_nonfinite_values() {
        for (value, gain) in [(-1.0, 0), (0.0, 0), (0.5, 500), (1.0, 1000), (2.0, 1000)] {
            assert_eq!(volume_gain(value), Some(gain));
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(volume_gain(value), None);
        }
    }

    #[test]
    fn queue_boundaries_follow_pending_navigation_until_stop() {
        let mut state = second_track(Some(Mode::Playing));
        for (index, previous, next, queued) in [
            (0, None, Some(1), 3),
            (1, Some(0), Some(2), 2),
            (3, Some(2), None, 0),
        ] {
            state.navigate(index, state.mode());
            assert_eq!(state.previous_index(), previous);
            assert_eq!(state.next_index(), next);
            assert_eq!(state.queued(), queued);
        }
        state.stop();
        assert_eq!(state.navigation_index(), Some(1));
        assert_eq!(state.queued(), 2);
    }

    #[test]
    fn pause_follows_pending_navigation_in_both_directions() {
        for (direction, destination) in [
            (State::previous_index as fn(&State) -> Option<usize>, 0),
            (State::next_index, 2),
        ] {
            let mut state = second_track(Some(Mode::Playing));
            let index = direction(&state).unwrap();
            assert!(state.navigate(index, state.mode()).is_none());
            state.pause();
            assert_eq!(state.navigation_index(), Some(destination));
            assert!(state.mode() == Some(Mode::Paused));
            assert!(state.session.as_ref().unwrap().mode() == Mode::Stopping);
        }
    }

    #[test]
    fn repeated_navigation_uses_the_last_target_and_command() {
        let mut state = second_track(Some(Mode::Playing));
        for _ in 0..2 {
            state.navigate(state.next_index().unwrap(), state.mode());
        }
        state.pause();
        assert_eq!(state.navigation_index(), Some(3));
        assert_eq!(state.queued(), 0);
        assert!(state.mode() == Some(Mode::Paused));
        state.play();
        assert!(state.mode() == Some(Mode::Playing));
        state.stop();
        assert!(state.pending.is_none());
        assert_eq!(state.navigation_index(), Some(1));
        assert!(state.mode().is_none());
    }

    #[test]
    fn navigation_preserves_paused_and_stopped_modes() {
        let mut state = second_track(Some(Mode::Paused));
        state.navigate(2, state.mode());
        assert!(state.mode() == Some(Mode::Paused));
        state.stop();
        state.navigate(2, state.mode());
        state.pause();
        assert!(state.mode().is_none());
        let mut idle = second_track(None);
        assert_eq!(idle.navigate(2, idle.mode()), Some("third".into()));
        assert!(idle.mode().is_none());
    }

    #[test]
    fn pause_during_replay_keeps_the_outgoing_worker_stopped() {
        let mut state = second_track(Some(Mode::Playing));
        state.stop();
        state.play();
        state.pause();
        assert!(matches!(
            state.pending,
            Some(PendingPlayback::Replay(Mode::Paused))
        ));
        assert!(state.mode() == Some(Mode::Paused));
        assert!(state.session.as_ref().unwrap().mode() == Mode::Stopping);
    }
}
