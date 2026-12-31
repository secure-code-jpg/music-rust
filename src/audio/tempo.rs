//! Pitch-preserving playback on the audio worker. Keep the sink at the source rate.
use libsonic::SonicStream;

use super::{NORMAL_SPEED, PlaybackResult};

#[derive(Default)]
pub(super) struct Tempo {
    stream: Option<SonicStream>,
    input: Vec<f32>,
    output: Vec<i16>,
}

impl Tempo {
    pub fn process<'a>(
        &'a mut self,
        samples: &'a [i16],
        rate: u32,
        channels: usize,
        speed: u8,
    ) -> PlaybackResult<&'a [i16]> {
        if speed == NORMAL_SPEED {
            if self.stream.is_none() {
                return Ok(samples);
            }
            // Preserve the last fraction of a second when returning to 1×.
            self.finish();
            self.output.extend_from_slice(samples);
            return Ok(&self.output);
        }

        let stream = match &mut self.stream {
            Some(stream) => stream,
            slot => slot.insert(
                SonicStream::new(rate, channels as u32)
                    .map_err(|_| "Could not initialize playback speed.")?,
            ),
        };
        stream.set_speed(f32::from(speed) / f32::from(NORMAL_SPEED));
        // One validated, interleaved chunk (at most 20 ms) at a time. Drain
        // all available frames on every write so no track-sized buffer builds up.
        self.input.clear();
        self.input
            .extend(samples.iter().map(|&s| f32::from(s) / 32767.0));
        stream.write_f32(&self.input);
        read_samples(stream, &mut self.output);
        Ok(&self.output)
    }

    pub fn finish(&mut self) -> &[i16] {
        let Some(mut stream) = self.stream.take() else {
            return &[];
        };
        stream.flush();
        read_samples(&mut stream, &mut self.output);
        &self.output
    }
}

fn read_samples(stream: &mut SonicStream, output: &mut Vec<i16>) {
    output.clear();
    let samples = stream.read_f32(stream.available_frames());
    output.extend(samples.into_iter().map(|s| (s * 32767.0).round() as i16));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{MAX_SPEED, MIN_SPEED, rate};

    #[test]
    fn tempo_changes_duration_but_preserves_pitch() {
        // Repeating this 20 ms block gives a continuous 200 Hz test tone.
        let block: [i16; 960] = std::array::from_fn(|i| {
            ((std::f32::consts::TAU * i as f32 / 240.0).sin() * 16000.0) as i16
        });
        let mut tempo = Tempo::default();
        let direct = tempo.process(&block, 48_000, 1, NORMAL_SPEED).unwrap();
        assert!(std::ptr::eq(direct, block.as_slice()));
        for speed in [MIN_SPEED, 15, MAX_SPEED] {
            let mut samples = Vec::new();
            for _ in 0..50 {
                samples.extend_from_slice(tempo.process(&block, 48_000, 1, speed).unwrap());
            }
            samples.extend_from_slice(tempo.finish());
            let seconds = samples.len() as f64 / 48_000.0;
            let cycles = samples.windows(2).filter(|p| p[0] <= 0 && p[1] > 0).count();
            assert!(
                (seconds * rate(speed) - 1.0).abs() < 0.04,
                "{speed}: {seconds} s"
            );
            assert!(
                (cycles as f64 / seconds - 200.0).abs() < 6.0,
                "{speed}: {cycles} cycles in {seconds} s"
            );
        }
    }
}
