//! Security+ 2.0 framing for the wired wall-control bus.
//!
//! Based on the wire format in Chamberlain's patent application US20110317835A1.
//! The deployed lane tables, trit placement and parity were checked against the
//! captured frames published by Clayton Smith in argilo/secplus.

pub const HEADER: [u8; 3] = [0x55, 0x01, 0x00];
pub const FRAME_LEN: usize = 19;
pub const WAVE_LEN: usize = (FRAME_LEN * 10 + 3) * 4;
const ROLLING_LIMIT: u32 = 1 << 28;
const PARITY_SHIFT: u32 = 12;

pub fn wireline_command_id(fixed: u64, command_low: u8) -> u16 {
    (((fixed >> 24) as u16) & 0x0f00) | u16::from(command_low)
}

/// The first sample is the inverted start bit, followed by 8 data bits and stop.
pub fn inverted_uart_byte(samples: u16) -> Option<u8> {
    (samples & 0x201 == 1).then_some((!samples >> 1) as u8)
}

const TRIT_ORDER: [[usize; 9]; 2] = [
    [6, 7, 8, 9, 1, 14, 15, 16, 17],
    [2, 3, 4, 5, 0, 10, 11, 12, 13],
];

// Indexed by two indicator trits interpreted as a base-three number.
// Lane numbers 0 and 1 carry fixed and data bits, lane 2 carries rolling trits.
const LANE_ORDER: [[usize; 3]; 9] = [
    [0, 2, 1],
    [2, 0, 1],
    [0, 1, 2],
    [1, 2, 0],
    [1, 0, 2],
    [2, 1, 0],
    [1, 2, 0],
    [2, 1, 0],
    [0, 1, 2],
];
const INVERT_LANES: [u8; 9] = [
    0b110, 0b010, 0b001, 0b111, 0b101, 0b011, 0b100, 0b000, 0b101,
];

fn ternary_pair(bits: u8) -> Option<usize> {
    let high = bits >> 2;
    let low = bits & 3;
    (high < 3 && low < 3).then_some(usize::from(3 * high + low))
}

fn parity(fixed: u64, data: u32) -> u32 {
    let mut sum = (fixed >> 32) as u32;
    for shift in (0..32).step_by(4) {
        sum ^= data >> shift;
    }
    sum & 0xf
}

fn lane_pattern(indicator: u8) -> Option<([usize; 3], u8)> {
    let order = LANE_ORDER[ternary_pair(indicator >> 4)?];
    let inversion = INVERT_LANES[ternary_pair(indicator & 0xf)?];
    Some((order, inversion))
}

/// Encode the 28-bit rolling code, 40-bit fixed code and data with computed parity.
pub fn encode(rolling: u32, fixed: u64, data: u32) -> Option<[u8; FRAME_LEN]> {
    if rolling >= ROLLING_LIMIT || fixed >= 1 << 40 {
        return None;
    }

    let mut frame = [0; FRAME_LEN];
    frame[..HEADER.len()].copy_from_slice(&HEADER);
    let data = data & !(0xf << PARITY_SHIFT);
    let data = data | (parity(fixed, data) << PARITY_SHIFT);

    let mut mirrored = rolling.reverse_bits() >> 4;
    let mut trits = [0; 18];
    for trit in trits.iter_mut().rev() {
        *trit = mirrored % 3;
        mirrored /= 3;
    }

    for (half, (indices, bytes)) in TRIT_ORDER
        .iter()
        .zip(frame[HEADER.len()..].as_chunks_mut::<8>().0)
        .enumerate()
    {
        let rolling_lane = indices
            .iter()
            .fold(0, |lane, &index| (lane << 2) | trits[index]);
        let indicator = rolling_lane as u8;
        let (order, inversion) = lane_pattern(indicator)?;
        let fixed_half = (fixed >> (20 * (1 - half))) as u32;
        let data_half = data >> (16 * (1 - half));
        let lanes = [
            ((fixed_half >> 10) & 0x3ff) << 8 | ((data_half >> 8) & 0xff),
            (fixed_half & 0x3ff) << 8 | (data_half & 0xff),
            rolling_lane,
        ];

        // The two reserved bits between the indicator and payload stay clear.
        let mut payload = 0u64;
        for bit in (0..18).rev() {
            for (wire_lane, &lane) in order.iter().enumerate() {
                let value = ((lanes[lane] >> bit) ^ u32::from(inversion >> (2 - wire_lane))) & 1;
                payload = (payload << 1) | u64::from(value);
            }
        }
        let packed = (u64::from(indicator) << 56) | payload;
        bytes.copy_from_slice(&packed.to_be_bytes());
    }

    Some(frame)
}

/// Decode a complete frame and validate its indicators, rolling trits and parity.
pub fn decode(frame: &[u8; FRAME_LEN]) -> Option<(u32, u64, u32)> {
    let payload = frame.strip_prefix(&HEADER)?;
    let mut trits = [0; 18];
    let mut fixed = 0;
    let mut data = 0;

    for (indices, bytes) in TRIT_ORDER.iter().zip(payload.as_chunks::<8>().0) {
        let packed = u64::from_be_bytes(*bytes);
        if packed & (3 << 54) != 0 {
            return None;
        }
        let indicator = bytes[0];
        let (order, inversion) = lane_pattern(indicator)?;

        let mut lanes = [0u32; 3];
        for bit in (0..18).rev() {
            for (wire_lane, &lane) in order.iter().enumerate() {
                let value = ((packed >> (bit * 3 + 2 - wire_lane))
                    ^ u64::from(inversion >> (2 - wire_lane)))
                    & 1;
                lanes[lane] = (lanes[lane] << 1) | value as u32;
            }
        }

        let [left, right, rolling_lane] = lanes;
        if rolling_lane as u8 != indicator {
            return None;
        }
        for (position, &index) in indices.iter().rev().enumerate() {
            let trit = (rolling_lane >> (position * 2)) & 3;
            if trit == 3 {
                return None;
            }
            trits[index] = trit;
        }
        fixed = (fixed << 20) | u64::from(((left >> 8) << 10) | (right >> 8));
        data = (data << 16) | ((left & 0xff) << 8) | (right & 0xff);
    }

    let mirrored = trits
        .iter()
        .copied()
        .fold(0, |value, trit| 3 * value + trit);
    if mirrored >= ROLLING_LIMIT || parity(fixed, data) != 0 {
        return None;
    }

    Some(((mirrored << 4).reverse_bits(), fixed, data))
}

/// PWM20 waveform-mode samples at 1 MHz for an active-high bus sink.
pub fn pwm_wave(frame: &[u8; FRAME_LEN]) -> [u16; WAVE_LEN] {
    const BIT: u16 = 104;
    const RELEASE: u16 = 0x8000;
    // Each group is [compare0, compare1, compare2, period].
    let mut wave = [0; WAVE_LEN];
    for period in wave.as_chunks_mut::<4>().0 {
        period[0] = RELEASE;
        period[3] = BIT;
    }
    wave[0] = RELEASE | 1_301;
    wave[3] = 1_300;
    wave[7] = 130;
    for (byte_index, byte) in frame.iter().copied().enumerate() {
        let start = (2 + byte_index * 10) * 4;
        wave[start] = RELEASE | (BIT + 1);
        for bit in 0..8 {
            if byte & (1 << bit) == 0 {
                wave[start + (bit + 1) * 4] = RELEASE | (BIT + 1);
            }
        }
    }
    wave
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverted_uart_checks_start_and_stop_bits() {
        for byte in 0..=255u8 {
            let samples = 1 | (u16::from(!byte) << 1);
            assert_eq!(inverted_uart_byte(samples), Some(byte));
            assert_eq!(inverted_uart_byte(samples ^ 1), None);
            assert_eq!(inverted_uart_byte(samples | 0x200), None);
        }
    }

    #[test]
    fn wireline_command_ignores_device_id_high_nibble() {
        assert_eq!(wireline_command_id(0x22_0000_0000, 0x85), 0x285);
        assert_eq!(wireline_command_id(0xf0_0000_0000, 0x81), 0x081);
    }

    #[test]
    fn published_wireline_vectors() {
        // https://github.com/argilo/secplus/blob/master/test_secplus.py
        for (rolling, fixed, data, frame) in [
            (
                1375,
                0xc21895590c,
                0xf085,
                [
                    0x55, 0x01, 0x00, 0x5a, 0x3a, 0x32, 0xc7, 0x29, 0xb2, 0xc9, 0x65, 0x8a, 0x28,
                    0xb3, 0xc6, 0x35, 0x52, 0x4e, 0x79,
                ],
            ),
            (
                733,
                0x10aad8002e,
                0x0260f281,
                [
                    0x55, 0x01, 0x00, 0xa2, 0x18, 0x71, 0x96, 0xaa, 0x0d, 0x12, 0x61, 0x19, 0x14,
                    0x80, 0x82, 0x4c, 0x69, 0x68, 0x15,
                ],
            ),
        ] {
            assert_eq!(decode(&frame), Some((rolling, fixed, data)));
            assert_eq!(
                encode(rolling, fixed, data ^ (0xf << PARITY_SHIFT)),
                Some(frame)
            );
        }
    }

    #[test]
    fn wireline_zero_indicator_inverts_two_lanes() {
        let frame = [
            0x55, 0x01, 0x00, 0x00, 0x36, 0xdb, 0x6d, 0xb6, 0xdb, 0x6d, 0xb6, 0x00, 0x36, 0xdb,
            0x6d, 0xb6, 0xdb, 0x6d, 0xb6,
        ];
        assert_eq!(encode(0, 0, 0), Some(frame));
        assert_eq!(decode(&frame), Some((0, 0, 0)));
    }

    #[test]
    fn limits_and_corruption() {
        assert_eq!(encode(ROLLING_LIMIT, 0, 0), None);
        assert_eq!(encode(0, 1 << 40, 0), None);
        let frame = encode(ROLLING_LIMIT - 1, (1 << 40) - 1, u32::MAX).unwrap();
        assert_eq!(
            decode(&frame),
            Some((ROLLING_LIMIT - 1, (1 << 40) - 1, 0xffff_0fff))
        );
        for (byte, bit) in [(0, 0), (3, 7), (4, 6), (12, 7)] {
            let mut corrupt = frame;
            corrupt[byte] ^= 1 << bit;
            assert_eq!(decode(&corrupt), None);
        }

        let mut frame = encode(0, 0, 0).unwrap();
        frame[8] ^= 0x80;
        assert_eq!(decode(&frame), None);
    }

    #[test]
    fn waveform_has_preamble_and_lsb_first_uart() {
        let frame = encode(0, 0, 0).unwrap();
        let wave = pwm_wave(&frame);
        let periods = wave.as_chunks::<4>().0;
        assert_eq!(periods[0][3], 1300);
        assert_eq!(periods[1][3], 130);
        assert!(periods[0][0] > 0x8000);
        assert_eq!(periods[1][0], 0x8000);
        assert_eq!(periods.last().unwrap()[0], 0x8000);
        for (byte, bits) in frame.iter().zip(periods[2..].as_chunks::<10>().0) {
            assert!(bits[0][0] > 0x8000);
            assert_eq!(bits[9][0], 0x8000);
            for (bit, period) in bits[1..9].iter().enumerate() {
                assert_eq!(period[0] == 0x8000, byte & (1 << bit) != 0);
                assert_eq!(period[3], 104);
            }
        }
    }
}
