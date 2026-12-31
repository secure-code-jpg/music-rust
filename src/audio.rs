mod decoder;
mod output;
mod tempo;

use std::{
    fs::File,
    os::fd::AsRawFd,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU8, AtomicU16, AtomicU64, Ordering},
    },
    thread,
};

use decoder::{Decoder, Frame};
use futures_channel::mpsc;
use output::Output;
use rustix::fs::{FileType, Mode as FileMode, OFlags, fstat};
use tempo::Tempo;

use crate::decoder_protocol::UNKNOWN_MS;

pub const UNITY_GAIN: u16 = 1000;
// Tenths of normal speed, so repeated key presses do not accumulate rounding error.
pub const MIN_SPEED: u8 = 1;
pub const NORMAL_SPEED: u8 = 10;
pub const MAX_SPEED: u8 = 50;

pub fn rate(speed: u8) -> f64 {
    f64::from(speed) / f64::from(NORMAL_SPEED)
}

pub struct Settings {
    pub volume: AtomicU16,
    pub speed: AtomicU8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: AtomicU16::new(UNITY_GAIN),
            speed: AtomicU8::new(NORMAL_SPEED),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Playing,
    Paused,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackError {
    Track(&'static str),
    Player(&'static str),
}

// Only explicitly identified track failures may advance the queue.
impl From<&'static str> for PlaybackError {
    fn from(message: &'static str) -> Self {
        Self::Player(message)
    }
}

type PlaybackResult<T = ()> = Result<T, PlaybackError>;

#[derive(Debug, PartialEq, Eq)]
pub enum SeekOutcome {
    Ignored,
    Queued,
    PastEnd,
}

enum Seek {
    Idle,
    Pending(u64),
    InFlight(u64),
}

struct PlaybackState {
    mode: Mode,
    seek: Seek,
}

impl PlaybackState {
    fn begin_seek(&mut self) -> Option<u64> {
        let Seek::Pending(position) = self.seek else {
            return None;
        };
        self.seek = Seek::InFlight(position);
        Some(position)
    }

    fn output_interrupted(&self) -> bool {
        self.mode == Mode::Stopping || matches!(self.seek, Seek::Pending(_))
    }
}

struct Control {
    state: Mutex<PlaybackState>,
    changed: Condvar,
    elapsed_ms: AtomicU64,
    duration_ms: AtomicU64,
    seeked_ms: AtomicU64,
    result: OnceLock<PlaybackResult>,
}

impl Control {
    fn new(mode: Mode) -> Self {
        Self {
            state: Mutex::new(PlaybackState {
                mode,
                seek: Seek::Idle,
            }),
            changed: Condvar::new(),
            elapsed_ms: AtomicU64::new(UNKNOWN_MS),
            duration_ms: AtomicU64::new(UNKNOWN_MS),
            seeked_ms: AtomicU64::new(UNKNOWN_MS),
            result: OnceLock::new(),
        }
    }

    fn mode(&self) -> Mode {
        self.state.lock().unwrap().mode
    }

    fn output_mode(&self) -> Option<Mode> {
        let state = self.state.lock().unwrap();
        (!state.output_interrupted()).then_some(state.mode)
    }

    fn finish_seek(&self, actual: u64) {
        let mut state = self.state.lock().unwrap();
        if state.mode == Mode::Stopping {
            return;
        }
        if actual == UNKNOWN_MS {
            self.duration_ms.store(UNKNOWN_MS, Ordering::Relaxed);
            state.seek = Seek::Idle;
            return;
        }
        self.elapsed_ms.store(actual, Ordering::Relaxed);
        // A new request may have replaced the in-flight target during decoder I/O.
        if matches!(state.seek, Seek::InFlight(_)) {
            state.seek = Seek::Idle;
            self.seeked_ms.store(actual, Ordering::Relaxed);
        }
    }

    fn complete(&self, result: PlaybackResult) {
        let mut state = self.state.lock().unwrap();
        state.seek = Seek::Idle;
        let _ = self.result.set(result);
    }

    fn wait_for_playback_or_seek(&self) -> bool {
        let state = self.state.lock().unwrap();
        let state = self
            .changed
            .wait_while(state, |state| {
                state.mode == Mode::Paused && !state.output_interrupted()
            })
            .unwrap();
        !state.output_interrupted()
    }
}

pub struct Session {
    control: Arc<Control>,
}

impl Session {
    #[cfg(test)]
    pub(super) fn without_worker(mode: Mode) -> Self {
        Self {
            control: Arc::new(Control::new(mode)),
        }
    }

    #[cfg(test)]
    pub(super) fn test_track(mode: Mode) -> Session {
        let session = Self::without_worker(mode);
        session.control.duration_ms.store(60_000, Ordering::Relaxed);
        session.control.elapsed_ms.store(5_000, Ordering::Relaxed);
        session
    }

    pub fn start(
        path: PathBuf,
        settings: Arc<Settings>,
        mode: Mode,
    ) -> std::io::Result<(Self, mpsc::Receiver<()>)> {
        // The single sender has one reserved slot. A pending update covers newer state.
        let (mut updates, events) = mpsc::channel(0);
        let control = Arc::new(Control::new(mode));
        let worker_control = Arc::clone(&control);
        thread::Builder::new()
            .name("music-playback".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    play(&path, &worker_control, &settings, &mut updates)
                }))
                .unwrap_or(Err(PlaybackError::Player(
                    "The audio decoder stopped unexpectedly.",
                )));
                // Playback has dropped its decoder and output before publishing completion.
                worker_control.complete(result);
                drop(updates);
            })?;
        Ok((Self { control }, events))
    }

    pub fn mode(&self) -> Mode {
        self.control.mode()
    }

    pub fn set_mode(&self, mode: Mode) {
        let mut state = self.control.state.lock().unwrap();
        if state.mode != Mode::Stopping {
            state.mode = mode;
            if mode == Mode::Stopping {
                state.seek = Seek::Idle;
            }
            self.control.changed.notify_one();
        }
    }

    pub fn elapsed_ms(&self) -> Option<u64> {
        known_ms(self.control.elapsed_ms.load(Ordering::Relaxed))
    }

    pub fn duration_ms(&self) -> Option<u64> {
        known_ms(self.control.duration_ms.load(Ordering::Relaxed))
    }

    pub fn seek(&self, position: u64) {
        self.request_seek(|_, _| Some(position));
    }

    pub fn seek_relative(&self, offset: i64) {
        self.request_seek(|position, _| Some(position.saturating_add_signed(offset)));
    }

    pub fn seek_mpris(&self, offset_us: i64) -> SeekOutcome {
        self.request_seek(|position, duration| {
            // Compare before rounding so even a one-microsecond overshoot counts.
            let target_us = position
                .saturating_mul(1_000)
                .saturating_add_signed(offset_us);
            (target_us <= duration.saturating_mul(1_000)).then_some(target_us / 1_000)
        })
    }

    fn request_seek(&self, target: impl FnOnce(u64, u64) -> Option<u64>) -> SeekOutcome {
        let mut state = self.control.state.lock().unwrap();
        let Some(duration) = self.duration_ms() else {
            return SeekOutcome::Ignored;
        };
        if state.mode == Mode::Stopping || self.is_finished() {
            return SeekOutcome::Ignored;
        }
        let position = match state.seek {
            Seek::Pending(ms) | Seek::InFlight(ms) => ms,
            Seek::Idle => self.elapsed_ms().unwrap_or_default(),
        };
        let Some(destination) = target(position, duration) else {
            return SeekOutcome::PastEnd;
        };
        state.seek = Seek::Pending(destination.min(duration - 1));
        self.control.changed.notify_one();
        SeekOutcome::Queued
    }

    pub fn take_seeked(&self) -> Option<u64> {
        known_ms(self.control.seeked_ms.swap(UNKNOWN_MS, Ordering::Relaxed))
    }

    pub fn is_finished(&self) -> bool {
        self.control.result.get().is_some()
    }

    pub fn finish(self) -> PlaybackResult {
        self.control
            .result
            .get()
            .copied()
            .unwrap_or(Err(PlaybackError::Player(
                "The audio decoder stopped unexpectedly.",
            )))
    }
}

fn known_ms(value: u64) -> Option<u64> {
    (value != UNKNOWN_MS).then_some(value)
}

fn open_track(path: &Path) -> Result<File, &'static str> {
    // Pin and inspect the file before opening it for I/O. Reopening its descriptor
    // keeps a path change from replacing the checked file with a device or FIFO.
    let entry = rustix::fs::open(path, OFlags::PATH | OFlags::CLOEXEC, FileMode::empty())
        .map_err(|_| "File missing or access lost.")?;
    let metadata = fstat(&entry).map_err(|_| "Could not inspect this file.")?;
    if FileType::from_raw_mode(metadata.st_mode) != FileType::RegularFile {
        return Err("Choose a regular audio file.");
    }
    rustix::fs::open(
        format!("/proc/self/fd/{}", entry.as_raw_fd()),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        FileMode::empty(),
    )
    .map(File::from)
    .map_err(|_| "File missing or access lost.")
}

fn play(
    path: &Path,
    control: &Control,
    settings: &Settings,
    updates: &mut mpsc::Sender<()>,
) -> PlaybackResult {
    if !control.wait_for_playback_or_seek() {
        return Ok(());
    }

    let file = open_track(path).map_err(PlaybackError::Track)?;
    let Some((mut decoder, duration)) = Decoder::open(file, control)? else {
        return Ok(());
    };
    control.duration_ms.store(duration, Ordering::Relaxed);
    let _ = updates.try_send(());

    let mut output: Option<(Output, u32, usize)> = None;
    let mut samples = Vec::<i16>::new();
    let mut tempo = Tempo::default();
    let mut source_frames = 0u64;
    let mut position_base = 0u64;
    'playback: loop {
        let seek = {
            let mut state = control.state.lock().unwrap();
            if state.mode == Mode::Stopping {
                return Ok(());
            }
            state.begin_seek()
        };
        if let Some(position) = seek {
            let Some(actual) = decoder.seek(position, control)? else {
                return Ok(());
            };
            if actual != UNKNOWN_MS {
                // Discard the old stream and its buffered PCM. A paused track opens
                // a fresh stream only when playback resumes.
                output = None;
                tempo = Tempo::default();
                source_frames = 0;
                position_base = actual;
            }
            control.finish_seek(actual);
            let _ = updates.try_send(());
        }
        let ready = match &mut output {
            Some((sink, _, _)) => sink.ready(control)?,
            None => control.wait_for_playback_or_seek(),
        };
        if !ready {
            continue;
        }
        let Some(frame) = decoder.next(&mut samples, control)? else {
            return Ok(());
        };
        let Frame::Audio {
            rate,
            channels,
            samples,
        } = frame
        else {
            let Some((sink, _, _)) = &mut output else {
                return if position_base > 0 {
                    Ok(())
                } else {
                    Err(PlaybackError::Track("The file contains no playable audio."))
                };
            };
            if sink.write(bytemuck::cast_slice(tempo.finish()), control)? && sink.drain(control)? {
                return Ok(());
            }
            continue;
        };
        let sink = match &mut output {
            Some((sink, old_rate, old_channels))
                if (rate, channels) == (*old_rate, *old_channels) =>
            {
                sink
            }
            Some(_) => {
                return Err(PlaybackError::Track(
                    "This file changes audio format during playback.",
                ));
            }
            None => {
                let Some(sink) = Output::connect(rate, channels, control)? else {
                    continue;
                };
                &mut output.insert((sink, rate, channels)).0
            }
        };

        // Decode and send one packet at a time. Check playback state every ~20 ms of PCM.
        for chunk in samples.chunks_mut(rate as usize / 50 * channels) {
            let gain = settings.volume.load(Ordering::Relaxed);
            if gain == 0 {
                chunk.fill(0);
            } else if gain != UNITY_GAIN {
                for sample in chunk.iter_mut() {
                    let scaled = i32::from(*sample) * i32::from(gain) / i32::from(UNITY_GAIN);
                    *sample = scaled as i16;
                }
            }
            let speed = settings.speed.load(Ordering::Relaxed);
            let pcm = tempo.process(chunk, rate, channels, speed)?;
            if !sink.write(bytemuck::cast_slice(pcm), control)? {
                continue 'playback;
            }
            // Seeking and MPRIS use the source timeline, independent of tempo.
            source_frames = source_frames.saturating_add((chunk.len() / channels) as u64);
            control.elapsed_ms.store(
                position_base.saturating_add(source_frames.saturating_mul(1_000) / u64::from(rate)),
                Ordering::Relaxed,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Split the worker at the decoder call so requests can be interleaved without sleeps.
    fn begin_seek(session: &Session) -> Option<u64> {
        session.control.state.lock().unwrap().begin_seek()
    }

    #[test]
    fn repeated_cancellation_releases_worker_resources() {
        check_workers(Path::new(""), Mode::Paused);
    }

    #[test]
    #[ignore = "requires a short local clip, the decoder binary and PulseAudio"]
    fn repeated_playback_releases_worker_resources() {
        let clip = std::env::var_os("PLAIN_MUSIC_TEST_CLIP").expect("set PLAIN_MUSIC_TEST_CLIP");
        check_workers(Path::new(&clip), Mode::Playing);
    }

    fn check_workers(path: &Path, mode: Mode) {
        use std::time::{Duration, Instant};

        let settings = Arc::new(Settings::default());
        for speed in [NORMAL_SPEED, 15, MAX_SPEED, NORMAL_SPEED] {
            settings.speed.store(speed, Ordering::Relaxed);
            let (session, mut events) =
                Session::start(path.to_owned(), Arc::clone(&settings), mode).unwrap();
            if mode == Mode::Paused {
                assert!(!session.is_finished());
                session.set_mode(Mode::Stopping);
            }
            let deadline = Instant::now() + Duration::from_secs(8);
            while events.try_recv() != Err(mpsc::TryRecvError::Closed)
                || Arc::strong_count(&settings) != 1
            {
                assert!(Instant::now() < deadline, "playback worker did not exit");
                thread::sleep(Duration::from_millis(5));
            }
            let elapsed = session.elapsed_ms();
            assert_eq!(session.finish(), Ok(()));
            assert_eq!(elapsed.is_some(), mode == Mode::Playing);
        }
    }

    #[test]
    fn mpris_checks_the_intended_position_before_rounding() {
        for mode in [Mode::Playing, Mode::Paused] {
            let session = Session::test_track(mode);
            assert_eq!(session.seek_mpris(45_000_000), SeekOutcome::Queued);
            assert_eq!(session.seek_mpris(10_000_001), SeekOutcome::PastEnd);
            assert_eq!(begin_seek(&session), Some(50_000));
            assert_eq!(session.seek_mpris(i64::MAX), SeekOutcome::PastEnd);
            assert_eq!(session.seek_mpris(10_000_000), SeekOutcome::Queued);
            session.control.finish_seek(49_992);
            assert_eq!(begin_seek(&session), Some(59_999));
            session.control.finish_seek(59_990);
            assert_eq!(session.seek_mpris(i64::MIN), SeekOutcome::Queued);
            assert_eq!(begin_seek(&session), Some(0));
            assert!(session.mode() == mode);
        }
    }

    #[test]
    fn mpris_cannot_skip_when_seeking_is_unavailable() {
        let session = Session::without_worker(Mode::Playing);
        assert_eq!(session.seek_mpris(i64::MAX), SeekOutcome::Ignored);
        let session = Session::test_track(Mode::Playing);
        session.set_mode(Mode::Stopping);
        assert_eq!(session.seek_mpris(i64::MAX), SeekOutcome::Ignored);
        assert_eq!(begin_seek(&session), None);
    }

    #[test]
    fn relative_seeks_accumulate_across_decoder_io() {
        for (offsets, expected) in [
            (&[10_000][..], 25_000),
            (&[-10_000][..], 5_000),
            (&[10_000, 10_000][..], 35_000),
        ] {
            let session = Session::test_track(Mode::Paused);
            session.seek_relative(10_000);
            assert_eq!(begin_seek(&session), Some(15_000));
            for &offset in offsets {
                session.seek_relative(offset);
            }
            session.control.finish_seek(14_980);
            assert_eq!(session.take_seeked(), None);
            assert!(session.control.output_mode().is_none());
            assert_eq!(begin_seek(&session), Some(expected));
            session.control.finish_seek(expected - 20);
            assert_eq!(session.take_seeked(), Some(expected - 20));
            assert!(session.mode() == Mode::Paused);
            session.seek_relative(1_000);
            assert_eq!(begin_seek(&session), Some(expected + 980));
        }
    }

    #[test]
    fn latest_absolute_target_is_the_base_for_relative_seeks() {
        let session = Session::test_track(Mode::Playing);
        session.seek(10_000);
        session.seek(20_000);
        assert_eq!(begin_seek(&session), Some(20_000));
        session.seek_relative(10_000);
        session.control.finish_seek(19_990);
        assert_eq!(begin_seek(&session), Some(30_000));
        session.seek(12_000);
        session.seek_relative(10_000);
        session.control.finish_seek(29_990);
        assert_eq!(begin_seek(&session), Some(22_000));
    }

    #[test]
    fn failed_seek_disables_and_discards_queued_seeks() {
        let session = Session::test_track(Mode::Playing);
        session.seek(20_000);
        assert_eq!(begin_seek(&session), Some(20_000));
        session.seek_relative(10_000);
        session.control.finish_seek(UNKNOWN_MS);
        session.seek_relative(10_000);
        assert_eq!(session.duration_ms(), None);
        assert_eq!(session.elapsed_ms(), Some(5_000));
        assert_eq!(begin_seek(&session), None);
        assert!(session.control.output_mode() == Some(Mode::Playing));
    }

    #[test]
    fn stop_and_completion_discard_outstanding_seeks() {
        let session = Session::test_track(Mode::Paused);
        session.seek(20_000);
        assert_eq!(begin_seek(&session), Some(20_000));
        session.seek_relative(10_000);
        session.set_mode(Mode::Stopping);
        session.control.finish_seek(20_000);
        assert_eq!(session.take_seeked(), None);
        assert!(!session.control.wait_for_playback_or_seek());
        assert_eq!(begin_seek(&session), None);

        let next = Session::test_track(Mode::Playing);
        next.seek_relative(10_000);
        assert_eq!(begin_seek(&next), Some(15_000));
        next.seek_relative(10_000);
        next.control.complete(Ok(()));
        next.seek(30_000);
        assert_eq!(begin_seek(&next), None);
    }
}
