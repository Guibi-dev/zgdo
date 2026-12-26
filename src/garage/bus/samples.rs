use crate::garage::bus::codec::{FRAME_LEN, HEADER, decode, inverted_uart_byte};

const SAMPLES_PER_BIT: usize = 16;
const CHARACTER: usize = 10 * SAMPLES_PER_BIT;
const MAX_BYTE_GAP: usize = 8 * SAMPLES_PER_BIT;
pub const BLOCK_BYTES: usize = 1_024;
const OVERLAP: usize = (FRAME_LEN * (CHARACTER + MAX_BYTE_GAP)).div_ceil(8) + 1;

pub struct SampleStream {
    samples: [u8; OVERLAP + BLOCK_BYTES],
    tail: usize,
}

impl Default for SampleStream {
    fn default() -> Self {
        Self::new()
    }
}

impl SampleStream {
    pub const fn new() -> Self {
        Self {
            samples: [0; OVERLAP + BLOCK_BYTES],
            tail: 0,
        }
    }

    pub fn push(
        &mut self,
        block: &[u8; BLOCK_BYTES],
        contiguous: bool,
        mut emit: impl FnMut([u8; FRAME_LEN]),
    ) {
        if !contiguous {
            self.tail = 0;
        }
        let end = self.tail + block.len();
        self.samples[self.tail..end].copy_from_slice(block);
        if self.samples[..end].iter().any(|&byte| byte != 0) {
            for (frame, frame_end) in frames(&self.samples[..end], || {}) {
                // Include the last sample of the three-sample stop-bit vote.
                if frame_end.saturating_sub(SAMPLES_PER_BIT / 2 - 2) > self.tail * 8 {
                    emit(frame);
                }
            }
        }
        self.samples.copy_within(end - OVERLAP..end, 0);
        self.tail = OVERLAP;
    }
}

fn high(samples: &[u8], sample: usize) -> bool {
    samples[sample / 8] & (0x80 >> (sample % 8)) != 0
}

fn majority(samples: &[u8], at: usize) -> bool {
    let center = high(samples, at);
    let before = high(samples, at - 1);
    if before == center {
        center
    } else {
        high(samples, at + 1)
    }
}

fn start_bit(samples: &[u8], at: usize) -> bool {
    let center = at + SAMPLES_PER_BIT / 2;
    center + 1 < samples.len() * 8
        && high(samples, at)
        && (at == 0 || !high(samples, at - 1))
        && majority(samples, center)
}

/// Read complete frames from a capture of the inverted wire. A new start edge
/// resynchronizes each byte, so clock error and small gaps do not accumulate.
/// The callback counts candidates that match the header but fail to decode.
pub fn frames<'a>(
    samples: &'a [u8],
    mut rejected: impl FnMut() + 'a,
) -> impl Iterator<Item = ([u8; FRAME_LEN], usize)> + 'a {
    let limit = samples.len() * 8;
    let mut cursor = 0;
    core::iter::from_fn(move || {
        while cursor + CHARACTER <= limit {
            let start = cursor;
            cursor += 1;
            if !start_bit(samples, start) {
                continue;
            }
            let mut frame = [0; FRAME_LEN];
            let mut edge = start;
            let mut n = 0;
            for (i, slot) in frame.iter_mut().enumerate() {
                if edge + CHARACTER - SAMPLES_PER_BIT / 2 + 1 >= limit {
                    break;
                }
                let mut bits = 0;
                for bit in 0..10 {
                    let at = edge + bit * SAMPLES_PER_BIT + SAMPLES_PER_BIT / 2;
                    bits |= u16::from(majority(samples, at)) << bit;
                }
                let Some(byte) = inverted_uart_byte(bits) else {
                    break;
                };
                if i < HEADER.len() && byte != HEADER[i] {
                    break;
                }
                *slot = byte;
                n += 1;
                if n == FRAME_LEN {
                    break;
                }
                let search = edge + CHARACTER - SAMPLES_PER_BIT / 4;
                let end = (edge + CHARACTER + MAX_BYTE_GAP).min(limit);
                let Some(next) = (search..end).find(|&at| start_bit(samples, at)) else {
                    break;
                };
                edge = next;
            }
            if n == FRAME_LEN && decode(&frame).is_some() {
                cursor = edge + CHARACTER - SAMPLES_PER_BIT / 4;
                return Some((frame, edge + CHARACTER));
            }
            if n >= HEADER.len() {
                rejected();
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::garage::bus::codec::encode;

    #[test]
    fn uart_rejects_a_short_false_start_and_majority_votes_through_a_bad_sample() {
        let frame = encode(733, 0x10aad8002e, 0x0260f281).unwrap();
        let mut samples = [0; BLOCK_BYTES];
        let gap = 2 * SAMPLES_PER_BIT;
        for (i, byte) in frame.into_iter().enumerate() {
            let start = 224 + i * (CHARACTER + gap);
            let bits = 1 | (u16::from(!byte) << 1);
            for bit in 0..10 {
                if bits & (1 << bit) != 0 {
                    let at = (start + bit * SAMPLES_PER_BIT) / 8;
                    samples[at..at + 2].fill(0xff);
                }
            }
        }
        let glitch = 224 + CHARACTER + 8;
        samples[glitch / 8] |= 0x80;
        let center = 224 + 3 * SAMPLES_PER_BIT + SAMPLES_PER_BIT / 2;
        samples[center / 8] ^= 0x80;
        assert_eq!(
            frames(&samples, || {}).next().map(|(frame, _)| frame),
            Some(frame)
        );
    }

    #[test]
    fn capture_skips_break_and_recovers_with_small_bit_clock_and_idle_gaps() {
        let frame = encode(1375, 0xc21895590c, 0xf085).unwrap();
        let mut samples = [0; 430];
        let mut pos = 0;
        let mut write = |high: bool, len: usize| {
            for _ in 0..len {
                if high {
                    samples[pos / 8] |= 0x80 >> (pos % 8);
                }
                pos += 1;
            }
        };
        write(true, 198);
        write(false, 23);
        for (i, byte) in frame.into_iter().enumerate() {
            write(true, 16);
            for bit in 0..8 {
                write(byte & (1 << bit) == 0, 16 + usize::from(bit == i % 8));
            }
            write(false, if i == 4 { 58 } else { 17 });
        }
        let mut decoded = frames(&samples, || {});
        assert_eq!(decoded.next().map(|(frame, _)| frame), Some(frame));
        assert_eq!(decoded.next(), None);
        let mut rejected = 0;
        assert_eq!(frames(&samples[..390], || rejected += 1).next(), None);
        assert_eq!(rejected, 1);
    }

    #[test]
    fn capture_recovers_two_frames_separated_by_idle_bus_time() {
        let frame = encode(733, 0x10aad8002e, 0x0260f281).unwrap();
        let mut samples = [0; 1_024];
        for start in [224, 4_224] {
            for (i, byte) in frame.iter().copied().enumerate() {
                let start = start + CHARACTER * i;
                let bits = 1 | (u16::from(!byte) << 1);
                for bit in 0..10 {
                    if bits & (1 << bit) != 0 {
                        let at = (start + bit * SAMPLES_PER_BIT) / 8;
                        samples[at..at + 2].fill(0xff);
                    }
                }
            }
        }
        let mut decoded = frames(&samples, || {});
        assert_eq!(decoded.next(), Some((frame, 224 + CHARACTER * FRAME_LEN)));
        assert_eq!(decoded.next(), Some((frame, 4_224 + CHARACTER * FRAME_LEN)));
        assert_eq!(decoded.next(), None);
    }

    #[test]
    fn stream_completes_a_split_frame_once_and_never_joins_across_a_gap() {
        let frame = encode(733, 0x10aad8002e, 0x0260f281).unwrap();
        let mut samples = [0; BLOCK_BYTES * 2];
        for (i, byte) in frame.into_iter().enumerate() {
            let start = BLOCK_BYTES * 8 - 13 + i * CHARACTER;
            let bits = 1 | (u16::from(!byte) << 1);
            for bit in 0..10 {
                if bits & (1 << bit) != 0 {
                    for at in start + bit * SAMPLES_PER_BIT..start + (bit + 1) * SAMPLES_PER_BIT {
                        samples[at / 8] |= 0x80 >> (at % 8);
                    }
                }
            }
        }
        let (first, second) = samples.split_at(BLOCK_BYTES);
        let mut stream = SampleStream::new();
        stream.push(first.try_into().unwrap(), false, |_| {
            panic!("partial frame")
        });
        let mut received = std::vec::Vec::new();
        stream.push(second.try_into().unwrap(), true, |frame| {
            received.push(frame)
        });
        stream.push(&[0; BLOCK_BYTES], true, |frame| received.push(frame));
        assert_eq!(received, [frame]);

        stream.push(first.try_into().unwrap(), false, |_| {
            panic!("partial frame")
        });
        stream.push(second.try_into().unwrap(), false, |_| {
            panic!("non-contiguous frame")
        });
    }
}
