// The local pipe protocol permits one outstanding request. Headers use little
// endian integers. PCM uses native-endian signed 16-bit samples.
pub const HELLO: [u8; 4] = *b"PMD1";
pub const OPEN: u8 = 0;
pub const NEXT: u8 = 1;
pub const SEEK: u8 = 2;
pub const UNKNOWN_MS: u64 = u64::MAX;
pub const MAX_DURATION_MS: u64 = i64::MAX as u64 / 1_000;
pub const MAX_PACKET_FRAMES: usize = 65_536;
pub const FRAME_HEADER_SIZE: usize = 12;
// Invalid as a hello, seek position or PCM header. A media error is distinct
// from a failed sandbox setup, a broken pipe or an unresponsive worker.
pub const BAD_TRACK: [u8; FRAME_HEADER_SIZE] = *b"BadTrackData";

pub fn supported_signal(rate: u32, channels: usize) -> bool {
    (8_000..=192_000).contains(&rate) && (1..=2).contains(&channels)
}

pub fn packet_samples(rate: u32, channels: usize, frames: usize) -> Option<usize> {
    if !supported_signal(rate, channels) || !(1..=MAX_PACKET_FRAMES).contains(&frames) {
        return None;
    }
    frames.checked_mul(channels)
}
