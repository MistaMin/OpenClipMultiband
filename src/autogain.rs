//! Auto Gain: what you hear is matched to the loudness of the plugin's input (before the
//! input gain), so a section does not sound better only for being louder or quieter.
//!
//! As OpenLimiter's monitor stage (and Harmonic Compressor's ADR-0001): K-weighted power
//! (BS.1770) of the raw input and of the output, each averaged over about 3 s; the output
//! gain follows their ratio within +-24 dB in a 50 ms glide, and holds while either side is
//! quiet (about -60 LUFS). It changes what leaves the plugin, so it must be off when printing.
//! Off and settled, the audio is not touched.

/// The loudness compared, as an exponential average: about the short-term window (3 s).
const AVG_S: f64 = 3.0;
/// How fast the gain follows, seconds.
const GLIDE_S: f32 = 0.05;
/// In f32 a glide this slow stalls short of its target; it lands from within this.
const SNAP: f32 = 2e-4;
pub const RANGE_DB: f32 = 24.0;
/// Below this K-weighted power (about -60 LUFS) a side counts as quiet: the gain is held.
const QUIET: f64 = 1e-6;

/// BS.1770 K-weighting: high shelf, then high-pass, as biquad `[b0, b1, b2, a1, a2]`.
fn k_weighting(sr: f64) -> ([f64; 5], [f64; 5]) {
    if (sr - 48_000.0).abs() < 0.5 {
        return (
            [1.53512485958697, -2.69169618940638, 1.19839281085285, -1.69065929318241, 0.73248077421585],
            [1.0, -2.0, 1.0, -1.99004745483398, 0.99007225036621],
        );
    }
    let (f0, g, q) = (1681.974450955533_f64, 3.999843853973347_f64, 0.7071752369554196_f64);
    let k = (std::f64::consts::PI * f0 / sr).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let s1 = [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
    let (f0, q) = (38.13547087602444_f64, 0.5003270373238773_f64);
    let k = (std::f64::consts::PI * f0 / sr).tan();
    let a0 = 1.0 + k / q + k * k;
    let s2 = [1.0, -2.0, 1.0, 2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0];
    (s1, s2)
}

// Four lanes at once: raw L, raw R, out L, out R. Each helper does one operation per lane.
#[inline(always)]
fn add4(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}
#[inline(always)]
fn sub4(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]]
}
#[inline(always)]
fn mul4(c: f64, x: [f64; 4]) -> [f64; 4] {
    [c * x[0], c * x[1], c * x[2], c * x[3]]
}
#[inline(always)]
fn bq4(c: &[f64; 5], z: &mut [[f64; 4]; 2], x: [f64; 4]) -> [f64; 4] {
    let y = add4(mul4(c[0], x), z[0]);
    z[0] = add4(sub4(mul4(c[1], x), mul4(c[3], y)), z[1]);
    z[1] = sub4(mul4(c[2], x), mul4(c[4], y));
    y
}

/// K-weighted power of the raw and output stereo pairs (four lanes), averaged.
struct Power {
    c: [[f64; 5]; 2],
    z: [[[f64; 4]; 2]; 2],
    avg: [f64; 2],
}

impl Power {
    fn new(sr: f64) -> Self {
        let (s1, s2) = k_weighting(sr);
        Self { c: [s1, s2], z: [[[0.0; 4]; 2]; 2], avg: [0.0; 2] }
    }
}

pub struct AutoGain {
    power: Power,
    avg_coef: f64,
    glide: f32,
    gain: f32,
    gain_target: f32,
    pub on: bool,
}

impl AutoGain {
    pub fn new(sample_rate: f32, on: bool) -> Self {
        let sr = f64::from(sample_rate);
        Self {
            power: Power::new(sr),
            avg_coef: 1.0 - (-1.0 / (AVG_S * sr)).exp(),
            glide: 1.0 - (-1.0 / (GLIDE_S * sample_rate)).exp(),
            gain: 1.0,
            gain_target: 1.0,
            on,
        }
    }

    /// The gain applied now, dB (0 when off and settled).
    pub fn gain_db(&self) -> f32 {
        20.0 * self.gain.max(1e-6).log10()
    }

    /// Feeds raw L/R and out L/R together, one operation at a time over the four lanes.
    #[inline]
    pub fn feed(&mut self, raw_l: &[f32], raw_r: &[f32], out_l: &[f32], out_r: &[f32]) {
        let n = raw_l.len().min(raw_r.len()).min(out_l.len()).min(out_r.len());
        let coef = self.avg_coef;
        for i in 0..n {
            let x = [raw_l[i], raw_r[i], out_l[i], out_r[i]].map(|v| if v.is_finite() { f64::from(v) } else { 0.0 }); // ST-2: NaN would freeze the gain
            let y = bq4(&self.power.c[0], &mut self.power.z[0], x);
            let y = bq4(&self.power.c[1], &mut self.power.z[1], y);
            let rs = y[0] * y[0] + y[1] * y[1];
            let os = y[2] * y[2] + y[3] * y[3];
            self.power.avg[0] += (rs - self.power.avg[0]) * coef;
            self.power.avg[1] += (os - self.power.avg[1]) * coef;
        }
    }

    /// Advances the loudness filters by `n % period` and the averages by `n` zero samples once
    /// the filters are in their zero-input cycle; false while any state is still moving or large.
    /// If the tiny filters never repeat a state, their power is already exactly zero and their
    /// values round away under the first non-zero f32 input, so they can be cleared instead.
    pub fn feed_fixed(&mut self, n: usize) -> bool {
        let same = |a: &[[[f64; 4]; 2]; 2], b: &[[[f64; 4]; 2]; 2]| {
            (0..2).all(|s| (0..2).all(|k| (0..4).all(|l| a[s][k][l].to_bits() == b[s][k][l].to_bits())))
        };
        let start = self.power.z;
        if !start.iter().flatten().flatten().all(|v| v.abs() <= 1e-290) {
            return false;
        }
        let x = [0.0f64; 4];
        let mut z = start;
        let (mut rs, mut os) = ([0.0f64; 24], [0.0f64; 24]);
        let mut period = 0usize;
        for p in 0..24 {
            let y = bq4(&self.power.c[0], &mut z[0], x);
            let y = bq4(&self.power.c[1], &mut z[1], y);
            rs[p] = y[0] * y[0] + y[1] * y[1];
            os[p] = y[2] * y[2] + y[3] * y[3];
            if same(&z, &start) {
                period = p + 1;
                break;
            }
        }
        let coef = self.avg_coef;
        let [mut r, mut o] = self.power.avg;
        if period == 0 {
            if rs.iter().any(|v| v.to_bits() != 0) || os.iter().any(|v| v.to_bits() != 0) {
                return false;
            }
            for _ in 0..n {
                r += (0.0 - r) * coef;
                o += (0.0 - o) * coef;
            }
            self.power.avg = [r, o];
            self.power.z = Default::default();
            return true;
        }
        for i in 0..n {
            let k = i % period;
            r += (rs[k] - r) * coef;
            o += (os[k] - o) * coef;
        }
        self.power.avg = [r, o];
        let mut z = start;
        for _ in 0..(n % period) {
            let y = bq4(&self.power.c[0], &mut z[0], x);
            let _ = bq4(&self.power.c[1], &mut z[1], y);
        }
        self.power.z = z;
        true
    }

    /// Applies the matching gain, in place.
    pub fn apply(&mut self, l: &mut [f32], r: &mut [f32]) {
        if self.on {
            if self.power.avg[0] > QUIET && self.power.avg[1] > QUIET {
                let db = (10.0 * (self.power.avg[0] / self.power.avg[1]).log10()) as f32;
                self.gain_target = 10f32.powf(db.clamp(-RANGE_DB, RANGE_DB) / 20.0);
            }
        } else {
            self.gain_target = 1.0;
        }
        if self.gain == 1.0 && self.gain_target == 1.0 {
            return;
        }
        for (a, b) in l.iter_mut().zip(r.iter_mut()) {
            self.gain += (self.gain_target - self.gain) * self.glide;
            if (self.gain - self.gain_target).abs() <= SNAP * self.gain_target {
                self.gain = self.gain_target;
            }
            *a *= self.gain;
            *b *= self.gain;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openplugin::core::DenormalGuard;

    // The old per-stereo-pair code, kept only as the test's reference.
    #[derive(Clone, Copy, Default)]
    struct RefBiquad {
        c: [f64; 5],
        z: [f64; 2],
    }
    impl RefBiquad {
        fn run(&mut self, x: f64) -> f64 {
            let [b0, b1, b2, a1, a2] = self.c;
            let y = b0 * x + self.z[0];
            self.z[0] = b1 * x - a1 * y + self.z[1];
            self.z[1] = b2 * x - a2 * y;
            y
        }
    }
    #[derive(Clone, Copy, Default)]
    struct RefPower {
        filters: [[RefBiquad; 2]; 2],
        avg: f64,
    }
    impl RefPower {
        fn new(sr: f64) -> Self {
            let (s1, s2) = k_weighting(sr);
            let f = [RefBiquad { c: s1, z: [0.0; 2] }, RefBiquad { c: s2, z: [0.0; 2] }];
            Self { filters: [f, f], avg: 0.0 }
        }
        fn feed(&mut self, l: f32, r: f32, coef: f64) {
            let mut sum = 0.0;
            for (c, x) in [l, r].into_iter().enumerate() {
                let [a, b] = &mut self.filters[c];
                let x = if x.is_finite() { f64::from(x) } else { 0.0 };
                let y = b.run(a.run(x));
                sum += y * y;
            }
            self.avg += (sum - self.avg) * coef;
        }
    }
    struct Ref {
        raw: RefPower,
        out: RefPower,
        coef: f64,
    }
    impl Ref {
        fn new(sr: f32) -> Self {
            let sr = f64::from(sr);
            Self { raw: RefPower::new(sr), out: RefPower::new(sr), coef: 1.0 - (-1.0 / (AVG_S * sr)).exp() }
        }
        fn feed(&mut self, rl: &[f32], rr: &[f32], ol: &[f32], or: &[f32]) {
            for (&a, &b) in rl.iter().zip(rr) {
                self.raw.feed(a, b, self.coef);
            }
            for (&a, &b) in ol.iter().zip(or) {
                self.out.feed(a, b, self.coef);
            }
        }
    }

    fn assert_states_equal(r: &Ref, n: &AutoGain) {
        assert_eq!(r.raw.avg.to_bits(), n.power.avg[0].to_bits());
        assert_eq!(r.out.avg.to_bits(), n.power.avg[1].to_bits());
        for s in 0..2 {
            for k in 0..5 {
                assert_eq!(r.raw.filters[0][s].c[k].to_bits(), n.power.c[s][k].to_bits());
            }
            for k in 0..2 {
                assert_eq!(r.raw.filters[0][s].z[k].to_bits(), n.power.z[s][k][0].to_bits());
                assert_eq!(r.raw.filters[1][s].z[k].to_bits(), n.power.z[s][k][1].to_bits());
                assert_eq!(r.out.filters[0][s].z[k].to_bits(), n.power.z[s][k][2].to_bits());
                assert_eq!(r.out.filters[1][s].z[k].to_bits(), n.power.z[s][k][3].to_bits());
            }
        }
    }

    fn check_feed_bits(sr: f32, ftz: bool) {
        let _guard = if ftz && DenormalGuard::SUPPORTED { Some(DenormalGuard::new()) } else { None };
        let mut reference = Ref::new(sr);
        let mut ag = AutoGain::new(sr, true);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ u64::from(sr.to_bits()) ^ u64::from(ftz);
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };
        let value = |x: u64| -> f32 {
            match x % 16 {
                0 => f32::NAN,
                1 => f32::INFINITY,
                2 => f32::NEG_INFINITY,
                3 => -0.0,
                4 => f32::from_bits(1),
                5 => f32::from_bits(0x007f_ffff),
                6 => f32::from_bits(0x8000_0001),
                _ => ((x >> 11) as f32 / (1u64 << 53) as f32) * 2.0 - 1.0,
            }
        };
        for len in 1..=600usize {
            let mut rl = vec![0.0f32; len];
            let mut rr = vec![0.0f32; len];
            let mut ol = vec![0.0f32; len];
            let mut or = vec![0.0f32; len];
            for i in 0..len {
                rl[i] = value(next());
                rr[i] = value(next());
                ol[i] = value(next());
                or[i] = value(next());
            }
            reference.feed(&rl, &rr, &ol, &or);
            ag.feed(&rl, &rr, &ol, &or);
            assert_states_equal(&reference, &ag);
        }
        // Tiny and zero blocks exercise denormal arithmetic under both flush modes.
        for len in [1usize, 17, 64, 173, 512, 600] {
            let rl: Vec<f32> = (0..len).map(|i| if i % 3 == 0 { f32::from_bits(1) } else { 0.0 }).collect();
            let rr: Vec<f32> = (0..len).map(|i| if i % 3 == 1 { f32::from_bits(0x8000_0001) } else { -0.0 }).collect();
            reference.feed(&rl, &rr, &rl, &rr);
            ag.feed(&rl, &rr, &rl, &rr);
            assert_states_equal(&reference, &ag);
        }
    }

    #[test]
    fn four_lane_feed_matches_the_old_code_bit_for_bit() {
        for sr in [48_000.0f32, 44_100.0] {
            check_feed_bits(sr, false);
            check_feed_bits(sr, true);
        }
    }

    /// A section that makes everything 9 dB louder: Auto Gain takes the 9 dB back.
    #[test]
    fn matches_the_input_loudness() {
        let sr = 48_000.0;
        let mut ag = AutoGain::new(sr, true);
        let n = 480;
        let up = 10f32.powf(9.0 / 20.0);
        let mut last = Vec::new();
        for b in 0..2000 {
            let x: Vec<f32> = (0..n).map(|i| 0.1 * ((b * n + i) as f32 * 0.07).sin()).collect();
            let mut l: Vec<f32> = x.iter().map(|v| v * up).collect();
            let mut r = l.clone();
            ag.feed(&x, &x, &l, &r);
            ag.apply(&mut l, &mut r);
            last = l;
        }
        assert!((ag.gain_db() + 9.0).abs() < 0.05, "{}", ag.gain_db());
        let peak = last.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.1).abs() < 0.002, "{peak}");
    }

    #[test]
    fn off_is_a_wire() {
        let mut ag = AutoGain::new(48_000.0, false);
        let x: Vec<f32> = (0..512).map(|i| (i as f32 * 0.1).sin()).collect();
        let (mut l, mut r) = (x.clone(), x.clone());
        ag.feed(&x, &x, &l, &r);
        ag.apply(&mut l, &mut r);
        assert_eq!(l, x);
    }
    #[test]
    fn fixed_feed_matches_full_feed_after_sound() {
        for ftz in [false, true] {
            let _guard = if ftz && DenormalGuard::SUPPORTED { Some(DenormalGuard::new()) } else { None };
            let (mut fast, mut full) = (AutoGain::new(48_000.0, true), AutoGain::new(48_000.0, true));
            let loud: Vec<f32> = (0..96_000).map(|i| 1.2 * ((i as f32 * 0.013).sin() + 0.5 * (i as f32 * 0.17).sin())).collect();
            for c in loud.chunks(512) {
                fast.feed(c, c, c, c);
                full.feed(c, c, c, c);
            }
            let z = vec![0.0f32; 512];
            let mut used = None;
            for k in 0..(5 * 48_000 / 512) {
                if fast.feed_fixed(512) {
                    if used.is_none() { used = Some(k); }
                } else {
                    fast.feed(&z, &z, &z, &z);
                }
                full.feed(&z, &z, &z, &z);
                assert_eq!(fast.power.avg.map(f64::to_bits), full.power.avg.map(f64::to_bits), "avg guard {ftz} block {k}");
            }
            assert!(used.is_some(), "guard {ftz}: fixed feed never started");
            // A normal non-zero f32 input washes out the tiny filter state.
            let mut seq: Vec<Vec<f32>> = vec![vec![-0.0f32; 64], vec![f32::MIN_POSITIVE; 64], vec![1e-20f32; 64], vec![0.5f32; 64]];
            seq[2].iter_mut().enumerate().for_each(|(i, v)| *v *= if i % 2 == 0 { 1.0 } else { -1.0 });
            for (j, x) in seq.iter().enumerate() {
                fast.feed(x, x, x, x);
                full.feed(x, x, x, x);
                assert_eq!(fast.power.avg.map(f64::to_bits), full.power.avg.map(f64::to_bits), "avg seq {j} guard {ftz}");
                if j > 0 {
                    for (za, zb) in fast.power.z.iter().zip(&full.power.z) {
                        for (a, b) in za.iter().zip(zb) {
                            assert!(a.iter().zip(b).all(|(u, v)| u.to_bits() == v.to_bits()), "z seq {j} guard {ftz}");
                        }
                    }
                }
            }
            println!("auto gain guard {ftz}: fixed feed started after {:.3} s zeros", used.unwrap() as f64 * 512.0 / 48_000.0);
        }
    }

}
