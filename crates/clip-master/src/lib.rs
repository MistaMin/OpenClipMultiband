//! Stereo-linked, look-ahead final clipper.
mod filters;

use clip_api::ClipEngine;
use filters::{INNER, OUTER, TOP};

type Factory = fn() -> Box<dyn ClipEngine>;

pub const ENGINES: &[(&str, Factory)] = &[("Master 8x", || Box::new(Master::new()))];

const TILE: usize = 64;
const GAIN_TAPS: usize = 5;
const FORECAST_DELAY: usize = 16 + GAIN_TAPS - 1;

// Keep the previous FIR support at the front. Each MAC loop below then runs over
// contiguous time samples, including when a caller splits a tile at any point.
struct Window<const CAP: usize> {
    samples: [f32; CAP],
}
impl<const CAP: usize> Default for Window<CAP> {
    fn default() -> Self {
        Self {
            samples: [0.0; CAP],
        }
    }
}
impl<const CAP: usize> Window<CAP> {
    fn put(&mut self, history: usize, x: &[f32]) {
        self.samples[history..history + x.len()].copy_from_slice(x);
    }
    fn finish(&mut self, history: usize, n: usize) {
        self.samples.copy_within(n..n + history, 0);
    }
    fn zero_history(&self, history: usize) -> bool {
        self.samples[..history].iter().all(|v| v.to_bits() == 0)
    }
}

/// Neighbouring outputs computed side by side.
const LANES: usize = 32;

/// `acc[j] = (x[a - i + j] + x[b + i + j]).mul_add(taps[i], acc[j])` for every tap in order.
/// `x` starts at the lowest sample any tap reads.
#[inline(always)]
fn pairs<const M: usize>(acc: &mut [f32; LANES], x: &[f32], taps: &[f32; M], a: usize, b: usize) {
    for (i, &h) in taps.iter().enumerate() {
        let lo = &x[a - i..a - i + LANES];
        let hi = &x[b + i..b + i + LANES];
        for j in 0..LANES {
            acc[j] = (lo[j] + hi[j]).mul_add(h, acc[j]);
        }
    }
}

#[inline(never)]
fn pairs_out<const M: usize>(
    acc: &mut [f32; LANES],
    x: &[f32],
    taps: &[f32; M],
    a: usize,
    b: usize,
) {
    pairs(acc, x, taps, a, b);
}

macro_rules! interpolate_impl {
    ($self:ident, $x:ident, $out:ident, $taps:ident, $m:ident) => {{
        let n = $x.len();
        $self.put(2 * $m, $x);
        let a = &$self.samples;

        for (k, out) in $out[..2 * n].chunks_mut(2 * LANES).enumerate() {
            let k = k * LANES;
            let mut mids = [0.0; LANES];
            pairs(&mut mids, &a[k + 1..k + 2 * $m + LANES], $taps, $m - 1, $m);
            for ((pair, &even), &odd) in out
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(&a[$m + k..])
                .zip(&mids)
            {
                pair.copy_from_slice(&[even, odd]);
            }
        }
        $self.finish(2 * $m, n);
    }};
}

macro_rules! apply_impl {
    ($self:ident, $x:ident, $out:ident, $centre:ident, $even:ident, $odd:ident, $m:ident, $pair:ident) => {{
        let m = $m;
        let n = $out.len();
        for ((pair, e), o) in $x
            .as_chunks::<2>()
            .0
            .iter()
            .zip(&mut $self.even.samples[2 * m..])
            .zip(&mut $self.odd.samples[2 * m..])
        {
            *e = pair[0];
            *o = pair[1];
        }

        for (k, out) in $out.chunks_mut(LANES).enumerate() {
            let k = k * LANES;
            let ewin = &$self.even.samples[k..k + 2 * m + LANES];
            let owin = &$self.odd.samples[k..k + 2 * m + LANES];
            let mut y = [0.0f32; LANES];
            let cwin = &ewin[m..m + LANES];
            for j in 0..LANES {
                y[j] = $centre * cwin[j];
            }
            $pair(&mut y, ewin, $even, m - 1, m + 1);
            $pair(&mut y, owin, $odd, m - 1, m);
            for (o, &v) in out.iter_mut().zip(&y) {
                *o = v;
            }
        }
        $self.even.finish(2 * m, n);
        $self.odd.finish(2 * m, n);
    }};
}

macro_rules! detect_impl {
    ($self:ident, $x:ident, $peak:ident, $last:ident) => {{
        let n = $peak.len();
        for c in 0..TILE / LANES {
            let k = c * LANES;
            if k >= n {
                break;
            }
            let peak = &mut $peak[k..(k + LANES).min(n)];
            let x = &$x[k..k + LANES + 31];
            let (mut sum, mut diff, mut half) = ([0.0f32; LANES], [0.0f32; LANES], [0.0f32; LANES]);
            for i in 0..16 {
                let a: &[f32; LANES] = x[i..i + LANES].try_into().unwrap();
                let b: &[f32; LANES] = x[31 - i..31 - i + LANES].try_into().unwrap();
                for j in 0..LANES {
                    let pair = a[j] + b[j];
                    sum[j] = pair.mul_add($self.sum[i], sum[j]);
                    diff[j] = (a[j] - b[j]).mul_add($self.diff[i], diff[j]);
                    half[j] = pair.mul_add($self.half[i], half[j]);
                }
            }
            let on: &[f32; LANES + 1] = x[15..16 + LANES].try_into().unwrap();
            let mut before = *$last;
            for (j, p) in peak.iter_mut().enumerate() {
                let q = sum[j] + diff[j];
                let tq = sum[j] - diff[j];
                let (a, b, next) = (on[j], half[j], on[j + 1]);
                let c = q.abs() > a.abs();
                let (mid, left, right) = (pick(c, q, a), pick(c, a, before), pick(c, b, q));
                let c = b.abs() > mid.abs();
                let (mid, left, right) =
                    (pick(c, b, mid), pick(c, q, left), pick(c, tq, right));
                let c = tq.abs() > mid.abs();
                let (mid, left, right) = (
                    pick(c, tq, mid),
                    pick(c, b, left),
                    pick(c, next, right),
                );
                // A parabola through three signed samples estimates the extremum between grid points.
                let mag = mid.abs();
                let curve = (2.0 * mid - left - right).abs();
                let slope = (right - left).abs().min(curve);
                let refined = mag + 0.125 * slope * slope / curve.max(1e-12);
                *p = p.max(refined);
                before = tq;
            }
            *$last = before;
        }
    }};
}

macro_rules! render_impl {
    ($self:ident, $x:ident, $ctrl:ident, $bank:ident, $probe:ident, $peak:ident, $interp:ident, $apply:ident, $detect:ident, $mean:ident) => {{
        let n = $x.len();
        for v in $x.iter_mut() {
            *v = if v.abs() >= 1e-24 {
                v.clamp(-1e20, 1e20)
            } else {
                0.0
            };
        }
        let mut x2 = [0.0; TILE * 2];
        let x2 = &mut x2[..n * 2];
        let mut x4 = [0.0; TILE * 4];
        let x4 = &mut x4[..n * 4];
        $self.up.$interp($x, x2, &OUTER);
        $self.inner_up.$interp(x2, x4, &INNER);
        let mut x8 = [0.0; TILE * 8];
        let x8 = &mut x8[..8 * n];
        $self.top_up.$interp(
            x4,
            &mut $self.intervals.samples[9..9 + 8 * n],
            &TOP,
        );
        // Read the centred tangent eight oversampled ticks behind the input.
        let v = &$self.intervals.samples;
        for (i, (out, &ctl)) in x8.as_chunks_mut::<8>().0.iter_mut().zip($ctrl).enumerate() {
            for (j, a) in out.iter_mut().enumerate() {
                let k = 8 * i + j;
                let mid = v[k + 1];
                let half = 0.25 * (v[k + 2] - v[k]).abs();
                *a = ctl.$mean(mid, half);
            }
        }
        $self.intervals.finish(9, 8 * n);
        $self.top_down.$apply(x8, x4, 0.5, &[], &TOP.map(|h| 0.5 * h));
        $self.inner_down.$apply(x4, x2, 0.5, &[], &INNER.map(|h| 0.5 * h));
        $self.down.$apply(
            x2,
            &mut $self.audio.samples[31..31 + n],
            $bank.centre,
            &$bank.even,
            &$bank.odd,
        );
        $probe.$detect(&$self.audio.samples, $peak, &mut $self.last_quarter);
        let emit = 31 - FORECAST_DELAY;
        $x.copy_from_slice(&$self.audio.samples[emit..emit + n]);
        $self.audio.finish(31, n);
    }};
}

macro_rules! primitive_impl {
    ($self:ident, $x:ident) => {{
        let ceiling = $self.ceiling as f64;
        let width = $self.width as f64;
        let k = ceiling - width;
        let span = 2.0 * width;
        let a = $x.abs();
        let core = a.min(k);
        let d = (a - k).clamp(0.0, span);
        let t = d * $self.inv_span as f64;
        0.5 * core * core
            + k * d
            + d * d * (0.5 + t * t * (-0.25 + 0.1 * t))
            + ceiling * (a - (ceiling + width)).max(0.0)
    }};
}

macro_rules! mean_impl {
    ($self:ident, $mid:ident, $half:ident, $prim:ident, $clip:ident) => {{
        let mid = $mid;
        let half = $half;
        if mid.abs() + half <= $self.ceiling - $self.width {
            return mid;
        }
        if mid.abs() - half >= $self.ceiling + $self.width {
            return $self.ceiling.copysign(mid);
        }
        // Limit cancellation for nearly equal endpoints.
        if half <= 0.002 * $self.width {
            return $self.$clip(mid);
        }
        let (mid, half) = (mid as f64, half as f64);
        (($self.$prim(mid + half) - $self.$prim(mid - half)) / (2.0 * half)) as f32
    }};
}

macro_rules! clip_impl {
    ($self:ident, $x:ident) => {{
        let a = $x.abs();
        let knee = $self.ceiling - $self.width;
        let t = ((a - knee) * $self.inv_span).clamp(0.0, 1.0);
        let transition = t * (1.0 - t * t * (1.0 - 0.5 * t));
        (knee.min(a) + 2.0 * $self.width * transition).copysign($x)
    }};
}

impl<const CAP: usize> Window<CAP> {
    fn interpolate<const M: usize>(&mut self, x: &[f32], out: &mut [f32], taps: &[f32; M]) {
        interpolate_impl!(self, x, out, taps, M);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn interpolate_fma<const M: usize>(
        &mut self,
        x: &[f32],
        out: &mut [f32],
        taps: &[f32; M],
    ) {
        interpolate_impl!(self, x, out, taps, M);
    }
}

#[derive(Default)]
struct Decimator<const CAP: usize> {
    even: Window<CAP>,
    odd: Window<CAP>,
}
impl<const CAP: usize> Decimator<CAP> {
    fn zero_history(&self, history: usize) -> bool {
        self.even.zero_history(history) && self.odd.zero_history(history)
    }
    fn apply<const ME: usize, const MO: usize>(
        &mut self,
        x: &[f32],
        out: &mut [f32],
        centre: f32,
        even: &[f32; ME],
        odd: &[f32; MO],
    ) {
        apply_impl!(self, x, out, centre, even, odd, MO, pairs_out);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn apply_fma<const ME: usize, const MO: usize>(
        &mut self,
        x: &[f32],
        out: &mut [f32],
        centre: f32,
        even: &[f32; ME],
        odd: &[f32; MO],
    ) {
        apply_impl!(self, x, out, centre, even, odd, MO, pairs);
    }
}

// The static knee integrates a cubic smoothstep slope. Its primitive gives an
// exact box mean along the local tangent at each oversampled point.
#[derive(Clone, Copy, Default)]
struct FrameSettings {
    ceiling: f32,
    width: f32,
    inv_span: f32,
    release: f32,
}
impl FrameSettings {
    fn primitive(self, x: f64) -> f64 {
        primitive_impl!(self, x)
    }
    fn mean(self, mid: f32, half: f32) -> f32 {
        mean_impl!(self, mid, half, primitive, clip)
    }
    #[inline]
    fn clip(self, x: f32) -> f32 {
        clip_impl!(self, x)
    }
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn primitive_fma(self, x: f64) -> f64 {
        primitive_impl!(self, x)
    }
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn mean_fma(self, mid: f32, half: f32) -> f32 {
        mean_impl!(self, mid, half, primitive_fma, clip_fma)
    }
    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn clip_fma(self, x: f32) -> f32 {
        clip_impl!(self, x)
    }

}

#[derive(Default)]
struct Channel {
    up: Window<{ TILE + 36 }>,
    inner_up: Window<{ 2 * TILE + 10 }>,
    top_up: Window<{ 4 * TILE + 8 }>,
    top_down: Decimator<{ 4 * TILE + 8 }>,
    inner_down: Decimator<{ 2 * TILE + 10 }>,
    down: Decimator<{ TILE + 36 }>,
    intervals: Window<{ 8 * TILE + 9 }>,
    audio: Window<{ TILE + 31 }>,
    last_quarter: f32,
}

impl Channel {
    fn render(
        &mut self,
        x: &mut [f32],
        ctrl: &[FrameSettings],
        bank: &OutputFilter,
        probe: &PeakDetector,
        peak: &mut [f32],
    ) {
        render_impl!(
            self, x, ctrl, bank, probe, peak, interpolate, apply, detect, mean
        );
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn render_fma(
        &mut self,
        x: &mut [f32],
        ctrl: &[FrameSettings],
        bank: &OutputFilter,
        probe: &PeakDetector,
        peak: &mut [f32],
    ) {
        render_impl!(
            self,
            x,
            ctrl,
            bank,
            probe,
            peak,
            interpolate_fma,
            apply_fma,
            detect_fma,
            mean_fma
        );
    }
}

struct OutputFilter {
    centre: f32,
    even: [f32; 18],
    odd: [f32; 18],
}
impl OutputFilter {
    fn new(h: &[f32; 37]) -> Self {
        Self {
            centre: h[0],
            even: std::array::from_fn(|i| h[2 * i + 2]),
            odd: std::array::from_fn(|i| h[2 * i + 1]),
        }
    }
}

#[inline(always)]
fn pick(c: bool, x: f32, y: f32) -> f32 {
    let m = u32::from(c).wrapping_neg();
    f32::from_bits((x.to_bits() & m) | (y.to_bits() & !m))
}

struct PeakDetector {
    sum: [f32; 16],
    diff: [f32; 16],
    half: [f32; 16],
}
impl PeakDetector {
    fn for_rate(rate: f32) -> Self {
        // At 44.1 kHz the passband approaches Nyquist. Its wider-band phase fit
        // maintains peak accuracy on bright, changing signals.
        if rate < 47_000.0 {
            return Self {
                sum: filters::QUARTER_SUM,
                diff: filters::QUARTER_DIFF,
                half: filters::HALF,
            };
        }
        fn h(t: f64) -> f32 {
            let a = std::f64::consts::PI * t;
            (a.sin() / a * (0.5 + 0.5 * (a / 16.0).cos())) as f32
        }
        Self {
            sum: std::array::from_fn(|i| 0.5 * (h(i as f64 - 15.25) + h(15.75 - i as f64))),
            diff: std::array::from_fn(|i| 0.5 * (h(i as f64 - 15.25) - h(15.75 - i as f64))),
            half: std::array::from_fn(|i| h(i as f64 - 15.5)),
        }
    }
    fn detect(&self, x: &[f32; TILE + 31], peak: &mut [f32], last: &mut f32) {
        detect_impl!(self, x, peak, last);
    }

    #[cfg(target_arch = "x86_64")]
    #[inline(always)]
    fn detect_fma(&self, x: &[f32; TILE + 31], peak: &mut [f32], last: &mut f32) {
        detect_impl!(self, x, peak, last);
    }

}

#[derive(Clone, Copy, PartialEq)]
struct Settings {
    ceiling: f32,
    shape: f32,
    character: f32,
}

struct Master {
    ch: [Channel; 2],
    probe: PeakDetector,
    down: OutputFilter,
    target: Settings,
    current: Settings,
    active: bool,
    rate: f32,
    envelope: f64,
    gain_history: [f64; GAIN_TAPS],
    cursor: usize,
    gain_sum: f64,
    smooth: f32,
}

impl Master {
    fn new() -> Self {
        let target = Settings {
            ceiling: 1.0,
            shape: 0.5,
            character: 0.5,
        };
        Self {
            ch: Default::default(),
            probe: PeakDetector::for_rate(48_000.0),
            down: OutputFilter::new(&filters::AUDIO),
            target,
            current: target,
            active: false,
            rate: 48_000.0,
            envelope: 1.0,
            gain_history: [1.0; GAIN_TAPS],
            cursor: 0,
            gain_sum: GAIN_TAPS as f64,
            smooth: 0.004,
        }
    }
    // Five forecast gain values spread the attack across the look-ahead.
    fn gain(&mut self, peak: f32, c: f32, release: f32) -> f32 {
        let required = (0.996 * c / peak.max(1e-12)).min(1.0);
        self.envelope =
            (required as f64).min(self.envelope + release as f64 * (1.0 - self.envelope));
        self.gain_sum += self.envelope - self.gain_history[self.cursor];
        self.gain_history[self.cursor] = self.envelope;
        self.cursor = (self.cursor + 1) % GAIN_TAPS;
        (self.gain_sum / GAIN_TAPS as f64) as f32
    }
    fn coefficients(&self) -> FrameSettings {
        let c = self.current.ceiling;
        let w = c * (0.035 + 0.40 * self.current.shape);
        let release = 1.0 / (self.rate * (0.008 + 0.072 * self.current.character));
        FrameSettings {
            ceiling: c,
            width: w,
            inv_span: 0.5 / w,
            release,
        }
    }
}

impl Master {
    pub fn settled_inner(&self) -> bool {
        if !self.active
            || (self.current.ceiling.to_bits(), self.current.shape.to_bits(), self.current.character.to_bits())
                != (self.target.ceiling.to_bits(), self.target.shape.to_bits(), self.target.character.to_bits())
        { return false; }
        let release = 1.0 / (self.rate * (0.008 + 0.072 * self.current.character));
        let required = (0.996 * self.current.ceiling / 0.0f32.max(1e-12)).min(1.0) as f64;
        let env = required.min(self.envelope + release as f64 * (1.0 - self.envelope));
        if env.to_bits() != self.envelope.to_bits() { return false; }
        !self.gain_history.iter().any(|v| v.to_bits() != self.envelope.to_bits())
    }

    pub fn rings_settled_inner(&self) -> bool {
        self.ch.iter().all(|ch| {
            ch.up.zero_history(2 * OUTER.len())
                && ch.inner_up.zero_history(2 * INNER.len())
                && ch.top_up.zero_history(2 * TOP.len())
                && ch.top_down.zero_history(2 * TOP.len())
                && ch.inner_down.zero_history(2 * INNER.len())
                && ch.down.zero_history(2 * OUTER.len())
                && ch.intervals.zero_history(9)
                && ch.audio.zero_history(31)
                && ch.last_quarter.to_bits() == 0
        })
    }

    pub fn perturb_settled_inner(&mut self, which: usize) -> bool {
        let bit = |v: &mut f32| *v = f32::from_bits(v.to_bits() ^ 1);
        match which {
            0 => self.active = !self.active,
            1 => self.current.ceiling = f32::from_bits(self.current.ceiling.to_bits() ^ (1 << 20)),
            2 => self.current.shape = f32::from_bits(self.current.shape.to_bits() ^ (1 << 20)),
            3 => self.current.character = f32::from_bits(self.current.character.to_bits() ^ (1 << 20)),
            4 => self.target.ceiling = f32::from_bits(self.target.ceiling.to_bits() ^ (1 << 20)),
            5 => self.envelope = f64::from_bits(self.envelope.to_bits() ^ (1u64 << 40)),
            6 => self.gain_history[0] = f64::from_bits(self.gain_history[0].to_bits() ^ 1),
            7 => bit(&mut self.ch[0].up.samples[0]),
            8 => bit(&mut self.ch[0].inner_up.samples[0]),
            9 => bit(&mut self.ch[0].top_up.samples[0]),
            10 => bit(&mut self.ch[0].top_down.even.samples[0]),
            11 => bit(&mut self.ch[0].top_down.odd.samples[0]),
            12 => bit(&mut self.ch[0].inner_down.even.samples[0]),
            13 => bit(&mut self.ch[0].inner_down.odd.samples[0]),
            14 => bit(&mut self.ch[0].down.even.samples[0]),
            15 => bit(&mut self.ch[0].down.odd.samples[0]),
            16 => bit(&mut self.ch[0].intervals.samples[0]),
            17 => bit(&mut self.ch[0].audio.samples[0]),
            18 => bit(&mut self.ch[0].last_quarter),
            _ => return false,
        }
        true
    }
}

impl ClipEngine for Master {
    fn name(&self) -> &'static str {
        "Master 8x"
    }
    fn prepare(&mut self, rate: f32, _max_block: usize) {
        self.rate = if rate.is_finite() {
            rate.clamp(8000.0, 768000.0)
        } else {
            48_000.0
        };
        self.probe = PeakDetector::for_rate(self.rate);
        self.down = OutputFilter::new(if self.rate < 47_000.0 {
            &filters::NARROW
        } else {
            &filters::AUDIO
        });
        self.smooth = 1.0 - (-1.0 / (self.rate * 0.004)).exp();
        self.reset();
    }
    fn reset(&mut self) {
        self.ch = Default::default();
        self.current = self.target;
        self.active = false;
        self.envelope = 1.0;
        self.gain_history = [1.0; GAIN_TAPS];
        self.cursor = 0;
        self.gain_sum = GAIN_TAPS as f64;
    }
    fn set(&mut self, c: f32, s: f32, k: f32) {
        fn valid(x: f32, lo: f32, hi: f32, old: f32) -> f32 {
            if x.is_nan() {
                old
            } else {
                x.clamp(lo, hi)
            }
        }
        self.target = Settings {
            ceiling: valid(c, 0.01, 1.0, self.target.ceiling),
            shape: valid(s, 0.0, 1.0, self.target.shape),
            character: valid(k, 0.0, 1.0, self.target.character),
        };
        if !self.active {
            self.current = self.target;
        }
    }
    fn latency(&self) -> usize {
        36 + 5 + 2 + 1 + FORECAST_DELAY
    }
    fn settled(&self) -> bool { self.settled_inner() }
    fn rings_settled(&self) -> bool { self.rings_settled_inner() }
    fn perturb_settled(&mut self, which: usize) -> bool { self.perturb_settled_inner(which) }
    fn process(&mut self, l: &mut [f32], r: &mut [f32]) {
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
            // SAFETY: the checks above prove both instructions are present.
            return unsafe { self.process_fma(l, r) };
        }
        self.run::<false>(l, r);
    }
}

impl Master {
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma")]
    unsafe fn process_fma(&mut self, l: &mut [f32], r: &mut [f32]) {
        self.run::<true>(l, r);
    }

    // One fused operation has one correctly rounded result, so the instruction and the
    // plain x86_64 library call give the same bits.
    #[inline(always)]
    fn run<const FMA: bool>(&mut self, l: &mut [f32], r: &mut [f32]) {
        if l.is_empty() || r.is_empty() {
            return;
        }
        self.active = true;
        for (left, right) in l.chunks_mut(TILE).zip(r.chunks_mut(TILE)) {
            let n = left.len().min(right.len());
            let (left, right) = (&mut left[..n], &mut right[..n]);
            let mut controls = [self.coefficients(); TILE];
            if self.current != self.target {
                for control in &mut controls[..n] {
                    fn slew(x: &mut f32, target: f32, alpha: f32) {
                        let next = *x + alpha * (target - *x);
                        *x = if next == *x { target } else { next };
                    }
                    slew(&mut self.current.ceiling, self.target.ceiling, self.smooth);
                    slew(&mut self.current.shape, self.target.shape, self.smooth);
                    slew(
                        &mut self.current.character,
                        self.target.character,
                        self.smooth,
                    );
                    *control = self.coefficients();
                }
            }
            let mut peak = [0.0; TILE];
            if FMA {
                #[cfg(target_arch = "x86_64")]
                {
                    self.ch[0].render_fma(
                        left,
                        &controls,
                        &self.down,
                        &self.probe,
                        &mut peak[..n],
                    );
                    self.ch[1].render_fma(
                        right,
                        &controls,
                        &self.down,
                        &self.probe,
                        &mut peak[..n],
                    );
                }
            } else {
                self.ch[0].render(left, &controls, &self.down, &self.probe, &mut peak[..n]);
                self.ch[1].render(right, &controls, &self.down, &self.probe, &mut peak[..n]);
            }
            for (((l, r), &p), ctl) in left.iter_mut().zip(right).zip(&peak).zip(&controls) {
                let gain = self.gain(p, ctl.ceiling, ctl.release);
                let rail = self.target.ceiling;
                *l = (*l * gain).clamp(-rail, rail);
                *r = (*r * gain).clamp(-rail, rail);
            }
        }
    }
}


#[cfg(test)]
mod lanes_test {
    use super::*;

    fn plain_add_pair(out: &mut [f32], a: &[f32], b: &[f32], tap: f32) {
        for ((y, &x), &z) in out.iter_mut().zip(a).zip(b) {
            *y = (x + z).mul_add(tap, *y);
        }
    }

    fn plain_interpolate<const CAP: usize, const M: usize>(
        w: &mut Window<CAP>,
        x: &[f32],
        out: &mut [f32],
        taps: &[f32; M],
    ) {
        let n = x.len();
        w.put(2 * M, x);
        let a = &w.samples;
        let mut mids = [0.0; 4 * TILE];
        for (i, &h) in taps.iter().enumerate() {
            plain_add_pair(&mut mids[..n], &a[M - i..], &a[M + 1 + i..], h);
        }
        for ((pair, &even), &odd) in out
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(&a[M..])
            .zip(&mids[..n])
        {
            pair.copy_from_slice(&[even, odd]);
        }
        w.finish(2 * M, n);
    }

    fn plain_apply<const CAP: usize>(
        d: &mut Decimator<CAP>,
        x: &[f32],
        out: &mut [f32],
        centre: f32,
        even: &[f32],
        odd: &[f32],
    ) {
        let m = odd.len();
        let n = out.len();
        for ((pair, e), o) in x
            .as_chunks::<2>()
            .0
            .iter()
            .zip(&mut d.even.samples[2 * m..])
            .zip(&mut d.odd.samples[2 * m..])
        {
            *e = pair[0];
            *o = pair[1];
        }
        for (y, &s) in out.iter_mut().zip(&d.even.samples[m..]) {
            *y = centre * s;
        }
        for (i, &h) in even.iter().enumerate() {
            plain_add_pair(
                out,
                &d.even.samples[m - 1 - i..],
                &d.even.samples[m + 1 + i..],
                h,
            );
        }
        for (i, &h) in odd.iter().enumerate() {
            plain_add_pair(out, &d.odd.samples[m - 1 - i..], &d.odd.samples[m + i..], h);
        }
        d.even.finish(2 * m, n);
        d.odd.finish(2 * m, n);
    }

    fn plain_detect(p: &PeakDetector, x: &[f32], peak: &mut [f32], last: &mut f32) {
        let n = peak.len();
        let (mut sum, mut diff, mut half) = ([0.0; TILE], [0.0; TILE], [0.0; TILE]);
        for i in 0..16 {
            let a = &x[i..i + n];
            let b = &x[31 - i..31 - i + n];
            for j in 0..n {
                let pair = a[j] + b[j];
                sum[j] = pair.mul_add(p.sum[i], sum[j]);
                diff[j] = (a[j] - b[j]).mul_add(p.diff[i], diff[j]);
                half[j] = pair.mul_add(p.half[i], half[j]);
            }
        }
        for j in 0..n {
            let q = sum[j] + diff[j];
            let tq = sum[j] - diff[j];
            let a = x[15 + j];
            let b = half[j];
            let (mut mid, mut left, mut right) = (a, *last, q);
            if q.abs() > mid.abs() {
                (mid, left, right) = (q, a, b);
            }
            if b.abs() > mid.abs() {
                (mid, left, right) = (b, q, tq);
            }
            if tq.abs() > mid.abs() {
                (mid, left, right) = (tq, b, x[16 + j]);
            }
            *last = tq;
            let mag = mid.abs();
            let curve = (2.0 * mid - left - right).abs();
            let slope = (right - left).abs().min(curve);
            let refined = mag + 0.125 * slope * slope / curve.max(1e-12);
            peak[j] = peak[j].max(refined);
        }
    }

    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }

    #[test]
    fn lanes_match_plain_bit_for_bit() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
            if seed & 0x3ff == 0 {
                -0.0
            } else {
                v * 4.0
            }
        };
        let sizes = [64usize, 37, 1, 63, 16, 64, 31];

        let (mut wa, mut wb) = (Window::<{ TILE + 36 }>::default(), Window::<{ TILE + 36 }>::default());
        for &n in &sizes {
            let x: Vec<f32> = (0..n).map(|_| next()).collect();
            let (mut oa, mut ob) = (vec![0.0; 2 * n], vec![0.0; 2 * n]);
            wa.interpolate(&x, &mut oa, &OUTER);
            plain_interpolate(&mut wb, &x, &mut ob, &OUTER);
            assert!(same(&oa, &ob), "interpolate n={n}");
            assert!(same(&wa.samples, &wb.samples), "interpolate window n={n}");
        }

        let (mut da, mut db) = (
            Decimator::<{ 4 * TILE + 8 }>::default(),
            Decimator::<{ 4 * TILE + 8 }>::default(),
        );
        let odd: [f32; 4] = TOP.map(|h| 0.5 * h);
        for &n in &sizes {
            let x: Vec<f32> = (0..2 * n).map(|_| next()).collect();
            let (mut oa, mut ob) = (vec![0.0; n], vec![0.0; n]);
            da.apply(&x, &mut oa, 0.5, &[], &odd);
            plain_apply(&mut db, &x, &mut ob, 0.5, &[], &odd);
            assert!(same(&oa, &ob), "apply n={n}");
            assert!(same(&da.even.samples, &db.even.samples), "apply even n={n}");
            assert!(same(&da.odd.samples, &db.odd.samples), "apply odd n={n}");
        }
        let (mut da, mut db) = (
            Decimator::<{ TILE + 36 }>::default(),
            Decimator::<{ TILE + 36 }>::default(),
        );
        for &n in &sizes {
            let x: Vec<f32> = (0..2 * n).map(|_| next()).collect();
            let (mut oa, mut ob) = (vec![0.0; n], vec![0.0; n]);
            da.apply(&x, &mut oa, 0.7, &OUTER, &OUTER);
            plain_apply(&mut db, &x, &mut ob, 0.7, &OUTER, &OUTER);
            assert!(same(&oa, &ob), "apply full n={n}");
            assert!(same(&da.even.samples, &db.even.samples), "apply full even n={n}");
            assert!(same(&da.odd.samples, &db.odd.samples), "apply full odd n={n}");
        }

        for rate in [44_100.0, 48_000.0] {
            let p = PeakDetector::for_rate(rate);
            let (mut la, mut lb) = (0.5, 0.5);
            for &n in &sizes {
                let mut x = [0.0f32; TILE + 31];
                x.iter_mut().for_each(|v| *v = next());
                let (mut pa, mut pb) = (vec![0.0; n], vec![0.0; n]);
                p.detect(&x, &mut pa, &mut la);
                plain_detect(&p, &x, &mut pb, &mut lb);
                assert!(same(&pa, &pb), "detect rate={rate} n={n}");
                assert_eq!(la.to_bits(), lb.to_bits(), "detect last rate={rate} n={n}");
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn process_fma_matches_plain_bit_for_bit() {
        let translated = std::process::Command::new("sysctl")
            .args(["-n", "sysctl.proc_translated"])
            .output()
            .is_ok_and(|o| o.status.success() && o.stdout == b"1\n");
        if !translated && !std::is_x86_feature_detected!("fma") {
            return;
        }
        let mut seed = 0x9e37_79b9u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
            if seed & 0x3ff == 0 {
                -0.0
            } else {
                v * 3.0
            }
        };
        let specials = [
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            0.0,
            -0.0,
            f32::MIN_POSITIVE,
            f32::from_bits(1),
            f32::from_bits(0x8000_0001),
            1e-30,
            -1e-30,
            1e20,
            -1e20,
        ];
        for rate in [44_100.0, 48_000.0] {
            for (c, shape, character) in [(0.01, 0.0, 1.0), (0.47, 1.0, 0.0), (1.0, 0.5, 0.5)] {
                let n = 4096;
                let mut left: Vec<f32> = (0..n).map(|_| next()).collect();
                let mut right: Vec<f32> = (0..n).map(|_| next()).collect();
                for (i, &v) in specials.iter().enumerate() {
                    let at = 17 * i + 3;
                    left[at] = v;
                    right[at + 64] = v;
                    left[at + 128] = v;
                    right[at + 128] = v;
                    left[at + 192] = v;
                    right[at + 192] = v;
                    left[at + 256] = 0.0;
                    right[at + 256] = -0.0;
                    left[at + 320] = -0.0;
                    right[at + 320] = 0.0;
                }
                right[..64].copy_from_slice(&left[..64]);
                let setup = || {
                    let mut e = Master::new();
                    e.prepare(rate, 512);
                    e.set(c, shape, character);
                    e
                };
                let (mut plain, mut fused, mut dispatch) = (setup(), setup(), setup());
                let (mut lp, mut rp) = (left.clone(), right.clone());
                let (mut lf, mut rf) = (left.clone(), right.clone());
                let (mut ld, mut rd) = (left, right);
                plain.run::<false>(&mut lp, &mut rp);
                // SAFETY: Rosetta or the CPU reports FMA, and the check above returned otherwise.
                unsafe { fused.process_fma(&mut lf, &mut rf) };
                dispatch.process(&mut ld, &mut rd);
                assert!(
                    same(&lp, &lf) && same(&rp, &rf),
                    "process_fma output rate={rate} c={c}"
                );
                assert!(
                    same(&lp, &ld) && same(&rp, &rd),
                    "process output rate={rate} c={c}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests;
