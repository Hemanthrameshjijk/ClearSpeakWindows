//! 48 kHz (the engine) <-> 8 kHz (G.711) by a factor of 6, with a windowed-sinc low-pass so the phone line gets no
//! aliasing and the caller's voice gets no images.

const FACTOR: usize = 6;
const TAPS: usize = 96; // 16 per phase
const CUTOFF_HZ: f32 = 3600.0;
const RATE_HZ: f32 = 48_000.0;

fn lowpass() -> [f32; TAPS] {
    let mut h = [0.0f32; TAPS];
    let fc = CUTOFF_HZ / RATE_HZ;
    let mid = (TAPS - 1) as f32 / 2.0;
    let mut sum = 0.0;
    for (i, v) in h.iter_mut().enumerate() {
        let n = i as f32 - mid;
        let sinc = if n == 0.0 { 2.0 * fc } else { (2.0 * std::f32::consts::PI * fc * n).sin() / (std::f32::consts::PI * n) };
        let x = i as f32 / (TAPS - 1) as f32;
        let blackman = 0.42 - 0.5 * (2.0 * std::f32::consts::PI * x).cos() + 0.08 * (4.0 * std::f32::consts::PI * x).cos();
        *v = sinc * blackman;
        sum += *v;
    }
    for v in h.iter_mut() {
        *v /= sum;
    }
    h
}

/// 48 kHz in, 8 kHz out.
pub struct Down6 {
    h: [f32; TAPS],
    hist: [f32; TAPS],
    pos: usize,
    phase: usize,
}

impl Default for Down6 {
    fn default() -> Self {
        Self { h: lowpass(), hist: [0.0; TAPS], pos: 0, phase: 0 }
    }
}

impl Down6 {
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        for &x in input {
            self.hist[self.pos] = x;
            self.pos = (self.pos + 1) % TAPS;
            self.phase += 1;
            if self.phase == FACTOR {
                self.phase = 0;
                // hist[pos - 1] is the newest sample.
                let mut acc = 0.0;
                for (k, &c) in self.h.iter().enumerate() {
                    acc += c * self.hist[(self.pos + TAPS - 1 - k) % TAPS];
                }
                out.push(acc);
            }
        }
    }
}

/// 8 kHz in, 48 kHz out.
pub struct Up6 {
    h: [f32; TAPS],
    hist: [f32; TAPS / FACTOR],
    pos: usize,
}

impl Default for Up6 {
    fn default() -> Self {
        Self { h: lowpass(), hist: [0.0; TAPS / FACTOR], pos: 0 }
    }
}

impl Up6 {
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let n = TAPS / FACTOR;
        for &x in input {
            self.hist[self.pos] = x;
            self.pos = (self.pos + 1) % n;
            for phase in 0..FACTOR {
                let mut acc = 0.0;
                for m in 0..n {
                    acc += self.h[phase + FACTOR * m] * self.hist[(self.pos + n - 1 - m) % n];
                }
                out.push(acc * FACTOR as f32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, rate: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / rate).sin()).collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn down_keeps_speech_and_removes_high_tones() {
        let mut d = Down6::default();
        let mut out = Vec::new();
        d.process(&tone(1000.0, 48_000.0, 48_000), &mut out);
        assert_eq!(out.len(), 8000);
        assert!((rms(&out[400..]) - 0.3535).abs() < 0.02, "1 kHz passes: {}", rms(&out[400..]));

        let mut d = Down6::default();
        let mut out = Vec::new();
        d.process(&tone(9000.0, 48_000.0, 48_000), &mut out);
        assert!(rms(&out[400..]) < 0.01, "9 kHz removed: {}", rms(&out[400..]));
    }

    #[test]
    fn up_keeps_level() {
        let mut u = Up6::default();
        let mut out = Vec::new();
        u.process(&tone(1000.0, 8000.0, 8000), &mut out);
        assert_eq!(out.len(), 48_000);
        assert!((rms(&out[2400..]) - 0.3535).abs() < 0.02, "level kept: {}", rms(&out[2400..]));
    }
}
