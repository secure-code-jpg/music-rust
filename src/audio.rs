mod output;

use std::{
    fs::File,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use output::Output;
use rustix::fs::{FileType, Mode as FileMode, OFlags, fstat};
use symphonia::{
    core::{
        codecs::{CodecParameters, audio::AudioDecoderOptions},
        common::Limit,
        errors::Error,
        formats::{FormatOptions, SeekMode, SeekTo, TrackType, probe::Hint},
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
    },
    default::{get_codecs, get_probe},
};

const MAX_PACKET_FRAMES: usize = 65_536;
const MAX_PACKET_BYTES: usize = 1024 * 1024;
const MAX_BAD_PACKETS: usize = 32;
const UNKNOWN_MS: u64 = u64::MAX;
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
}

impl Control {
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
    worker: JoinHandle<PlaybackResult>,
}

impl Session {
    pub fn start(path: PathBuf, volume: Arc<AtomicU16>, mode: Mode) -> std::io::Result<Self> {
        let control = Arc::new(Control {
            mode: Mutex::new(mode),
            changed: Condvar::new(),
            elapsed_ms: AtomicU64::new(UNKNOWN_MS),
            duration_ms: AtomicU64::new(UNKNOWN_MS),
            seek_ms: AtomicU64::new(UNKNOWN_MS),
            seeked_ms: AtomicU64::new(UNKNOWN_MS),
        });
        let worker_control = Arc::clone(&control);
        let worker = thread::Builder::new()
            .name("music-playback".into())
            .spawn(move || play(&path, &worker_control, &volume))?;
        Ok(Self { control, worker })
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
        self.worker.is_finished()
    }

    pub fn finish(self) -> PlaybackResult {
        self.worker
            .join()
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

fn supported_signal(rate: u32, channels: usize) -> bool {
    (8_000..=192_000).contains(&rate) && (1..=2).contains(&channels)
}

fn play(path: &Path, control: &Control, volume: &AtomicU16) -> PlaybackResult {
    if !control.wait_for_playback_or_seek() {
        return Ok(());
    }

    let source = MediaSourceStream::new(
        Box::new(open_track(path)?),
        MediaSourceStreamOptions::default(),
    );
    let metadata = MetadataOptions::default()
        .limit_visual_bytes(Limit::Maximum(0))
        .limit_tag_bytes(Limit::Maximum(4096));
    let mut format = get_probe()
        .probe(&Hint::new(), source, FormatOptions::default(), metadata)
        .map_err(|_| "Unsupported or unreadable audio file.")?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or("No supported audio track was found.")?;
    let track_id = track.id;
    let time_base = track.time_base;
    let start_time = time_base.and_then(|base| base.calc_time(track.start_ts));
    let duration = time_base
        .zip(track.duration)
        .and_then(|(base, duration)| base.calc_duration(duration))
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .filter(|&ms| ms > 0 && ms <= i64::MAX as u64 / 1_000);
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err("No supported audio track was found.");
    };
    if params
        .sample_rate
        .is_some_and(|rate| !supported_signal(rate, 1))
        || params
            .channels
            .as_ref()
            .is_some_and(|channels| !(1..=2).contains(&channels.count()))
        || params
            .max_frames_per_packet
            .is_some_and(|frames| frames > MAX_PACKET_FRAMES as u64)
    {
        return Err("Choose mono or stereo audio at 8–192 kHz.");
    }
    let mut decoder = get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|_| "Unsupported audio codec.")?;
    if let Some(duration) = duration.filter(|_| start_time.is_some()) {
        control.duration_ms.store(duration, Ordering::Relaxed);
    }

    let mut output: Option<(Output, u32, usize)> = None;
    let mut samples = Vec::<i16>::new();
    let mut frames_written = 0u64;
    let mut position_base = 0u64;
    let mut bad_packets = 0;
    'playback: loop {
        if control.mode() == Mode::Stopping {
            return Ok(());
        }
        if let Some(position) = known_ms(control.seek_ms.swap(UNKNOWN_MS, Ordering::Relaxed)) {
            let actual = time_base.zip(start_time).and_then(|(base, start)| {
                let timestamp = base.calc_timestamp(start.checked_add_millis(position as i64)?)?;
                let seeked = format
                    .seek(
                        SeekMode::Coarse,
                        SeekTo::Timestamp {
                            ts: timestamp,
                            track_id,
                        },
                    )
                    .ok()?;
                let actual = base.calc_time(seeked.actual_ts)?.as_millis() - start.as_millis();
                u64::try_from(actual.max(0)).ok()
            });
            if let Some(actual) = actual {
                // Discard the old stream and its buffered PCM. A paused track opens
                // a fresh stream only when playback resumes.
                output = None;
                decoder.reset();
                bad_packets = 0;
                frames_written = 0;
                position_base = actual;
                control.elapsed_ms.store(actual, Ordering::Relaxed);
                control.seeked_ms.store(actual, Ordering::Relaxed);
            } else {
                control.duration_ms.store(UNKNOWN_MS, Ordering::Relaxed);
            }
        }
        let ready = match &mut output {
            Some((sink, _, _)) => sink.ready(control)?,
            None => control.wait_for_playback_or_seek(),
        };
        if !ready || control.seek_pending() {
            continue;
        }
        let Some(packet) = format
            .next_packet()
            .map_err(|_| "Could not read the audio stream.")?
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
        if packet.track_id != track_id {
            continue;
        }
        if packet.data.len() > MAX_PACKET_BYTES {
            return Err("The file contains an oversized audio packet.");
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(Error::DecodeError(_) | Error::IoError(_)) if bad_packets < MAX_BAD_PACKETS => {
                bad_packets += 1;
                continue;
            }
            Err(_) => return Err("Could not decode the audio stream."),
        };
        if decoded.frames() == 0 {
            continue;
        }

        let rate = decoded.spec().rate();
        let channels = decoded.spec().channels().count();
        if !supported_signal(rate, channels) || decoded.frames() > MAX_PACKET_FRAMES {
            return Err("Unsupported audio stream parameters.");
        }
        bad_packets = 0;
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
        samples.clear();
        decoded.copy_to_vec_interleaved(&mut samples);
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
