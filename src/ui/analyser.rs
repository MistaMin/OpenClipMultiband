//! Spectrum analysis for the pages: a Hann-windowed FFT of the newest samples, read out on
//! log-spaced bands with fractional-octave smoothing and a falling decay.

#![allow(dead_code)] // the pages' toolbox: not every page uses every piece

use std::f32::consts::PI;

fn bit_reverse(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
}

/// In-place radix-2 FFT of `re` + i`im` (length a power of two).
#[cfg(test)]
pub fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    bit_reverse(re, im);
    let mut len = 2;
    while len <= n {
        let step = -2.0 * PI / len as f32;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (s, c) = (step * k as f32).sin_cos();
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// Sines and cosines of every pass of an `n`-point [`fft`], by the call the loop used in place.
fn twiddles(n: usize) -> Vec<Vec<(f32, f32)>> {
    (1..=n.trailing_zeros())
        .map(|p| {
            let len = 1usize << p;
            let step = -2.0 * PI / len as f32;
            (0..len / 2).map(|k| (step * k as f32).sin_cos()).collect()
        })
        .collect()
}

/// [`fft`] with its sines and cosines taken from `tw` instead of computed per butterfly.
fn fft_table(re: &mut [f32], im: &mut [f32], tw: &[Vec<(f32, f32)>]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n && tw.len() >= n.trailing_zeros() as usize);
    bit_reverse(re, im);
    for t in &tw[..n.trailing_zeros() as usize] {
        let half = t.len();
        for start in (0..n).step_by(2 * half) {
            let (ra, rb) = re[start..start + 2 * half].split_at_mut(half);
            let (ia, ib) = im[start..start + 2 * half].split_at_mut(half);
            for ((((ra, rb), ia), ib), &(s, c)) in ra.iter_mut().zip(rb).zip(ia).zip(ib).zip(t) {
                let (tr, ti) = (*rb * c - *ib * s, *rb * s + *ib * c);
                *rb = *ra - tr;
                *ib = *ia - ti;
                *ra += tr;
                *ia += ti;
            }
        }
    }
}

/// A spectrum on `bands` log-spaced frequencies from `lo` to `hi` Hz, in dB (a sine at full
/// scale reads about 0 dB), smoothed over `1/smooth` octave and falling at `decay_db_s`.
pub struct Spectrum {
    pub lo: f32,
    pub hi: f32,
    /// Band levels in dB, low to high.
    pub db: Vec<f32>,
    window: Vec<f32>,
    tw: Vec<Vec<(f32, f32)>>,
    edges: Vec<(usize, usize)>,
    edges_at: f32,
    levels: Vec<f32>,
    last: Vec<f32>,
    last_valid: bool,
    re: Vec<f32>,
    im: Vec<f32>,
    smooth: f32,
    decay_db_s: f32,
}

pub const SPECTRUM_FLOOR: f32 = -120.0;

/// How fast a band falls when its input level drops, in dB per second.
pub const DECAY_DB_S: f32 = 40.0;

impl Spectrum {
    pub fn new(size: usize, bands: usize, lo: f32, hi: f32) -> Self {
        let size = size.next_power_of_two();
        let window = (0..size).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / size as f32).cos()).collect();
        Self { lo, hi, db: vec![SPECTRUM_FLOOR; bands], window, tw: twiddles(size), edges: vec![(0, 0); bands], edges_at: f32::NAN, levels: vec![SPECTRUM_FLOOR; bands], last: vec![0.0; size], last_valid: false, re: vec![0.0; size], im: vec![0.0; size], smooth: 6.0, decay_db_s: DECAY_DB_S }
    }

    /// No peak hold: every update reads the newest window as it is (for comparing two spectra).
    pub fn instant(mut self) -> Self {
        self.decay_db_s = f32::INFINITY;
        self
    }

    /// The frequency of band `i`.
    #[cfg(test)]
    pub fn freq(&self, i: usize) -> f32 {
        let n = self.db.len().max(2) - 1;
        self.lo * (self.hi / self.lo).powf(i as f32 / n as f32)
    }

    /// Takes the newest samples (L and R are averaged when both given) and updates the bands.
    pub fn update(&mut self, left: &[f32], right: Option<&[f32]>, sample_rate: f32, dt: f32) {
        let size = self.re.len();
        let take = left.len().min(size);
        let off = left.len() - take;
        for i in 0..size {
            let s = if i < size - take {
                0.0
            } else {
                let j = off + i - (size - take);
                match right {
                    Some(r) => 0.5 * (left[j] + r.get(j).copied().unwrap_or(0.0)),
                    None => left[j],
                }
            };
            self.re[i] = s * self.window[i];
            self.im[i] = 0.0;
        }
        let fall = self.decay_db_s * dt.max(0.0);
        let same = self.last_valid
            && !self.edges_at.is_nan()
            && self.edges_at.to_bits() == sample_rate.to_bits()
            && self.last.iter().zip(&self.re).all(|(a, b)| a.to_bits() == b.to_bits());
        if !same {
            self.last.copy_from_slice(&self.re);
            self.last_valid = true;
            fft_table(&mut self.re, &mut self.im, &self.tw);
            // Power per bin, scaled so a full-scale sine reads 0 dB (Hann has gain 0.5).
            let norm = 16.0 / (size as f32 * size as f32);
            let half = size / 2;
            let bin_hz = sample_rate / size as f32;
            if self.edges_at.is_nan() || self.edges_at.to_bits() != sample_rate.to_bits() {
                let n = self.db.len().max(2) - 1;
                let ratio = self.hi / self.lo;
                let width = 2f32.powf(0.5 / self.smooth);
                for (b, edge) in self.edges.iter_mut().enumerate() {
                    let f = self.lo * ratio.powf(b as f32 / n as f32);
                    let (lo, hi) = (((f / width) / bin_hz).floor() as usize, ((f * width) / bin_hz).ceil() as usize);
                    *edge = (lo.clamp(1, half - 1), hi.clamp(1, half - 1));
                }
                self.edges_at = sample_rate;
            }
            for (b, &(lo, hi)) in self.edges.iter().enumerate() {
                let mut p = 0.0f32;
                for k in lo..=hi.max(lo) {
                    p = p.max(self.re[k] * self.re[k] + self.im[k] * self.im[k]);
                }
                self.levels[b] = (10.0 * (p * norm).max(1e-14).log10()).max(SPECTRUM_FLOOR);
            }
        }
        for (db, &level) in self.db.iter_mut().zip(&self.levels) {
            let old = *db;
            *db = if level >= old { level } else { (old - fall).max(level) };
        }
    }

    pub fn clear(&mut self) {
        self.db.fill(SPECTRUM_FLOOR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_scale_sine_reads_near_zero_at_its_frequency() {
        let sr = 48_000.0;
        let x: Vec<f32> = (0..4096).map(|i| (2.0 * PI * 1000.0 * i as f32 / sr).sin()).collect();
        let mut s = Spectrum::new(4096, 120, 20.0, 20_000.0);
        s.update(&x, None, sr, 0.0);
        let (i, peak) = s.db.iter().enumerate().fold((0, f32::MIN), |m, (i, &v)| if v > m.1 { (i, v) } else { m });
        assert!((s.freq(i) / 1000.0 - 1.0).abs() < 0.1, "peak at {} Hz", s.freq(i));
        assert!(peak > -2.0 && peak < 1.0, "peak {peak} dB");
        let far = s.db[s.db.len() - 5];
        assert!(far < -60.0, "far band {far}");
    }

    #[test]
    fn table_fft_matches_plain_fft_bit_for_bit() {
        for size in [2usize, 16, 256, 4096] {
            let re: Vec<f32> = (0..size).map(|i| ((i * 37 % 101) as f32 - 50.0) / 17.0).collect();
            let im: Vec<f32> = (0..size).map(|i| ((i * 53 % 97) as f32 - 48.0) / 23.0).collect();
            let (mut a_re, mut a_im) = (re.clone(), im.clone());
            let (mut b_re, mut b_im) = (re, im);
            fft(&mut a_re, &mut a_im);
            fft_table(&mut b_re, &mut b_im, &twiddles(size));
            assert!(a_re.iter().zip(&b_re).all(|(x, y)| x.to_bits() == y.to_bits()));
            assert!(a_im.iter().zip(&b_im).all(|(x, y)| x.to_bits() == y.to_bits()));
        }
    }

    fn plain_update(s: &mut Spectrum, left: &[f32], right: Option<&[f32]>, sample_rate: f32, dt: f32) {
        let size = s.re.len();
        let take = left.len().min(size);
        let off = left.len() - take;
        for i in 0..size {
            let x = if i < size - take {
                0.0
            } else {
                let j = off + i - (size - take);
                match right {
                    Some(r) => 0.5 * (left[j] + r.get(j).copied().unwrap_or(0.0)),
                    None => left[j],
                }
            };
            s.re[i] = x * s.window[i];
            s.im[i] = 0.0;
        }
        fft(&mut s.re, &mut s.im);
        let norm = 16.0 / (size as f32 * size as f32);
        let half = size / 2;
        let bin_hz = sample_rate / size as f32;
        let fall = s.decay_db_s * dt.max(0.0);
        for b in 0..s.db.len() {
            let f = s.freq(b);
            let width = 2f32.powf(0.5 / s.smooth);
            let (lo, hi) = (((f / width) / bin_hz).floor() as usize, ((f * width) / bin_hz).ceil() as usize);
            let (lo, hi) = (lo.clamp(1, half - 1), hi.clamp(1, half - 1));
            let mut p = 0.0f32;
            for k in lo..=hi.max(lo) {
                p = p.max(s.re[k] * s.re[k] + s.im[k] * s.im[k]);
            }
            let level = (10.0 * (p * norm).max(1e-14).log10()).max(SPECTRUM_FLOOR);
            let old = s.db[b];
            s.db[b] = if level >= old { level } else { (old - fall).max(level) };
        }
    }

    #[test]
    fn cached_update_matches_plain_update_bit_for_bit() {
        let sr = 48_000.0;
        let dt = 1.0 / 30.0;
        let mut opt = Spectrum::new(256, 24, 20.0, 20_000.0);
        let mut plain = Spectrum::new(256, 24, 20.0, 20_000.0);
        let a: Vec<f32> = (0..256).map(|i| (2.0 * PI * 1000.0 * i as f32 / sr).sin()).collect();
        let b: Vec<f32> = (0..256).map(|i| (2.0 * PI * 3000.0 * i as f32 / sr).sin()).collect();
        let steps: &[(Option<&[f32]>, f32, f32)] = &[
            (Some(a.as_slice()), sr, 0.0),
            (Some(a.as_slice()), sr, dt),
            (Some(a.as_slice()), sr, dt),
            (Some(b.as_slice()), sr, dt),
            (Some(b.as_slice()), 44_100.0, dt),
            (Some(b.as_slice()), 44_100.0, dt),
            (Some(b.as_slice()), sr, dt),
            (None, sr, dt),
            (None, sr, dt),
        ];
        for &(left, rate, step) in steps {
            let input = left.unwrap_or_default();
            opt.update(input, None, rate, step);
            plain_update(&mut plain, input, None, rate, step);
            assert!(opt.db.iter().zip(&plain.db).all(|(x, y)| x.to_bits() == y.to_bits()));
        }
        opt.clear();
        plain.clear();
        opt.update(&a, None, sr, dt);
        plain_update(&mut plain, &a, None, sr, dt);
        assert!(opt.db.iter().zip(&plain.db).all(|(x, y)| x.to_bits() == y.to_bits()));
    }
}
