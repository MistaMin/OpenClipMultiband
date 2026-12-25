// Copyright (c) 2026 Marcos Quirino Deida
//! The clipping algorithms as `Shaper`s: a static curve (with antiderivative and slope, so every
//! algorithm runs through the shared ADAA) between the stages that make each one what it is.
//! Ported from the first design engines (in the git history up to 397ba8c).

use clip_api::shaper::{ftz, Glide, Pt, Shaper};

/// Scales a curve given in ceiling units (`u = x / c`) back to signal units.
fn scaled(c: f64, p: Pt) -> Pt {
    Pt { f: c * p.f, big_f: c * c * p.big_f, df: p.df }
}

/// `scaled` with `c * c` kept from the settings bits it came from.
fn scaled_c2(c: f64, c2: f64, p: Pt) -> Pt {
    Pt { f: c * p.f, big_f: c2 * p.big_f, df: p.df }
}

// ---------------------------------------------------------------------- Honey (exponential knee)

/// Exponential knee from the DSP wiki, blended toward a parabolic knee by Character.
/// Shape sets the knee start `t = 0.10 + 0.85 shape` (0.8 gives the wiki's 0.78).
pub struct ExpKnee {
    g: Glide,
}

impl Default for ExpKnee {
    fn default() -> Self {
        Self { g: Glide::new([1.0, 0.8, 0.0]) }
    }
}

pub fn exp_knee(u: f64, t: f64, m: f64) -> Pt {
    let k = 1.0 - t;
    let v = u.abs();
    if v <= t {
        return Pt::linear(u);
    }
    let w = v - t;
    // exp(-w/k) - 1, clamped so the exponential never goes subnormal.
    let em = (-(w / k).min(700.0)).exp_m1();
    let (fe, fi_e, de) = (t - k * em, w + k * k * em, 1.0 + em);
    let (fp, fi_p, dp) = if w < 2.0 * k {
        (t + w - w * w / (4.0 * k), t * w + 0.5 * w * w - w * w * w / (12.0 * k), 1.0 - w / (2.0 * k))
    } else {
        (1.0, 2.0 * k * t + 4.0 / 3.0 * k * k + w - 2.0 * k, 0.0)
    };
    Pt { f: (fe + m * (fp - fe)).copysign(u), big_f: 0.5 * t * t + fi_e + m * (fi_p - fi_e), df: de + m * (dp - de) }
}

impl Shaper for ExpKnee {
    fn name(&self) -> &'static str {
        "Honey"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.8, 0.0]
    }
    fn set_rate(&mut self, rate: f64) {
        self.g.set_rate(rate, [10.0; 3]);
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        self.g.tick();
        x
    }
    fn curve(&self, x: f64) -> Pt {
        let [c, shape, m] = self.g.cur;
        scaled(c, exp_knee(x / c, 0.10 + 0.85 * shape, m))
    }
    fn settled(&self) -> bool {
        self.g.settled()
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        if which == 0 { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); true } else { false }
    }
}

// ------------------------------------------------------------------------------ Flint (hard clip)

/// Hard clip at the ceiling with a quadratic knee of half-width `0.2 shape` (in ceiling units).
pub struct Hard {
    g: Glide,
}

impl Default for Hard {
    fn default() -> Self {
        Self { g: Glide::new([1.0, 0.0, 0.0]) }
    }
}

pub fn hard_knee(u: f64, w: f64) -> Pt {
    let v = u.abs();
    let a = 1.0 - w;
    if v <= a {
        return Pt::linear(u);
    }
    if w > 1e-9 && v < 1.0 + w {
        let e = v - a;
        return Pt { f: (v - e * e / (4.0 * w)).copysign(u), big_f: 0.5 * v * v - e * e * e / (12.0 * w), df: 1.0 - e / (2.0 * w) };
    }
    let top = 0.5 * (1.0 + w) * (1.0 + w) - 2.0 * w * w / 3.0;
    Pt { f: 1f64.copysign(u), big_f: top + v - (1.0 + w), df: 0.0 }
}

impl Shaper for Hard {
    fn name(&self) -> &'static str {
        "Flint"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.0, 0.0]
    }
    fn set_rate(&mut self, rate: f64) {
        self.g.set_rate(rate, [5.0; 3]);
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        self.g.tick();
        x
    }
    fn curve(&self, x: f64) -> Pt {
        let [c, shape, _] = self.g.cur;
        scaled(c, hard_knee(x / c, 0.2 * shape))
    }
    fn settled(&self) -> bool {
        self.g.settled()
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        if which == 0 { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); true } else { false }
    }
}

// ---------------------------------------------------------------- Ghost (look-ahead smooth clip)

const HILBERT: usize = 15;
const BOX_48K: usize = 24;
const RELEASE_MS: f64 = 30.0;
const KNEE_DB: f64 = 6.0;
const ONE: f64 = (1u64 << 30) as f64;

/// Look-ahead clip: each clip's gain reduction is spread over about 1 ms (Hilbert envelope,
/// running minimum, recovery, two exact boxes). The curve after it is a hard clip that only
/// catches rounding. Shape: knee from hard (0) to 6 dB under the ceiling. Character: up to 30 ms
/// of extra recovery.
pub struct SmoothClip {
    g: Glide,
    rate: f64,
    k: usize,
    mask: usize,
    x: [Vec<f64>; 2],
    n: usize,
    dq_t: Vec<usize>,
    dq_g: Vec<f64>,
    head: usize,
    tail: usize,
    rel: f64,
    box1: Vec<u64>,
    box2: Vec<u64>,
    bi: usize,
    sum1: u64,
    sum2: u64,
    hil: [f64; HILBERT.div_ceil(2)],
    /// Settings bits, and the knee start and recovery they give.
    held: ([u64; 3], f64, f64),
    scale: f64,
}

impl Default for SmoothClip {
    fn default() -> Self {
        let mut hil = [0.0; HILBERT.div_ceil(2)];
        for (i, h) in hil.iter_mut().enumerate() {
            let k = (2 * i + 1) as f64;
            let ph = std::f64::consts::PI * k / (HILBERT + 1) as f64;
            *h = 2.0 / (std::f64::consts::PI * k) * (0.42 + 0.5 * ph.cos() + 0.08 * (2.0 * ph).cos());
        }
        let mut s = Self {
            g: Glide::new([1.0, 0.5, 0.3]),
            rate: 48_000.0,
            k: BOX_48K,
            mask: 0,
            x: [Vec::new(), Vec::new()],
            n: 0,
            dq_t: Vec::new(),
            dq_g: Vec::new(),
            head: 0,
            tail: 0,
            rel: 1.0,
            box1: Vec::new(),
            box2: Vec::new(),
            bi: 0,
            sum1: 0,
            sum2: 0,
            hil,
            held: ([u64::MAX; 3], 0.0, 0.0),
            scale: 1.0,
        };
        s.alloc(48_000.0);
        s.set_rate(48_000.0);
        s
    }
}

impl SmoothClip {
    fn box_len(rate: f64) -> usize {
        ((BOX_48K as f64 * rate / 48_000.0).round() as usize).max(HILBERT)
    }
}

impl Shaper for SmoothClip {
    fn name(&self) -> &'static str {
        "Ghost"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.5, 0.3]
    }
    fn alloc(&mut self, max_rate: f64) {
        let k = Self::box_len(max_rate);
        let size = (HILBERT + 2 * k).next_power_of_two();
        self.x = [vec![0.0; size], vec![0.0; size]];
        self.dq_t = vec![0; size];
        self.dq_g = vec![1.0; size];
        self.box1 = vec![0; k];
        self.box2 = vec![0; k];
    }
    fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
        self.held.0 = [u64::MAX; 3];
        self.k = Self::box_len(rate).min(self.box1.len());
        self.mask = (HILBERT + 2 * self.k).next_power_of_two().min(self.x[0].len()) - 1;
        self.g.set_rate(rate, [5.0; 3]);
        for x in &mut self.x {
            x.fill(0.0);
        }
        (self.n, self.head, self.tail, self.rel, self.bi) = (0, 0, 0, 1.0, 0);
        let q = ONE as u64;
        let k = self.k as u64;
        self.box1[..self.k].fill(q);
        self.box2[..self.k].fill(q * k);
        self.sum1 = q * k;
        self.sum2 = self.sum1 * k;
        self.scale = ONE * (self.k * self.k) as f64;
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn latency(&self) -> usize {
        HILBERT + 2 * self.k - 2
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        let moved = self.g.tick();
        let cur = self.g.cur;
        let [c, shape, character] = cur;
        let bits = cur.map(f64::to_bits);
        if moved || self.held.0 != bits {
            let tau = RELEASE_MS * 1e-3 * character * self.rate;
            self.held = (bits, c * 10f64.powf(-KNEE_DB * shape / 20.0), if tau > 1e-3 { (-1.0 / tau).exp() } else { 0.0 });
        }
        let (_, t, alpha) = self.held;
        let (k, m, w) = (self.k, self.mask, 2 * self.k - 1);
        let n = self.n;
        let i = n & m;
        self.x[0][i] = x[0];
        self.x[1][i] = x[1];

        // Analytic envelope of x[n - H], the louder channel.
        let mut env2: f64 = 0.0;
        let base = n.wrapping_sub(2 * HILBERT) & m;
        if base + 2 * HILBERT <= m {
            let len = 2 * HILBERT + 1;
            let (w0, w1) = (&self.x[0][base..base + len], &self.x[1][base..base + len]);
            let (mut h0, mut h1) = (0.0, 0.0);
            for (j, cj) in self.hil.iter().enumerate() {
                let (p, q) = (HILBERT + 1 + 2 * j, HILBERT - 1 - 2 * j);
                h0 += cj * (w0[q] - w0[p]);
                h1 += cj * (w1[q] - w1[p]);
            }
            env2 = env2.max(w0[HILBERT] * w0[HILBERT] + h0 * h0);
            env2 = env2.max(w1[HILBERT] * w1[HILBERT] + h1 * h1);
        } else {
            for xs in &self.x {
                let mid = xs[n.wrapping_sub(HILBERT) & m];
                let mut h = 0.0;
                for (j, cj) in self.hil.iter().enumerate() {
                    let o = 2 * j + 1;
                    h += cj * (xs[n.wrapping_sub(HILBERT + o) & m] - xs[n.wrapping_sub(HILBERT - o) & m]);
                }
                env2 = env2.max(mid * mid + h * h);
            }
        }
        let g = if env2 > 1e-30 {
            let e = env2.sqrt();
            if e <= t {
                1.0
            } else {
                let span = c - t;
                (if span < 1e-9 { c } else { t + span * ((e - t) / span).tanh() }) / e
            }
        } else {
            1.0
        };

        // Minimum over the last 2k-1 gains.
        while self.tail != self.head && self.dq_g[(self.tail - 1) & m] >= g {
            self.tail -= 1;
        }
        self.dq_t[self.tail & m] = n;
        self.dq_g[self.tail & m] = g;
        self.tail += 1;
        while n - self.dq_t[self.head & m] >= w {
            self.head += 1;
        }
        let gmin = self.dq_g[self.head & m];
        self.rel = if gmin < self.rel { gmin } else { self.rel + (1.0 - alpha) * (gmin - self.rel) };

        // Two exact boxes of k: a triangle that never exceeds the minimum it smooths.
        let q = (self.rel * ONE) as u64;
        self.sum1 = self.sum1 + q - self.box1[self.bi];
        self.box1[self.bi] = q;
        self.sum2 = self.sum2 + self.sum1 - self.box2[self.bi];
        self.box2[self.bi] = self.sum1;
        self.bi = if self.bi + 1 == k { 0 } else { self.bi + 1 };
        let s = self.sum2 as f64 / self.scale;
        let d = self.latency();
        self.n = n + 1;
        [self.x[0][n.wrapping_sub(d) & m] * s, self.x[1][n.wrapping_sub(d) & m] * s]
    }
    fn curve(&self, x: f64) -> Pt {
        let c = self.g.cur[0];
        scaled(c, hard_knee(x / c, 0.0))
    }
    fn settled(&self) -> bool {
        let bits = self.g.cur.map(f64::to_bits);
        if !self.g.settled() || self.held.0 != bits { return false; }
        let zero = |b: u64| b == 0 || b == 0x8000_0000_0000_0000;
        if !self.x.iter().all(|r| r[..=self.mask].iter().all(|v| zero(v.to_bits()))) { return false; }
        let i = self.n & self.mask;
        if self.x.iter().any(|r| !zero(r[i].to_bits())) { return false; }
        let h = self.head & self.mask;
        if self.head.wrapping_add(1) != self.tail || self.dq_t[h] != self.n.wrapping_sub(1) || self.dq_g[h].to_bits() != 1.0f64.to_bits() { return false; }
        let gmin = 1.0f64;
        let rel = if gmin < self.rel { gmin } else { self.rel + (1.0 - (-1.0 / (RELEASE_MS * 1e-3 * self.g.cur[2] * self.rate)).exp()) * (gmin - self.rel) };
        if rel.to_bits() != self.rel.to_bits() { return false; }
        let (q, k) = ((rel * ONE) as u64, self.k as u64);
        if self.sum1 != q.wrapping_mul(k) || self.box1[..self.k].iter().any(|&v| v != q) { return false; }
        self.sum2 == self.sum1.wrapping_mul(k) && self.box2[..self.k].iter().all(|&v| v == self.sum1)
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        let h = self.head & self.mask;
        match which {
            0 => { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); }
            1 => { self.held.0[0] ^= 1; }
            2 => { self.x[0][0] = f64::from_bits(self.x[0][0].to_bits() ^ 1); }
            3 => { self.x[1][self.n & self.mask] = f64::from_bits(self.x[1][self.n & self.mask].to_bits() ^ 1); }
            4 => { self.dq_t[h] ^= 1; }
            5 => { self.dq_g[h] = f64::from_bits(self.dq_g[h].to_bits() ^ 1); }
            6 => { self.rel = f64::from_bits(self.rel.to_bits() ^ 1); }
            7 => { self.sum1 ^= 1; }
            8 => { self.sum2 ^= 1; }
            9 => { self.box1[0] ^= 1; }
            10 => { self.box2[0] ^= 1; }
            11 => { self.head ^= 1; }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod ghost_tests {
    use super::*;

    fn plain_pre(s: &mut SmoothClip, x: [f64; 2]) -> [f64; 2] {
        s.g.tick();
        let [c, shape, character] = s.g.cur;
        let t = c * 10f64.powf(-KNEE_DB * shape / 20.0);
        let tau = RELEASE_MS * 1e-3 * character * s.rate;
        let alpha = if tau > 1e-3 { (-1.0 / tau).exp() } else { 0.0 };
        let (k, m, w) = (s.k, s.mask, 2 * s.k - 1);
        let n = s.n;
        s.x[0][n & m] = x[0];
        s.x[1][n & m] = x[1];
        let mut env2: f64 = 0.0;
        for xs in &s.x {
            let mid = xs[n.wrapping_sub(HILBERT) & m];
            let mut h = 0.0;
            for (j, cj) in s.hil.iter().enumerate() {
                let o = 2 * j + 1;
                h += cj * (xs[n.wrapping_sub(HILBERT + o) & m] - xs[n.wrapping_sub(HILBERT - o) & m]);
            }
            env2 = env2.max(mid * mid + h * h);
        }
        let g = if env2 > 1e-30 {
            let e = env2.sqrt();
            if e <= t {
                1.0
            } else {
                let span = c - t;
                (if span < 1e-9 { c } else { t + span * ((e - t) / span).tanh() }) / e
            }
        } else {
            1.0
        };
        while s.tail != s.head && s.dq_g[(s.tail - 1) & m] >= g {
            s.tail -= 1;
        }
        s.dq_t[s.tail & m] = n;
        s.dq_g[s.tail & m] = g;
        s.tail += 1;
        while n - s.dq_t[s.head & m] >= w {
            s.head += 1;
        }
        let gmin = s.dq_g[s.head & m];
        s.rel = if gmin < s.rel { gmin } else { s.rel + (1.0 - alpha) * (gmin - s.rel) };
        let q = (s.rel * ONE) as u64;
        s.sum1 = s.sum1 + q - s.box1[s.bi];
        s.box1[s.bi] = q;
        s.sum2 = s.sum2 + s.sum1 - s.box2[s.bi];
        s.box2[s.bi] = s.sum1;
        s.bi = if s.bi + 1 == k { 0 } else { s.bi + 1 };
        let sc = s.sum2 as f64 / (ONE * (k * k) as f64);
        let d = s.latency();
        s.n = n + 1;
        [s.x[0][n.wrapping_sub(d) & m] * sc, s.x[1][n.wrapping_sub(d) & m] * sc]
    }

    #[test]
    fn optimized_pre_matches_the_plain_one_bit_for_bit() {
        let mut fast = SmoothClip::default();
        let mut plain = SmoothClip::default();
        fast.set(0.8, 0.4, 0.6);
        plain.set(0.8, 0.4, 0.6);
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 11) as f64 / (1u64 << 53) as f64) * 2.0 - 1.0
        };
        for i in 0..4000 {
            match i {
                500 => {
                    fast.set(0.6, 0.9, 0.2);
                    plain.set(0.6, 0.9, 0.2);
                }
                1500 => {
                    fast.set_rate(96_000.0);
                    plain.set_rate(96_000.0);
                }
                2000 => {
                    fast.set(0.9, 0.1, 0.8);
                    plain.set(0.9, 0.1, 0.8);
                }
                2500 => {
                    fast.set_rate(44_100.0);
                    plain.set_rate(44_100.0);
                }
                _ => {}
            }
            let x = [next() * 1.5, next() * 1.5];
            let a = fast.pre(x);
            let b = plain_pre(&mut plain, x);
            assert_eq!(a.map(f64::to_bits), b.map(f64::to_bits), "sample {i}");
        }
    }
}

// ------------------------------------------------------------------ Ember (tone-shaped clip)

const TONE_KNEE: f64 = 0.5;
const BIAS_MAX: f64 = 0.25;
const EMPH_DB: f64 = 12.0;
const EMPH_HZ: f64 = 3_000.0;
const DC_HZ: f64 = 5.0;

/// Tanh knee (rail 1, linear to 0.5): value, antiderivative, slope.
fn tanh_knee(t: f64) -> Pt {
    let a = t.abs();
    if a <= TONE_KNEE {
        return Pt::linear(t);
    }
    let r = 1.0 - TONE_KNEE;
    let z = (a - TONE_KNEE) / r;
    let e = (-2.0 * z).exp();
    let th = (1.0 - e) / (1.0 + e);
    Pt {
        f: (TONE_KNEE + r * th).copysign(t),
        big_f: 0.5 * TONE_KNEE * TONE_KNEE + TONE_KNEE * (a - TONE_KNEE) + r * r * (z + e.ln_1p() - std::f64::consts::LN_2),
        df: 1.0 - th * th,
    }
}

/// Tanh knee inside a matched pre-/de-emphasis pair (Shape: up to 12 dB more drive on highs, so
/// they clip first and the distortion comes out darker), with a bias for even harmonics
/// (Character) and a 5 Hz DC blocker after the curve.
pub struct ToneClip {
    g: Glide,
    rate: f64,
    pole: f64,
    b: (f64, f64),
    dc: f64,
    /// Per channel: emphasis in/out, DC blocker in/out, de-emphasis in/out.
    st: [[f64; 6]; 2],
}

impl Default for ToneClip {
    fn default() -> Self {
        let mut s = Self { g: Glide::new([1.0, 0.3, 0.3]), rate: 48_000.0, pole: 0.0, b: (1.0, 0.0), dc: 0.0, st: [[0.0; 6]; 2] };
        s.set_rate(48_000.0);
        s
    }
}

impl Shaper for ToneClip {
    fn name(&self) -> &'static str {
        "Ember"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.3, 0.3]
    }
    fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
        let k = (std::f64::consts::PI * EMPH_HZ.min(0.4 * rate) / rate).tan();
        self.pole = (1.0 - k) / (1.0 + k);
        self.dc = (-2.0 * std::f64::consts::PI * DC_HZ / rate).exp();
        self.g.set_rate(rate, [5.0, 5.0, 100.0]);
        self.st = [[0.0; 6]; 2];
        self.update();
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
        self.update();
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        if self.g.tick() {
            self.update();
        }
        let (b0, b1) = self.b;
        let mut out = [0.0; 2];
        for (c, (st, x)) in self.st.iter_mut().zip(x).enumerate() {
            // P = (1 - p z^-1) / (b0 + b1 z^-1)
            let xp = ftz((x - self.pole * st[0] - b1 * st[1]) / b0);
            (st[0], st[1]) = (x, xp);
            out[c] = xp;
        }
        out
    }
    fn curve(&self, x: f64) -> Pt {
        let [c, _, character] = self.g.cur;
        let b = BIAS_MAX * character;
        let s = 1.0 / (1.0 + b);
        let u = x / c;
        let p = tanh_knee(u / s + b);
        scaled(c, Pt { f: s * (p.f - b), big_f: s * s * p.big_f - s * b * u, df: p.df })
    }
    fn post(&mut self, y: [f64; 2]) -> [f64; 2] {
        let c = self.g.cur[0];
        let (b0, b1) = self.b;
        let mut out = [0.0; 2];
        for (ch, (st, y)) in self.st.iter_mut().zip(y).enumerate() {
            // DC blocker, then the ceiling, then D = (b0 + b1 z^-1) / (1 - p z^-1) (non-negative
            // impulse response summing to 1, so it cannot raise a peak), then the ceiling again.
            let v = ftz(y - st[2] + self.dc * st[3]);
            (st[2], st[3]) = (y, v);
            let v = v.clamp(-c, c);
            let d = ftz(b0 * v + b1 * st[4] + self.pole * st[5]);
            (st[4], st[5]) = (v, d);
            out[ch] = d.clamp(-c, c);
        }
        out
    }
    fn settled(&self) -> bool {
        let zero = |v: f64| v.to_bits() == 0 || v.to_bits() == 0x8000_0000_0000_0000;
        self.g.settled() && self.st.iter().all(|ch| zero(ch[0]) && ch[1..].iter().all(|v| v.to_bits() == 0))
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        match which {
            0 => { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); }
            1 => { self.st[0][0] = f64::from_bits(self.st[0][0].to_bits() ^ 1); }
            2 => { self.st[0][1] = f64::from_bits(self.st[0][1].to_bits() ^ 1); }
            3 => { self.st[0][5] = f64::from_bits(self.st[0][5].to_bits() ^ 1); }
            _ => return false,
        }
        true
    }
}

impl ToneClip {
    fn update(&mut self) {
        let g = 10f64.powf(-EMPH_DB * self.g.cur[1] / 20.0);
        let half = 0.5 * (1.0 - g) * (1.0 - self.pole);
        self.b = (g + half, half - g * self.pole);
    }
}

// --------------------------------------------------------- Magnet and Volt (soft saturators)

/// `s v / sqrt(s^2 + v^2)`: bounded at `s`, slope 1 at 0.
fn soft_core(u: f64, s: f64) -> Pt {
    let r = (s * s + u * u).sqrt();
    Pt { f: s * u / r, big_f: s * r - s * s, df: s * s * s / (r * r * r) }
}

/// Linear up to `t`, then `soft_core`'s algebraic knee rising towards 1 (the ceiling), slope 1 at
/// the join. Shape moves `t`: the saturation starts later, the output stays nearer the ceiling.
fn soft_knee(u: f64, t: f64) -> Pt {
    let a = u.abs();
    if a <= t {
        return Pt { f: u, big_f: 0.5 * u * u, df: 1.0 };
    }
    let w = 1.0 - t;
    let k = soft_core((a - t) / w, 1.0);
    Pt { f: u.signum() * (t + w * k.f), big_f: 0.5 * t * t + t * (a - t) + w * w * k.big_f, df: k.df }
}

/// Where Magnet's and Volt's knee starts, in units of the ceiling: 0.6 (4.4 dB under) at Shape 0,
/// the first sample at Shape 1.
fn knee_start(shape: f64) -> f64 {
    0.6 * (1.0 - shape)
}

/// Soft saturator driven harder above 1.8 kHz (matched emphasis pair), rising towards the ceiling.
/// Shape softens it (the knee starts 4.4 dB under the ceiling at 0, from the first sample at 1);
/// Character raises the high-frequency drive (up to +9.5 dB).
pub struct Ferro {
    g: Glide,
    lp: f64,
    /// Per channel: low-passed input, low-passed output.
    st: [[f64; 2]; 2],
}

impl Default for Ferro {
    fn default() -> Self {
        let mut s = Self { g: Glide::new([1.0, 0.2, 0.1]), lp: 0.0, st: [[0.0; 2]; 2] };
        s.set_rate(48_000.0);
        s
    }
}

impl Shaper for Ferro {
    fn name(&self) -> &'static str {
        "Magnet"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.2, 0.1]
    }
    fn set_rate(&mut self, rate: f64) {
        self.lp = 1.0 - (-2.0 * std::f64::consts::PI * 1_800.0 / rate).exp();
        self.g.set_rate(rate, [5.0; 3]);
        self.st = [[0.0; 2]; 2];
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        self.g.tick();
        let k = 2.0 * self.g.cur[2];
        let mut out = [0.0; 2];
        for (c, (st, x)) in self.st.iter_mut().zip(x).enumerate() {
            out[c] = (1.0 + k) * x - k * st[0];
            st[0] = ftz(st[0] + self.lp * (x - st[0]));
        }
        out
    }
    fn curve(&self, x: f64) -> Pt {
        let [c, shape, _] = self.g.cur;
        scaled(c, soft_knee(x / c, knee_start(shape)))
    }
    fn post(&mut self, y: [f64; 2]) -> [f64; 2] {
        let [c, _, character] = self.g.cur;
        let k = 2.0 * character;
        let mut out = [0.0; 2];
        for (ch, (st, y)) in self.st.iter_mut().zip(y).enumerate() {
            let o = (y + k * st[1]) / (1.0 + k);
            st[1] = ftz(st[1] + self.lp * (o - st[1]));
            out[ch] = o.clamp(-c, c);
        }
        out
    }
    fn settled(&self) -> bool {
        self.g.settled() && self.st.iter().all(|ch| ch.iter().all(|v| v.to_bits() == 0))
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        match which {
            0 => { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); }
            1 => { self.st[0][0] = f64::from_bits(self.st[0][0].to_bits() ^ 1); }
            2 => { self.st[0][1] = f64::from_bits(self.st[0][1].to_bits() ^ 1); }
            _ => return false,
        }
        true
    }
}

/// Constants of `soft_knee` for one Shape bit pattern.
#[derive(Default)]
struct SoftKnee {
    t: f64,
    w: f64,
    w2: f64,
    half_t2: f64,
}

impl SoftKnee {
    fn new(shape: f64) -> Self {
        let t = knee_start(shape);
        let w = 1.0 - t;
        Self { t, w, w2: w * w, half_t2: 0.5 * t * t }
    }
    /// `soft_knee(u, t)` with the constants kept; same bits.
    fn at(&self, u: f64) -> Pt {
        let a = u.abs();
        if a <= self.t {
            return Pt { f: u, big_f: 0.5 * u * u, df: 1.0 };
        }
        let k = soft_core((a - self.t) / self.w, 1.0);
        Pt { f: u.signum() * (self.t + self.w * k.f), big_f: self.half_t2 + self.t * (a - self.t) + self.w2 * k.big_f, df: k.df }
    }
}

/// Soft saturator with overload recovery and an output slew limit, rising towards the ceiling.
/// Shape softens it (as Magnet); Character speeds recovery (30 to 2 ms) and raises the slew limit
/// (8 to 80 kHz).
pub struct Rail {
    g: Glide,
    rate: f64,
    /// Per channel: overload envelope, previous output.
    st: [[f64; 2]; 2],
    /// Constants of `pre`, `curve` and `post` for the exact rate and settings bits they were made from.
    held: RailHeld,
}

/// Constants of Volt's stages and curve for one set of `[rate, c, shape, character]` bits.
#[derive(Default)]
struct RailHeld {
    key: [u64; 4],
    c: f64,
    c2: f64,
    release: f64,
    slew: f64,
    knee: SoftKnee,
}

impl RailHeld {
    fn new(rate: f64, c: f64, shape: f64, character: f64) -> Self {
        let release = (-1.0 / (rate * (0.03 - 0.028 * character))).exp();
        let slew = 2.0 * std::f64::consts::PI * (8_000.0 + 72_000.0 * character) / rate * c;
        Self { key: [rate.to_bits(), c.to_bits(), shape.to_bits(), character.to_bits()], c, c2: c * c, release, slew, knee: SoftKnee::new(shape) }
    }
}

impl Default for Rail {
    fn default() -> Self {
        let mut s = Self {
            g: Glide::new([1.0, 0.65, 0.6]),
            rate: 48_000.0,
            st: [[0.0; 2]; 2],
            held: RailHeld { key: [u64::MAX; 4], ..Default::default() },
        };
        s.set_rate(48_000.0);
        s
    }
}

impl Rail {
    fn sync(&mut self) {
        let [c, shape, character] = self.g.cur;
        let key = [self.rate.to_bits(), c.to_bits(), shape.to_bits(), character.to_bits()];
        if self.held.key != key {
            self.held = RailHeld::new(self.rate, c, shape, character);
        }
    }
}

impl Shaper for Rail {
    fn name(&self) -> &'static str {
        "Volt"
    }
    fn recommended(&self) -> [f64; 2] {
        [0.65, 0.6]
    }
    fn set_rate(&mut self, rate: f64) {
        self.rate = rate;
        self.g.set_rate(rate, [5.0; 3]);
        self.st = [[0.0; 2]; 2];
        self.sync();
    }
    fn set(&mut self, c: f64, s: f64, ch: f64) {
        self.g.set(c, s, ch);
        self.sync();
    }
    fn ceiling(&self) -> f64 {
        self.g.cur[0]
    }
    fn moved(&self) -> bool {
        self.g.moved
    }
    fn pre(&mut self, x: [f64; 2]) -> [f64; 2] {
        if self.g.tick() {
            self.sync();
        }
        let (c, release) = (self.held.c, self.held.release);
        let mut out = [0.0; 2];
        for (ch, (st, x)) in self.st.iter_mut().zip(x).enumerate() {
            let excess = (x.abs() / c - 1.0).clamp(0.0, 10_000.0);
            st[0] = ftz(excess.max(st[0] * release));
            out[ch] = x / (1.0 + 0.18 * st[0]);
        }
        out
    }
    fn curve(&self, x: f64) -> Pt {
        let h = &self.held;
        scaled_c2(h.c, h.c2, h.knee.at(x / h.c))
    }
    fn post(&mut self, y: [f64; 2]) -> [f64; 2] {
        let (c, slew) = (self.held.c, self.held.slew);
        let mut out = [0.0; 2];
        for (ch, (st, y)) in self.st.iter_mut().zip(y).enumerate() {
            st[1] = ftz((st[1] + (y - st[1]).clamp(-slew, slew)).clamp(-c, c));
            out[ch] = st[1];
        }
        out
    }
    fn settled(&self) -> bool {
        self.g.settled() && self.st.iter().all(|ch| ch.iter().all(|v| v.to_bits() == 0))
    }
    fn perturb_settled(&mut self, which: usize) -> bool {
        match which {
            0 => { self.g.cur[0] = f64::from_bits(self.g.cur[0].to_bits() ^ 1); }
            1 => { self.st[0][0] = f64::from_bits(self.st[0][0].to_bits() ^ 1); }
            2 => { self.st[0][1] = f64::from_bits(self.st[0][1].to_bits() ^ 1); }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curves() -> Vec<Box<dyn Shaper>> {
        crate::ALGOS.iter().map(|a| (a.1)()).collect()
    }

    #[test]
    fn every_curve_integrates_to_its_antiderivative_and_slope() {
        for mut s in curves() {
            for (shape, character) in [(0.0, 0.0), (0.5, 0.5), (1.0, 1.0), (0.8, 0.0)] {
                s.set_rate(48_000.0);
                s.set(0.7, shape, character);
                let _ = s.pre([0.0, 0.0]);
                let h = 1e-5;
                let mut u = -3.0;
                while u < 3.0 {
                    let (a, b) = (s.curve(u - h), s.curve(u + h));
                    let p = s.curve(u);
                    let num_f = (b.big_f - a.big_f) / (2.0 * h);
                    assert!((num_f - p.f).abs() < 2e-5, "{} {shape} {character} at {u}: F' {num_f} f {}", s.name(), p.f);
                    let num_d = (b.f - a.f) / (2.0 * h);
                    assert!((num_d - p.df).abs() < 2e-3, "{} {shape} {character} at {u}: f' {num_d} df {}", s.name(), p.df);
                    assert!(p.f.abs() <= 0.7 + 1e-9, "{} exceeds the ceiling at {u}: {}", s.name(), p.f);
                    u += 0.0137;
                }
            }
        }
    }

    #[test]
    fn every_curve_is_a_wire_near_zero() {
        for mut s in curves() {
            s.set_rate(48_000.0);
            s.set(1.0, 0.5, 0.5);
            let _ = s.pre([0.0, 0.0]);
            let p = s.curve(1e-4);
            assert!((p.f - 1e-4).abs() < 1e-9 && (p.df - 1.0).abs() < 1e-6, "{}: {p:?}", s.name());
        }
    }

    #[test]
    fn held_constants_match_the_plain_volt_curve_bit_for_bit() {
        let bits = |p: Pt| (p.f.to_bits(), p.big_f.to_bits(), p.df.to_bits());
        let mut volt = Rail::default();
        for (c, shape, ch) in [(0.7, 0.0, 0.0), (0.35, 0.37, 0.81), (1.0, 1.0, 1.0), (0.01, 0.2, 0.5)] {
            volt.set_rate(48_000.0);
            volt.set(c, shape, ch);
            let _ = volt.pre([0.0, 0.0]);
            volt.set(c * 0.8, 1.0 - shape, 1.0 - ch);
            for step in 0..400 {
                let _ = volt.pre([0.0, 0.0]);
                let [vc, vs, vch] = volt.g.cur;
                assert_eq!(volt.held.release.to_bits(), (-1.0 / (volt.rate * (0.03 - 0.028 * vch))).exp().to_bits());
                assert_eq!(volt.held.slew.to_bits(), (2.0 * std::f64::consts::PI * (8_000.0 + 72_000.0 * vch) / volt.rate * vc).to_bits());
                for i in -25..=25 {
                    let u = i as f64 * 0.1;
                    assert_eq!(bits(volt.curve(u)), bits(scaled(vc, soft_knee(u / vc, knee_start(vs)))), "Volt at {u} step {step}");
                }
            }
        }
    }
}
