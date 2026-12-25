//! Minimum-phase all-pass-matched Linkwitz-Riley crossover for 1 to 6 stereo bands.
//!
//! Supports three Linkwitz-Riley slopes, all built from trapezoidal (TPT / Cytomic) SVFs in f64
//! so real-time frequency automation stays unconditionally stable and click-free:
//!
//! * **12 dB/oct (LR2):** two 1-pole TPT stages per LP/HP, HP polarity-inverted so
//!   `LP^2 - HP^2 == AP1` identically in the z-domain.
//! * **24 dB/oct (LR4):** two 2-pole Butterworth SVFs (`k = sqrt(2)`), `LP2^2 + HP2^2 == AP2`.
//! * **48 dB/oct (LR8):** two 4-pole Butterworth cascades (`k1 = 2 cos(pi/8)`, `k2 = 2 cos(3pi/8)`),
//!   `LP4^2 + HP4^2 == AP2(k1) * AP2(k2)`.
//!
//! For `N >= 3` bands peeled bottom-to-top at sorted frequencies `f_0 < ... < f_{N-2}`, each lower
//! band `b < k` passes through the matched all-pass `AP(f_k)` of every higher split `k > b`.
//! By induction the sum of all bands equals `AP(f_{N-2}) ... AP(f_0) * x` to machine precision
//! (0.000 dB magnitude ripple everywhere, even when crossovers sit close together).
//!
//! A lightweight phase-reference chain runs the exact same `AP(f_0) ... AP(f_{N-2})` on the dry
//! signal so Delta mode (`wet - dry_ref`) nulls cleanly at unity even with 6 bands at 48 dB/oct.
#![forbid(unsafe_code)]

use std::f64::consts::{PI, SQRT_2};

pub const MAX_BANDS: usize = 6;
pub const MAX_SPLITS: usize = MAX_BANDS - 1;
pub const FREQ_MIN: f32 = 20.0;
pub const FREQ_MAX: f32 = 20_000.0;
pub const DEFAULT_FREQS: [f32; MAX_SPLITS] = [120.0, 750.0, 3000.0, 8000.0, 14_000.0];
pub const SLOPE_LABELS: &[&str] = &["12 dB", "24 dB", "48 dB"];

/// 4th-order Butterworth SVF dampings (`1/Q = 2 cos((2m+1) pi / 8)`).
const K8_A: f64 = 1.847_759_065_022_573_5;
const K8_B: f64 = 0.765_366_864_730_179_6;
const SMOOTH_MS: f64 = 5.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slope {
    Db12 = 0,
    Db24 = 1,
    Db48 = 2,
}

impl Slope {
    pub fn from_param(v: f32) -> Self {
        match v.round() as i32 {
            0 => Self::Db12,
            2 => Self::Db48,
            _ => Self::Db24,
        }
    }
}

/// Two lanes, left and right: each lane runs the scalar code's operations in the same order.
#[derive(Clone, Copy, Default, Debug)]
struct F2([f64; 2]);

impl PartialEq for F2 {
    fn eq(&self, o: &Self) -> bool { self.0[0].to_bits() == o.0[0].to_bits() && self.0[1].to_bits() == o.0[1].to_bits() }
}

macro_rules! lanes {
    ($($t:ident $f:ident $op:tt),*) => {$(
        impl std::ops::$t for F2 {
            type Output = F2;
            #[inline(always)]
            fn $f(self, o: F2) -> F2 {
                F2([self.0[0] $op o.0[0], self.0[1] $op o.0[1]])
            }
        }
    )*};
}
lanes!(Add add +, Sub sub -, Mul mul *);

impl std::ops::Neg for F2 {
    type Output = F2;
    #[inline(always)]
    fn neg(self) -> F2 {
        F2([-self.0[0], -self.0[1]])
    }
}

#[inline(always)]
fn splat(v: f64) -> F2 {
    F2([v; 2])
}

/// 1-pole trapezoidal low-pass (used for LR2).
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct OnePole {
    s: F2,
}

impl OnePole {
    #[inline(always)]
    fn lp(&mut self, x: F2, big_g: F2) -> F2 {
        let v = (x - self.s) * big_g;
        let y = v + self.s;
        self.s = y + v;
        y
    }
}

/// 2-pole trapezoidal SVF (Cytomic / Simper), used for LR4 and LR8.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Svf2 {
    ic1: F2,
    ic2: F2,
}

#[derive(Clone, Copy, Default)]
struct SvfCoefs {
    a1: F2,
    a2: F2,
    a3: F2,
    k: F2,
    /// `2k` is exact, so `2 * k * bp` is the same value as `k2 * bp`.
    k2: F2,
}

impl SvfCoefs {
    #[inline(always)]
    fn new(g: f64, k: f64) -> Self {
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        Self { a1: splat(a1), a2: splat(a2), a3: splat(a3), k: splat(k), k2: splat(2.0 * k) }
    }
}

impl Svf2 {
    /// Returns (low, band-pass, high) of the input.
    #[inline(always)]
    fn tick(&mut self, x: F2, c: &SvfCoefs) -> (F2, F2, F2) {
        let v3 = x - self.ic2;
        let v1 = c.a1 * self.ic1 + c.a2 * v3;
        let v2 = self.ic2 + c.a2 * self.ic1 + c.a3 * v3;
        self.ic1 = splat(2.0) * v1 - self.ic1;
        self.ic2 = splat(2.0) * v2 - self.ic2;
        (v2, v1, x - c.k * v1 - v2)
    }
}

/// What one split uses at its current `g`: the slope's own coefficient sets only.
#[derive(Clone, Copy, Default)]
struct Coefs {
    /// 12 dB: `g / (1 + g)`.
    bg: F2,
    /// 24 dB: `sqrt(2)`; 48 dB: `K8_A`.
    a: SvfCoefs,
    /// 48 dB: `K8_B`.
    b: SvfCoefs,
}

impl Coefs {
    fn new(g: f64, slope: Slope) -> Self {
        match slope {
            Slope::Db12 => Self { bg: splat(g / (1.0 + g)), ..Self::default() },
            Slope::Db24 => Self { a: SvfCoefs::new(g, SQRT_2), ..Self::default() },
            Slope::Db48 => Self { a: SvfCoefs::new(g, K8_A), b: SvfCoefs::new(g, K8_B), ..Self::default() },
        }
    }
}

/// One two-way Linkwitz-Riley split. The low and high chains' first sections get the same input from the same
/// state (both start at zero and see the same samples), so one section serves both.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct SplitCell {
    /// 12 dB: the first 1-pole section, shared by the low and high chains.
    p0: OnePole,
    /// 12 dB: the second section of the low chain (`[0]`) and of the high chain (`[1]`).
    p: [OnePole; 2],
    /// 24 and 48 dB: the first SVF section, shared by the low and high chains.
    s0: Svf2,
    /// 24 and 48 dB: the later sections of the low chain.
    lo: [Svf2; 3],
    /// 24 and 48 dB: the later sections of the high chain.
    hi: [Svf2; 3],
}

impl SplitCell {
    /// Low and high outputs, and the first all-pass section's output, for one input. `S` is the slope.
    #[inline(always)]
    fn run<const S: u8>(&mut self, x: F2, c: &Coefs) -> (F2, F2, F2) {
        if S == 0 {
            let y = self.p0.lp(x, c.bg);
            let lo = self.p[0].lp(y, c.bg);
            let h = x - y;
            let hi = -(h - self.p[1].lp(h, c.bg));
            return (lo, hi, splat(2.0) * y - x);
        }
        let (lp, bp, hp) = self.s0.tick(x, &c.a);
        let ap = x - c.a.k2 * bp;
        if S == 1 {
            return (self.lo[0].tick(lp, &c.a).0, self.hi[0].tick(hp, &c.a).2, ap);
        }
        let lo = self.lo[0].tick(lp, &c.b).0;
        let lo = self.lo[1].tick(lo, &c.a).0;
        let lo = self.lo[2].tick(lo, &c.b).0;
        let hi = self.hi[0].tick(hp, &c.b).2;
        let hi = self.hi[1].tick(hi, &c.a).2;
        let hi = self.hi[2].tick(hi, &c.b).2;
        (lo, hi, ap)
    }
}

/// One matched all-pass cell matching a [`SplitCell`] at the same `g` and `slope`.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct ApCell {
    p1: OnePole,
    s2: [Svf2; 2],
}

impl ApCell {
    #[inline(always)]
    fn run<const S: u8>(&mut self, x: F2, c: &Coefs) -> F2 {
        if S == 0 {
            return splat(2.0) * self.p1.lp(x, c.bg) - x;
        }
        let y = x - c.a.k2 * self.s2[0].tick(x, &c.a).1;
        self.second::<S>(y, c)
    }

    /// The all-pass section after the first one, for an input whose first section ran in its split.
    #[inline(always)]
    fn second<const S: u8>(&mut self, y: F2, c: &Coefs) -> F2 {
        if S == 2 {
            y - c.b.k2 * self.s2[1].tick(y, &c.b).1
        } else {
            y
        }
    }
}

enum ZeroCycle {
    Period(usize),
    Sign { period: usize, output: usize, from: u32, to: u32 },
    NotTiny,
    Moving,
    NoPeriod,
}

/// Stereo 1-to-6-band all-pass-matched Linkwitz-Riley crossover.
pub struct Crossover {
    sr: f64,
    bands: usize,
    slope: Slope,
    /// Target and smoothed `g = tan(pi * fc / sr)` for each active split (sorted low to high).
    g: [f64; MAX_SPLITS],
    g_target: [f64; MAX_SPLITS],
    raw_freqs: [f32; MAX_SPLITS],
    smooth: f64,
    splits: [SplitCell; MAX_SPLITS],
    /// `ap[b][k]` aligns band `b` with higher split `k` (used for `b < k`).
    ap: [[ApCell; MAX_SPLITS]; MAX_BANDS],
    /// Phase reference: `AP(f_0) * ... * AP(f_{splits-1})`, matching the sum of all bands.
    ref_ap: [ApCell; MAX_SPLITS],
}

impl Default for Crossover {
    fn default() -> Self {
        let mut x = Self {
            sr: 48_000.0,
            bands: 4,
            slope: Slope::Db24,
            g: [0.01; MAX_SPLITS],
            g_target: [0.01; MAX_SPLITS],
            raw_freqs: DEFAULT_FREQS,
            smooth: 1.0,
            splits: Default::default(),
            ap: Default::default(),
            ref_ap: Default::default(),
        };
        x.prepare(48_000.0);
        x
    }
}

fn freq_to_g(freq_hz: f32, sr: f64) -> f64 {
    let max_f = (sr * 0.45).max(40.0);
    let f = (freq_hz as f64).clamp(FREQ_MIN as f64, max_f);
    (PI * f / sr).tan()
}

impl Crossover {
    pub fn prepare(&mut self, sample_rate: f32) {
        self.sr = (sample_rate as f64).max(1000.0);
        self.smooth = 1.0 - (-1.0 / (SMOOTH_MS * 1e-3 * self.sr)).exp();
        self.update_targets();
        self.g = self.g_target;
        self.reset();
    }

    pub fn reset(&mut self) {
        self.splits = Default::default();
        self.ap = Default::default();
        self.ref_ap = Default::default();
        self.g = self.g_target;
    }

    pub fn set_topology(&mut self, bands: usize, slope: Slope) {
        let bands = bands.clamp(1, MAX_BANDS);
        if bands != self.bands || slope != self.slope {
            self.bands = bands;
            self.slope = slope;
            self.update_targets();
            self.reset();
        }
    }

    pub fn set_freq(&mut self, split: usize, freq_hz: f32) {
        if split < MAX_SPLITS {
            self.raw_freqs[split] = freq_hz;
            self.update_targets();
        }
    }

    pub fn bands(&self) -> usize {
        self.bands
    }

    pub fn slope(&self) -> Slope {
        self.slope
    }

    /// Sorted active crossover frequencies in Hz (`bands - 1` entries).
    pub fn active_freqs(&self) -> Vec<f32> {
        let n = self.bands.saturating_sub(1);
        let mut f: Vec<f32> = self.raw_freqs[..n].to_vec();
        f.sort_by(|a, b| a.total_cmp(b));
        f
    }

    fn update_targets(&mut self) {
        let n = self.bands.saturating_sub(1);
        let mut sorted = [0.0f32; MAX_SPLITS];
        sorted[..n].copy_from_slice(&self.raw_freqs[..n]);
        sorted[..n].sort_by(|a, b| a.total_cmp(b));
        for (g, &f) in self.g_target.iter_mut().zip(&sorted[..n]) {
            *g = freq_to_g(f, self.sr);
        }
    }

    /// Splits stereo `(in_l, in_r)` into `out_l[0..bands]` and `out_r[0..bands]`, and writes the
    /// phase-matched dry reference (`AP_total * in`) into `(ref_l, ref_r)`.
    ///
    /// For 1 band, copies input directly with zero filtering.
    pub fn split_block(
        &mut self,
        in_l: &[f32],
        in_r: &[f32],
        out_l: &mut [Vec<f32>; MAX_BANDS],
        out_r: &mut [Vec<f32>; MAX_BANDS],
        ref_l: &mut [f32],
        ref_r: &mut [f32],
    ) {
        let n = in_l.len();
        if self.bands <= 1 {
            out_l[0][..n].copy_from_slice(in_l);
            out_r[0][..n].copy_from_slice(in_r);
            ref_l[..n].copy_from_slice(in_l);
            ref_r[..n].copy_from_slice(in_r);
            return;
        }
        match self.slope {
            Slope::Db12 => self.run_block::<0>(in_l, in_r, out_l, out_r, ref_l, ref_r),
            Slope::Db24 => self.run_block::<1>(in_l, in_r, out_l, out_r, ref_l, ref_r),
            Slope::Db48 => self.run_block::<2>(in_l, in_r, out_l, out_r, ref_l, ref_r),
        }
    }

    #[doc(hidden)]
    pub fn perturb_settled(&mut self, which: usize) -> bool {
        let flip = |v: &mut f64| { *v = f64::from_bits(v.to_bits() ^ (1u64 << 60)); };
        match which {
            0 => flip(&mut self.splits[0].p0.s.0[0]),
            1 => flip(&mut self.splits[0].s0.ic1.0[0]),
            2 => flip(&mut self.ap[0][1].s2[0].ic1.0[0]),
            3 => flip(&mut self.ref_ap[0].s2[0].ic1.0[0]),
            _ => return false,
        }
        true
    }

    fn tiny(v: f64) -> bool { v.abs() <= 1e-290 }
    fn tiny_f2(v: F2) -> bool { v.0.iter().all(|x| Self::tiny(*x)) }

    /// Every active state is zero or tiny enough to have reached its flush-to-zero cycle.
    fn cells_tiny(&self, n: usize) -> bool {
        for k in 0..n {
            let c = &self.splits[k];
            if !Self::tiny_f2(c.p0.s)
                || c.p.iter().any(|p| !Self::tiny_f2(p.s))
                || !Self::tiny_f2(c.s0.ic1) || !Self::tiny_f2(c.s0.ic2)
                || c.lo.iter().chain(&c.hi).any(|s| !Self::tiny_f2(s.ic1) || !Self::tiny_f2(s.ic2))
            {
                return false;
            }
        }
        let ap_tiny = |a: &ApCell| Self::tiny_f2(a.p1.s) && a.s2.iter().all(|s| Self::tiny_f2(s.ic1) && Self::tiny_f2(s.ic2));
        for b in 0..n {
            if !ap_tiny(&self.ref_ap[b]) { return false; }
            for k in (b + 1)..n {
                if !ap_tiny(&self.ap[b][k]) { return false; }
            }
        }
        true
    }

    fn step_zero<const S: u8>(&mut self, co: &[Coefs; MAX_SPLITS], n: usize) -> ([F2; MAX_BANDS], F2) {
        let x = F2([0.0, 0.0]);
        let mut bands = [F2::default(); MAX_BANDS];
        let (mut rem, mut r) = (x, x);
        for k in 0..n {
            let c = &co[k];
            let (lo, hi, ap) = self.splits[k].run::<S>(rem, c);
            bands[k] = lo;
            for (b, v) in bands[..k].iter_mut().enumerate() {
                *v = self.ap[b][k].run::<S>(*v, c);
            }
            r = if k == 0 { self.ref_ap[0].second::<S>(ap, c) } else { self.ref_ap[k].run::<S>(r, c) };
            rem = hi;
        }
        bands[n] = rem;
        (bands, r)
    }

    fn zero_cycle(&self) -> ZeroCycle {
        let n = self.bands.saturating_sub(1).min(MAX_SPLITS);
        if n == 0 { return ZeroCycle::Period(1); }
        for k in 0..n {
            let g = self.g[k] + (self.g_target[k] - self.g[k]) * self.smooth;
            if g.to_bits() != self.g[k].to_bits() { return ZeroCycle::Moving; }
        }
        if !self.cells_tiny(n) { return ZeroCycle::NotTiny; }
        let slope = self.slope;
        let mut co = [Coefs::default(); MAX_SPLITS];
        for (c, &g) in co.iter_mut().zip(&self.g).take(n) {
            *c = Coefs::new(g, slope);
        }
        let (start_splits, start_ap, start_ref) = (self.splits, self.ap, self.ref_ap);
        let mut trial = Crossover {
            sr: self.sr,
            bands: self.bands,
            slope,
            g: self.g,
            g_target: self.g_target,
            raw_freqs: self.raw_freqs,
            smooth: self.smooth,
            splits: start_splits,
            ap: start_ap,
            ref_ap: start_ref,
        };
        let mut zero_bits = [None::<u32>; 2 * MAX_BANDS + 2];
        for p in 1..=24 {
            let (bands, r) = match slope {
                Slope::Db12 => trial.step_zero::<0>(&co, n),
                Slope::Db24 => trial.step_zero::<1>(&co, n),
                Slope::Db48 => trial.step_zero::<2>(&co, n),
            };
            for (o, v) in bands[..=n].iter().flat_map(|b| b.0).chain(r.0).enumerate() {
                let bits = (v as f32).to_bits();
                if bits != 0 && bits != 0x8000_0000 { return ZeroCycle::Sign { period: p, output: o, from: bits, to: bits }; }
                match zero_bits[o] {
                    None => zero_bits[o] = Some(bits),
                    Some(z) if z != bits => return ZeroCycle::Sign { period: p, output: o, from: z, to: bits },
                    _ => {}
                }
            }
            if trial.splits == start_splits && trial.ap == start_ap && trial.ref_ap == start_ref {
                return ZeroCycle::Period(p);
            }
        }
        ZeroCycle::NoPeriod
    }

    /// Period of the zero-input state cycle if every band and reference output stays a zero of
    /// one sign over the whole cycle; `None` while moving, non-zero or changing zero sign.
    pub fn silent_cycle(&self) -> Option<usize> {
        match self.zero_cycle() {
            ZeroCycle::Period(p) => Some(p),
            _ => None,
        }
    }

    #[doc(hidden)]
    pub fn zero_cycle_note(&self) -> String {
        match self.zero_cycle() {
            ZeroCycle::Period(p) => format!("period {p}"),
            ZeroCycle::Sign { period, output, from, to } => {
                format!("period {period} output {output} flips 0x{from:08x} -> 0x{to:08x}")
            }
            ZeroCycle::NotTiny => "state above 1e-290".into(),
            ZeroCycle::Moving => "gain moving".into(),
            ZeroCycle::NoPeriod => "no period within 24 steps".into(),
        }
    }

    /// Advances the settled zero-input cycle by `steps` samples with the ordinary update.
    pub fn advance_zero(&mut self, steps: usize) {
        let n = self.bands.saturating_sub(1).min(MAX_SPLITS);
        if n == 0 || steps == 0 { return; }
        let slope = self.slope;
        let mut co = [Coefs::default(); MAX_SPLITS];
        for (c, &g) in co.iter_mut().zip(&self.g).take(n) {
            *c = Coefs::new(g, slope);
        }
        for _ in 0..steps {
            match slope {
                Slope::Db12 => { self.step_zero::<0>(&co, n); }
                Slope::Db24 => { self.step_zero::<1>(&co, n); }
                Slope::Db48 => { self.step_zero::<2>(&co, n); }
            }
        }
    }

    /// `split_block` for one slope, chosen outside the sample loop.
    fn run_block<const S: u8>(
        &mut self,
        in_l: &[f32],
        in_r: &[f32],
        out_l: &mut [Vec<f32>; MAX_BANDS],
        out_r: &mut [Vec<f32>; MAX_BANDS],
        ref_l: &mut [f32],
        ref_r: &mut [f32],
    ) {
        let n = in_l.len();
        let splits = (self.bands - 1).min(MAX_SPLITS);
        let (slope, smooth) = (self.slope, self.smooth);
        // Coefficients depend on `g` alone, so they are computed per split, not per channel and sample.
        let mut co = [Coefs::default(); MAX_SPLITS];
        for (co, &g) in co.iter_mut().zip(&self.g).take(splits) {
            *co = Coefs::new(g, slope);
        }
        let ok = |v: f32| if v.is_finite() { v as f64 } else { 0.0 }; // ST-2: NaN in the state never leaves
        let mut moving = true;
        for i in 0..n {
            if moving {
                // A step that changes no bit leaves `g` where it is for every later step of this block.
                moving = false;
                for (k, c) in co.iter_mut().enumerate().take(splits) {
                    let g = self.g[k] + (self.g_target[k] - self.g[k]) * smooth;
                    if g.to_bits() != self.g[k].to_bits() {
                        self.g[k] = g;
                        *c = Coefs::new(g, slope);
                        moving = true;
                    }
                }
            }
            let x = F2([ok(in_l[i]), ok(in_r[i])]);
            let mut bands = [F2::default(); MAX_BANDS];
            let (mut rem, mut r) = (x, x);
            for k in 0..splits {
                let c = &co[k];
                let (lo, hi, ap) = self.splits[k].run::<S>(rem, c);
                bands[k] = lo;
                // Phase-align all previously peeled lower bands with split `k`.
                for (b, v) in bands[..k].iter_mut().enumerate() {
                    *v = self.ap[b][k].run::<S>(*v, c);
                }
                // The reference's first all-pass at split 0 is the split's own first section: same input, same state.
                r = if k == 0 { self.ref_ap[0].second::<S>(ap, c) } else { self.ref_ap[k].run::<S>(r, c) };
                rem = hi;
            }
            bands[splits] = rem;
            for (b, v) in bands[..=splits].iter().enumerate() {
                (out_l[b][i], out_r[b][i]) = (v.0[0] as f32, v.0[1] as f32);
            }
            (ref_l[i], ref_r[i]) = (r.0[0] as f32, r.0[1] as f32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum_matches_ref(bands: usize, slope: Slope, sr: f32) {
        let mut xo = Crossover::default();
        xo.set_topology(bands, slope);
        xo.prepare(sr);
        let n = 4096;
        // Impulse + broadband multitone + noise-like chirp.
        let mut src = vec![0.0f32; n];
        src[0] = 1.0;
        let mut seed = 42u32;
        for (i, s) in src.iter_mut().enumerate().skip(1) {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
            let t = i as f32 / sr;
            *s = 0.25 * (2.0 * std::f32::consts::PI * 95.0 * t).sin()
                + 0.25 * (2.0 * std::f32::consts::PI * 1000.0 * t).sin()
                + 0.25 * (2.0 * std::f32::consts::PI * 6500.0 * t).sin()
                + 0.2 * noise;
        }
        let mut out_l: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
        let mut out_r: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
        let mut ref_l = vec![0.0f32; n];
        let mut ref_r = vec![0.0f32; n];
        xo.split_block(&src, &src, &mut out_l, &mut out_r, &mut ref_l, &mut ref_r);

        // 1. Sample-for-sample sum matches the all-pass phase reference (exact Delta null).
        let mut max_diff = 0.0f32;
        for i in 0..n {
            let sum: f32 = (0..bands).map(|b| out_l[b][i]).sum();
            max_diff = max_diff.max((sum - ref_l[i]).abs());
        }
        assert!(max_diff < 1e-6, "bands={bands} slope={slope:?} sr={sr}: sum vs ref diff {max_diff}");

        // 2. Flat magnitude response across the whole spectrum (0.00 dB within 0.01 dB).
        for &freq in &[40.0f32, 120.0, 350.0, 750.0, 1500.0, 3000.0, 8000.0, 14_000.0] {
            if freq >= sr * 0.42 {
                continue;
            }
            let mut xo2 = Crossover::default();
            xo2.set_topology(bands, slope);
            xo2.prepare(sr);
            let m = 16_384;
            let sine: Vec<f32> = (0..m).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin()).collect();
            let mut ol: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; m]);
            let mut or: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; m]);
            let mut rl = vec![0.0; m];
            let mut rr = vec![0.0; m];
            xo2.split_block(&sine, &sine, &mut ol, &mut or, &mut rl, &mut rr);
            // Measure over an exact integer number of cycles after settling so phase shift
            // from the all-pass response does not bias a fractional-cycle RMS window.
            let cycles = ((m / 2) as f64 * freq as f64 / sr as f64).floor().max(1.0);
            let win = ((cycles * sr as f64 / freq as f64).round() as usize).min(m / 2);
            let start = m - win;
            let rms_in = (sine[start..m].iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / win as f64).sqrt();
            let rms_sum = ((start..m)
                .map(|i| {
                    let s: f64 = (0..bands).map(|b| ol[b][i] as f64).sum();
                    s * s
                })
                .sum::<f64>()
                / win as f64)
                .sqrt();
            let err_db = (20.0 * (rms_sum / rms_in).log10()).abs();
            assert!(err_db < 0.005, "bands={bands} slope={slope:?} freq={freq}: err {err_db:.4} dB");
        }
    }

    #[test]
    fn exact_sum_and_flat_magnitude_for_all_band_counts_and_slopes() {
        for slope in [Slope::Db12, Slope::Db24, Slope::Db48] {
            for bands in 1..=MAX_BANDS {
                sum_matches_ref(bands, slope, 48_000.0);
            }
        }
        sum_matches_ref(4, Slope::Db24, 96_000.0);
    }

    #[test]
    fn bands_isolate_their_frequency_ranges() {
        let sr = 48_000.0;
        let mut xo = Crossover::default();
        xo.set_topology(4, Slope::Db24);
        xo.prepare(sr);
        let m = 8192;
        let mut ol: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; m]);
        let mut or: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; m]);
        let mut rl = vec![0.0; m];
        let mut rr = vec![0.0; m];
        for (expected_band, freq) in [(0usize, 50.0f32), (1, 300.0), (2, 1500.0), (3, 10_000.0)] {
            xo.reset();
            let sine: Vec<f32> = (0..m).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin()).collect();
            xo.split_block(&sine, &sine, &mut ol, &mut or, &mut rl, &mut rr);
            let energies: Vec<f64> = (0..4).map(|b| ol[b][m / 2..].iter().map(|v| (*v as f64).powi(2)).sum()).collect();
            let loudest = energies.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
            assert_eq!(loudest, expected_band, "freq={freq} Hz energies={energies:?}");
            // Out-of-band rejection well below in-band energy.
            let total: f64 = energies.iter().sum();
            assert!(energies[expected_band] / total > 0.95, "freq={freq}: share {}", energies[expected_band] / total);
        }
    }

    #[test]
    fn single_band_is_bit_exact_wire() {
        let mut xo = Crossover::default();
        xo.set_topology(1, Slope::Db48);
        xo.prepare(48_000.0);
        let src: Vec<f32> = (0..512).map(|i| (i as f32 * 0.13).sin() * 0.7).collect();
        let mut ol: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; 512]);
        let mut or: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; 512]);
        let mut rl = vec![0.0; 512];
        let mut rr = vec![0.0; 512];
        xo.split_block(&src, &src, &mut ol, &mut or, &mut rl, &mut rr);
        assert_eq!(&ol[0][..], &src[..]);
        assert_eq!(&rl[..], &src[..]);
    }

    #[test]
    fn rapid_frequency_automation_stays_finite_and_matched() {
        let mut xo = Crossover::default();
        xo.set_topology(6, Slope::Db48);
        xo.prepare(48_000.0);
        let n = 64;
        let mut ol: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
        let mut or: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
        let mut rl = vec![0.0; n];
        let mut rr = vec![0.0; n];
        for step in 0..200 {
            // Hostile: swap/cross frequencies deliberately.
            xo.set_freq(0, 100.0 + (step as f32) * 80.0);
            xo.set_freq(2, 5000.0 - (step as f32) * 20.0);
            let src: Vec<f32> = (0..n).map(|i| ((step * n + i) as f32 * 0.05).sin() * 0.5).collect();
            xo.split_block(&src, &src, &mut ol, &mut or, &mut rl, &mut rr);
            for i in 0..n {
                let sum: f32 = (0..6).map(|b| ol[b][i]).sum();
                assert!(sum.is_finite() && rl[i].is_finite());
                assert!((sum - rl[i]).abs() < 1e-4, "step {step} i {i}: sum={sum} ref={}", rl[i]);
            }
        }
    }
}

#[cfg(test)]
mod plain_match {
    use super::*;

    fn op(s: &mut [f64; 2], x: f64, bg: f64) -> f64 {
        let v = (x - s[0]) * bg;
        let y = v + s[0];
        s[0] = y + v;
        y
    }

    /// Returns (low, band-pass, high).
    fn svf(s: &mut [f64; 2], x: f64, g: f64, k: f64) -> (f64, f64, f64) {
        let a1 = 1.0 / (1.0 + g * (g + k));
        let a2 = g * a1;
        let a3 = g * a2;
        let v3 = x - s[1];
        let v1 = a1 * s[0] + a2 * v3;
        let v2 = s[1] + a2 * s[0] + a3 * v3;
        s[0] = 2.0 * v1 - s[0];
        s[1] = 2.0 * v2 - s[1];
        (v2, v1, x - k * v1 - v2)
    }

    /// Low and high of one split. `st` holds the low chain's states in 0..4 and the high chain's in 4..8.
    fn split(slope: Slope, st: &mut [[f64; 2]; 8], x: f64, g: f64) -> (f64, f64) {
        match slope {
            Slope::Db12 => {
                let bg = g / (1.0 + g);
                let lo = op(&mut st[0], x, bg);
                let lo = op(&mut st[1], lo, bg);
                let hi = x - op(&mut st[4], x, bg);
                let hi = -(hi - op(&mut st[5], hi, bg));
                (lo, hi)
            }
            Slope::Db24 => {
                let lo = svf(&mut st[0], x, g, SQRT_2).0;
                let lo = svf(&mut st[1], lo, g, SQRT_2).0;
                let hi = svf(&mut st[4], x, g, SQRT_2).2;
                let hi = svf(&mut st[5], hi, g, SQRT_2).2;
                (lo, hi)
            }
            Slope::Db48 => {
                let lo = svf(&mut st[0], x, g, K8_A).0;
                let lo = svf(&mut st[1], lo, g, K8_B).0;
                let lo = svf(&mut st[2], lo, g, K8_A).0;
                let lo = svf(&mut st[3], lo, g, K8_B).0;
                let hi = svf(&mut st[4], x, g, K8_A).2;
                let hi = svf(&mut st[5], hi, g, K8_B).2;
                let hi = svf(&mut st[6], hi, g, K8_A).2;
                let hi = svf(&mut st[7], hi, g, K8_B).2;
                (lo, hi)
            }
        }
    }

    /// One matched all-pass cell; `st` holds its states.
    fn allpass(slope: Slope, st: &mut [[f64; 2]; 2], x: f64, g: f64) -> f64 {
        match slope {
            Slope::Db12 => 2.0 * op(&mut st[0], x, g / (1.0 + g)) - x,
            Slope::Db24 => x - 2.0 * SQRT_2 * svf(&mut st[0], x, g, SQRT_2).1,
            Slope::Db48 => {
                let y = x - 2.0 * K8_A * svf(&mut st[0], x, g, K8_A).1;
                y - 2.0 * K8_B * svf(&mut st[1], y, g, K8_B).1
            }
        }
    }

    /// One channel the plain way: every section has its own state, every coefficient is computed where it is
    /// used, and `g` steps every sample.
    struct Plain {
        slope: Slope,
        bands: usize,
        smooth: f64,
        g: [f64; MAX_SPLITS],
        target: [f64; MAX_SPLITS],
        split: [[[f64; 2]; 8]; MAX_SPLITS],
        ap: [[[[f64; 2]; 2]; MAX_SPLITS]; MAX_BANDS],
        ref_ap: [[[f64; 2]; 2]; MAX_SPLITS],
    }

    impl Plain {
        /// `freqs` are the sorted active crossover frequencies, as `Crossover::active_freqs` returns them.
        fn new(bands: usize, slope: Slope, sr: f64, freqs: &[f32]) -> Self {
            let mut p = Self {
                slope,
                bands,
                smooth: 1.0 - (-1.0 / (SMOOTH_MS * 1e-3 * sr)).exp(),
                g: [0.0; MAX_SPLITS],
                target: [0.0; MAX_SPLITS],
                split: Default::default(),
                ap: Default::default(),
                ref_ap: Default::default(),
            };
            p.set_targets(freqs, sr);
            p.g = p.target;
            p
        }

        fn set_targets(&mut self, freqs: &[f32], sr: f64) {
            for (t, &f) in self.target.iter_mut().zip(freqs) {
                *t = freq_to_g(f, sr);
            }
        }

        /// One sample in: the bands and the reference out.
        fn step(&mut self, x: f64) -> ([f64; MAX_BANDS], f64) {
            let n = self.bands - 1;
            for (g, &t) in self.g.iter_mut().zip(&self.target).take(n) {
                *g += (t - *g) * self.smooth;
            }
            let mut out = [0.0; MAX_BANDS];
            let mut rem = x;
            for k in 0..n {
                let (lo, hi) = split(self.slope, &mut self.split[k], rem, self.g[k]);
                out[k] = lo;
                for (b, o) in out.iter_mut().enumerate().take(k) {
                    *o = allpass(self.slope, &mut self.ap[b][k], *o, self.g[k]);
                }
                rem = hi;
            }
            out[n] = rem;
            let mut r = x;
            for (cell, &g) in self.ref_ap.iter_mut().zip(&self.g).take(n) {
                r = allpass(self.slope, cell, r, g);
            }
            (out, r)
        }
    }

    fn pair(xo: &Crossover, sr: f64) -> [Plain; 2] {
        let freqs = xo.active_freqs();
        [(); 2].map(|_| Plain::new(xo.bands(), xo.slope(), sr, &freqs))
    }

    /// Stereo output bits equal the plain one-channel-at-a-time run, for every slope and band count, while
    /// `g` glides after a frequency change, after `reset`, and with non-finite input.
    #[test]
    fn lanes_and_cached_coefficients_match_the_plain_way_bit_for_bit() {
        let sr = 48_000.0f32;
        let guard = |v: f32| if v.is_finite() { v as f64 } else { 0.0 };
        for slope in [Slope::Db12, Slope::Db24, Slope::Db48] {
            for bands in 2..=MAX_BANDS {
                let mut xo = Crossover::default();
                xo.set_topology(bands, slope);
                xo.prepare(sr);
                let mut pl = pair(&xo, sr as f64);
                let n = 4096;
                for block in 0..4 {
                    if block == 1 {
                        for k in 0..bands - 1 {
                            xo.set_freq(k, 6000.0 - 900.0 * k as f32);
                        }
                        for p in &mut pl {
                            p.set_targets(&xo.active_freqs(), sr as f64);
                        }
                    }
                    if block == 2 {
                        xo.reset();
                        pl = pair(&xo, sr as f64);
                    }
                    let t0 = (block * n) as f32;
                    let mut in_l: Vec<f32> = (0..n).map(|i| ((t0 + i as f32) * 0.0431).sin() * 0.6 + ((t0 + i as f32) * 0.9).sin() * 0.2).collect();
                    let mut in_r: Vec<f32> = (0..n).map(|i| ((t0 + i as f32) * 0.0777).sin() * 0.5 - ((t0 + i as f32) * 0.29).cos() * 0.3).collect();
                    if block == 3 {
                        in_l[7] = f32::NAN;
                        in_r[9] = f32::INFINITY;
                    }
                    let mut out_l: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
                    let mut out_r: [Vec<f32>; MAX_BANDS] = std::array::from_fn(|_| vec![0.0; n]);
                    let mut ref_l = vec![0.0f32; n];
                    let mut ref_r = vec![0.0f32; n];
                    xo.split_block(&in_l, &in_r, &mut out_l, &mut out_r, &mut ref_l, &mut ref_r);
                    for (i, (&l, &r)) in in_l.iter().zip(&in_r).enumerate() {
                        let (bl, rl) = pl[0].step(guard(l));
                        let (br, rr) = pl[1].step(guard(r));
                        for (b, (ol, or)) in out_l.iter().zip(&out_r).enumerate().take(bands) {
                            assert_eq!(ol[i].to_bits(), (bl[b] as f32).to_bits(), "{slope:?} {bands} bands, block {block}, sample {i}, band {b}, left");
                            assert_eq!(or[i].to_bits(), (br[b] as f32).to_bits(), "{slope:?} {bands} bands, block {block}, sample {i}, band {b}, right");
                        }
                        assert_eq!(ref_l[i].to_bits(), (rl as f32).to_bits(), "{slope:?} {bands} bands, block {block}, sample {i}, reference left");
                        assert_eq!(ref_r[i].to_bits(), (rr as f32).to_bits(), "{slope:?} {bands} bands, block {block}, sample {i}, reference right");
                    }
                }
            }
        }
    }
}
