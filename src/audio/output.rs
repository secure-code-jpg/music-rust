use std::time::{Duration, Instant};

use libpulse_binding::{
    context::{Context, FlagSet as ContextFlags, State as ContextState},
    def::BufferAttr,
    mainloop::standard::Mainloop,
    operation::State as OperationState,
    sample,
    stream::{FlagSet as StreamFlags, SeekMode, State as StreamState, Stream},
    time::MicroSeconds,
};

use super::{Control, Mode, PlaybackResult};

const OUTPUT_ERROR: &str = "Audio output disconnected.";
const CONNECT_ERROR: &str = "Could not connect to PulseAudio.";
const OPERATION_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) struct Output {
    stream: Stream,
    _context: Context,
    mainloop: Mainloop,
    frame_bytes: usize,
    corked: bool,
}

impl Output {
    pub(super) fn connect(
        rate: u32,
        channels: usize,
        control: &Control,
    ) -> Result<Option<Self>, &'static str> {
        let mut mainloop = Mainloop::new().ok_or(CONNECT_ERROR)?;
        let mut context = Context::new(&mainloop, "Plain Music").ok_or(CONNECT_ERROR)?;
        context
            .connect(None, ContextFlags::NOAUTOSPAWN, None)
            .map_err(|_| CONNECT_ERROR)?;
        if !wait_for(&mut mainloop, control, CONNECT_ERROR, || {
            match context.get_state() {
                ContextState::Ready => Ok(true),
                state if state.is_good() => Ok(false),
                _ => Err(CONNECT_ERROR),
            }
        })? {
            return Ok(None);
        }

        let spec = sample::Spec {
            format: sample::Format::S16NE,
            rate,
            channels: channels as u8,
        };
        let frame_bytes = spec.frame_size();
        let buffer_bytes = |ms| (rate * ms / 1_000) * frame_bytes as u32;
        let attr = BufferAttr {
            maxlength: buffer_bytes(250),
            tlength: buffer_bytes(100),
            prebuf: buffer_bytes(20),
            minreq: buffer_bytes(20),
            fragsize: u32::MAX,
        };
        let mut stream = Stream::new(&mut context, "Music", &spec, None).ok_or(CONNECT_ERROR)?;
        stream
            .connect_playback(None, Some(&attr), StreamFlags::NOFLAGS, None, None)
            .map_err(|_| CONNECT_ERROR)?;
        if !wait_for(&mut mainloop, control, CONNECT_ERROR, || {
            match stream.get_state() {
                StreamState::Ready => Ok(true),
                StreamState::Creating => Ok(false),
                _ => Err(CONNECT_ERROR),
            }
        })? {
            return Ok(None);
        }
        Ok(Some(Self {
            stream,
            _context: context,
            mainloop,
            frame_bytes,
            corked: false,
        }))
    }

    pub(super) fn ready(&mut self, control: &Control) -> Result<bool, &'static str> {
        loop {
            if control.seek_pending() {
                return Ok(false);
            }
            let cork = match control.mode() {
                Mode::Stopping => return Ok(false),
                Mode::Playing if !self.corked => return Ok(true),
                Mode::Paused if self.corked => {
                    control.wait_for_playback_or_seek();
                    continue;
                }
                mode => mode == Mode::Paused,
            };
            if self.stream.get_state() != StreamState::Ready {
                return Err(OUTPUT_ERROR);
            }
            // The operation has no callback to retain if Stop cancels it.
            let mut operation = self.stream.set_corked_state(cork, None);
            let result = wait_for(
                &mut self.mainloop,
                control,
                OUTPUT_ERROR,
                || match operation.get_state() {
                    OperationState::Done => Ok(true),
                    OperationState::Running => Ok(false),
                    OperationState::Cancelled => Err(OUTPUT_ERROR),
                },
            );
            if !matches!(result, Ok(true)) {
                operation.cancel();
                return result;
            }
            self.corked = cork;
        }
    }

    pub(super) fn write(
        &mut self,
        mut bytes: &[u8],
        control: &Control,
    ) -> Result<bool, &'static str> {
        while !bytes.is_empty() {
            if !self.ready(control)? {
                return Ok(false);
            }
            let room = self.stream.writable_size().ok_or(OUTPUT_ERROR)?;
            let length = bytes.len().min(room) / self.frame_bytes * self.frame_bytes;
            if length == 0 {
                poll(&mut self.mainloop, OUTPUT_ERROR)?;
                continue;
            }
            self.stream
                .write_copy(&bytes[..length], 0, SeekMode::Relative)
                .map_err(|_| OUTPUT_ERROR)?;
            bytes = &bytes[length..];
        }
        Ok(true)
    }

    pub(super) fn drain(&mut self, control: &Control) -> Result<bool, &'static str> {
        if !self.ready(control)? {
            return Ok(false);
        }
        if self.stream.get_state() != StreamState::Ready {
            return Err(OUTPUT_ERROR);
        }
        let mut operation = self.stream.drain(None);
        let result = (|| {
            while self.ready(control)? {
                match operation.get_state() {
                    OperationState::Done => return Ok(true),
                    OperationState::Running => poll(&mut self.mainloop, OUTPUT_ERROR)?,
                    OperationState::Cancelled => return Err(OUTPUT_ERROR),
                }
            }
            Ok(false)
        })();
        if operation.get_state() == OperationState::Running {
            operation.cancel();
        }
        result
    }
}

fn poll(mainloop: &mut Mainloop, error: &'static str) -> PlaybackResult {
    // Limit waits so Stop can interrupt a stalled or suspended sink.
    mainloop
        .prepare(Some(MicroSeconds(20_000)))
        .map_err(|_| error)?;
    mainloop.poll().map_err(|_| error)?;
    mainloop.dispatch().map_err(|_| error)?;
    Ok(())
}

fn wait_for(
    mainloop: &mut Mainloop,
    control: &Control,
    error: &'static str,
    mut ready: impl FnMut() -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    while control.mode() != Mode::Stopping && !control.seek_pending() {
        if ready()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Err(error);
        }
        poll(mainloop, error)?;
    }
    Ok(false)
}
