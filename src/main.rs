#![forbid(unsafe_code)]

mod audio;
mod decoder_protocol;
#[cfg(test)]
mod desktop_tests;
mod mpris;
mod portal;
mod render;
mod ui;

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
};

use gio::{glib, prelude::*};
use winit::window::{UserAttentionType, Window};

use audio::{Mode, Session};

const APP_ID: &str = "io.github.secure_code_jpg.PlainMusic";

const MAX_SELECTION_ITEMS: usize = 2048;
const MAX_QUEUE_PATH_BYTES: usize = 4 * 1024 * 1024;

enum PendingPlayback {
    Navigate { index: usize, mode: Option<Mode> },
    Replay(Mode),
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
}

impl State {
    fn replace_queue(&mut self, uris: &glib::Variant) -> Result<(), &'static str> {
        let count = uris.n_children();
        if count > MAX_SELECTION_ITEMS {
            return Err("Choose at most 2,048 files at a time.");
        }

        let mut paths = Vec::new();
        paths
            .try_reserve_exact(count)
            .map_err(|_| "Not enough memory for this selection. Choose fewer files.")?;
        let mut remaining = MAX_QUEUE_PATH_BYTES;
        for value in uris.iter() {
            let uri = value.str().ok_or("Could not read the file selection.")?;
            let Some(path) = gio::File::for_uri(uri).path() else {
                continue;
            };
            remaining = remaining
                .checked_sub(path.capacity())
                .ok_or("The selected paths exceed 4 MiB. Choose fewer files.")?;
            paths.push(path);
        }
        if paths.is_empty() {
            return Err("Choose audio files stored on this device.");
        }

        self.queue = paths;
        self.queue_index = None;
        Ok(())
    }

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
        if let Some(session) = &self.session {
            session.set_mode(Mode::Stopping);
            self.pending = Some(PendingPlayback::Navigate { index, mode });
            None
        } else {
            Some(self.select_track(index))
        }
    }

    fn play(&mut self) -> Option<PathBuf> {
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

    fn next_index(&self) -> Option<usize> {
        let index = self.navigation_index().map_or(0, |index| index + 1);
        (index < self.queue.len()).then_some(index)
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
}

struct Player {
    state: RefCell<State>,
    mpris: RefCell<Option<mpris::Service>>,
    volume: Arc<AtomicU16>,
    window: std::rc::Weak<Window>,
    track_name: RefCell<String>,
    status: Cell<&'static str>,
    error: Cell<Option<&'static str>>,
    chooser: RefCell<Option<portal::Request>>,
}

impl Player {
    fn new(window: std::rc::Weak<Window>, bus: Option<gio::DBusConnection>) -> Rc<Self> {
        let player = Rc::new(Self {
            state: RefCell::default(),
            mpris: RefCell::default(),
            volume: Arc::new(AtomicU16::new(audio::UNITY_GAIN)),
            window,
            track_name: RefCell::new("No track selected".into()),
            status: Cell::new("Open audio files to begin"),
            error: Cell::default(),
            chooser: RefCell::default(),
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
        let Ok((session, mut events)) = Session::start(path, Arc::clone(&self.volume), mode) else {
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
            self.navigate(index, self.mode());
        }
    }

    fn previous(self: &Rc<Self>) {
        let index = self.state.borrow().previous_index();
        if let Some(index) = index {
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
        self.state.borrow_mut().stop();
        self.refresh();
    }

    fn volume(&self) -> f64 {
        f64::from(self.volume.load(Ordering::Relaxed)) / f64::from(audio::UNITY_GAIN)
    }

    fn set_volume(&self, value: f64) -> bool {
        let Some(gain) = volume_gain(value) else {
            return false;
        };
        if self.volume.load(Ordering::Relaxed) != gain {
            self.volume.store(gain, Ordering::Relaxed);
            self.notify_mpris();
        }
        true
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
        let stopped = session.mode() == Mode::Stopping;
        let result = session.finish();
        let next_track = match state.pending.take() {
            Some(PendingPlayback::Navigate { index, mode }) => {
                Some((state.select_track(index), mode))
            }
            Some(PendingPlayback::Replay(mode)) => {
                state.track.clone().map(|path| (path, Some(mode)))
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
        let state = self.state.borrow();
        let Some(session) = state.session.as_ref() else {
            return status_with_queue(self.status.get().into(), state.queued());
        };
        let mode = state.mode().unwrap_or(Mode::Stopping);
        let (elapsed, duration) = if state.pending.is_some() {
            (None, None)
        } else {
            (session.elapsed_ms(), state.duration_ms)
        };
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
        status_with_queue(label, state.queued())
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

fn volume_gain(value: f64) -> Option<u16> {
    value
        .is_finite()
        .then(|| (value.clamp(0.0, 1.0) * f64::from(audio::UNITY_GAIN)).round() as u16)
}

fn timestamp(ms: u64) -> String {
    let seconds = ms / 1_000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    ui::run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second_track(mode: Option<Mode>) -> State {
        State {
            queue: ["first", "second", "third", "fourth"]
                .map(PathBuf::from)
                .into(),
            queue_index: Some(1),
            track: Some("second".into()),
            session: mode.map(Session::without_worker),
            ..State::default()
        }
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
    fn selection_keeps_local_paths_in_order() {
        let mut state = State::default();
        let remote = "https://example.invalid/remote.wav";
        assert!(
            state
                .replace_queue(&Vec::<String>::new().to_variant())
                .is_err()
        );
        assert!(
            state
                .replace_queue(&[remote].as_slice().to_variant())
                .is_err()
        );
        let uris = ["file:///one.wav", remote, "file:///two.wav"];
        state.replace_queue(&uris.as_slice().to_variant()).unwrap();
        assert_eq!(state.queue, [Path::new("/one.wav"), Path::new("/two.wav")]);
    }

    #[test]
    fn oversized_selection_preserves_playback_and_queue() {
        let mut files = vec!["file:///track.wav"; MAX_SELECTION_ITEMS];
        let mut state = State::default();
        state.replace_queue(&files.to_variant()).unwrap();
        assert_eq!(state.queue.len(), MAX_SELECTION_ITEMS);

        let mut playing = second_track(Some(Mode::Playing));
        files.push("https://example.invalid/remote.wav");
        assert!(playing.replace_queue(&files.to_variant()).is_err());
        let long_path = format!("file://{}", "/directory".repeat(210));
        let paths = vec![long_path.as_str(); MAX_SELECTION_ITEMS];
        assert!(playing.replace_queue(&paths.to_variant()).is_err());
        assert_eq!(playing.queue.len(), 4);
        assert_eq!(playing.queue_index, Some(1));
        assert!(playing.mode() == Some(Mode::Playing));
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
