mod decoder;
mod output;

use std::{
    fs::File,
    os::fd::AsRawFd,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
    thread,
};

use decoder::{Decoder, Frame};
use futures_channel::mpsc;
use output::Output;
use rustix::fs::{FileType, Mode as FileMode, OFlags, fstat};

use crate::decoder_protocol::UNKNOWN_MS;

pub const UNITY_GAIN: u16 = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Playing,
    Paused,
    Stopping,
}

pub type PlaybackResult = Result<(), &'static str>;

struct Control {
    mode: Mutex<Mode>,
    changed: Condvar,
    elapsed_ms: AtomicU64,
    duration_ms: AtomicU64,
    seek_ms: AtomicU64,
    seeked_ms: AtomicU64,
    result: OnceLock<PlaybackResult>,
}

impl Control {
    fn new(mode: Mode) -> Self {
        Self {
            mode: Mutex::new(mode),
            changed: Condvar::new(),
            elapsed_ms: AtomicU64::new(UNKNOWN_MS),
            duration_ms: AtomicU64::new(UNKNOWN_MS),
            seek_ms: AtomicU64::new(UNKNOWN_MS),
            seeked_ms: AtomicU64::new(UNKNOWN_MS),
            result: OnceLock::new(),
        }
    }

    fn mode(&self) -> Mode {
        *self.mode.lock().unwrap()
    }

    fn seek_pending(&self) -> bool {
        self.seek_ms.load(Ordering::Relaxed) != UNKNOWN_MS
    }

    fn wait_for_playback_or_seek(&self) -> bool {
        let mode = self.mode.lock().unwrap();
        let mode = self
            .changed
            .wait_while(mode, |mode| *mode == Mode::Paused && !self.seek_pending())
            .unwrap();
        *mode != Mode::Stopping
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

    pub fn start(
        path: PathBuf,
        volume: Arc<AtomicU16>,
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
                    play(&path, &worker_control, &volume, &mut updates)
                }))
                .unwrap_or(Err("The audio decoder stopped unexpectedly."));
                // Playback has dropped its decoder and output before publishing completion.
                let _ = worker_control.result.set(result);
                drop(updates);
            })?;
        Ok((Self { control }, events))
    }

    pub fn mode(&self) -> Mode {
        self.control.mode()
    }

    pub fn set_mode(&self, mode: Mode) {
        let mut current = self.control.mode.lock().unwrap();
        if *current != Mode::Stopping {
            *current = mode;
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
        let Some(duration) = self.duration_ms() else {
            return;
        };
        let mode = self.control.mode.lock().unwrap();
        if *mode != Mode::Stopping && !self.is_finished() {
            self.control
                .seek_ms
                .store(position.min(duration - 1), Ordering::Relaxed);
            self.control.changed.notify_one();
        }
    }

    pub fn seek_relative(&self, offset: i64) {
        let position = known_ms(self.control.seek_ms.load(Ordering::Relaxed))
            .or_else(|| self.elapsed_ms())
            .unwrap_or_default();
        self.seek(position.saturating_add_signed(offset));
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
            .unwrap_or(Err("The audio decoder stopped unexpectedly."))
    }
}

fn known_ms(value: u64) -> Option<u64> {
    (value != UNKNOWN_MS).then_some(value)
}

fn open_track(path: &Path) -> Result<File, &'static str> {
    // Pin and inspect the file before opening it for I/O. Reopening its descriptor
    // keeps a path change from replacing the checked file with a device or FIFO.
    let entry = rustix::fs::open(path, OFlags::PATH | OFlags::CLOEXEC, FileMode::empty())
        .map_err(|_| "Could not open this file.")?;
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
    .map_err(|_| "Could not open this file.")
}

fn play(
    path: &Path,
    control: &Control,
    volume: &AtomicU16,
    updates: &mut mpsc::Sender<()>,
) -> PlaybackResult {
    if !control.wait_for_playback_or_seek() {
        return Ok(());
    }

    let Some((mut decoder, duration)) = Decoder::open(open_track(path)?, control)? else {
        return Ok(());
    };
    control.duration_ms.store(duration, Ordering::Relaxed);
    let _ = updates.try_send(());

    let mut output: Option<(Output, u32, usize)> = None;
    let mut samples = Vec::<i16>::new();
    let mut frames_written = 0u64;
    let mut position_base = 0u64;
    'playback: loop {
        if control.mode() == Mode::Stopping {
            return Ok(());
        }
        if let Some(position) = known_ms(control.seek_ms.swap(UNKNOWN_MS, Ordering::Relaxed)) {
            let Some(actual) = decoder.seek(position, control)? else {
                return Ok(());
            };
            if actual != UNKNOWN_MS {
                // Discard the old stream and its buffered PCM. A paused track opens
                // a fresh stream only when playback resumes.
                output = None;
                frames_written = 0;
                position_base = actual;
                control.elapsed_ms.store(actual, Ordering::Relaxed);
                control.seeked_ms.store(actual, Ordering::Relaxed);
            } else {
                control.duration_ms.store(UNKNOWN_MS, Ordering::Relaxed);
            }
            let _ = updates.try_send(());
        }
        let ready = match &mut output {
            Some((sink, _, _)) => sink.ready(control)?,
            None => control.wait_for_playback_or_seek(),
        };
        if !ready || control.seek_pending() {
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
                    Err("The file contains no playable audio.")
                };
            };
            if sink.drain(control)? {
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
            Some(_) => return Err("This file changes audio format during playback."),
            None => {
                let Some(sink) = Output::connect(rate, channels, control)? else {
                    continue;
                };
                &mut output.insert((sink, rate, channels)).0
            }
        };

        // Decode and send one packet at a time. Check playback state every ~20 ms of PCM.
        for chunk in samples.chunks_mut(rate as usize / 50 * channels) {
            let gain = volume.load(Ordering::Relaxed);
            if gain != UNITY_GAIN {
                for sample in chunk.iter_mut() {
                    let scaled = i32::from(*sample) * i32::from(gain) / i32::from(UNITY_GAIN);
                    *sample = scaled as i16;
                }
            }
            if !sink.write(bytemuck::cast_slice(chunk), control)? {
                continue 'playback;
            }
            frames_written += (chunk.len() / channels) as u64;
            control.elapsed_ms.store(
                position_base
                    .saturating_add(frames_written.saturating_mul(1_000) / u64::from(rate)),
                Ordering::Relaxed,
            );
        }
    }
}
