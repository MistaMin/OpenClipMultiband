// Copyright (c) 2026 Marcos Quirino Deida
//! The clip section of OpenClip Multiband: Drive, then one clipping algorithm through the chosen
//! anti-aliasing (Hann-B1 ADAA, adaptive ADAA or none) and oversampling (1x to 64x), behind the
//! olm-api `Module` contract.
//!
//! Every algorithm is built and prepared up front, so switching never allocates; the old and new
//! algorithms crossfade over 10 ms. Each is padded to the slowest one's latency, so the section's
//! latency follows only the quality setting. A quality change fades out for 5 ms, applies, and
//! fades back in. In Zero Latency mode the section runs adaptive ADAA at 1x and an algorithm that
//! needs look-ahead falls back to `ZERO_FALLBACK`.

pub mod algos;

use std::sync::LazyLock;

use algos::{ExpKnee, Ferro, Hard, Rail, SmoothClip, ToneClip};
use clip_api::shaper::{Shaped, CURVE_POINTS};
pub use clip_api::shaper::Shaper;
use clip_api::ClipEngine;
use olm_api::{Kind, Meters, Module, ParamDesc};

pub use clip_api::shaper::{Drawn, Pt, AA_LABELS, CURVE_POINTS as DRAWN_POINTS, OS_LABELS};

pub type Factory = fn() -> Box<dyn ClipEngine>;
pub type ShaperFactory = fn() -> Box<dyn Shaper>;

fn eng<S: Shaper + Default + 'static>() -> Box<dyn ClipEngine> {
    Box::new(Shaped::new(S::default()))
}

fn shp<S: Shaper + Default + 'static>() -> Box<dyn Shaper> {
    Box::new(S::default())
}

/// Every algorithm as a bare curve and stages (the editor draws these), in host choice order.
pub const ALGOS: &[(&str, ShaperFactory)] = &[
    ("Honey", shp::<ExpKnee>),
    ("Flint", shp::<Hard>),
    ("Ghost", shp::<SmoothClip>),
    ("Ember", shp::<ToneClip>),
    ("Magnet", shp::<Ferro>),
    ("Volt", shp::<Rail>),
];

/// The same algorithms as engines. Append only once released: sessions store the index.
pub const ENGINES: &[(&str, Factory)] = &[
    ("Honey", eng::<ExpKnee>),
    ("Flint", eng::<Hard>),
    ("Ghost", eng::<SmoothClip>),
    ("Ember", eng::<ToneClip>),
    ("Magnet", eng::<Ferro>),
    ("Volt", eng::<Rail>),
];

fn master8x() -> Box<dyn ClipEngine> {
    (clip_master::ENGINES[0].1)()
}

/// The output ceiling: the true-peak-safe master engine, and Honey for Zero Latency.
pub const OUTPUT_ENGINES: &[(&str, Factory)] = &[("Master 8x", master8x), ("Honey", eng::<ExpKnee>)];

/// Engine used in Zero Latency mode when the chosen one has latency.
pub const ZERO_FALLBACK: &str = "Honey";

pub mod index {
    pub const ALGORITHM: usize = 0;
    pub const DRIVE: usize = 1;
    pub const CEILING: usize = 2;
    pub const SHAPE: usize = 3;
    pub const CHARACTER: usize = 4;
    pub const AA: usize = 5;
    pub const OS: usize = 6;
}

static LABELS: LazyLock<&'static [&'static str]> = LazyLock::new(|| Box::leak(ENGINES.iter().map(|e| e.0).collect::<Vec<_>>().into_boxed_slice()));

static PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        ParamDesc::choice("algorithm", "Algorithm", &LABELS, 0),
        // Wider than any one host control: a band adds its own offset to the All Bands set.
        ParamDesc::new("drive", "Drive", -24.0, 48.0, 0.0, Kind::Db),
        ParamDesc::new("ceiling", "Ceiling", -48.0, 0.0, 0.0, Kind::Db),
        ParamDesc::new("shape", "Shape", 0.0, 100.0, 50.0, Kind::Percent).steps(101),
        ParamDesc::new("character", "Character", 0.0, 100.0, 50.0, Kind::Percent).steps(101),
        ParamDesc::choice("aa", "Anti-Alias", AA_LABELS, 0),
        ParamDesc::choice("oversampling", "Oversampling", OS_LABELS, 0),
    ]
});

/// Index of an algorithm label in `ENGINES`.
pub fn engine_index(label: &str) -> Option<usize> {
    ENGINES.iter().position(|e| e.0 == label)
}

const FADE_MS: f32 = 10.0;
const DIP_MS: f32 = 5.0;
const SMOOTH_MS: f32 = 5.0;
/// Settings move in steps this long while they glide.
const CHUNK: usize = 32;
/// Room for the slowest algorithm at 64x, in host samples.
const MAX_PAD: usize = 1024;

/// A delay line of up to `len` samples (the plugin's dry paths use it too).
#[derive(Default)]
pub struct Delay {
    buf: Vec<f32>,
    pos: usize,
}

impl Delay {
    pub fn alloc(&mut self, len: usize) {
        self.buf = vec![0.0; len + 1];
        self.pos = 0;
    }

    pub fn clear(&mut self) {
        self.buf.fill(0.0);
    }

    #[inline]
    pub fn push(&mut self, x: f32, d: usize) -> f32 {
        let n = self.buf.len();
        if d == 0 || n == 0 {
            return x;
        }
        self.buf[self.pos] = x;
        let y = self.buf[(self.pos + n - d.min(n - 1)) % n];
        self.pos = (self.pos + 1) % n;
        y
    }

    /// True when every ring element equals the first; its position is invisible when uniform.
    pub fn uniform(&self) -> bool {
        self.buf.first().is_none_or(|f| self.buf.iter().all(|v| v.to_bits() == f.to_bits()))
    }

    /// Block version of `push`: processes a block of samples.
    pub fn run(&mut self, x: &mut [f32], d: usize) {
        let n = self.buf.len();
        if d == 0 || n == 0 {
            return;
        }
        let d = d.min(n - 1);
        if d == 0 {
            // n == 1: push writes each sample to the only slot and returns it.
            if let Some(&last) = x.last() {
                self.buf[0] = last;
            }
            return;
        }
        let mut at = 0;
        let mut w = self.pos;
        let mut r = (w + n - d) % n;
        let mut tmp = [0.0f32; 64];
        while at < x.len() {
            let k = (x.len() - at).min(d).min(64).min(n - w).min(n - r);
            tmp[..k].copy_from_slice(&self.buf[r..r + k]);
            self.buf[w..w + k].copy_from_slice(&x[at..at + k]);
            x[at..at + k].copy_from_slice(&tmp[..k]);
            at += k;
            w += k;
            if w == n {
                w = 0;
            }
            r += k;
            if r == n {
                r = 0;
            }
        }
        self.pos = w;
    }
}

/// Returns true if a further smoother step would not change any bit of `cur`.
#[inline]
pub fn steady(cur: f32, target: f32, smooth: f32) -> bool {
    (cur + (target - cur) * smooth).to_bits() == cur.to_bits()
}

/// Block peak detection with 16 lanes. Returns the maximum absolute value.
/// `max` ignores NaN and does not depend on the order; zero is +0.0 as before.
#[inline]
pub fn peak(x: &[f32]) -> f32 {
    let (chunks, rest) = x.as_chunks::<16>();
    let mut lanes = [0.0f32; 16];
    for c in chunks {
        for (a, v) in lanes.iter_mut().zip(c) {
            *a = a.max(v.abs());
        }
    }
    lanes.iter().chain(rest).fold(0.0, |m, v| m.max(v.abs()))
}

#[cfg(test)]
mod delay_tests {
    use super::*;

    fn plain_peak(x: &[f32]) -> f32 {
        let mut m = 0.0f32;
        for &v in x {
            m = m.max(v.abs());
        }
        m
    }

    #[test]
    fn delay_run_matches_push() {
        let blocks = [0usize, 1, 7, 64, 512, 1, 7, 64, 0, 512, 3];
        let total: usize = blocks.iter().sum();
        let data: Vec<f32> = (0..total)
            .map(|i| if i % 13 == 0 { -0.0 } else { ((i * 37) % 101) as f32 / 50.0 - 1.0 })
            .collect();
        for alloc in [63usize, 64, 127] {
            let ring = alloc + 1;
            for d in [0usize, 1, 32, 63, ring / 2, ring - 1, ring, ring + 37] {
                let mut a = Delay::default();
                let mut b = Delay::default();
                a.alloc(alloc);
                b.alloc(alloc);
                let mut at = 0;
                for &len in &blocks {
                    let mut xa = data[at..at + len].to_vec();
                    let mut xb = xa.clone();
                    for v in &mut xa {
                        *v = a.push(*v, d);
                    }
                    b.run(&mut xb, d);
                    for (i, (a, b)) in xa.iter().zip(&xb).enumerate() {
                        assert_eq!(
                            a.to_bits(),
                            b.to_bits(),
                            "alloc {alloc} d {d} block {len} at {at} sample {i}"
                        );
                    }
                    at += len;
                }
                assert_eq!(a.pos, b.pos, "alloc {alloc} d {d} pos");
                for (i, (x, y)) in a.buf.iter().zip(&b.buf).enumerate() {
                    assert_eq!(x.to_bits(), y.to_bits(), "alloc {alloc} d {d} buf {i}");
                }
            }
        }
    }

    #[test]
    fn uniform_rejects_one_changed_bit() {
        let mut d = Delay::default();
        d.alloc(64);
        assert!(d.uniform());
        d.buf[0] = f32::from_bits(1);
        assert!(!d.uniform());
    }

    #[test]
    fn steady_matches_smoother() {
        assert!(steady(1.0, 1.0, 0.5));
        assert!(steady(1.0, 2.0, 0.0));
        assert!(!steady(1.0, 2.0, 0.5));
        // A nonzero step that rounds away must count as steady.
        assert!(steady(1.0, 1.0 + f32::EPSILON, 0.5));
        let smooth = 1.0f32 - (-1.0f32 / (0.005f32 * 48_000.0f32)).exp();
        let (mut cur, target) = (0.0f32, 1.0f32);
        let mut steps = 0;
        while !steady(cur, target, smooth) {
            cur += (target - cur) * smooth;
            steps += 1;
            assert!(steps < 1_000_000, "glide did not stop");
        }
        assert_eq!((cur + (target - cur) * smooth).to_bits(), cur.to_bits());
        assert!(steps > 100);
    }

    #[test]
    fn peak_matches_per_sample_bits() {
        let mut x: Vec<f32> = (0..200).map(|i| (i as f32 * 0.37).sin() * (1.0 + (i % 7) as f32)).collect();
        x[0] = -0.0;
        x[15] = -0.0;
        x[16] = 0.0;
        x[17] = f32::NAN;
        x[31] = f32::NAN;
        x[63] = f32::NEG_INFINITY;
        assert_eq!(plain_peak(&x).to_bits(), peak(&x).to_bits());
        for len in 0..=40 {
            let x: Vec<f32> = (0..len)
                .map(|i| if i % 3 == 0 { f32::NAN } else { (i as f32 - 10.0) * 0.25 })
                .collect();
            assert_eq!(plain_peak(&x).to_bits(), peak(&x).to_bits(), "len {len}");
        }
        assert_eq!(peak(&[-0.0f32; 20]).to_bits(), 0.0f32.to_bits());
        assert_eq!(peak(&[f32::NAN; 17]).to_bits(), plain_peak(&[f32::NAN; 17]).to_bits());
    }
}

/// Settings steps that fall in the next `n` samples when the stream is `phase` samples into a chunk.
fn grid_steps(phase: usize, n: usize) -> usize {
    (phase + n).div_ceil(CHUNK) - phase.div_ceil(CHUNK)
}

pub struct Clipper {
    engines: Vec<Box<dyn ClipEngine>>,
    lat: Vec<usize>,
    pads: Vec<[Delay; 2]>,
    max_lat: usize,
    /// Section latency for every (aa, os) quality, measured in `prepare`.
    lat_at: [[usize; OS_LABELS.len()]; AA_LABELS.len()],
    fallback: usize,
    zero: bool,
    algo: usize,
    active: usize,
    prev: Option<usize>,
    fade: f32,
    fade_step: f32,
    /// Quality asked for (aa, os) and in force; a change dips the output while it is applied.
    quality: (usize, usize),
    applied: (usize, usize),
    dip: f32,
    dip_step: f32,
    drive: f32,
    drive_target: f32,
    /// Ceiling (linear), shape, character: current and target.
    set_now: [f32; 3],
    set_to: [f32; 3],
    smooth: f32,
    chunk_smooth: f32,
    /// Samples since the last reset, modulo `CHUNK`: where the stream sits on the chunk grid.
    phase: usize,
    scratch: [Vec<f32>; 2],
    /// The driven input delayed by the latency, and its block: the reduction is taken against the input the output came from.
    red_in: [Delay; 2],
    red_buf: [Vec<f32>; 2],
    meters: Meters,
    view: [f32; 4],
}

impl Default for Clipper {
    fn default() -> Self {
        Self::with(ENGINES)
    }
}

impl Clipper {
    /// A clipper over `list` (algorithm parameter indexes it).
    pub fn with(list: &[(&str, Factory)]) -> Self {
        let engines: Vec<Box<dyn ClipEngine>> = list.iter().map(|e| (e.1)()).collect();
        let n = engines.len();
        let mut c = Self {
            engines,
            lat: vec![0; n],
            pads: (0..n).map(|_| Default::default()).collect(),
            max_lat: 0,
            lat_at: Default::default(),
            fallback: list.iter().position(|e| e.0 == ZERO_FALLBACK).unwrap_or(0),
            zero: false,
            algo: 0,
            active: 0,
            prev: None,
            fade: 0.0,
            fade_step: 1.0,
            quality: (0, 0),
            applied: (usize::MAX, 0),
            dip: 1.0,
            dip_step: 1.0,
            drive: 1.0,
            drive_target: 1.0,
            set_now: [1.0, 0.5, 0.5],
            set_to: [1.0, 0.5, 0.5],
            smooth: 1.0,
            chunk_smooth: 1.0,
            phase: 0,
            scratch: Default::default(),
            red_in: Default::default(),
            red_buf: Default::default(),
            meters: Meters::default(),
            view: [0.0, 0.0, -200.0, -200.0],
        };
        for (i, d) in PARAMS.iter().enumerate() {
            c.set_param(i, d.default);
        }
        c
    }

    /// The dry path's twin: every engine with a straight-line curve.
    pub fn set_twin(&mut self, on: bool) {
        for e in &mut self.engines {
            e.set_twin(on);
        }
    }

    /// A drawn curve in place of every algorithm's own, or `None`.
    pub fn set_custom(&mut self, points: Option<&[f32; CURVE_POINTS]>) {
        for e in &mut self.engines {
            e.set_custom(points.map(|p| &p[..]));
        }
    }

    /// Quality in force for the current mode: Zero Latency runs adaptive ADAA at 1x.
    fn effective(&self) -> (usize, usize) {
        if self.zero { (1, 0) } else { self.quality }
    }

    fn apply_quality(&mut self) {
        let q = self.effective();
        for (e, eng) in self.engines.iter_mut().enumerate() {
            eng.set_quality(q.0, q.1);
            self.lat[e] = eng.latency();
            for d in &mut self.pads[e] {
                d.buf.fill(0.0);
            }
        }
        for d in &mut self.red_in {
            d.clear();
        }
        self.max_lat = self.lat.iter().copied().max().unwrap_or(0).min(MAX_PAD);
        self.applied = q;
        self.active = self.wanted();
        self.prev = None;
    }

    /// The latency once a pending quality or Zero Latency change is applied; `latency` is the one in force.
    pub fn latency_at(&self, zero: bool) -> usize {
        let (aa, os) = self.quality;
        if zero { 0 } else { self.lat_at.get(aa).and_then(|r| r.get(os)).copied().unwrap_or(self.max_lat) }
    }

    /// The latency the next block runs with: a pending quality applies at its start once the fade has reached silence.
    pub fn latency_next(&self) -> usize {
        if self.applied != self.effective() && self.dip <= 0.0 { self.latency_at(self.zero) } else { self.pad_to() }
    }

    /// The largest latency any quality setting gives (known after `prepare`).
    pub fn max_latency(&self) -> usize {
        self.lat_at.iter().flatten().copied().max().unwrap_or(0)
    }

    fn wanted(&self) -> usize {
        if self.zero && self.lat[self.algo] > 0 { self.fallback } else { self.algo }
    }

    fn pad_to(&self) -> usize {
        if self.zero { 0 } else { self.max_lat }
    }

    fn apply_settings(&mut self, e: usize) {
        let [c, s, k] = self.set_now;
        self.engines[e].set(c, s, k);
    }

    /// Whether the settings are still more than a rounding step from their targets.
    fn gliding(&self) -> bool {
        (0..3).any(|k| (self.set_to[k] - self.set_now[k]).abs() > 1e-5)
    }

    /// One chunk's glide step toward the targets; none once the settings have arrived.
    fn glide_step(&mut self) {
        if self.gliding() {
            for k in 0..3 {
                self.set_now[k] += (self.set_to[k] - self.set_now[k]) * self.chunk_smooth;
            }
        }
    }

    /// Runs engine `e` and its latency pad over the buffers, gliding settings in chunks.
    fn run_engine(&mut self, e: usize, l: &mut [f32], r: &mut [f32], glide: bool) {
        let pad = self.pad_to().saturating_sub(self.lat[e]);
        if !glide {
            self.apply_settings(e);
            self.engines[e].process(l, r);
        } else {
            // Steps fall on the stream's chunk grid, so a block's steps depend on where it sits, not on its length.
            let saved = self.set_now;
            let n = l.len();
            let head = ((CHUNK - self.phase) % CHUNK).min(n);
            if head > 0 {
                self.apply_settings(e);
                self.engines[e].process(&mut l[..head], &mut r[..head]);
            }
            let mut at = head;
            while at < n {
                self.glide_step();
                let end = (at + CHUNK).min(n);
                self.apply_settings(e);
                self.engines[e].process(&mut l[at..end], &mut r[at..end]);
                at = end;
            }
            // The caller replays this block's steps once, for every engine alike.
            self.set_now = saved;
        }
        if pad > 0 {
            let [pl, pr] = &mut self.pads[e];
            pl.run(l, pad);
            pr.run(r, pad);
        }
    }

    fn start_engine(&mut self, e: usize) {
        self.engines[e].reset();
        for d in &mut self.pads[e] {
            d.buf.fill(0.0);
        }
    }

    pub fn settled(&self) -> bool {
        if self.prev.is_some() || self.active != self.wanted() || self.applied != self.effective() || self.dip != 1.0
            || (0..3).any(|k| (self.set_to[k] - self.set_now[k]).abs() > 1e-5)
            || !steady(self.drive, self.drive_target, self.smooth)
        { return false; }
        if !self.engines[self.active].settled() { return false; }
        self.view[0].to_bits() == 0x8000_0000 && self.view[1].to_bits() == 0x8000_0000
            && self.view[2].to_bits() == (-200.0f32).to_bits() && self.view[3].to_bits() == (-200.0f32).to_bits()
            && self.meters.reduction_db.to_bits() == 0
            && self.meters.band_reduction_db.iter().all(|v| v.to_bits() == 0)
    }

    pub fn rings_settled(&self) -> bool {
        let e = self.active;
        if !self.engines[e].rings_settled() { return false; }
        let pad = self.pad_to().saturating_sub(self.lat[e]);
        (pad == 0 || self.pads[e].iter().all(|d| d.uniform())) && self.red_in.iter().all(|d| d.uniform())
    }

    pub fn advance_zero(&mut self, frames: usize) {
        self.phase = (self.phase + frames) % CHUNK;
        let e = self.active;
        self.engines[e].advance_zero(frames);
    }

}

impl Module for Clipper {
    fn params(&self) -> &'static [ParamDesc] {
        &PARAMS
    }

    fn prepare(&mut self, sample_rate: f32, max_block: usize) {
        for eng in &mut self.engines {
            eng.prepare(sample_rate, max_block);
        }
        for p in &mut self.pads {
            for d in p {
                d.alloc(MAX_PAD);
            }
        }
        self.scratch = [vec![0.0; max_block], vec![0.0; max_block]];
        self.red_buf = [vec![0.0; max_block], vec![0.0; max_block]];
        for d in &mut self.red_in {
            d.alloc(MAX_PAD);
        }
        self.fade_step = 1.0 / (FADE_MS * 1e-3 * sample_rate).max(1.0);
        self.dip_step = 1.0 / (DIP_MS * 1e-3 * sample_rate).max(1.0);
        self.smooth = 1.0 - (-1.0 / (SMOOTH_MS * 1e-3 * sample_rate)).exp();
        self.chunk_smooth = 1.0 - (-(CHUNK as f32) / (SMOOTH_MS * 1e-3 * sample_rate)).exp();
        self.phase = 0;
        for (aa, row) in self.lat_at.iter_mut().enumerate() {
            for (os, l) in row.iter_mut().enumerate() {
                *l = self.engines.iter_mut().map(|e| {
                    e.set_quality(aa, os);
                    e.latency()
                }).max().unwrap_or(0).min(MAX_PAD);
            }
        }
        self.apply_quality();
        self.dip = 1.0;
        self.drive = self.drive_target;
        self.set_now = self.set_to;
    }

    fn reset(&mut self) {
        self.phase = 0;
        for e in 0..self.engines.len() {
            self.start_engine(e);
        }
        for d in &mut self.red_in {
            d.clear();
        }
        if self.applied != self.effective() {
            self.apply_quality();
        }
        self.active = self.wanted();
        self.prev = None;
        self.dip = 1.0;
        self.drive = self.drive_target;
        self.set_now = self.set_to;
    }

    fn set_param(&mut self, index: usize, value: f32) {
        let Some(d) = PARAMS.get(index) else { return };
        let v = value.clamp(d.min, d.max);
        match index {
            index::ALGORITHM => self.algo = (v.round() as usize).min(self.engines.len() - 1),
            index::DRIVE => self.drive_target = 10f32.powf(v / 20.0),
            index::CEILING => self.set_to[0] = 10f32.powf(v / 20.0),
            index::SHAPE => self.set_to[1] = v / 100.0,
            index::CHARACTER => self.set_to[2] = v / 100.0,
            index::AA => self.quality.0 = v.round() as usize,
            index::OS => self.quality.1 = v.round() as usize,
            _ => {}
        }
    }

    fn latency(&self) -> usize {
        self.pad_to()
    }

    fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len().min(right.len()).min(self.scratch[0].len());
        let (left, right) = (&mut left[..n], &mut right[..n]);
        if self.applied != self.effective() && self.dip <= 0.0 {
            self.apply_quality();
        }
        let mut pin = [0.0f32; 2];
        // Drive smoothing: use steady to run in blocks when the gain is constant
        if steady(self.drive, self.drive_target, self.smooth) {
            // Gain is steady: apply constant gain and compute peak in one pass
            let gain = self.drive;
            for i in 0..n {
                left[i] *= gain;
                right[i] *= gain;
            }
            pin[0] = peak(left);
            pin[1] = peak(right);
        } else {
            // Gain is gliding: per-sample smoothing and peak
            for i in 0..n {
                self.drive += (self.drive_target - self.drive) * self.smooth;
                left[i] *= self.drive;
                right[i] *= self.drive;
                pin[0] = pin[0].max(left[i].abs());
                pin[1] = pin[1].max(right[i].abs());
            }
        }

        // The reduction is taken against the input the output came from: the driven input, delayed by the latency.
        let lat = self.latency();
        self.red_buf[0][..n].copy_from_slice(left);
        self.red_buf[1][..n].copy_from_slice(right);
        for c in 0..2 {
            self.red_in[c].run(&mut self.red_buf[c][..n], lat);
        }
        let red_in = [peak(&self.red_buf[0][..n]), peak(&self.red_buf[1][..n])];

        let want = self.wanted();
        if self.prev.is_none() && want != self.active {
            self.prev = Some(self.active);
            self.active = want;
            self.start_engine(want);
            self.fade = 0.0;
        }
        let glide = self.gliding();

        if let Some(p) = self.prev {
            let [sl, sr] = &mut self.scratch;
            sl[..n].copy_from_slice(left);
            sr[..n].copy_from_slice(right);
            let (mut a, mut b) = (std::mem::take(&mut self.scratch[0]), std::mem::take(&mut self.scratch[1]));
            self.run_engine(p, &mut a[..n], &mut b[..n], glide);
            self.run_engine(self.active, left, right, glide);
            for i in 0..n {
                self.fade = (self.fade + self.fade_step).min(1.0);
                left[i] = a[i] + (left[i] - a[i]) * self.fade;
                right[i] = b[i] + (right[i] - b[i]) * self.fade;
            }
            self.scratch = [a, b];
            if self.fade >= 1.0 {
                self.prev = None;
            }
        } else {
            self.run_engine(self.active, left, right, glide);
        }
        if glide {
            for _ in 0..grid_steps(self.phase, n) {
                self.glide_step();
            }
        }
        self.phase = (self.phase + n) % CHUNK;
        // Quality changes dip the output while the engines are reconfigured.
        let dip_to = if self.applied != self.effective() { 0.0 } else { 1.0 };
        if self.dip != dip_to || self.dip < 1.0 {
            for i in 0..n {
                self.dip = if self.dip < dip_to { (self.dip + self.dip_step).min(1.0) } else { (self.dip - self.dip_step).max(dip_to) };
                left[i] *= self.dip;
                right[i] *= self.dip;
            }
        }

        // Output peak detection using block peak
        let pout = [peak(left), peak(right)];
        let db = |v: f32| if v > 1e-9 { 20.0 * v.log10() } else { -200.0 };
        let red = |c: usize| if red_in[c] > 1e-6 { (db(red_in[c]) - db(pout[c])).max(0.0) } else { 0.0 };
        let (rl, rr) = (red(0), red(1));
        self.meters = Meters { reduction_db: rl.max(rr), ..Meters::default() };
        self.view = [-rl, -rr, db(pin[0]), db(pin[1])];
    }

    fn meters(&self) -> Meters {
        self.meters
    }

    fn set_zero_latency(&mut self, on: bool) {
        if self.zero != on {
            self.zero = on;
            self.apply_quality();
        }
    }

    /// Slots: gain change dB (left, right; negative while clipping), driven input peak dB (left, right).
    fn view(&self, out: &mut [f32]) -> usize {
        let n = out.len().min(4);
        out[..n].copy_from_slice(&self.view[..n]);
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Magnet and Volt rise towards the ceiling: a sine 6 dB over a 0 dBFS ceiling comes out within
    /// 1.5 dB of it at every Shape (it used to level off 3 to 5 dB under), and never far above it.
    #[test]
    fn magnet_and_volt_reach_the_ceiling() {
        for name in ["Magnet", "Volt"] {
            for shape in [0.0f32, 0.5, 1.0] {
                let mut e = (ENGINES.iter().find(|e| e.0 == name).expect(name).1)();
                e.prepare(48_000.0, 512);
                e.set(1.0, shape, 0.0);
                let n = 48_000;
                let mut l: Vec<f32> = (0..n).map(|i| 2.0 * (std::f32::consts::TAU * 200.0 * i as f32 / 48_000.0).sin()).collect();
                let mut r = l.clone();
                for (a, b) in l.chunks_mut(512).zip(r.chunks_mut(512)) {
                    e.process(a, b);
                }
                let peak = l[n / 2..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
                let db = 20.0 * peak.log10();
                assert!((-1.5..=0.3).contains(&db), "{name} shape {shape}: peak {db:.2} dB");
            }
        }
    }

    fn sine(n: usize, amp: f32) -> Vec<f32> {
        (0..n).map(|t| amp * (t as f32 * 0.05).sin()).collect()
    }

    fn with_engine(label: &str) -> Clipper {
        let mut c = Clipper::default();
        c.set_param(index::ALGORITHM, engine_index(label).expect(label) as f32);
        c
    }

    fn run(c: &mut Clipper, x: &[f32]) -> Vec<f32> {
        let (mut l, mut r) = (x.to_vec(), x.to_vec());
        for k in (0..x.len()).step_by(256) {
            let e = (k + 256).min(x.len());
            c.process(&mut l[k..e], &mut r[k..e]);
        }
        l
    }

    #[test]
    fn every_algorithm_at_every_quality_passes_the_contract() {
        for (_, make) in ENGINES.iter().chain(OUTPUT_ENGINES) {
            for (aa, os) in [(0, 0), (1, 0), (2, 0), (0, 1), (1, 3), (2, 5)] {
                let make = move || -> Box<dyn ClipEngine> {
                    let mut e = make();
                    e.set_quality(aa, os);
                    e
                };
                clip_api::bench::assert_contract(&make);
            }
        }
    }

    /// Ceiling-safe algorithms stay under the ceiling with no ADAA at every drive and corner (the
    /// ADAA methods may overshoot by design; the output ceiling catches that).
    #[test]
    fn clamped_algorithms_hold_the_ceiling() {
        let mut seed = 1u32;
        let mut signals: Vec<Vec<f32>> = [60.0f32, 1_000.0, 7_000.0, 15_000.0]
            .iter()
            .map(|hz| (0..9_600).map(|t| 0.5 * (std::f32::consts::TAU * hz * t as f32 / 48_000.0).sin()).collect())
            .collect();
        signals.push(
            (0..9_600)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    0.5 * ((seed >> 8) as f32 / (1u32 << 23) as f32 - 1.0)
                })
                .collect(),
        );
        let mut worst = Vec::new();
        for (label, make) in ENGINES.iter().filter(|e| ["Ember", "Magnet", "Volt"].contains(&e.0)) {
            for (shape, character) in [(0.0, 0.0), (1.0, 1.0), (0.5, 0.5)] {
                for drive_db in [0.0f32, 6.0, 12.0, 24.0] {
                    let g = 10f32.powf(drive_db / 20.0);
                    let mut e = make();
                    e.prepare(48_000.0, 512);
                    e.set_quality(0, 0);
                    e.set(0.25, shape, character);
                    for x in &signals {
                        e.reset();
                        let x: Vec<f32> = x.iter().map(|v| v * g).collect();
                        let y = clip_api::bench::run(e.as_mut(), &x, &[512]);
                        let peak = y.iter().fold(0.0f32, |m, v| m.max(v.abs())) / 0.25;
                        if peak > 1.0 + 1e-4 {
                            worst.push(format!("{label} {shape}/{character} +{drive_db} dB: {peak:.4}x"));
                        }
                    }
                }
            }
        }
        assert!(worst.is_empty(), "over the ceiling:\n{}", worst.join("\n"));
    }

    #[test]
    fn below_the_ceiling_it_matches_its_twin() {
        for (a, (label, _)) in ENGINES.iter().enumerate() {
            for (aa, os) in [(0.0, 0.0), (1.0, 2.0), (2.0, 1.0)] {
                let mk = |twin: bool| {
                    let mut c = Clipper::default();
                    c.set_param(index::ALGORITHM, a as f32);
                    c.set_param(index::AA, aa);
                    c.set_param(index::OS, os);
                    c.set_twin(twin);
                    c.prepare(48_000.0, 256);
                    c
                };
                let x = sine(4096, 0.05);
                let (p, q) = (run(&mut mk(false), &x), run(&mut mk(true), &x));
                let err = p.iter().zip(&q).skip(1024).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
                assert!(err < 2e-4, "{label} aa {aa} os {os}: {err}");
            }
        }
    }

    #[test]
    fn quality_change_moves_latency_after_a_dip_without_clicks() {
        let mut c = with_engine("Flint");
        c.prepare(48_000.0, 256);
        let base = c.latency();
        c.set_param(index::OS, 3.0);
        let x = sine(256 * 40, 0.3);
        let (mut l, mut r) = (x.clone(), x.clone());
        let mut prev = 0.0f32;
        for k in (0..x.len()).step_by(256) {
            c.process(&mut l[k..k + 256], &mut r[k..k + 256]);
            for v in &l[k..k + 256] {
                assert!((v - prev).abs() < 0.1, "click");
                prev = *v;
            }
        }
        assert!(c.latency() > base, "{base} -> {}", c.latency());
        c.set_zero_latency(true);
        assert_eq!(c.latency(), 0);
    }

    #[test]
    fn drawn_curve_replaces_the_algorithm_curve() {
        let mut c = with_engine("Honey");
        c.set_param(index::AA, 2.0);
        c.set_param(index::CEILING, -6.0);
        c.prepare(48_000.0, 256);
        let pts = [0.4f32; CURVE_POINTS];
        c.set_custom(Some(&pts));
        let y = run(&mut c, &vec![1.5f32; 512]);
        assert!((y[511] - 0.4 * 10f32.powf(-6.0 / 20.0)).abs() < 1e-3, "{}", y[511]);
        c.set_custom(None);
        let y = run(&mut c, &vec![1.5f32; 512]);
        assert!(y[511] > 0.45, "{}", y[511]);
    }

    #[test]
    fn drawn_curve_takes_shape_and_character_out_of_play() {
        for (a, (label, _)) in ENGINES.iter().enumerate() {
            let run = |shape: f32, character: f32| {
                let mut c = Clipper::default();
                c.set_param(index::ALGORITHM, a as f32);
                c.set_param(index::SHAPE, shape);
                c.set_param(index::CHARACTER, character);
                c.prepare(48_000.0, 256);
                c.set_custom(Some(&[0.6; CURVE_POINTS]));
                run(&mut c, &sine(4096, 1.5))
            };
            let (p, q) = (run(0.0, 0.0), run(100.0, 100.0));
            let diff = p.iter().zip(&q).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(diff < 1e-6, "{label}: Shape/Character still act with a drawn curve ({diff})");
        }
    }

    #[test]
    fn moving_settings_and_algorithm_stay_bounded() {
        let mut c = Clipper::default();
        c.prepare(48_000.0, 256);
        let x = sine(256 * 200, 0.5);
        for k in 0..200 {
            c.set_param(index::ALGORITHM, (k / 20) as f32);
            c.set_param(index::CEILING, -((k % 13) as f32));
            c.set_param(index::DRIVE, (k % 25) as f32);
            let mut l = x[k * 256..(k + 1) * 256].to_vec();
            let mut r = l.clone();
            c.process(&mut l, &mut r);
            assert!(l.iter().all(|v| v.is_finite() && v.abs() <= 2.0));
        }
    }
    #[test]
    fn settled_and_rings_reject_every_changed_state_bit() {
        let mut c = with_engine("Honey");
        c.prepare(48_000.0, 512);
        let (mut l, mut r) = (vec![0.0f32; 512], vec![0.0f32; 512]);
        c.process(&mut l, &mut r);
        assert!(c.settled() && c.rings_settled());
        macro_rules! flip {
            ($f:expr, $bit:expr) => {{
                $f = f32::from_bits($f.to_bits() ^ (1u32 << $bit));
                assert!(!(c.settled() && c.rings_settled()), "{}", stringify!($f));
                $f = f32::from_bits($f.to_bits() ^ (1u32 << $bit));
                assert!(c.settled() && c.rings_settled());
            }};
        }
        if c.pad_to() > c.lat[c.active] {
            flip!(c.pads[c.active][0].buf[0], 0);
        }
        flip!(c.view[0], 0);
        flip!(c.meters.reduction_db, 0);
        flip!(c.drive, 20);
        flip!(c.drive_target, 20);
        flip!(c.set_to[0], 20);
        flip!(c.dip, 20);
        c.prev = Some(c.active);
        assert!(!c.settled());
        c.prev = None;
        assert!(c.settled());
    }

    /// Noise bursts at -30 dBFS never clip, so no block may read reduction. A burst that starts late in a
    /// block used to read against the quiet input of the block the delayed output still held (up to 170 dB).
    #[test]
    fn quiet_bursts_at_their_onsets_read_no_reduction() {
        let mut c = Clipper::default();
        c.prepare(48_000.0, 512);
        let (mut l, mut r) = (vec![0.0f32; 512], vec![0.0f32; 512]);
        let amp = 10f32.powf(-30.0 / 20.0);
        let mut seed = 7u32;
        let mut noise = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / 8_388_608.0 - 1.0
        };
        let (mut on, mut next, mut sample) = (true, 2000usize, 0usize);
        let mut worst = 0.0f32;
        for _ in 0..375 {
            for v in l.iter_mut().chain(r.iter_mut()) {
                if sample >= next {
                    on = !on;
                    let len = 200 + (noise().abs() * 1800.0) as usize;
                    let gap = 300 + (noise().abs() * 2700.0) as usize;
                    next = sample + if on { len } else { gap };
                }
                *v = if on { amp * noise() } else { 0.0 };
                sample += 1;
            }
            c.process(&mut l, &mut r);
            worst = worst.max(c.meters().reduction_db);
        }
        assert!(c.latency() > 0 && worst < 1.0, "latency {} reduction {worst:.2} dB", c.latency());
    }
}
