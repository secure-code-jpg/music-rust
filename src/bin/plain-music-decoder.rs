#![forbid(unsafe_code)]

#[path = "../decoder_protocol.rs"]
mod protocol;

use std::{
    collections::hash_map::RandomState,
    error::Error as StdError,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    process::ExitCode,
};

use protocol::{
    FRAME_HEADER_SIZE, HELLO, MAX_DURATION_MS, MAX_PACKET_FRAMES, NEXT, OPEN, SEEK, UNKNOWN_MS,
    packet_samples, supported_signal,
};
use rustix::process::{
    DumpableBehavior, Resource, Rlimit, Signal, getppid, getrlimit, set_dumpable_behavior,
    set_parent_process_death_signal, setrlimit,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter_all_threads,
};
use symphonia::{
    core::{
        codecs::{CodecParameters, audio::AudioDecoderOptions},
        common::Limit,
        errors::Error,
        formats::{
            FormatOptions, SeekMode, SeekTo, TrackType,
            probe::{Hint, Probe, ProbeOptions},
        },
        io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
    },
    default::{get_codecs, register_enabled_formats},
};

const MAX_PACKET_BYTES: usize = 1024 * 1024;
const HEADER_WORDS: usize = FRAME_HEADER_SIZE / size_of::<i16>();
const MAX_BAD_PACKETS: usize = 32;
const MAX_ADDRESS_SPACE: u64 = 256 * 1024 * 1024;
const MAX_PROBE_BYTES: u32 = 4 * 1024 * 1024;
const MAX_LEADING_TAGS: usize = 16;
const ID3_HEADER_SIZE: u64 = 10;

struct TrackFile<'a> {
    file: &'a File,
    length: u64,
}

impl Read for TrackFile<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

impl Seek for TrackFile<'_> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.file.seek(position)
    }
}

impl MediaSource for TrackFile<'_> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

fn skip_leading_tags(source: &mut MediaSourceStream<'_>, length: u64) -> io::Result<()> {
    let mut offset = 0;
    for _ in 0..MAX_LEADING_TAGS {
        if length - offset < ID3_HEADER_SIZE {
            break;
        }
        source.seek(SeekFrom::Start(offset))?;
        let mut header = [0; ID3_HEADER_SIZE as usize];
        source.read_exact(&mut header)?;
        if &header[..3] != b"ID3"
            || header[3..5].contains(&0xff)
            || header[6..].iter().any(|byte| byte & 0x80 != 0)
        {
            break;
        }
        // ID3's four size bytes contain seven bits each. Skip the payload
        // without allocating space for it or parsing its frames.
        let size = header[6..]
            .iter()
            .fold(0u64, |size, byte| (size << 7) | u64::from(*byte));
        if size > length - offset - ID3_HEADER_SIZE {
            break;
        }
        offset += ID3_HEADER_SIZE + size;
        if header[3] == 4 && header[5] & 0x10 != 0 && length - offset >= ID3_HEADER_SIZE {
            source.seek(SeekFrom::Start(offset))?;
            let mut footer = [0; ID3_HEADER_SIZE as usize];
            source.read_exact(&mut footer)?;
            if &footer[..3] == b"3DI" && footer[3..] == header[3..] {
                offset += ID3_HEADER_SIZE;
            }
        }
    }
    source.seek(SeekFrom::Start(offset))?;
    Ok(())
}

fn main() -> ExitCode {
    let mut requests = io::stdin().lock();
    let Ok((file, length, mut responses)) = setup() else {
        return ExitCode::FAILURE;
    };
    let track = TrackFile {
        file: &file,
        length,
    };
    let result = decode(track, &mut requests, &mut responses);
    if result.is_err() {
        let _ = responses.write_all(&protocol::BAD_TRACK);
    }
    // Debug builds of File::drop use fcntl, which the sandbox forbids. Replies
    // are unbuffered, so let the kernel close both descriptors on process exit.
    std::process::exit(i32::from(result.is_err()))
}

fn setup() -> Result<(File, u64, File), Box<dyn StdError>> {
    // The launcher attaches the validated read-only audio descriptor as fd 2.
    // Cache its size before sandboxing, so decoding needs no path or stat calls.
    let parent = getppid();
    set_parent_process_death_signal(Some(Signal::KILL))?;
    if parent.is_none() || getppid() != parent {
        return Err("The player is no longer running.".into());
    }
    let file = File::from(rustix::io::dup(io::stderr())?);
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err("A regular audio file is required.".into());
    }
    let responses = File::from(rustix::io::dup(io::stdout())?);
    // Seed Rust's thread-local hash state before glibc's first getrandom
    // call can set up its vDSO mapping. No audio has been read at this point.
    std::hint::black_box(RandomState::new());
    restrict(file.as_raw_fd(), responses.as_raw_fd())?;
    Ok((file, metadata.len(), responses))
}

fn decode(
    track_file: TrackFile<'_>,
    requests: &mut impl Read,
    responses: &mut File,
) -> Result<(), Box<dyn StdError>> {
    let mut request = [0; 1];
    if requests.read(&mut request)? == 0 {
        return Ok(());
    }
    if request[0] != OPEN {
        return Err("Expected an open request.".into());
    }

    let length = track_file.length;
    let mut source =
        MediaSourceStream::new(Box::new(track_file), MediaSourceStreamOptions::default());
    skip_leading_tags(&mut source, length)?;
    let mut probe = Probe::new_with_options(&ProbeOptions {
        max_probe_depth: MAX_PROBE_BYTES,
        ..ProbeOptions::default()
    });
    register_enabled_formats(&mut probe);
    let metadata = MetadataOptions::default()
        .limit_visual_bytes(Limit::Maximum(0))
        .limit_tag_bytes(Limit::Maximum(4096));
    let mut format = probe.probe(&Hint::new(), source, FormatOptions::default(), metadata)?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or("No audio track was found.")?;
    let track_id = track.id;
    let time_base = track.time_base;
    let start_time = time_base.and_then(|base| base.calc_time(track.start_ts));
    let duration = time_base
        .zip(track.duration)
        .and_then(|(base, duration)| base.calc_duration(duration))
        .and_then(|time| u64::try_from(time.as_millis()).ok())
        .filter(|&ms| start_time.is_some() && (1..=MAX_DURATION_MS).contains(&ms));
    let Some(CodecParameters::Audio(params)) = &track.codec_params else {
        return Err("Unsupported audio track.".into());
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
        return Err("Unsupported audio stream parameters.".into());
    }
    let mut decoder = get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default())?;

    responses.write_all(&HELLO)?;
    responses.write_all(&duration.unwrap_or(UNKNOWN_MS).to_le_bytes())?;
    let mut response = Vec::<i16>::new();
    while requests.read(&mut request)? != 0 {
        match request[0] {
            SEEK => {
                let mut position = [0; 8];
                requests.read_exact(&mut position)?;
                let position = u64::from_le_bytes(position);
                let actual = duration.filter(|&length| position < length).and_then(|_| {
                    let (base, start) = time_base.zip(start_time)?;
                    let timestamp =
                        base.calc_timestamp(start.checked_add_millis(position as i64)?)?;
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
                if actual.is_some() {
                    decoder.reset();
                }
                responses.write_all(&actual.unwrap_or(UNKNOWN_MS).to_le_bytes())?;
            }
            NEXT => {
                let mut bad_packets = 0;
                loop {
                    let Some(packet) = format.next_packet()? else {
                        responses.write_all(&[0; FRAME_HEADER_SIZE])?;
                        break;
                    };
                    if packet.track_id != track_id {
                        continue;
                    }
                    if packet.data.len() > MAX_PACKET_BYTES {
                        return Err("Oversized audio packet.".into());
                    }
                    let decoded = match decoder.decode(&packet) {
                        Ok(decoded) => decoded,
                        Err(Error::DecodeError(_) | Error::IoError(_))
                            if bad_packets < MAX_BAD_PACKETS =>
                        {
                            bad_packets += 1;
                            continue;
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let rate = decoded.spec().rate();
                    let channels = decoded.spec().channels().count();
                    let frames = decoded.frames();
                    if frames == 0 {
                        continue;
                    }
                    // Keep the header and PCM in one aligned buffer. Only initialize
                    // new space when a larger packet arrives, then write both together.
                    let words = packet_samples(rate, channels, frames)
                        .and_then(|count| count.checked_add(HEADER_WORDS))
                        .ok_or("Unsupported audio stream parameters.")?;
                    if words > response.len() {
                        response.resize(words, 0);
                    }
                    let reply = &mut response[..words];
                    let (header, samples) = reply.split_at_mut(HEADER_WORDS);
                    let header: &mut [u8] = bytemuck::cast_slice_mut(header);
                    header[0..4].copy_from_slice(&rate.to_le_bytes());
                    header[4..8].copy_from_slice(&(channels as u32).to_le_bytes());
                    header[8..12].copy_from_slice(&(frames as u32).to_le_bytes());
                    decoded.copy_to_slice_interleaved(samples);
                    responses.write_all(bytemuck::cast_slice(reply))?;
                    break;
                }
            }
            _ => return Err("Unknown request.".into()),
        }
    }
    Ok(())
}

fn restrict(media_fd: i32, response_fd: i32) -> Result<(), Box<dyn StdError>> {
    set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    let existing = getrlimit(Resource::As);
    let limit = existing
        .current
        .unwrap_or(MAX_ADDRESS_SPACE)
        .min(MAX_ADDRESS_SPACE);
    setrlimit(
        Resource::As,
        Rlimit {
            current: Some(limit),
            maximum: Some(limit),
        },
    )?;
    setrlimit(
        Resource::Core,
        Rlimit {
            current: Some(0),
            maximum: Some(0),
        },
    )?;

    let on_fd = |fd| {
        SeccompRule::new(vec![SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            fd,
        )?])
    };
    let no_exec = || {
        SeccompCondition::new(
            2,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::MaskedEq(libc::PROT_EXEC as u64),
            0,
        )
    };
    let map_flags = (libc::MAP_ANONYMOUS | libc::MAP_PRIVATE) as u64;
    let map_mask = map_flags | libc::MAP_SHARED as u64;
    let rules = [
        (libc::SYS_read, vec![on_fd(0)?, on_fd(media_fd as u64)?]),
        (libc::SYS_write, vec![on_fd(response_fd as u64)?]),
        (libc::SYS_lseek, vec![on_fd(media_fd as u64)?]),
        (
            libc::SYS_close,
            vec![on_fd(media_fd as u64)?, on_fd(response_fd as u64)?],
        ),
        (libc::SYS_getrandom, vec![]),
        (libc::SYS_brk, vec![]),
        (
            libc::SYS_mmap,
            vec![SeccompRule::new(vec![
                no_exec()?,
                SeccompCondition::new(
                    3,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::MaskedEq(map_mask),
                    map_flags,
                )?,
            ])?],
        ),
        (
            libc::SYS_mprotect,
            vec![SeccompRule::new(vec![no_exec()?])?],
        ),
        (libc::SYS_mremap, vec![]),
        (libc::SYS_munmap, vec![]),
        (libc::SYS_madvise, vec![]),
        (libc::SYS_rt_sigreturn, vec![]),
        (libc::SYS_exit, vec![]),
        (libc::SYS_exit_group, vec![]),
    ];
    let filter: BpfProgram = SeccompFilter::new(
        rules.into_iter().collect(),
        SeccompAction::KillProcess,
        SeccompAction::Allow,
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    apply_filter_all_threads(&filter)?;
    Ok(())
}
