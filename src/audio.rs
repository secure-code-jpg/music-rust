use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU16, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};

use libpulse_binding::{def::BufferAttr, sample, stream::Direction};
use libpulse_simple_binding::Simple;
use rustix::fs::{Mode as FileMode, OFlags};
use symphonia::{
    core::{
        codecs::{CodecParameters, audio::AudioDecoderOptions},
        common::Limit,
        formats::{FormatOptions, TrackType, probe::Hint},
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
    },
    default::{get_codecs, get_probe},
};

const MAX_PACKET_FRAMES: usize = 65_536;
const MAX_PACKET_BYTES: usize = 1024 * 1024;
const NOT_STARTED: u64 = u64::MAX;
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
}

impl Control {
    fn wait_until_playing(&self) -> bool {
        let mode = self.mode.lock().unwrap();
        let mode = self
            .changed
            .wait_while(mode, |mode| *mode == Mode::Paused)
            .unwrap();
        *mode == Mode::Playing
    }
}

pub struct Session {
    control: Arc<Control>,
    worker: JoinHandle<PlaybackResult>,
}

impl Session {
    pub fn start(path: PathBuf, volume: Arc<AtomicU16>) -> std::io::Result<Self> {
        let control = Arc::new(Control {
            mode: Mutex::new(Mode::Playing),
            changed: Condvar::new(),
            elapsed_ms: AtomicU64::new(NOT_STARTED),
        });
        let worker_control = Arc::clone(&control);
        let worker = thread::Builder::new()
            .name("music-playback".into())
            .spawn(move || play(&path, &worker_control, &volume))?;
        Ok(Self { control, worker })
    }

    pub fn mode(&self) -> Mode {
        *self.control.mode.lock().unwrap()
    }

    pub fn set_mode(&self, mode: Mode) {
        let mut current = self.control.mode.lock().unwrap();
        if *current != Mode::Stopping {
            *current = mode;
            self.control.changed.notify_one();
        }
    }

    pub fn elapsed_ms(&self) -> Option<u64> {
        let value = self.control.elapsed_ms.load(Ordering::Relaxed);
        (value != NOT_STARTED).then_some(value)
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

fn open_track(path: &Path) -> Result<File, &'static str> {
    // Nonblocking open keeps a FIFO supplied as a file from stalling the worker.
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        FileMode::empty(),
    )
    .map_err(|_| "Could not open this file.")?;
    let file = File::from(fd);
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err("Choose a regular audio file.");
    }
    Ok(file)
}

fn supported_signal(rate: u32, channels: usize) -> bool {
    (8_000..=192_000).contains(&rate) && (1..=2).contains(&channels)
}

fn connect_audio(rate: u32, channels: u8) -> Result<Simple, &'static str> {
    let spec = sample::Spec {
        format: sample::Format::S16le,
        rate,
        channels,
    };
    let bytes_per_ms = |ms| rate * u32::from(channels) * 2 * ms / 1_000;
    let attr = BufferAttr {
        maxlength: bytes_per_ms(250),
        tlength: bytes_per_ms(100),
        prebuf: bytes_per_ms(20),
        minreq: u32::MAX,
        fragsize: u32::MAX,
    };
    Simple::new(
        None,
        "Plain Music",
        Direction::Playback,
        None,
        "Music",
        &spec,
        None,
        Some(&attr),
    )
    .map_err(|_| "Could not connect to PulseAudio.")
}

fn play(path: &Path, control: &Control, volume: &AtomicU16) -> PlaybackResult {
    if !control.wait_until_playing() {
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

    let mut output: Option<(Simple, u32, usize)> = None;
    let mut samples = Vec::<i16>::new();
    let mut bytes = Vec::<u8>::new();
    let mut frames_written = 0u64;
    while control.wait_until_playing() {
        let Some(packet) = format
            .next_packet()
            .map_err(|_| "Could not read the audio stream.")?
        else {
            let Some((sink, _, _)) = output else {
                return Err("The file contains no playable audio.");
            };
            return sink.drain().map_err(|_| "Audio output disconnected.");
        };
        if packet.track_id != track_id {
            continue;
        }
        if packet.data.len() > MAX_PACKET_BYTES {
            return Err("The file contains an oversized audio packet.");
        }
        let decoded = decoder
            .decode(&packet)
            .map_err(|_| "Could not decode the audio stream.")?;
        if decoded.frames() == 0 {
            continue;
        }

        let rate = decoded.spec().rate();
        let channels = decoded.spec().channels().count();
        if !supported_signal(rate, channels) || decoded.frames() > MAX_PACKET_FRAMES {
            return Err("Unsupported audio stream parameters.");
        }
        let sink = match &output {
            Some((sink, old_rate, old_channels))
                if (rate, channels) == (*old_rate, *old_channels) =>
            {
                sink
            }
            Some(_) => return Err("This file changes audio format during playback."),
            None => {
                &output
                    .insert((connect_audio(rate, channels as u8)?, rate, channels))
                    .0
            }
        };

        // Decode and send one packet at a time. Check playback state every ~20 ms of PCM.
        samples.clear();
        decoded.copy_to_vec_interleaved(&mut samples);
        for chunk in samples.chunks(rate as usize / 50 * channels) {
            if !control.wait_until_playing() {
                return Ok(());
            }
            bytes.clear();
            let gain = volume.load(Ordering::Relaxed);
            if gain == UNITY_GAIN {
                bytes.extend(chunk.iter().flat_map(|sample| sample.to_le_bytes()));
            } else {
                bytes.extend(chunk.iter().flat_map(|sample| {
                    let scaled = i32::from(*sample) * i32::from(gain) / i32::from(UNITY_GAIN);
                    (scaled as i16).to_le_bytes()
                }));
            }
            sink.write(&bytes)
                .map_err(|_| "Audio output disconnected.")?;
            frames_written += (chunk.len() / channels) as u64;
            control.elapsed_ms.store(
                frames_written.saturating_mul(1_000) / u64::from(rate),
                Ordering::Relaxed,
            );
        }
    }
    Ok(())
}
