//! G.711 (ITU-T): PCMU (mu-law, RTP payload 0) and PCMA (A-law, payload 8). Every phone system speaks these.

pub const PT_PCMU: u8 = 0;
pub const PT_PCMA: u8 = 8;

const BIAS: i32 = 0x84;
const CLIP: i32 = 32635;

pub fn ulaw_encode(sample: i16) -> u8 {
    let mut s = sample as i32;
    let sign = if s < 0 {
        s = -s;
        0x80
    } else {
        0
    };
    s = s.min(CLIP) + BIAS;
    let mut exponent = 7;
    let mut mask = 0x4000;
    while exponent > 0 && s & mask == 0 {
        exponent -= 1;
        mask >>= 1;
    }
    let mantissa = (s >> (exponent + 3)) & 0x0F;
    !(sign | (exponent << 4) | mantissa) as u8
}

pub fn ulaw_decode(byte: u8) -> i16 {
    let u = !byte as i32;
    let sign = u & 0x80;
    let exponent = (u >> 4) & 0x07;
    let mantissa = u & 0x0F;
    let s = (((mantissa << 3) + BIAS) << exponent) - BIAS;
    (if sign != 0 { -s } else { s }) as i16
}

pub fn alaw_encode(sample: i16) -> u8 {
    let mut s = sample as i32;
    let sign = if s >= 0 { 0xD5 } else { 0x55 };
    if s < 0 {
        s = -s - 1;
    }
    s = s.min(32767) >> 3;
    let byte = if s < 32 {
        (s >> 1) as u8
    } else {
        let mut exponent = 1;
        let mut v = s >> 5;
        while v > 1 && exponent < 7 {
            v >>= 1;
            exponent += 1;
        }
        ((exponent << 4) | ((s >> exponent) & 0x0F)) as u8
    };
    byte ^ sign
}

pub fn alaw_decode(byte: u8) -> i16 {
    let a = (byte ^ 0x55) as i32;
    let sign = a & 0x80;
    let exponent = (a >> 4) & 0x07;
    let mantissa = a & 0x0F;
    let s = if exponent == 0 { (mantissa << 4) + 8 } else { ((mantissa << 4) + 0x108) << (exponent - 1) };
    (if sign != 0 { s } else { -s }) as i16
}

pub fn encode(pt: u8, samples: &[i16], out: &mut Vec<u8>) {
    out.extend(samples.iter().map(|&s| if pt == PT_PCMA { alaw_encode(s) } else { ulaw_encode(s) }));
}

pub fn decode(pt: u8, bytes: &[u8], out: &mut Vec<i16>) {
    out.extend(bytes.iter().map(|&b| if pt == PT_PCMA { alaw_decode(b) } else { ulaw_decode(b) }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round trip stays within G.711's quantisation step (about 1/16 of the value at most, plus a small floor).
    fn close(a: i16, b: i16) -> bool {
        let err = (a as i32 - b as i32).abs();
        err <= (a as i32).abs() / 12 + 16
    }

    #[test]
    fn ulaw_round_trips() {
        for s in (-32000i32..32000).step_by(97) {
            let d = ulaw_decode(ulaw_encode(s as i16));
            assert!(close(s as i16, d), "{s} -> {d}");
        }
        assert_eq!(ulaw_encode(0), 0xFF);
    }

    #[test]
    fn alaw_round_trips() {
        for s in (-32000i32..32000).step_by(97) {
            let d = alaw_decode(alaw_encode(s as i16));
            assert!(close(s as i16, d), "{s} -> {d}");
        }
        assert_eq!(alaw_encode(0), 0xD5);
    }
}
