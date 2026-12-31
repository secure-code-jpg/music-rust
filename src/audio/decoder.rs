use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::fd::AsFd,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::Errno,
};

use super::{Control, Mode, PlaybackError, PlaybackResult};
use crate::decoder_protocol::{
    BAD_TRACK, FRAME_HEADER_SIZE, HELLO, MAX_DURATION_MS, NEXT, OPEN, SEEK, UNKNOWN_MS,
    packet_samples,
};

const DECODE_ERROR: &str = "The audio decoder stopped or could not read this file.";
const INVALID_RESPONSE: &str = "The audio decoder returned invalid data.";
const TIMEOUT: &str = "The audio decoder stopped responding.";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) enum Frame<'samples> {
    Audio {
        rate: u32,
        channels: usize,
        samples: &'samples mut [i16],
    },
    End,
}

pub(super) struct Decoder {
    child: Option<Child>,
    requests: ChildStdin,
    responses: ChildStdout,
}

impl Decoder {
    pub(super) fn open(file: File, control: &Control) -> PlaybackResult<Option<(Self, u64)>> {
        let executable = std::env::current_exe()
            .map_err(|_| "Could not locate the audio decoder.")?
            .with_file_name("plain-music-decoder");
        // Cargo puts the test harness and the decoder binary in different directories.
        #[cfg(test)]
        let executable = std::env::var_os("PLAIN_MUSIC_TEST_DECODER")
            .map(std::path::PathBuf::from)
            .unwrap_or(executable);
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

        set_nonblocking(&decoder.requests)?;
        set_nonblocking(&decoder.responses)?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        let mut hello = [0; 4];
        if !decoder.exchange(&[OPEN], &mut hello, deadline, control)? {
            return Ok(None);
        }
        if hello != HELLO {
            return Err(INVALID_RESPONSE.into());
        }
        let mut duration = [0; 8];
        if !decoder.receive(&mut duration, deadline, control)? {
            return Ok(None);
        }
        let duration = u64::from_le_bytes(duration);
        if duration != UNKNOWN_MS && !(1..=MAX_DURATION_MS).contains(&duration) {
            return Err(INVALID_RESPONSE.into());
        }
        Ok(Some((decoder, duration)))
    }

    pub(super) fn seek(&mut self, position: u64, control: &Control) -> PlaybackResult<Option<u64>> {
        let mut request = [0; 9];
        request[0] = SEEK;
        request[1..].copy_from_slice(&position.to_le_bytes());
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut reply = [0; 8];
        if !self.exchange(&request, &mut reply, deadline, control)? {
            return Ok(None);
        }
        let actual = u64::from_le_bytes(reply);
        if actual != UNKNOWN_MS && actual > MAX_DURATION_MS {
            return Err(INVALID_RESPONSE.into());
        }
        Ok(Some(actual))
    }

    pub(super) fn next<'samples>(
        &mut self,
        samples: &'samples mut Vec<i16>,
        control: &Control,
    ) -> PlaybackResult<Option<Frame<'samples>>> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut header = [0; FRAME_HEADER_SIZE];
        if !self.exchange(&[NEXT], &mut header, deadline, control)? {
            return Ok(None);
        }
        if header == [0; FRAME_HEADER_SIZE] {
            return Ok(Some(Frame::End));
        }

        let fields: [[u8; 4]; 3] = bytemuck::cast(header);
        let [rate, channels, frames] = fields.map(u32::from_le_bytes);
        let channels = channels as usize;
        let sample_count =
            packet_samples(rate, channels, frames as usize).ok_or(INVALID_RESPONSE)?;
        if sample_count > samples.len() {
            samples.resize(sample_count, 0);
        }
        let samples = &mut samples[..sample_count];
        if !self.receive(bytemuck::cast_slice_mut(samples), deadline, control)? {
            return Ok(None);
        }
        Ok(Some(Frame::Audio {
            rate,
            channels,
            samples,
        }))
    }

    fn exchange(
        &mut self,
        message: &[u8],
        reply: &mut [u8],
        deadline: Instant,
        control: &Control,
    ) -> PlaybackResult<bool> {
        // A misbehaving child can return replies without consuming requests.
        // Bound writes as well as reads so a full pipe cannot block Stop.
        if !transfer(
            &mut self.requests,
            PollFlags::OUT,
            message.len(),
            deadline,
            control,
            |pipe, offset| pipe.write(&message[offset..]),
        )? {
            return Ok(false);
        }
        let received = self.receive(reply, deadline, control)?;
        if received && BAD_TRACK.starts_with(reply) {
            return Err(PlaybackError::Track("Unsupported or damaged audio file."));
        }
        Ok(received)
    }

    fn receive(
        &mut self,
        bytes: &mut [u8],
        deadline: Instant,
        control: &Control,
    ) -> Result<bool, &'static str> {
        transfer(
            &mut self.responses,
            PollFlags::IN,
            bytes.len(),
            deadline,
            control,
            |pipe, offset| pipe.read(&mut bytes[offset..]),
        )
    }
}

fn set_nonblocking(pipe: &impl AsFd) -> Result<(), &'static str> {
    let flags = fcntl_getfl(pipe).map_err(|_| DECODE_ERROR)?;
    fcntl_setfl(pipe, flags | OFlags::NONBLOCK).map_err(|_| DECODE_ERROR)
}

fn transfer<T: AsFd>(
    pipe: &mut T,
    interest: PollFlags,
    length: usize,
    deadline: Instant,
    control: &Control,
    mut operation: impl FnMut(&mut T, usize) -> io::Result<usize>,
) -> Result<bool, &'static str> {
    let mut offset = 0;
    while offset < length {
        if control.mode() == Mode::Stopping {
            return Ok(false);
        }
        if Instant::now() >= deadline {
            return Err(TIMEOUT);
        }
        match operation(pipe, offset) {
            Ok(0) => return Err(DECODE_ERROR),
            Ok(count) => offset += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let mut fds = [PollFd::new(&*pipe, interest)];
                match poll(
                    &mut fds,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_request_pipe_times_out_and_can_be_stopped() {
        let (_reader, mut writer) = io::pipe().unwrap();
        set_nonblocking(&writer).unwrap();
        let buffer = [0; 4096];
        loop {
            match writer.write(&buffer) {
                Ok(n) => assert_eq!(n, buffer.len()),
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) => panic!("Could not fill test pipe: {error}"),
            }
        }

        let control = Control::new(Mode::Playing);
        let result = transfer(
            &mut writer,
            PollFlags::OUT,
            1,
            Instant::now() + Duration::from_millis(40),
            &control,
            |pipe, _| pipe.write(&[NEXT]),
        );
        assert_eq!(result, Err(TIMEOUT));

        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(30));
                control.state.lock().unwrap().mode = Mode::Stopping;
            });
            let result = transfer(
                &mut writer,
                PollFlags::OUT,
                1,
                Instant::now() + REQUEST_TIMEOUT,
                &control,
                |pipe, _| pipe.write(&[NEXT]),
            );
            assert_eq!(result, Ok(false));
        });
    }
}
