#![forbid(unsafe_code)]

mod audio;
mod decoder_protocol;
#[cfg(test)]
mod desktop_tests;
mod mpris;
mod ui;

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use gio::prelude::*;

use audio::{Mode, Session};

const APP_ID: &str = "io.github.secure_code_jpg.PlainMusic";

const MAX_SELECTION_ITEMS: u32 = 4096;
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
    last_elapsed_ms: Option<u64>,
    chooser: bool,
}

impl State {
    fn replace_queue(&mut self, files: &gio::ListModel) -> Result<(), &'static str> {
        let count = files.n_items();
        if count > MAX_SELECTION_ITEMS {
            return Err("Choose at most 4,096 files at a time.");
        }

        let mut paths = Vec::new();
        paths
            .try_reserve_exact(count as usize)
            .map_err(|_| "Not enough memory for this selection. Choose fewer files.")?;
        let mut remaining = MAX_QUEUE_PATH_BYTES;
        for index in 0..count {
            let Some(file) = files.item(index).and_downcast::<gio::File>() else {
                return Err("Could not read the file selection.");
            };
            let Some(path) = file.path() else {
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

#[derive(Clone, Default, PartialEq)]
struct View {
    track_name: String,
    status: String,
    mode: Option<Mode>,
    duration: Option<u64>,
    elapsed: u64,
    can_play: bool,
    can_stop: bool,
    can_next: bool,
    can_previous: bool,
    can_seek: bool,
    choosing: bool,
}

struct Player {
    state: RefCell<State>,
    mpris: RefCell<Option<mpris::Service>>,
    volume: Arc<AtomicU16>,
    status: RefCell<String>,
    timeline_timer: RefCell<Option<glib::SourceId>>,
    visible: Cell<bool>,
    view: Arc<Mutex<View>>,
    context: egui::Context,
}

impl Player {
    fn new(context: egui::Context, view: Arc<Mutex<View>>) -> Rc<Self> {
        let player = Rc::new(Self {
            state: RefCell::default(),
            mpris: RefCell::default(),
            volume: Arc::new(AtomicU16::new(audio::UNITY_GAIN)),
            status: RefCell::new("Open audio files to begin".into()),
            timeline_timer: RefCell::default(),
            visible: Cell::new(true),
            view,
            context,
        });
        player.publish();
        player
    }

    fn publish(&self) {
        let state = self.state.borrow();
        let mode = state.mode();
        let active = state.session.is_some() && state.pending.is_none();
        let view = View {
            track_name: state.track.as_deref().map(display_name)
                .unwrap_or_else(|| "No track selected".into()),
            status: self.status.borrow().clone(),
            mode,
            duration: if active { state.duration_ms } else { None },
            elapsed: if active { state.last_elapsed_ms.unwrap_or_default() } else { 0 },
            can_play: state.track.is_some() || mode.is_some(),
            can_stop: mode.is_some(),
            can_next: state.next_index().is_some(),
            can_previous: state.previous_index().is_some(),
            can_seek: active && state.duration_ms.is_some() && mode.is_some(),
            choosing: state.chooser,
        };
        drop(state);
        let mut previous = self.view.lock().expect("view lock");
        if *previous != view {
            *previous = view;
            drop(previous);
            if self.visible.get() {
                self.context.request_repaint();
            }
        }
    }

    fn set_visible(self: &Rc<Self>, visible: bool) {
        self.visible.set(visible);
        self.sync_timeline_timer();
        if visible {
            self.context.request_repaint();
        }
    }

    fn start(self: &Rc<Self>, path: PathBuf, mode: Option<Mode>) {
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
        self.sync_timeline_timer();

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

    fn sync_timeline_timer(self: &Rc<Self>) {
        if !self.visible.get() {
            self.stop_timeline_timer();
            return;
        }
        if self.timeline_timer.borrow().is_some()
            || self.state.borrow().pending.is_some()
            || self.mode() != Some(Mode::Playing)
        {
            return;
        }
        self.refresh_progress();
        let player = Rc::downgrade(self);
        let timer = glib::timeout_add_local(Duration::from_millis(200), move || {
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

    fn select(self: &Rc<Self>, files: &gio::ListModel) {
        let result = self.state.borrow_mut().replace_queue(files);
        if let Err(message) = result {
            self.status.replace(message.into());
            self.publish();
            return;
        }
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
            self.stop_timeline_timer();
            self.refresh();
        }
    }

    fn choose(self: &Rc<Self>) {
        if self.state.borrow().chooser {
            return;
        }
        self.state.borrow_mut().chooser = true;
        self.publish();
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let files = rfd::AsyncFileDialog::new()
                .set_title("Open audio files")
                .add_filter("Audio files", &["mp3", "flac", "ogg", "oga", "wav"])
                .pick_files().await;
            let Some(player) = weak.upgrade() else { return };
            player.state.borrow_mut().chooser = false;
            if let Some(files) = files {
                if files.len() > MAX_SELECTION_ITEMS as usize {
                    player.status.replace("Choose at most 4,096 files at a time.".into());
                } else {
                    let list = gio::ListStore::new::<gio::File>();
                    for file in files {
                        list.append(&gio::File::for_path(file.path()));
                    }
                    player.select(list.upcast_ref());
                }
            }
            player.publish();
        });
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
            self.sync_timeline_timer();
        }
    }

    fn pause(&self) {
        self.state.borrow_mut().pause();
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
        self.state.borrow_mut().stop();
        self.stop_timeline_timer();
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
            if elapsed != previous_elapsed || seeked.is_some() {
                self.publish();
            }
        }
        if let Some(ms) = seeked
            && let Some(service) = self.mpris.borrow().as_ref()
        {
            service.seeked(ms);
        }
    }

    fn idle(&self, text: &str) {
        let queued = self.state.borrow().queued();
        self.status.replace(status_with_queue(text.into(), queued));
        self.publish();
        self.notify_mpris();
    }

    fn refresh(&self) {
        let mut state = self.state.borrow_mut();
        let Some(session) = &state.session else {
            drop(state);
            self.publish();
            self.notify_mpris();
            return;
        };
        let mode = state.mode().unwrap_or(Mode::Stopping);
        let (elapsed, duration) = if state.pending.is_some() {
            (None, None)
        } else {
            (session.elapsed_ms(), state.duration_ms)
        };
        state.last_elapsed_ms = elapsed;
        let queued = state.queued();
        drop(state);
        self.refresh_status(mode, elapsed, duration, queued);
        self.publish();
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
        self.status.replace(label);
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

fn main() -> std::process::ExitCode {
    match ui::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Plain Music: {error}");
            std::process::ExitCode::FAILURE
        }
    }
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
        let files = gio::ListStore::new::<gio::File>();
        let mut state = State::default();
        assert!(state.replace_queue(files.upcast_ref()).is_err());
        files.append(&gio::File::for_uri("https://example.invalid/remote.wav"));
        assert!(state.replace_queue(files.upcast_ref()).is_err());
        files.remove_all();
        files.append(&gio::File::for_path("/one.wav"));
        state.replace_queue(files.upcast_ref()).unwrap();
        assert_eq!(state.queue, [Path::new("/one.wav")]);
        files.append(&gio::File::for_uri("https://example.invalid/remote.wav"));
        files.append(&gio::File::for_path("/two.wav"));
        state.replace_queue(files.upcast_ref()).unwrap();
        assert_eq!(state.queue, [Path::new("/one.wav"), Path::new("/two.wav")]);
    }

    #[test]
    fn oversized_selection_preserves_playback_and_queue() {
        let files = gio::ListStore::new::<gio::File>();
        let file = gio::File::for_path("/track.wav");
        for _ in 0..MAX_SELECTION_ITEMS {
            files.append(&file);
        }
        let mut state = State::default();
        state.replace_queue(files.upcast_ref()).unwrap();
        assert_eq!(state.queue.len(), MAX_SELECTION_ITEMS as usize);

        let mut playing = second_track(Some(Mode::Playing));
        files.append(&gio::File::for_uri("https://example.invalid/remote.wav"));
        assert!(playing.replace_queue(files.upcast_ref()).is_err());
        files.remove_all();
        let long_path = gio::File::for_path("/directory".repeat(150));
        for _ in 0..MAX_SELECTION_ITEMS {
            files.append(&long_path);
        }
        assert!(playing.replace_queue(files.upcast_ref()).is_err());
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
