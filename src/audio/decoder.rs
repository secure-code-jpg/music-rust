use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::Errno,
};

use super::{Control, Mode, PlaybackResult};
use crate::decoder_protocol::{
    FRAME_HEADER_SIZE, HELLO, MAX_DURATION_MS, MAX_PACKET_FRAMES, NEXT, OPEN, SEEK, UNKNOWN_MS,
    supported_signal,
};

const DECODE_ERROR: &str = "The audio decoder stopped or could not read this file.";
const INVALID_RESPONSE: &str = "The audio decoder returned invalid data.";
const TIMEOUT: &str = "The audio decoder stopped responding.";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) enum Frame {
    Audio { rate: u32, channels: usize },
    End,
}

pub(super) struct Decoder {
    child: Option<Child>,
    requests: ChildStdin,
    responses: ChildStdout,
}

impl Decoder {
    pub(super) fn open(file: File, control: &Control) -> Result<Option<(Self, u64)>, &'static str> {
        let executable = std::env::current_exe()
            .map_err(|_| "Could not locate the audio decoder.")?
            .with_file_name("plain-music-decoder");
        let mut child = Command::new(executable)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // The decoder receives only the selected, read-only audio descriptor.
            .stderr(Stdio::from(file))
            .spawn()
            .map_err(|_| "Could not start the audio decoder.")?;
        let requests = child.stdin.take().expect("piped decoder input");
        let responses = child.stdout.take().expect("piped decoder output");
        let mut decoder = Self {
            child: Some(child),
            requests,
            responses,
        };

        let flags = fcntl_getfl(&decoder.responses).map_err(|_| DECODE_ERROR)?;
        fcntl_setfl(&decoder.responses, flags | OFlags::NONBLOCK).map_err(|_| DECODE_ERROR)?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        decoder.send(&[OPEN])?;
        let mut hello = [0; 4];
        if !decoder.receive(&mut hello, deadline, control)? {
            return Ok(None);
        }
        if hello != HELLO {
            return Err(INVALID_RESPONSE);
        }
        let mut duration = [0; 8];
        if !decoder.receive(&mut duration, deadline, control)? {
            return Ok(None);
        }
        let duration = u64::from_le_bytes(duration);
        if duration != UNKNOWN_MS && !(1..=MAX_DURATION_MS).contains(&duration) {
            return Err(INVALID_RESPONSE);
        }
        Ok(Some((decoder, duration)))
    }

    pub(super) fn seek(
        &mut self,
        position: u64,
        control: &Control,
    ) -> Result<Option<u64>, &'static str> {
        let mut request = [0; 9];
        request[0] = SEEK;
        request[1..].copy_from_slice(&position.to_le_bytes());
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        self.send(&request)?;
        let mut reply = [0; 8];
        if !self.receive(&mut reply, deadline, control)? {
            return Ok(None);
        }
        let actual = u64::from_le_bytes(reply);
        if actual != UNKNOWN_MS && actual > MAX_DURATION_MS {
            return Err(INVALID_RESPONSE);
        }
        Ok(Some(actual))
    }

    pub(super) fn next(
        &mut self,
        samples: &mut Vec<i16>,
        control: &Control,
    ) -> Result<Option<Frame>, &'static str> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        self.send(&[NEXT])?;
        let mut header = [0; FRAME_HEADER_SIZE];
        if !self.receive(&mut header, deadline, control)? {
            return Ok(None);
        }
        if header == [0; FRAME_HEADER_SIZE] {
            return Ok(Some(Frame::End));
        }

        let rate = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let channels = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let frames = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        if !supported_signal(rate, channels) || !(1..=MAX_PACKET_FRAMES).contains(&frames) {
            return Err(INVALID_RESPONSE);
        }
        samples.resize(frames * channels, 0);
        if !self.receive(bytemuck::cast_slice_mut(samples), deadline, control)? {
            return Ok(None);
        }
        Ok(Some(Frame::Audio { rate, channels }))
    }

    fn send(&mut self, message: &[u8]) -> PlaybackResult {
        // One request at a time, at most nine bytes. A stuck decoder cannot
        // fill the request pipe because another request needs a full reply.
        self.requests.write_all(message).map_err(|_| DECODE_ERROR)
    }

    fn receive(
        &mut self,
        mut bytes: &mut [u8],
        deadline: Instant,
        control: &Control,
    ) -> Result<bool, &'static str> {
        while !bytes.is_empty() {
            if control.mode() == Mode::Stopping {
                return Ok(false);
            }
            if Instant::now() >= deadline {
                return Err(TIMEOUT);
            }
            match self.responses.read(bytes) {
                Ok(0) => return Err(DECODE_ERROR),
                Ok(count) => bytes = &mut bytes[count..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let mut pipe = [PollFd::new(&self.responses, PollFlags::IN)];
                    match poll(
                        &mut pipe,
                        Some(&Timespec {
                            tv_sec: 0,
                            tv_nsec: 20_000_000,
                        }),
                    ) {
                        Ok(_) | Err(Errno::INTR) => {}
                        Err(_) => return Err(DECODE_ERROR),
                    }
                }
                Err(_) => return Err(DECODE_ERROR),
            }
        }
        Ok(true)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let mut child = self.child.take().expect("owned decoder process");
        let _ = child.kill();
        // Normally the killed child is immediately reapable. A read stuck in
        // the kernel (for example on a disconnected mount) must not stop Next.
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = thread::Builder::new()
            .name("decoder-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}
