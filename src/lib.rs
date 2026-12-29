// Copyright (c) 2026 Marcos Quirino Deida
//! OpenClip Multiband: a 1-to-6-band Linkwitz-Riley multiband clipper built on OpenMultiband,
//! blending multiband clipping, single-band clipping and the dry signal in phase.
//!
//! ```text
//! in -> Input Gain -> Linkwitz-Riley Crossover (1..=6 bands, 12/24/48 dB/oct)
//!    -> Multi:  per band Drive -> Clipper -> Band Gain / Bypass / Solo / Mute -> sum
//!    -> Single: all-pass-matched full band -> Drive -> Clipper
//!    -> Dry:    all-pass-matched full band -> linear twin of the clipper
//!    -> Single <-> Multi blend -> Dry <-> Wet mix -> Output Ceiling -> Output Gain -> Delta -> Auto Gain -> out
//! ```
//!
//! One algorithm runs in every clipper. The three paths line up exactly: the crossover's matched
//! all-pass makes the full-band signal phase-identical to the band sum, every clipper has the same
//! padded latency, and the dry path runs through the same algorithm at -60 dB (its linear region),
//! so it carries the same small-signal phase as the clipped paths. Blending therefore never
//! comb-filters, and Delta nulls when nothing clips.

mod autogain;
pub mod crossover;
mod shared;
mod text;
mod ui;

use std::sync::{Arc, LazyLock};

use clip::{peak, steady, Clipper, Delay};
use clip::{AA_LABELS, OS_LABELS};
use crossover::{Crossover, Slope, DEFAULT_FREQS, FREQ_MAX, FREQ_MIN, SLOPE_LABELS};
use olm_api::Module;
use openplugin::core::EditorState;
use openplugin::prelude::*;

pub use crossover::{MAX_BANDS, MAX_SPLITS};
pub use shared::Shared;
pub use ui::make_editor;

pub const BAND_COUNT_CHOICES: &[&str] = &["1", "2", "3", "4", "5", "6"];

// Global parameter indices.
pub const P_INPUT: usize = 0;
pub const P_OUTPUT: usize = 1;
pub const P_ZERO_LATENCY: usize = 2;
pub const P_AUTO_GAIN: usize = 3;
pub const P_DELTA: usize = 4;
pub const P_BAND_COUNT: usize = 5;
pub const P_XOVER_SLOPE: usize = 6;
pub const P_XOVER_BASE: usize = 7; // 5 crossover frequencies: 7..12
pub const P_ALGORITHM: usize = 12;
pub const P_SHAPE: usize = 13;
pub const P_CHARACTER: usize = 14;
/// Single (0 %) to Multi (100 %).
pub const P_BLEND: usize = 15;
/// Dry (0 %) to Wet (100 %).
pub const P_MIX: usize = 16;
pub const P_SINGLE_DRIVE: usize = 17;
pub const P_SINGLE_CEILING: usize = 18;
pub const P_OUT_CEILING_ON: usize = 19;
pub const P_OUT_CEILING: usize = 20;
pub const P_AA: usize = 21;
pub const P_OVERSAMPLING: usize = 22;
/// Editor only: the band columns are open.
pub const P_BANDS_OPEN: usize = 23;
/// The drawn curve replaces the algorithm's curve.
pub const P_CURVE_ON: usize = 24;
pub const P_CURVE_BASE: usize = 25; // CURVE_POINTS points: 25..41
pub const CURVE_POINTS: usize = clip::DRAWN_POINTS;
/// One set for all bands; each band's own Drive, Ceiling and Gain add on top.
pub const P_ALL_DRIVE: usize = P_CURVE_BASE + CURVE_POINTS;
pub const P_ALL_CEILING: usize = P_ALL_DRIVE + 1;
pub const P_ALL_GAIN: usize = P_ALL_DRIVE + 2;
pub const P_BAND_BASE: usize = P_ALL_DRIVE + 3;
const BAND_STRIDE: usize = 6;

/// Parameter indices for one band.
#[derive(Clone, Copy, Debug)]
pub struct BandInfo {
    pub drive: usize,
    pub ceiling: usize,
    pub gain: usize,
    pub solo: usize,
    pub mute: usize,
    pub bypass: usize,
}

pub const BANDS: [BandInfo; MAX_BANDS] = {
    let mut a = [BandInfo { drive: 0, ceiling: 0, gain: 0, solo: 0, mute: 0, bypass: 0 }; MAX_BANDS];
    let mut b = 0;
    while b < MAX_BANDS {
        let p = P_BAND_BASE + b * BAND_STRIDE;
        a[b] = BandInfo { drive: p, ceiling: p + 1, gain: p + 2, solo: p + 3, mute: p + 4, bypass: p + 5 };
        b += 1;
    }
    a
};

const DEFAULT_ENGINE: &str = "Honey";

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

static PARAMS: LazyLock<Vec<ParamInfo>> = LazyLock::new(|| {
    let labels: &'static [&'static str] = Box::leak(clip::ENGINES.iter().map(|e| e.0).collect::<Vec<_>>().into_boxed_slice());
    let db = |id: &'static str, name: &'static str, min: f32, max: f32, default: f32, steps: u32, group: &'static str| {
        // Whole dB everywhere but ceilings, which keep a tenth; the same text for host and editor.
        let shown: fn(f32) -> String = if id.to_lowercase().ends_with("ceiling") { text::db_tenth } else { text::db };
        ParamInfo::new(id, name, min, max, default, Unit::Db).with_steps(steps).with_group(group).with_text(shown, text::parse_db)
    };
    let pct = |id: &'static str, name: &'static str, default: f32, group: &'static str| {
        ParamInfo::new(id, name, 0.0, 100.0, default, Unit::Percent).with_steps(101).with_group(group)
    };
    let toggle = |id: &'static str, name: &'static str, on: bool, group: &'static str| {
        ParamInfo::new(id, name, 0.0, 1.0, f32::from(u8::from(on)), Unit::Toggle).with_group(group)
    };
    let mut params = vec![
        db("input", "Input Gain", -24.0, 24.0, 0.0, 49, "Global"),
        db("output", "Output Gain", -24.0, 24.0, 0.0, 49, "Global"),
        toggle("zeroLatency", "Zero Latency", false, "Global"),
        toggle("autoGain", "Auto Gain", false, "Global"),
        toggle("delta", "Delta", false, "Global"),
        ParamInfo::new("bandCount", "Bands", 0.0, (MAX_BANDS - 1) as f32, 3.0, Unit::Choice)
            .with_choices(BAND_COUNT_CHOICES)
            .with_steps(MAX_BANDS as u32)
            .with_group("Crossover"),
        ParamInfo::new("xoverSlope", "Crossover Slope", 0.0, (SLOPE_LABELS.len() - 1) as f32, 1.0, Unit::Choice)
            .with_choices(SLOPE_LABELS)
            .with_steps(SLOPE_LABELS.len() as u32)
            .with_group("Crossover"),
    ];
    for (k, &def) in DEFAULT_FREQS.iter().enumerate() {
        let n = k + 1;
        params.push(
            ParamInfo::new(leak(format!("xover{n}")), leak(format!("Crossover {n}")), FREQ_MIN, FREQ_MAX, def, Unit::Hz)
                .with_taper(Taper::Log)
                .with_text(text::hz, text::parse_hz)
                .with_group("Crossover"),
        );
    }
    let default_engine = clip::engine_index(DEFAULT_ENGINE).unwrap_or(0) as f32;
    params.extend([
        ParamInfo::new("algorithm", "Algorithm", 0.0, (labels.len() - 1) as f32, default_engine, Unit::Choice)
            .with_choices(labels)
            .with_steps(labels.len() as u32)
            .with_group("Clipper"),
        // Honey's recommended knee (-2.2 dB) and its pure exponential curve.
        pct("shape", "Shape", 80.0, "Clipper"),
        pct("character", "Character", 0.0, "Clipper"),
        pct("blend", "Single/Multi Blend", 100.0, "Blend"),
        pct("mix", "Dry/Wet Mix", 100.0, "Blend"),
        db("singleDrive", "Single Drive", 0.0, 24.0, 0.0, 25, "Single"),
        // Tenths of a dB: a ceiling needs -0.3 or -1.0.
        db("singleCeiling", "Single Ceiling", -24.0, 0.0, 0.0, 241, "Single"),
        toggle("outCeilingOn", "Output Ceiling On", true, "Output"),
        // Headroom for later sample-rate conversion (Master 8x report).
        db("outCeiling", "Output Ceiling", -24.0, 0.0, -1.0, 241, "Output"),
        ParamInfo::new("aa", "Anti-Alias", 0.0, (AA_LABELS.len() - 1) as f32, 0.0, Unit::Choice)
            .with_choices(AA_LABELS)
            .with_steps(AA_LABELS.len() as u32)
            .with_group("Clipper"),
        ParamInfo::new("oversampling", "Oversampling", 0.0, (OS_LABELS.len() - 1) as f32, 0.0, Unit::Choice)
            .with_choices(OS_LABELS)
            .with_steps(OS_LABELS.len() as u32)
            .with_group("Clipper"),
        toggle("bandsOpen", "Bands Open", false, "Global"),
        toggle("curveDraw", "Drawn Curve", false, "Curve"),
    ]);
    for k in 1..=CURVE_POINTS {
        // Output at input 2k/16 of the ceiling, in percent of the ceiling. Default: a plain hard
        // clip, out = min(in, ceiling), in whole percent like every value the 1 % steps can hold
        // (points 1, 3, 5, 7 sit 0.5 % above the line), so a saved session reopens as it was.
        let at = 2.0 * k as f32 / CURVE_POINTS as f32;
        params.push(pct(leak(format!("curve{k}")), leak(format!("Curve Point {k}")), (100.0 * at.min(1.0)).round(), "Curve"));
    }
    params.extend([
        db("allDrive", "All Bands Drive", 0.0, 24.0, 0.0, 25, "All Bands"),
        db("allCeiling", "All Bands Ceiling", -24.0, 0.0, 0.0, 241, "All Bands"),
        db("allGain", "All Bands Gain", -24.0, 24.0, 0.0, 49, "All Bands"),
    ]);
    for b in 0..MAX_BANDS {
        let n = b + 1;
        let grp = leak(format!("Band {n}"));
        let id = |s: &str| leak(format!("b{n}.{s}"));
        let name = |s: &str| leak(format!("Band {n} {s}"));
        // Offsets from the All Bands set: push or pull the band by up to 24 dB either way.
        params.extend([
            db(id("drive"), name("Drive"), -24.0, 24.0, 0.0, 49, grp),
            db(id("ceiling"), name("Ceiling"), -24.0, 24.0, 0.0, 481, grp),
            db(id("gain"), name("Gain"), -24.0, 24.0, 0.0, 49, grp),
            toggle(id("solo"), name("Solo"), false, grp),
            toggle(id("mute"), name("Mute"), false, grp),
            toggle(id("bypass"), name("Bypass"), false, grp),
        ]);
    }
    params
});

pub static INFO: LazyLock<PluginInfo> = LazyLock::new(|| {
    PluginInfo::new("com.opengrid.openclipmultiband", "OpenClip Multiband", "OpenGrid", env!("CARGO_PKG_VERSION"), Category::Dynamics, &PARAMS)
        .with_url("https://github.com/MistaMin/OpenClipMultiband")
        .with_editor(true)
});

static LAYOUTS: &[IoConfig] = &[IoConfig::STEREO];

/// Zero samples between two proof/template ticks: 2 * MAX_PAD (band and output clippers in series).
const SILENT_TICK: usize = 2048;
/// Reported tail: the worst case (all crossovers at 20 Hz, 48 dB, 6 bands) rings ~490 ms to -90 dBFS.
const TAIL_MS: f32 = 600.0;
const FADE_MS: f32 = 10.0;
/// Fade out and back in around topology switches (Zero Latency, band count, slope).
const DIP_MS: f32 = 5.0;
const DELTA_GLIDE_MS: f32 = 50.0;
/// The dry twin runs this far down, inside every engine's linear region.
const TWIN_SCALE: f32 = 1e-3;
/// Largest sample the chain carries after Input Gain. Audio stays far below it (Input Gain tops out at +24 dB,
/// about 16 times full scale). sqrt(f32::MAX) = 1.8e19 is the largest value whose square fits in f32, and the
/// gains after this point (Drive and Gain up to +48 dB, Output Gain up to +24 dB) multiply it by about 1e6.
const LIMIT: f32 = 1e15;

const EMPTY_COL: [f32; 4] = [f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::NEG_INFINITY];

/// The output ceiling's clipper (its own engine list).
fn clipper(algorithm: f32, shape: f32, character: f32) -> Clipper {
    let mut c = Clipper::with(clip::OUTPUT_ENGINES);
    c.set_param(clip::index::ALGORITHM, algorithm);
    c.set_param(clip::index::SHAPE, shape);
    c.set_param(clip::index::CHARACTER, character);
    c
}

struct BandState {
    clip: Clipper,
    gain: f32,
    gain_target: f32,
    solo: bool,
    mute: bool,
    bypass: bool,
    /// 0 = active, 1 = bypassed (10 ms crossfade).
    bypass_fade: f32,
    /// Smoothed audibility (0 = muted/non-soloed, 1 = audible).
    aud: f32,
    /// Clean crossover band delayed by the clipper latency for click-free Band Bypass.
    dry_band: [Delay; 2],
    /// The band through the selected algorithm's linear path: the bypass path where the delay is not aligned with Dry.
    twin: Clipper,
    /// Weight of the twin in the bypass path (0 = delay, 1 = twin), ramped over FADE_MS.
    twin_w: f32,
    /// The AA and oversampling the twin last restarted with; it takes quality only on a restart, never mid-crossfade.
    twin_key: (f32, f32),
    /// Latency the bypass delay runs at: held while a crossfade still weights the delay, since moving it there would click.
    dly: usize,
    /// Aligns the twin with Dry: Dry pads to the slowest engine, the twin holds two, so it delays by the difference.
    twin_pad: [Delay; 2],
    pad: usize,
}

impl BandState {
    fn new() -> Self {
        Self {
            clip: Clipper::default(),
            gain: 1.0,
            gain_target: 1.0,
            solo: false,
            mute: false,
            bypass: false,
            bypass_fade: 0.0,
            aud: 1.0,
            dry_band: Default::default(),
            // Honey and Ember only: every other engine's twin equals Honey's, and Ember's alone differs.
            twin: {
                let mut t = Clipper::with(&[clip::ENGINES[0], clip::ENGINES[clip::engine_index("Ember").unwrap()]]);
                t.set_twin(true);
                t
            },
            twin_pad: Default::default(),
            pad: 0,
            twin_w: 0.0,
            twin_key: (0.0, 0.0),
            dly: 0,
        }
    }

    /// The bypass twin from rest at this quality; `lat` is Dry's latency.
    fn restart_twin(&mut self, (aa, os): (f32, f32), zero: bool, lat: usize) {
        self.twin.set_param(clip::index::AA, aa);
        self.twin.set_param(clip::index::OS, os);
        self.twin.reset();
        self.twin_pad[0].clear();
        self.twin_pad[1].clear();
        self.pad = lat.saturating_sub(self.twin.latency_at(zero));
        self.twin_key = (aa, os);
    }
}

pub struct OpenClipMultiband {
    values: Vec<f32>,
    crossover: Crossover,
    bands: [BandState; MAX_BANDS],
    single: Clipper,
    /// The dry path: the selected algorithm run in its linear region, for phase alignment.
    twin: Clipper,
    out_clip: Clipper,
    out_on: bool,
    out_fade: f32,
    out_dry: [Delay; 2],
    blend: f32,
    blend_target: f32,
    mix: f32,
    mix_target: f32,
    in_gain: f32,
    in_gain_target: f32,
    out_gain: f32,
    out_gain_target: f32,
    smooth: f32,
    fade_step: f32,
    sample_rate: f32,
    max_block: usize,
    // Pre-allocated scratch buffers (zero allocation on audio thread).
    band_l: [Vec<f32>; MAX_BANDS],
    band_r: [Vec<f32>; MAX_BANDS],
    band_dry: [Vec<f32>; 2],
    ref_raw: [Vec<f32>; 2],
    single_buf: [Vec<f32>; 2],
    dry_buf: [Vec<f32>; 2],
    twin_buf: [Vec<f32>; 2],
    pre: [Vec<f32>; 2],
    ag_raw: [Vec<f32>; 2],
    pre_delay: [Delay; 2],
    sum: [Vec<f32>; 2],
    mono: Vec<f32>,
    /// History: per lane (whole, then bands) the input and output mid signal of this block, and
    /// the column being gathered ([in min, in max, out min, out max]).
    hist_in: [Vec<f32>; shared::HIST_LANES],
    hist_out: [Vec<f32>; shared::HIST_LANES],
    hist_col: [[f32; 4]; shared::HIST_LANES],
    hist_fill: usize,
    hist_len: usize,
    view: [f32; 4],
    shared: Arc<Shared>,
    // Topology state (dips 5 ms when changed live).
    zero_want: bool,
    zero: bool,
    bands_want: usize,
    bands_active: usize,
    slope_want: Slope,
    slope_active: Slope,
    dip: f32,
    dip_step: f32,
    autogain: autogain::AutoGain,
    offline: bool,
    delta: bool,
    delta_mix: f32,
    delta_step: f32,
    silent_ok: bool,
    silent_proven: bool,
    silent_zeros: usize,
    cross_period: usize,
    hist_tmpl: [[f32; 2]; shared::HIST_LANES],
    tap_tmpl: [[f32; 2]; 2],
    #[cfg(test)]
    skip_off: bool,
    #[cfg(test)]
    skipped: usize,
}

fn log_line(msg: &str) {
    // Cargo sets CARGO_MANIFEST_DIR for integration tests too (a failing test panics through this hook); hosts never do.
    if cfg!(test) || std::env::var_os("CARGO_MANIFEST_DIR").is_some() {
        return;
    }
    let path = if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Library/Logs/OpenClipMultiband/panic.log"))
    } else {
        ui::theme::pref_file("panic.log")
    };
    if let Some(path) = path {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            use std::io::Write;
            let _ = writeln!(f, "{} {msg}", env!("CARGO_PKG_VERSION"));
        }
    }
}

fn log_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            log_line(&format!("{info}"));
            prev(info);
        }));
    });
}

fn db_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn lin_to_db(v: f32) -> f32 {
    if v > 1e-9 { 20.0 * v.log10() } else { -200.0 }
}

fn const_bits(x: &[f32]) -> Option<u32> {
    let b = x.first()?.to_bits();
    x.iter().all(|v| v.to_bits() == b).then_some(b)
}

fn all_zero_bits(x: &[f32]) -> bool { x.iter().all(|v| v.to_bits() == 0) }

fn read_view(m: &Clipper, view: &mut [f32; 4]) -> ([f32; 2], [f32; 2]) {
    if m.view(view) >= 4 { ([view[0], view[1]], [view[2], view[3]]) } else { ([0.0; 2], [-200.0; 2]) }
}

fn share_band(shared: &Shared, b: usize, clip: Option<&Clipper>, active: bool, net_gain_db: f32, level_db: f32) {
    let mut view = [0.0f32; 4];
    let (g, d) = clip.map_or(([0.0; 2], [-200.0; 2]), |m| read_view(m, &mut view));
    shared.band_clip(b, g, d, active);
    shared.band_summary(b, if clip.is_some() { g[0].min(g[1]) } else { net_gain_db }, level_db);
}

/// Pop-out windows of an instance read its shared state: they close before the instance goes.
impl Drop for OpenClipMultiband {
    fn drop(&mut self) {
        ui::pops::close_all(&self.shared);
    }
}

impl Default for OpenClipMultiband {
    fn default() -> Self {
        log_panics();
        let values: Vec<f32> = INFO.params.iter().map(|p| p.default).collect();
        let mut p = Self {
            values: values.clone(),
            crossover: Crossover::default(),
            bands: std::array::from_fn(|_| BandState::new()),
            single: Clipper::default(),
            twin: {
                let mut t = Clipper::default();
                t.set_twin(true);
                t
            },
            out_clip: clipper(0.0, 50.0, 50.0),
            out_on: true,
            out_fade: 1.0,
            out_dry: Default::default(),
            blend: 1.0,
            blend_target: 1.0,
            mix: 1.0,
            mix_target: 1.0,
            in_gain: 1.0,
            in_gain_target: 1.0,
            out_gain: 1.0,
            out_gain_target: 1.0,
            smooth: 1.0,
            fade_step: 1.0,
            sample_rate: 48_000.0,
            max_block: 0,
            band_l: std::array::from_fn(|_| Vec::new()),
            band_r: std::array::from_fn(|_| Vec::new()),
            band_dry: Default::default(),
            ref_raw: Default::default(),
            single_buf: Default::default(),
            dry_buf: Default::default(),
            twin_buf: Default::default(),
            pre: Default::default(),
            ag_raw: Default::default(),
            pre_delay: Default::default(),
            sum: Default::default(),
            mono: Vec::new(),
            hist_in: std::array::from_fn(|_| Vec::new()),
            hist_out: std::array::from_fn(|_| Vec::new()),
            hist_col: [EMPTY_COL; shared::HIST_LANES],
            hist_fill: 0,
            hist_len: 240,
            view: [0.0; 4],
            shared: Arc::new(Shared::default()),
            zero_want: false,
            zero: false,
            bands_want: 4,
            bands_active: 4,
            slope_want: Slope::Db24,
            slope_active: Slope::Db24,
            dip: 1.0,
            dip_step: 1.0,
            autogain: autogain::AutoGain::new(48_000.0, false),
            offline: false,
            delta: false,
            delta_mix: 0.0,
            delta_step: 1.0,
            silent_ok: false,
            silent_proven: false,
            silent_zeros: 0,
            cross_period: 1,
            hist_tmpl: [[0.0; 2]; shared::HIST_LANES],
            tap_tmpl: [[0.0; 2]; 2],
            #[cfg(test)]
            skip_off: false,
            #[cfg(test)]
            skipped: 0,
        };
        for (i, &v) in values.iter().enumerate() {
            p.set_param_index(i, v);
        }
        p.apply_topology();
        for b in &mut p.bands {
            b.bypass_fade = if b.bypass { 1.0 } else { 0.0 };
        }
        p.out_fade = if p.out_on { 1.0 } else { 0.0 };
        p.blend = p.blend_target;
        p.mix = p.mix_target;
        p
    }
}

impl OpenClipMultiband {
    /// Every clipper that runs the selected algorithm.
    fn clippers(&mut self) -> impl Iterator<Item = &mut Clipper> {
        self.bands.iter_mut().map(|b| &mut b.clip).chain([&mut self.single, &mut self.twin])
    }

    /// Whether a bypassed band must run its twin: its delay matches Dry only with Hann-B1 or no ADAA at 1x, not Ember.
    fn bypass_twin_needed(&self) -> bool {
        let (aa, os) = if self.zero { (1.0, 0.0) } else { (self.values[P_AA], self.values[P_OVERSAMPLING]) };
        aa == 1.0 || os != 0.0 || clip::engine_index("Ember") == Some(self.values[P_ALGORITHM] as usize)
    }

    /// Every path starts from rest here, so a bypassed band is on its twin at once: there is nothing to fade from.
    fn start_bypass(&mut self) {
        let (needed, zero, lat) = (self.bypass_twin_needed(), self.zero, self.twin.latency_at(self.zero));
        let quality = (self.values[P_AA], self.values[P_OVERSAMPLING]);
        for b in &mut self.bands {
            b.dly = lat;
            b.twin_w = 0.0;
            if b.bypass && needed {
                b.restart_twin(quality, zero, lat);
                b.twin_w = 1.0;
            }
        }
    }

    fn topology_pending(&self) -> bool {
        self.zero != self.zero_want || self.bands_active != self.bands_want || self.slope_active != self.slope_want
    }

    fn share_single(&self) {
        let mut view = [0.0f32; 4];
        let (g, d) = read_view(&self.single, &mut view);
        self.shared.single(g, d, self.blend_target < 1.0 && self.mix_target > 0.0);
    }

    fn share_output(&mut self) {
        let (g, d) = read_view(&self.out_clip, &mut self.view);
        self.shared.output_clip(g, d, self.out_on);
    }

    fn clear_silent(&mut self) {
        self.silent_ok = false;
        self.silent_proven = false;
        self.silent_zeros = 0;
    }

    /// An export starts with nothing learned before it, so each one is the same. Playback keeps what
    /// Auto Gain has learned: hosts reset at every start and every seek.
    fn restart_auto_gain(&mut self) {
        self.clear_silent();
        self.autogain = autogain::AutoGain::new(self.sample_rate, self.values[P_AUTO_GAIN] >= 0.5);
    }

    fn apply_topology(&mut self) {
        self.clear_silent();
        self.zero = self.zero_want;
        self.bands_active = self.bands_want;
        self.slope_active = self.slope_want;
        self.crossover.set_topology(self.bands_active, self.slope_active);
        let zero = self.zero;
        for c in self.clippers() {
            c.set_zero_latency(zero);
            c.reset();
        }
        for b in &mut self.bands {
            b.twin.set_zero_latency(zero);
        }
        self.start_bypass();
        self.out_clip.set_zero_latency(zero);
        self.out_clip.reset();
        for b in &mut self.bands {
            b.dry_band[0].clear();
            b.dry_band[1].clear();
        }
        for d in self.out_dry.iter_mut().chain(self.pre_delay.iter_mut()) {
            d.clear();
        }
    }

    /// The latency the next block runs with. A change is reported with the audio it changes: a pending Zero
    /// Latency, band or quality change applies at the start of the block after its fade reaches silence.
    fn total_latency(&self) -> usize {
        if self.topology_pending() && self.dip <= 0.0 {
            // That block resets every clipper, which takes its pending quality and Zero Latency at once.
            self.twin.latency_at(self.zero_want) + self.out_clip.latency_at(self.zero_want)
        } else {
            self.twin.latency_next() + self.out_clip.latency_next()
        }
    }

    fn run(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len();
        if n == 0 { return; }
        let zero_in = all_zero_bits(left) && all_zero_bits(right);
        if !zero_in {
            self.clear_silent();
        } else if self.silent_ok {
            // Every setter clears silent_ok; skip_block advances the crossover cycle by n % period.
            #[cfg(test)]
            if self.skip_off {
                self.clear_silent();
                self.silent_zeros = n;
            } else {
                self.skipped += 1;
                self.skip_block(left, right);
                return;
            }
            #[cfg(not(test))]
            {
                self.skip_block(left, right);
                return;
            }
        } else {
            self.silent_zeros = self.silent_zeros.saturating_add(n);
        }
        if self.dip <= 0.0 && self.topology_pending() {
            self.apply_topology();
        }
        self.ag_raw[0][..n].copy_from_slice(left);
        self.ag_raw[1][..n].copy_from_slice(right);

        if steady(self.in_gain, self.in_gain_target, self.smooth) {
            let g = self.in_gain;
            left.iter_mut().chain(right.iter_mut()).for_each(|v| *v *= g);
        } else {
            for i in 0..n {
                self.in_gain += (self.in_gain_target - self.in_gain) * self.smooth;
                left[i] *= self.in_gain;
                right[i] *= self.in_gain;
            }
        }
        // Every path starts here: a non-finite sample would stay in the filters for good, and a finite one past
        // LIMIT is held there so that no later gain or filter can overflow f32.
        for v in left.iter_mut().chain(right.iter_mut()) {
            *v = if v.is_finite() { v.clamp(-LIMIT, LIMIT) } else { 0.0 };
        }
        let peak_in = [peak(left), peak(right)];

        // Split into 1..=6 bands plus the matched all-pass full-band reference.
        let [ref_l, ref_r] = &mut self.ref_raw;
        self.crossover.split_block(left, right, &mut self.band_l, &mut self.band_r, &mut ref_l[..n], &mut ref_r[..n]);
        let lat = self.twin.latency();

        // Single and dry paths both start from the reference, so they share the band sum's phase.
        for c in 0..2 {
            self.single_buf[c][..n].copy_from_slice(&self.ref_raw[c][..n]);
            for (d, r) in self.dry_buf[c][..n].iter_mut().zip(&self.ref_raw[c][..n]) {
                *d = r * TWIN_SCALE;
            }
        }
        {
            let [sl, sr] = &mut self.single_buf;
            self.single.process(&mut sl[..n], &mut sr[..n]);
            let [dl, dr] = &mut self.dry_buf;
            self.twin.process(&mut dl[..n], &mut dr[..n]);
        }
        for v in self.dry_buf.iter_mut().flat_map(|c| c[..n].iter_mut()) {
            *v /= TWIN_SCALE;
        }
        self.share_single();

        // Multiband path.
        self.sum[0][..n].fill(0.0);
        self.sum[1][..n].fill(0.0);
        let active = self.bands_active;
        let any_solo = (0..active).any(|b| self.bands[b].solo);
        let step = self.fade_step;
        let (twin_needed, (aa, os)) = (self.bypass_twin_needed(), (self.values[P_AA], self.values[P_OVERSAMPLING]));
        let smooth = self.smooth;
        for b in 0..MAX_BANDS {
            if b >= active {
                share_band(&self.shared, b, None, false, 0.0, -200.0);
                self.hist_in[1 + b][..n].fill(0.0);
                self.hist_out[1 + b][..n].fill(0.0);
                continue;
            }
            let bl = &mut self.band_l[b][..n];
            let br = &mut self.band_r[b][..n];
            self.band_dry[0][..n].copy_from_slice(bl);
            self.band_dry[1][..n].copy_from_slice(br);
            let band = &mut self.bands[b];
            // The bypass twin starts from rest at the quality now asked for, and fades in and out like the bypass.
            let want = band.bypass && twin_needed;
            if want && band.twin_w == 0.0 {
                band.restart_twin((aa, os), self.zero, self.twin.latency_at(self.zero));
            }
            let twin_target = if want && band.twin_key == (aa, os) { 1.0 } else { 0.0 };
            let twin_run = band.twin_w > 0.0 || twin_target > 0.0;
            if twin_run {
                for c in 0..2 {
                    for (t, x) in self.twin_buf[c][..n].iter_mut().zip(&self.band_dry[c][..n]) {
                        *t = x * TWIN_SCALE;
                    }
                }
                let [tl, tr] = &mut self.twin_buf;
                band.twin.process(&mut tl[..n], &mut tr[..n]);
                band.twin_pad[0].run(&mut tl[..n], band.pad);
                band.twin_pad[1].run(&mut tr[..n], band.pad);
                for v in self.twin_buf.iter_mut().flat_map(|c| c[..n].iter_mut()) {
                    *v /= TWIN_SCALE;
                }
            }
            let aud_target = if any_solo {
                if band.solo { 1.0 } else { 0.0 }
            } else if band.mute {
                0.0
            } else {
                1.0
            };
            let skip = band.bypass && band.bypass_fade >= 1.0;
            if !skip {
                if !band.bypass && band.bypass_fade >= 1.0 {
                    band.clip.reset();
                }
                band.clip.process(bl, br);
            }
            let byp_target = if band.bypass { 1.0 } else { 0.0 };
            let mut band_peak = 0.0f32;
            let drive = db_to_gain(Self::band_settings(&self.values, b)[0]);
            let (hin, hout) = (&mut self.hist_in[1 + b][..n], &mut self.hist_out[1 + b][..n]);
            // The bypass path: the input delayed to the latency in force, mixed into the twin while it runs.
            // The delay keeps its latency while a crossfade weights it, and takes the pending one at zero weight: no click.
            let dly = if !twin_run { lat } else if band.twin_w == 1.0 { self.twin.latency_at(self.zero) } else { band.dly };
            band.dly = dly;
            band.dry_band[0].run(&mut self.band_dry[0][..n], dly);
            band.dry_band[1].run(&mut self.band_dry[1][..n], dly);
            if twin_run {
                for i in 0..n {
                    if band.twin_w != twin_target {
                        band.twin_w = if band.twin_w < twin_target { (band.twin_w + step).min(1.0) } else { (band.twin_w - step).max(0.0) };
                    }
                    for c in 0..2 {
                        let d = self.band_dry[c][i];
                        self.band_dry[c][i] = d + (self.twin_buf[c][i] - d) * band.twin_w;
                    }
                }
            }
            if steady(band.gain, band.gain_target, smooth) && steady(band.aud, aud_target, smooth) && band.bypass_fade == byp_target {
                let (dl, dr) = (&self.band_dry[0][..n], &self.band_dry[1][..n]);
                let k = if skip { 1.0 } else { drive };
                for (h, (l, r)) in hin.iter_mut().zip(dl.iter().zip(dr.iter())) {
                    *h = 0.5 * (l + r) * k;
                }
                if skip {
                    hout.copy_from_slice(hin);
                } else {
                    for (h, (l, r)) in hout.iter_mut().zip(bl.iter().zip(br.iter())) {
                        *h = 0.5 * (l + r);
                    }
                }
                let (gain, aud, fade) = (band.gain, band.aud, band.bypass_fade);
                for ((x, d), sum) in [(&mut *bl, dl), (&mut *br, dr)].into_iter().zip(&mut self.sum) {
                    if skip {
                        x.iter_mut().zip(d).for_each(|(x, d)| *x = *d * aud);
                    } else {
                        x.iter_mut().zip(d).for_each(|(x, d)| {
                            let a = *x * gain;
                            *x = (a + (*d - a) * fade) * aud;
                        });
                    }
                    band_peak = band_peak.max(peak(x));
                    sum[..n].iter_mut().zip(x.iter()).for_each(|(s, x)| *s += x);
                }
                share_band(&self.shared, b, if skip { None } else { Some(&band.clip) }, !skip, 0.0, lin_to_db(band_peak));
                continue;
            }
            for i in 0..n {
                let (dry_l, dry_r) = (self.band_dry[0][i], self.band_dry[1][i]);
                hin[i] = 0.5 * (dry_l + dry_r) * if skip { 1.0 } else { drive };
                hout[i] = if skip { hin[i] } else { 0.5 * (bl[i] + br[i]) };
                band.gain += (band.gain_target - band.gain) * smooth;
                band.aud += (aud_target - band.aud) * smooth;
                if band.bypass_fade != byp_target {
                    band.bypass_fade = if band.bypass_fade < byp_target { (band.bypass_fade + step).min(1.0) } else { (band.bypass_fade - step).max(0.0) };
                }
                let (wl, wr) = if skip {
                    (dry_l, dry_r)
                } else {
                    let (al, ar) = (bl[i] * band.gain, br[i] * band.gain);
                    (al + (dry_l - al) * band.bypass_fade, ar + (dry_r - ar) * band.bypass_fade)
                };
                let (ol, or) = (wl * band.aud, wr * band.aud);
                band_peak = band_peak.max(ol.abs()).max(or.abs());
                self.sum[0][i] += ol;
                self.sum[1][i] += or;
            }
            share_band(&self.shared, b, if skip { None } else { Some(&band.clip) }, !skip, 0.0, lin_to_db(band_peak));
        }

        // Single <-> Multi, then Dry <-> Wet.
        if steady(self.blend, self.blend_target, smooth) && steady(self.mix, self.mix_target, smooth) {
            let (blend, mix) = (self.blend, self.mix);
            for (c, out) in [&mut *left, &mut *right].into_iter().enumerate() {
                let (single, sum, dry) = (&self.single_buf[c][..n], &self.sum[c][..n], &self.dry_buf[c][..n]);
                for (((o, single), sum), dry) in out.iter_mut().zip(single).zip(sum).zip(dry) {
                    let wet = single + (sum - single) * blend;
                    *o = dry + (wet - dry) * mix;
                }
            }
        } else {
            for i in 0..n {
                self.blend += (self.blend_target - self.blend) * smooth;
                self.mix += (self.mix_target - self.mix) * smooth;
                for (c, out) in [&mut *left, &mut *right].into_iter().enumerate() {
                    let single = self.single_buf[c][i];
                    let wet = single + (self.sum[c][i] - single) * self.blend;
                    let dry = self.dry_buf[c][i];
                    out[i] = dry + (wet - dry) * self.mix;
                }
            }
        }

        // Output ceiling (latency kept when off, so switching it never moves the plugin's delay).
        let out_lat = self.out_clip.latency();
        self.sum[0][..n].copy_from_slice(left);
        self.sum[1][..n].copy_from_slice(right);
        if self.out_on || self.out_fade > 0.0 {
            if self.out_on && self.out_fade <= 0.0 {
                self.out_clip.reset();
            }
            self.out_clip.process(left, right);
        }
        let target = if self.out_on { 1.0 } else { 0.0 };
        for c in 0..2 {
            self.out_dry[c].run(&mut self.sum[c][..n], out_lat);
            // Delta and spectrum reference: the dry twin, through the same output delay.
            self.pre[c][..n].copy_from_slice(&self.dry_buf[c][..n]);
            self.pre_delay[c].run(&mut self.pre[c][..n], out_lat);
        }
        if self.out_fade != target || self.out_fade < 1.0 {
            for i in 0..n {
                let (dl, dr) = (self.sum[0][i], self.sum[1][i]);
                if self.out_fade != target {
                    self.out_fade = if self.out_fade < target { (self.out_fade + step).min(1.0) } else { (self.out_fade - step).max(0.0) };
                }
                if self.out_fade < 1.0 {
                    left[i] = dl + (left[i] - dl) * self.out_fade;
                    right[i] = dr + (right[i] - dr) * self.out_fade;
                }
            }
        }
        self.share_output();
        self.shared.push_taps([&self.pre[0][..n], &self.pre[1][..n]], [left, right]);
        let [pl, pr] = &self.pre;
        self.hist_in[0][..n].iter_mut().zip(pl.iter().zip(pr)).for_each(|(h, (l, r))| *h = 0.5 * (l + r));
        self.hist_out[0][..n].iter_mut().zip(left.iter().zip(right.iter())).for_each(|(h, (l, r))| *h = 0.5 * (l + r));
        self.gather_history(n);

        let dip_to = if self.topology_pending() { 0.0 } else { 1.0 };
        let delta_to = if self.delta { 1.0 } else { 0.0 };
        if steady(self.out_gain, self.out_gain_target, smooth) && self.dip == dip_to {
            let g = self.out_gain * self.dip;
            left.iter_mut().chain(right.iter_mut()).for_each(|v| *v *= g);
            // Keep g so Delta scales the reference identically, sample by sample.
            self.sum[0][..n].fill(g);
        } else {
            for i in 0..n {
                self.out_gain += (self.out_gain_target - self.out_gain) * smooth;
                if self.dip != dip_to {
                    self.dip = if self.dip < dip_to { (self.dip + self.dip_step).min(1.0) } else { (self.dip - self.dip_step).max(0.0) };
                }
                let g = self.out_gain * self.dip;
                left[i] *= g;
                right[i] *= g;
                // Keep g so Delta scales the reference identically, sample by sample.
                self.sum[0][i] = g;
            }
        }
        self.shared.peaks(peak_in, [peak(left), peak(right)]);
        let [rl, rr] = &self.ag_raw;
        // The feed comes before the Delta difference: the output whose loudness is matched is the output before the difference.
        self.autogain.feed(&rl[..n], &rr[..n], left, right);

        if self.delta_mix != 0.0 || delta_to != 0.0 {
            if self.delta_mix == delta_to {
                let mix = self.delta_mix;
                for i in 0..n {
                    let m = mix * self.sum[0][i];
                    left[i] -= m * self.pre[0][i];
                    right[i] -= m * self.pre[1][i];
                }
            } else {
                for i in 0..n {
                    if self.delta_mix != delta_to {
                        self.delta_mix = if self.delta_mix < delta_to { (self.delta_mix + self.delta_step).min(1.0) } else { (self.delta_mix - self.delta_step).max(0.0) };
                    }
                    let m = self.delta_mix * self.sum[0][i];
                    left[i] -= m * self.pre[0][i];
                    right[i] -= m * self.pre[1][i];
                }
            }
        }
        self.autogain.apply(left, right);
        self.shared.set_auto_gain(self.autogain.gain_db());
        // The f64 crossover and the twin's scaling leave values too small for f32; hosts without FTZ must not get denormals.
        for v in left.iter_mut().chain(right.iter_mut()) {
            if v.abs() < 1e-30 {
                *v = 0.0;
            }
        }
        if zero_in && self.silent_zeros >= SILENT_TICK {
            self.silent_zeros = 0;
            if self.silent_proven {
                if self.rest_settled() && self.finish_probe(left, right, n) {
                    self.silent_ok = true;
                    self.silent_proven = false;
                }
            } else if self.rest_settled() {
                // Above 204.8 kHz the 10 ms bypass fade outlasts the 2048-sample tick; the template waits for rest too.
                if let Some(period) = self.crossover.silent_cycle() {
                    self.cross_period = period;
                    self.silent_proven = true;
                }
            }
        }
    }

    fn rest_settled(&self) -> bool {
        if self.topology_pending() || self.dip != 1.0 { return false; }
        let smooth = self.smooth;
        if !(steady(self.in_gain, self.in_gain_target, smooth)
            && steady(self.out_gain, self.out_gain_target, smooth)
            && steady(self.blend, self.blend_target, smooth)
            && steady(self.mix, self.mix_target, smooth)
            && self.out_fade == if self.out_on { 1.0 } else { 0.0 }
            && self.delta_mix == if self.delta { 1.0 } else { 0.0 }) { return false; }
        let active = self.bands_active;
        let any_solo = (0..active).any(|b| self.bands[b].solo);
        let band_steady = |b: usize| {
            let band = &self.bands[b];
            let aud_target = if any_solo { if band.solo { 1.0 } else { 0.0 } } else if band.mute { 0.0 } else { 1.0 };
            steady(band.gain, band.gain_target, smooth) && steady(band.aud, aud_target, smooth)
                && band.bypass_fade == if band.bypass { 1.0 } else { 0.0 }
        };
        // A running twin keeps the state moving, so silence is not skipped while one is in use.
        let twin_needed = self.bypass_twin_needed();
        if (0..active).any(|b| self.bands[b].twin_w != 0.0 || (self.bands[b].bypass && twin_needed)) { return false; }
        if !(0..active).all(band_steady) { return false; }
        if (self.out_on && !self.out_clip.settled()) || !self.single.settled() || !self.twin.settled() { return false; }
        if !(0..active).all(|b| { let band = &self.bands[b]; (band.bypass && band.bypass_fade >= 1.0) || band.clip.settled() }) { return false; }
        if !self.single.rings_settled() || !self.twin.rings_settled() || (self.out_on && !self.out_clip.rings_settled()) { return false; }
        if !(0..active).all(|b| { let band = &self.bands[b]; (band.bypass && band.bypass_fade >= 1.0) || band.clip.rings_settled() }) { return false; }
        let lat = self.twin.latency();
        if lat > 0 && (0..active).any(|b| !self.bands[b].dry_band[0].uniform() || !self.bands[b].dry_band[1].uniform()) { return false; }
        let out_lat = self.out_clip.latency();
        out_lat == 0 || self.out_dry.iter().chain(self.pre_delay.iter()).all(|d| d.uniform())
    }

    #[cfg(test)]
    fn state_settled(&self) -> Option<usize> {
        let period = self.crossover.silent_cycle()?;
        self.rest_settled().then_some(period)
    }

    fn finish_probe(&mut self, left: &[f32], right: &[f32], n: usize) -> bool {
        if !all_zero_bits(left) || !all_zero_bits(right) { return false; }
        let mut ok = true;
        for lane in 0..shared::HIST_LANES {
            match (const_bits(&self.hist_in[lane][..n]), const_bits(&self.hist_out[lane][..n])) {
                (Some(a), Some(b)) => self.hist_tmpl[lane] = [f32::from_bits(a), f32::from_bits(b)],
                _ => ok = false,
            }
        }
        let pre = [const_bits(&self.pre[0][..n]), const_bits(&self.pre[1][..n])];
        self.shared.read_tap(2, &mut self.band_l[0][..n]);
        self.shared.read_tap(3, &mut self.band_r[0][..n]);
        let post = [const_bits(&self.band_l[0][..n]), const_bits(&self.band_r[0][..n])];
        if let ([Some(a), Some(b)], [Some(c), Some(d)]) = (pre, post) {
            if ok && c == 0 && d == 0 {
                self.tap_tmpl = [[f32::from_bits(a), f32::from_bits(b)], [f32::from_bits(c), f32::from_bits(d)]];
                for c in 0..2 {
                    self.pre[c].fill(self.tap_tmpl[0][c]);
                    self.sum[c].fill(self.tap_tmpl[1][c]);
                }
                return true;
            }
        }
        false
    }

    fn skip_history(&mut self, n: usize) {
        // min/max with a fixed operand is idempotent (equal operands keep their bits, also +-0 on x86_64), so n samples fold once.
        let tmpl = self.hist_tmpl;
        let fold = |col: &mut [f32; 4], lane: usize| {
            let (a, b) = (tmpl[lane][0], tmpl[lane][1]);
            *col = [col[0].min(a), col[1].max(a), col[2].min(b), col[3].max(b)];
        };
        for (lane, col) in self.hist_col.iter_mut().enumerate() { fold(col, lane); }
        self.hist_fill += n;
        while self.hist_fill >= self.hist_len {
            self.shared.push_history(&self.hist_col);
            self.hist_fill -= self.hist_len;
            self.hist_col = [EMPTY_COL; shared::HIST_LANES];
            if self.hist_fill > 0 {
                for (lane, col) in self.hist_col.iter_mut().enumerate() { fold(col, lane); }
            }
        }
    }

    fn skip_block(&mut self, left: &mut [f32], right: &mut [f32]) {
        let n = left.len();
        self.share_single();
        let active = self.bands_active;
        for b in 0..MAX_BANDS {
            let clip = (b < active && !(self.bands[b].bypass && self.bands[b].bypass_fade >= 1.0)).then_some(&self.bands[b].clip);
            share_band(&self.shared, b, clip, clip.is_some(), 0.0, -200.0);
        }
        self.share_output();
        self.shared.push_taps_const([self.pre[0][0], self.pre[1][0], self.sum[0][0], self.sum[1][0]], n);
        self.skip_history(n);
        self.shared.peaks([0.0; 2], [0.0; 2]);
        if self.cross_period > 1 { self.crossover.advance_zero(n % self.cross_period); }
        if n > 0 && !self.autogain.feed_fixed(n) {
            self.autogain.feed(left, right, &self.sum[0][..n], &self.sum[1][..n]);
        }
        self.autogain.apply(left, right);
        self.shared.set_auto_gain(self.autogain.gain_db());
        self.single.advance_zero(n);
        self.twin.advance_zero(n);
        if self.out_on { self.out_clip.advance_zero(n); }
        for b in 0..active {
            if !(self.bands[b].bypass && self.bands[b].bypass_fade >= 1.0) { self.bands[b].clip.advance_zero(n); }
        }
    }

    /// Folds this block's lane signals into history columns and publishes each full column.
    fn gather_history(&mut self, n: usize) {
        for i in 0..n {
            for (lane, col) in self.hist_col.iter_mut().enumerate() {
                let (a, b) = (self.hist_in[lane][i], self.hist_out[lane][i]);
                *col = [col[0].min(a), col[1].max(a), col[2].min(b), col[3].max(b)];
            }
            self.hist_fill += 1;
            if self.hist_fill >= self.hist_len {
                self.shared.push_history(&self.hist_col);
                self.hist_col = [EMPTY_COL; shared::HIST_LANES];
                self.hist_fill = 0;
            }
        }
    }

    /// Band `b`'s Drive, Ceiling and Gain in force: the all-bands set plus the band's own offset
    /// (up to 48 dB of range per band; a ceiling never goes above 0 dBFS).
    pub fn band_settings(values: &[f32], b: usize) -> [f32; 3] {
        let bl = BANDS[b];
        [
            (values[P_ALL_DRIVE] + values[bl.drive]).clamp(-24.0, 48.0),
            (values[P_ALL_CEILING] + values[bl.ceiling]).clamp(-48.0, 0.0),
            (values[P_ALL_GAIN] + values[bl.gain]).clamp(-48.0, 48.0),
        ]
    }

    fn apply_band(&mut self, b: usize) {
        let [drive, ceiling, gain] = Self::band_settings(&self.values, b);
        let band = &mut self.bands[b];
        band.clip.set_param(clip::index::DRIVE, drive);
        band.clip.set_param(clip::index::CEILING, ceiling);
        band.gain_target = db_to_gain(gain);
    }

    /// Hands the drawn curve (or none) to every clipper that runs the selected algorithm.
    fn update_custom(&mut self) {
        let mut pts = [0.0f32; CURVE_POINTS];
        for (p, v) in pts.iter_mut().zip(&self.values[P_CURVE_BASE..P_CURVE_BASE + CURVE_POINTS]) {
            *p = v / 100.0;
        }
        let on = self.values[P_CURVE_ON] >= 0.5;
        for c in self.clippers() {
            c.set_custom(on.then_some(&pts));
        }
        for b in &mut self.bands {
            b.twin.set_custom(on.then_some(&pts));
        }
    }
}

impl Plugin for OpenClipMultiband {
    fn state_is_parameters_only(&self) -> bool {
        true
    }

    fn info(&self) -> &'static PluginInfo {
        &INFO
    }

    fn prepare(&mut self, sample_rate: f32, max_block: usize, _channels: usize) {
        self.clear_silent();
        self.sample_rate = sample_rate.max(1.0);
        self.max_block = max_block.max(1);
        let sr = self.sample_rate;
        let block = self.max_block;
        self.crossover.prepare(sr);
        for c in self.clippers() {
            c.prepare(sr, block);
        }
        for b in &mut self.bands {
            b.twin.prepare(sr, block);
        }
        self.out_clip.prepare(sr, block);
        let dry_len = self.twin.max_latency().max(self.out_clip.max_latency()) + 2;
        for b in &mut self.bands {
            b.dry_band[0].alloc(dry_len);
            b.dry_band[1].alloc(dry_len);
            b.twin_pad[0].alloc(dry_len);
            b.twin_pad[1].alloc(dry_len);
            b.gain = b.gain_target;
            b.bypass_fade = if b.bypass { 1.0 } else { 0.0 };
        }
        for d in self.out_dry.iter_mut().chain(self.pre_delay.iter_mut()) {
            d.alloc(dry_len);
        }
        self.out_fade = if self.out_on { 1.0 } else { 0.0 };
        let buf = || vec![0.0f32; block];
        self.band_l = std::array::from_fn(|_| buf());
        self.band_r = std::array::from_fn(|_| buf());
        for v in [&mut self.band_dry, &mut self.ref_raw, &mut self.single_buf, &mut self.dry_buf, &mut self.pre, &mut self.ag_raw, &mut self.sum] {
            *v = [buf(), buf()];
        }
        self.mono = buf();
        self.twin_buf = [buf(), buf()];
        self.hist_in = std::array::from_fn(|_| buf());
        self.hist_out = std::array::from_fn(|_| buf());
        self.hist_len = (sr * shared::HIST_SECONDS_PER_COL).round().max(1.0) as usize;
        (self.hist_col, self.hist_fill) = ([EMPTY_COL; shared::HIST_LANES], 0);

        self.smooth = 1.0 - (-1.0 / (0.005 * sr)).exp();
        self.fade_step = 1.0 / (FADE_MS * 1e-3 * sr);
        self.dip_step = 1.0 / (DIP_MS * 1e-3 * sr);
        self.delta_step = 1.0 / (DELTA_GLIDE_MS * 1e-3 * sr);
        self.delta_mix = if self.delta { 1.0 } else { 0.0 };
        if self.topology_pending() {
            self.apply_topology();
        }
        self.start_bypass();
        let any_solo = (0..self.bands_active).any(|b| self.bands[b].solo);
        for b in &mut self.bands {
            b.aud = if any_solo {
                if b.solo { 1.0 } else { 0.0 }
            } else if b.mute {
                0.0
            } else {
                1.0
            };
        }
        self.dip = 1.0;
        self.autogain = autogain::AutoGain::new(sr, self.values[P_AUTO_GAIN] >= 0.5);
        self.in_gain = self.in_gain_target;
        self.out_gain = self.out_gain_target;
        self.blend = self.blend_target;
        self.mix = self.mix_target;
        self.shared.set_sample_rate(sr);
    }

    fn set_offline(&mut self, offline: bool) {
        if offline && !self.offline {
            self.restart_auto_gain();
        }
        self.offline = offline;
    }

    fn reset(&mut self) {
        self.clear_silent();
        self.crossover.reset();
        for c in self.clippers() {
            c.reset();
        }
        self.out_clip.reset();
        for b in &mut self.bands {
            b.dry_band[0].clear();
            b.dry_band[1].clear();
            b.gain = b.gain_target;
            b.bypass_fade = if b.bypass { 1.0 } else { 0.0 };
        }
        self.start_bypass();
        for d in self.out_dry.iter_mut().chain(self.pre_delay.iter_mut()) {
            d.clear();
        }
        self.out_fade = if self.out_on { 1.0 } else { 0.0 };
        self.in_gain = self.in_gain_target;
        self.out_gain = self.out_gain_target;
        self.blend = self.blend_target;
        self.mix = self.mix_target;
        if self.offline {
            self.restart_auto_gain();
        }
    }

    fn set_param(&mut self, id: &str, value: f32) -> bool {
        match INFO.params.iter().position(|p| p.id == id) {
            Some(i) => self.set_param_index(i, value),
            None => false,
        }
    }

    fn set_param_index(&mut self, index: usize, value: f32) -> bool {
        let Some(info) = INFO.params.get(index) else { return false };
        self.clear_silent();
        let value = info.clamp(value);
        self.values[index] = value;
        self.shared.set_param(index, value);
        let topology = |p: &mut Self| {
            if p.max_block == 0 {
                p.apply_topology();
            }
        };
        match index {
            P_INPUT => self.in_gain_target = db_to_gain(value),
            P_OUTPUT => self.out_gain_target = db_to_gain(value),
            P_ZERO_LATENCY => {
                self.zero_want = value >= 0.5;
                topology(self);
            }
            P_AUTO_GAIN => self.autogain.on = value >= 0.5,
            P_DELTA => self.delta = value >= 0.5,
            P_BAND_COUNT => {
                self.bands_want = (value.round() as usize + 1).clamp(1, MAX_BANDS);
                topology(self);
            }
            P_XOVER_SLOPE => {
                self.slope_want = Slope::from_param(value);
                topology(self);
            }
            i if (P_XOVER_BASE..P_XOVER_BASE + MAX_SPLITS).contains(&i) => self.crossover.set_freq(i - P_XOVER_BASE, value),
            P_ALGORITHM | P_SHAPE | P_CHARACTER | P_AA | P_OVERSAMPLING => {
                let local = match index {
                    P_ALGORITHM => clip::index::ALGORITHM,
                    P_SHAPE => clip::index::SHAPE,
                    P_CHARACTER => clip::index::CHARACTER,
                    P_AA => clip::index::AA,
                    _ => clip::index::OS,
                };
                for c in self.clippers() {
                    c.set_param(local, value);
                }
                // The bypass twins take quality only when they restart, so a change never dips one still crossfading.
                if !matches!(index, P_AA | P_OVERSAMPLING) {
                    // The twin holds only Honey (0) and Ember (1), so the algorithm index maps onto those two.
                    let twin_value = if local == clip::index::ALGORITHM {
                        if value.round() as usize == clip::engine_index("Ember").unwrap_or(usize::MAX) { 1.0 } else { 0.0 }
                    } else {
                        value
                    };
                    for b in &mut self.bands {
                        b.twin.set_param(local, twin_value);
                    }
                }
            }
            P_BLEND => self.blend_target = value / 100.0,
            P_MIX => self.mix_target = value / 100.0,
            P_SINGLE_DRIVE => self.single.set_param(clip::index::DRIVE, value),
            P_SINGLE_CEILING => self.single.set_param(clip::index::CEILING, value),
            P_OUT_CEILING_ON => self.out_on = value >= 0.5,
            P_OUT_CEILING => self.out_clip.set_param(clip::index::CEILING, value),
            P_BANDS_OPEN => {}
            P_ALL_DRIVE | P_ALL_CEILING | P_ALL_GAIN => {
                for b in 0..MAX_BANDS {
                    self.apply_band(b);
                }
            }
            i if i == P_CURVE_ON || (P_CURVE_BASE..P_CURVE_BASE + CURVE_POINTS).contains(&i) => self.update_custom(),
            i => {
                let Some(b) = i.checked_sub(P_BAND_BASE).map(|k| k / BAND_STRIDE).filter(|&b| b < MAX_BANDS) else { return false };
                let bl = BANDS[b];
                let band = &mut self.bands[b];
                match i {
                    _ if i == bl.solo => band.solo = value >= 0.5,
                    _ if i == bl.mute => band.mute = value >= 0.5,
                    _ if i == bl.bypass => band.bypass = value >= 0.5,
                    _ => self.apply_band(b),
                }
            }
        }
        true
    }

    fn param(&self, id: &str) -> Option<f32> {
        INFO.params.iter().position(|p| p.id == id).map(|i| self.values[i])
    }

    fn supported_layouts(&self) -> &'static [IoConfig] {
        LAYOUTS
    }

    fn process(&mut self, io: &mut [&mut [f32]], frames: usize) {
        if self.max_block == 0 {
            return;
        }
        let mut mono = std::mem::take(&mut self.mono);
        let Some((first, rest)) = io.split_first_mut() else { return };
        let mut start = 0;
        while start < frames {
            let n = (frames - start).min(self.max_block);
            let l = &mut first[start..start + n];
            match rest.first_mut() {
                Some(r) => self.run(l, &mut r[start..start + n]),
                None => {
                    let r = &mut mono[..n];
                    r.copy_from_slice(l);
                    self.run(l, r);
                }
            }
            start += n;
        }
        self.mono = mono;
    }

    fn latency(&self) -> usize {
        self.total_latency()
    }

    fn tail(&self) -> openplugin::core::Tail {
        openplugin::core::Tail::Finite((TAIL_MS * 1e-3 * self.sample_rate).ceil() as u32)
    }

    /// The algorithms' time constants are designed for 8 kHz and up.
    fn accepts_sample_rate(&self, sample_rate: f32) -> bool {
        sample_rate >= 8_000.0 && openplugin::core::sample_rate_supported(f64::from(sample_rate))
    }

    fn max_latency(&self) -> Option<usize> {
        // The filters' delays are fixed in samples, so a time bound would be too small at low rates.
        Some(self.twin.max_latency() + self.out_clip.max_latency())
    }

    fn meters(&self) -> MeterFrame {
        let mut m = MeterFrame::SILENT;
        let bands = (0..self.bands_active).filter(|&b| !self.bands[b].bypass && !self.bands[b].mute).map(|b| self.bands[b].clip.meters().reduction_db);
        let out = if self.out_on { self.out_clip.meters().reduction_db } else { 0.0 };
        m.reduction_db = bands.chain([self.single.meters().reduction_db, out]).fold(0.0f32, f32::max);
        m
    }

    fn editor_state(&self) -> Option<EditorState> {
        Some(self.shared.clone())
    }

    fn note_ports(&self) -> NotePorts {
        NotePorts { input: false, output: false }
    }

    fn lv2_uri(&self) -> Option<&'static str> {
        Some("https://opengrid.studio/plugins/openclipmultiband")
    }

    fn aax_ids(&self) -> Option<openplugin::core::AaxIds> {
        Some(openplugin::core::AaxIds { manufacturer: *b"OpGd", product: *b"OCMb", mono: *b"OCbM", stereo: *b"OCbS" })
    }
}

openplugin::targets::export_clap!(OpenClipMultiband, editor = make_editor);
openplugin::targets::export_lv2!(OpenClipMultiband, editor = make_editor);
openplugin::targets::export_shell!(OpenClipMultiband, editor = make_editor);

#[cfg(test)]
mod tests {
    use super::*;

    fn block(p: &mut OpenClipMultiband, l: &mut [f32], r: &mut [f32]) {
        let n = l.len();
        let mut io: [&mut [f32]; 2] = [l, r];
        p.process(&mut io, n);
    }

    fn engine(label: &str) -> f32 {
        clip::engine_index(label).expect(label) as f32
    }

    fn tones(n: usize, amp: f32) -> Vec<f32> {
        (0..n).map(|i| amp * (0.4 * (i as f32 * 0.013).sin() + 0.35 * (i as f32 * 0.17).sin() + 0.25 * (i as f32 * 1.2).sin())).collect()
    }

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0f32, |m, v| m.max(v.abs()))
    }

    #[test]
    fn params_are_unique_and_layout_is_complete() {
        let ids: std::collections::HashSet<_> = INFO.params.iter().map(|p| p.id).collect();
        assert_eq!(ids.len(), INFO.params.len());
        // AAX truncates parameter display names to 31 chars: keep every name unique within 31 chars.
        let mut names31 = std::collections::HashSet::new();
        for p in INFO.params {
            let short: String = p.name.chars().take(31).collect();
            assert!(names31.insert(short.clone()), "duplicate 31-char parameter name: {short:?} ({})", p.id);
        }
        assert_eq!(BANDS[MAX_BANDS - 1].bypass + 1, INFO.params.len());
        assert_eq!(INFO.params[BANDS[2].ceiling].id, "b3.ceiling");
        assert_eq!(INFO.params[P_OUT_CEILING].id, "outCeiling");
    }

    #[test]
    fn db_controls_move_in_whole_steps_and_ceilings_in_tenths() {
        for p in INFO.params.iter().filter(|p| matches!(p.unit, Unit::Db)) {
            assert!(p.steps > 1, "{} is not stepped", p.id);
            let unit = if p.id.to_lowercase().ends_with("ceiling") { 0.1 } else { 1.0 };
            let on_grid = |v: f32| ((v / unit) - (v / unit).round()).abs() < 1e-3;
            assert!(on_grid(p.default), "{} default {}", p.id, p.default);
            for v in [p.min + 0.37, (p.min + p.max) * 0.5 + 0.21, p.max - 0.04] {
                let c = p.clamp(v);
                assert!(on_grid(c), "{}: {v} -> {c}", p.id);
            }
        }
    }

    #[test]
    fn defaults_resolve() {
        let p = OpenClipMultiband::default();
        assert_eq!(p.param("algorithm"), Some(engine(DEFAULT_ENGINE)));
        assert_eq!(p.param("aa"), Some(0.0));
        assert_eq!(p.param("oversampling"), Some(0.0));
        assert_eq!(p.param("bandsOpen"), Some(0.0));
        assert_eq!(p.param("curve16"), Some(100.0));
        assert_eq!(p.param("curve4"), Some(50.0));
        // Every curve point default is on the parameter's 1 % grid (F8: off-grid defaults moved on reopen).
        let points: Vec<f32> = (1..=CURVE_POINTS).map(|k| p.param(&format!("curve{k}")).unwrap()).collect();
        assert_eq!(&points[..8], &[13.0, 25.0, 38.0, 50.0, 63.0, 75.0, 88.0, 100.0]);
        assert!(points.iter().all(|v| v.fract() == 0.0));
        assert!(p.param("outCeiling").is_some_and(|c| (c + 1.0).abs() < 1e-4));
        assert_eq!(p.param("blend"), Some(100.0));
        assert_eq!(p.param("mix"), Some(100.0));
    }

    /// The core promise: below the ceiling, single, multi and dry are the same signal, so any blend
    /// of them nulls against the dry reference in Delta, for every algorithm, band count and slope.
    #[test]
    fn all_three_paths_are_phase_aligned_for_every_algorithm() {
        let mut worst = Vec::new();
        for (a, (label, _)) in clip::ENGINES.iter().enumerate() {
            for (bands, slope) in [(3usize, 0.0f32), (5, 1.0), (6, 2.0)] {
                let mut p = OpenClipMultiband::default();
                p.set_param_index(P_ALGORITHM, a as f32);
                p.set_param("bandCount", (bands - 1) as f32);
                p.set_param("xoverSlope", slope);
                p.set_param("blend", 50.0);
                p.set_param("mix", 50.0);
                p.set_param("outCeilingOn", 0.0);
                p.set_param("delta", 1.0);
                p.prepare(48_000.0, 256, 2);
                let src = tones(6000, 0.01);
                let (mut l, mut r) = (src.clone(), src.clone());
                block(&mut p, &mut l, &mut r);
                let res = peak(&l[3000..]);
                if res > 1e-4 {
                    worst.push(format!("{label} bands {bands} slope {slope}: residual {res:.2e} (signal 1e-2)"));
                }
            }
        }
        assert!(worst.is_empty(), "paths not aligned:\n{}", worst.join("\n"));
    }

    #[test]
    fn mix_zero_with_output_ceiling_off_is_a_delayed_wire() {
        let mut p = OpenClipMultiband::default();
        p.set_param_index(P_ALGORITHM, engine("Flint"));
        p.set_param("bandCount", 0.0);
        p.set_param("mix", 0.0);
        p.set_param("outCeilingOn", 0.0);
        p.prepare(48_000.0, 256, 2);
        let src = tones(2048, 0.5);
        let (mut l, mut r) = (src.clone(), src.clone());
        block(&mut p, &mut l, &mut r);
        let lat = p.latency();
        assert!(lat < 1000, "{lat}");
        let err = l[lat..].iter().zip(&src).fold(0.0f32, |m, (a, b)| m.max((a - b).abs()));
        assert!(err < 1e-6, "{err}");
    }

    #[test]
    fn blend_picks_single_or_multi_and_the_output_ceiling_holds() {
        let run = |setup: &dyn Fn(&mut OpenClipMultiband)| {
            let mut p = OpenClipMultiband::default();
            p.set_param("outCeilingOn", 0.0);
            setup(&mut p);
            p.prepare(48_000.0, 256, 2);
            let src = tones(8192, 1.5);
            let (mut l, mut r) = (src.clone(), src.clone());
            block(&mut p, &mut l, &mut r);
            peak(&l[2048..])
        };
        // All single at -12 dB: the single clipper alone sets the peak.
        // No ADAA: the curve itself never passes the ceiling (the ADAA methods may overshoot it).
        let single = run(&|p| {
            p.set_param("aa", 2.0);
            p.set_param("blend", 0.0);
            p.set_param("singleCeiling", -12.0);
        });
        assert!(single <= db_to_gain(-12.0) + 1e-4, "{single}");
        // All multi with every band at -12 dB: the bands clip, the single setting is ignored.
        let multi = run(&|p| {
            p.set_param("aa", 2.0);
            p.set_param("singleCeiling", -24.0);
            for b in &BANDS {
                p.set_param_index(b.ceiling, -12.0);
            }
        });
        assert!(multi > db_to_gain(-12.0) && multi < 4.0 * db_to_gain(-12.0), "{multi}");
        // Half dry, then the output ceiling catches what the dry signal brings back.
        let capped = run(&|p| {
            p.set_param("mix", 50.0);
            p.set_param("outCeilingOn", 1.0);
            p.set_param("outCeiling", -3.0);
        });
        assert!(capped <= db_to_gain(-3.0) + 1e-3, "{capped}");
    }

    #[test]
    fn solo_mute_bypass_and_band_gain_act_independently() {
        let sr = 48_000.0;
        let run_sine = |freq: f32, setup: &dyn Fn(&mut OpenClipMultiband)| -> f32 {
            let mut p = OpenClipMultiband::default();
            p.set_param("outCeilingOn", 0.0);
            setup(&mut p);
            p.prepare(sr, 256, 2);
            let n = 8192;
            let mut l: Vec<f32> = (0..n).map(|i| 0.4 * (2.0 * std::f32::consts::PI * freq * i as f32 / sr).sin()).collect();
            let mut r = l.clone();
            block(&mut p, &mut l, &mut r);
            (l[n / 2..].iter().map(|v| v * v).sum::<f32>() / (n / 2) as f32).sqrt()
        };
        // Solo Band 1 (20..120 Hz): 60 Hz passes, 2 kHz is silenced.
        let low_solo = run_sine(60.0, &|p| {
            p.set_param("b1.solo", 1.0);
        });
        let hi_solo = run_sine(2000.0, &|p| {
            p.set_param("b1.solo", 1.0);
        });
        assert!(low_solo > 0.25 && hi_solo < 0.005, "solo: low={low_solo} hi={hi_solo}");
        // Mute Band 1: 60 Hz is an octave under the 120 Hz split, so only the LR4 skirt remains.
        let low_mute = run_sine(60.0, &|p| {
            p.set_param("b1.mute", 1.0);
        });
        let hi_mute = run_sine(2000.0, &|p| {
            p.set_param("b1.mute", 1.0);
        });
        assert!(low_mute < 0.02 && hi_mute > 0.25, "mute: low={low_mute} hi={hi_mute}");
        // Band 4 (3k..20k) gain +6 dB lifts 12 kHz by +6 dB without touching 60 Hz.
        let base_hi = run_sine(12_000.0, &|_| {});
        let boosted_hi = run_sine(12_000.0, &|p| {
            p.set_param("b4.gain", 6.0);
        });
        let base_low = run_sine(60.0, &|_| {});
        let boosted_low = run_sine(60.0, &|p| {
            p.set_param("b4.gain", 6.0);
        });
        assert!((boosted_hi / base_hi - db_to_gain(6.0)).abs() < 0.02, "hi ratio {}", boosted_hi / base_hi);
        assert!((boosted_low / base_low - 1.0).abs() < 0.02, "low ratio {}", boosted_low / base_low);
        // Band Bypass skips Band 1's clipper.
        let clipped = run_sine(60.0, &|p| {
            p.set_param("b1.ceiling", -24.0);
        });
        let bypassed = run_sine(60.0, &|p| {
            p.set_param("b1.ceiling", -24.0);
            p.set_param("b1.bypass", 1.0);
        });
        assert!(clipped < base_low * 0.5 && (bypassed / base_low - 1.0).abs() < 0.02, "clip={clipped} byp={bypassed} base={base_low}");
    }

    /// Left output of `input` in 64-sample blocks, with `params` set first.
    fn render_left(params: &[(&str, f32)], input: &[f32]) -> Vec<f32> {
        let mut p = OpenClipMultiband::default();
        p.prepare(48_000.0, 64, 2);
        for (id, v) in params {
            assert!(p.set_param(id, *v), "{id}");
        }
        let mut out = Vec::with_capacity(input.len());
        for chunk in input.chunks(64) {
            let (mut l, mut r) = (chunk.to_vec(), chunk.to_vec());
            block(&mut p, &mut l, &mut r);
            out.extend_from_slice(&l);
        }
        out
    }

    #[test]
    #[cfg_attr(debug_assertions, ignore = "release only: 72 renders of 24000 samples")]
    fn bypassed_band_matches_dry_once_its_twin_settles() {
        let input: Vec<f32> = (0..24_000).map(|n| 0.3 * (std::f32::consts::TAU * 1000.0 * n as f32 / 48_000.0).sin()).collect();
        for aa in [0.0, 1.0, 2.0] {
            for os in [0.0, 1.0] {
                for algo in ["Honey", "Flint", "Ghost", "Ember", "Magnet", "Volt"] {
                    let base = [("algorithm", engine(algo)), ("aa", aa), ("oversampling", os), ("outCeilingOn", 0.0), ("bandCount", 0.0)];
                    let (mut dry_p, mut byp_p) = (base.to_vec(), base.to_vec());
                    dry_p.push(("mix", 0.0));
                    byp_p.push(("b1.bypass", 1.0));
                    let (dry, byp) = (render_left(&dry_p, &input), render_left(&byp_p, &input));
                    let peak = (12_000..input.len()).map(|i| (byp[i] - dry[i]).abs()).fold(0.0f32, f32::max);
                    assert!(peak < 1e-6, "aa {aa} os {os} {algo}: bypassed band is {peak:e} off Dry");
                }
            }
        }
    }

    /// A session can load with a band bypassed, and hosts reset at every start: the first sample counts too.
    #[test]
    fn bypassed_band_matches_dry_from_the_first_sample() {
        let input: Vec<f32> = (0..2_400).map(|n| 0.3 * (std::f32::consts::TAU * 1000.0 * n as f32 / 48_000.0).cos()).collect();
        for (aa, os, algo) in [(0.0, 0.0, "Honey"), (1.0, 0.0, "Honey"), (1.0, 1.0, "Honey"), (0.0, 1.0, "Volt"), (0.0, 0.0, "Ember")] {
            let make = |extra: (&str, f32)| {
                let mut p = OpenClipMultiband::default();
                for (id, v) in [("algorithm", engine(algo)), ("aa", aa), ("oversampling", os), ("outCeilingOn", 0.0), ("bandCount", 0.0), extra] {
                    assert!(p.set_param(id, v), "{id}");
                }
                p.prepare(48_000.0, 64, 2);
                p
            };
            let (mut dry, mut byp) = (make(("mix", 0.0)), make(("b1.bypass", 1.0)));
            for start in ["fresh", "reset", "prepare", "Zero Latency on", "Zero Latency off"] {
                for p in [&mut dry, &mut byp] {
                    match start {
                        "reset" => p.reset(),
                        "prepare" => p.prepare(48_000.0, 64, 2),
                        "Zero Latency on" => assert!(p.set_param("zeroLatency", 1.0)),
                        "Zero Latency off" => assert!(p.set_param("zeroLatency", 0.0)),
                        _ => {}
                    }
                }
                for (k, x) in input.chunks(64).enumerate() {
                    let [d, b] = [&mut dry, &mut byp].map(|p| {
                        let (mut l, mut r) = (x.to_vec(), x.to_vec());
                        block(p, &mut l, &mut r);
                        l
                    });
                    let peak = d.iter().zip(&b).map(|(d, b)| (d - b).abs()).fold(0.0f32, f32::max);
                    assert!(peak < 1e-6, "aa {aa} os {os} {algo}, {start}, block {k}: bypassed band is {peak:e} off Dry");
                }
            }
        }
    }

    #[test]
    #[cfg_attr(debug_assertions, ignore = "release only: six settled renders of 24000 samples")]
    fn bypassed_band_follows_each_algorithm_switched_to() {
        fn run_blocks(p: &mut OpenClipMultiband, x: &[f32]) -> Vec<f32> {
            let mut out = Vec::with_capacity(x.len());
            for c in x.chunks(64) {
                let (mut l, mut r) = (c.to_vec(), c.to_vec());
                block(p, &mut l, &mut r);
                out.extend_from_slice(&l);
            }
            out
        }
        let (mut dry, mut byp) = (OpenClipMultiband::default(), OpenClipMultiband::default());
        for (p, extra) in [(&mut dry, ("mix", 0.0)), (&mut byp, ("b1.bypass", 1.0))] {
            p.prepare(48_000.0, 64, 2);
            for (id, v) in [("bandCount", 0.0), ("outCeilingOn", 0.0), ("aa", 1.0), extra] {
                assert!(p.set_param(id, v), "{id}");
            }
        }
        let input: Vec<f32> = (0..6 * 24_000).map(|n| 0.3 * (std::f32::consts::TAU * 1000.0 * n as f32 / 48_000.0).sin()).collect();
        for (k, algo) in ["Honey", "Flint", "Ghost", "Ember", "Magnet", "Volt"].into_iter().enumerate() {
            for p in [&mut dry, &mut byp] {
                assert!(p.set_param("algorithm", engine(algo)), "{algo}");
            }
            let seg = &input[k * 24_000..(k + 1) * 24_000];
            let (d, b) = (run_blocks(&mut dry, seg), run_blocks(&mut byp, seg));
            let peak = (12_000..seg.len()).map(|i| (b[i] - d[i]).abs()).fold(0.0f32, f32::max);
            assert!(peak < 1e-6, "switched to {algo} while bypassed: {peak:e} off Dry");
        }
    }

    /// Largest sample step while `change` is set under a bypassed band: (steady step before it, largest step across it).
    fn steps_across_switch(setup: &[(&str, f32)], change: (&str, f32)) -> (f32, f32) {
        let mut p = OpenClipMultiband::default();
        p.prepare(48_000.0, 64, 2);
        for &(id, v) in [("bandCount", 0.0), ("outCeilingOn", 0.0), ("mix", 100.0), ("blend", 100.0), ("b1.bypass", 1.0)].iter().chain(setup) {
            assert!(p.set_param(id, v), "{id}");
        }
        let (switch_at, blocks) = (200usize, 340usize);
        let mut out = Vec::with_capacity(blocks * 64);
        for b in 0..blocks {
            if b == switch_at {
                assert!(p.set_param(change.0, change.1), "{}", change.0);
            }
            let (mut l, mut r) = (vec![0.0f32; 64], vec![0.0f32; 64]);
            for i in 0..64 {
                let t = (b * 64 + i) as f32 / 48_000.0;
                l[i] = 0.3 * (std::f32::consts::TAU * 200.0 * t).sin() + 0.7 * (std::f32::consts::TAU * 1000.0 * t).sin();
                r[i] = 0.9 * l[i];
            }
            block(&mut p, &mut l, &mut r);
            out.extend_from_slice(&l);
        }
        let step = |a: usize, b: usize| out[a..b].windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0f32, f32::max);
        let s = switch_at * 64;
        (step(100 * 64, s), step(s - 1, s + 4096))
    }

    #[test]
    #[cfg_attr(debug_assertions, ignore = "release only: eight switches of 340 blocks")]
    fn switching_a_bypassed_band_adds_no_step() {
        let cases = vec![
            (vec![("aa", 0.0)], ("aa", 1.0)),
            (vec![("aa", 1.0)], ("aa", 0.0)),
            (vec![("aa", 2.0)], ("aa", 1.0)),
            (vec![("aa", 0.0), ("oversampling", 0.0)], ("oversampling", 1.0)),
            (vec![("aa", 0.0), ("oversampling", 1.0)], ("oversampling", 0.0)),
            (vec![("aa", 1.0), ("oversampling", 1.0)], ("oversampling", 2.0)),
            (vec![("aa", 0.0), ("algorithm", engine("Honey"))], ("algorithm", engine("Ember"))),
            (vec![("aa", 0.0), ("algorithm", engine("Ember"))], ("algorithm", engine("Honey"))),
        ];
        for (setup, change) in cases {
            let (steady, across) = steps_across_switch(&setup, change);
            assert!(across <= 1.05 * steady, "{change:?} after {setup:?}: step {across} is {:.3} x the steady {steady}", across / steady);
        }
    }

    #[test]
    fn zero_latency_reports_and_is_zero() {
        let mut p = OpenClipMultiband::default();
        p.prepare(48_000.0, 256, 2);
        let normal = p.latency();
        assert!(normal > 0);
        p.set_param("zeroLatency", 1.0);
        for _ in 0..4 {
            block(&mut p, &mut vec![0.0; 256], &mut vec![0.0; 256]);
        }
        assert_eq!(p.latency(), 0);
        p.set_param("zeroLatency", 0.0);
        for _ in 0..4 {
            block(&mut p, &mut vec![0.0; 256], &mut vec![0.0; 256]);
        }
        assert_eq!(p.latency(), normal);
    }

    /// Prepares with No ADAA and the output ceiling off (the issue's setup) and `init` set, switches once, and
    /// feeds one impulse at the start of block `at`. Returns the latency read before that block and where the
    /// impulse came out, or `None` if the switch's fade ate it.
    fn impulse_after_switch(init: &[(&str, f32)], switch: (&str, f32), at: usize) -> (usize, Option<usize>) {
        const B: usize = 64;
        let mut p = OpenClipMultiband::default();
        p.set_param("aa", 2.0);
        p.set_param("outCeilingOn", 0.0);
        for &(id, v) in init {
            p.set_param(id, v);
        }
        p.prepare(48_000.0, B, 2);
        for _ in 0..8 {
            block(&mut p, &mut vec![0.0; B], &mut vec![0.0; B]);
        }
        p.set_param(switch.0, switch.1);
        let mut out = Vec::new();
        let mut reported = 0;
        for b in 0..at + 12 {
            if b == at {
                reported = p.latency();
            }
            let mut l = vec![0.0f32; B];
            if b == at {
                l[0] = 0.5;
            }
            let mut r = l.clone();
            block(&mut p, &mut l, &mut r);
            out.extend(l);
        }
        let (mut peak_at, mut peak) = (0, 0.0f32);
        for (i, v) in out[at * B..].iter().enumerate() {
            if v.abs() > peak {
                (peak_at, peak) = (i, v.abs());
            }
        }
        (reported, (peak > 1e-6).then_some(peak_at))
    }

    /// The latency read before a block must name the delay that block's audio has, so a switch is reported
    /// when its audio changes. The fade ends at 240 samples (5 ms at 48 kHz) and the switch lands on the next
    /// 64-sample block, 256. An impulse that comes out a block or more before that must come out on the old
    /// chain, one that enters after it on the new chain. The last block before the switch can leave a residue
    /// (also on main), so there only the report is checked.
    #[test]
    fn reported_latency_changes_with_the_audio() {
        type Setting = (&'static str, f32);
        const B: usize = 64;
        const SWITCH_AT: usize = 256;
        let switches: [(&[Setting], Setting); 4] = [
            (&[("oversampling", 0.0)], ("oversampling", 1.0)),
            (&[("oversampling", 1.0)], ("oversampling", 0.0)),
            (&[], ("zeroLatency", 1.0)),
            (&[("zeroLatency", 1.0)], ("zeroLatency", 0.0)),
        ];
        for (init, switch) in switches {
            // Settled on each side: the latency, and where an impulse peaks (a sample or two after it).
            let (old_lat, old_peak) = impulse_after_switch(init, ("aa", 2.0), 0);
            let both: Vec<(&str, f32)> = init.iter().copied().chain([switch]).collect();
            let (new_lat, new_peak) = impulse_after_switch(&both, ("aa", 2.0), 0);
            let (Some(old_peak), Some(new_peak)) = (old_peak, new_peak) else { panic!("{init:?}: no impulse in a settled chain") };
            for at in 0..6 {
                let (reported, found) = impulse_after_switch(init, switch, at);
                let start = at * B;
                let what = format!("{switch:?} after {init:?}, impulse in block {at}: reported {reported}, came out at {found:?}");
                if start + old_peak + B <= SWITCH_AT {
                    assert_eq!((reported, found), (old_lat, Some(old_peak)), "{what}");
                } else if start >= SWITCH_AT {
                    assert_eq!((reported, found), (new_lat, Some(new_peak)), "{what}");
                } else {
                    assert!(reported == old_lat || reported == new_lat, "{what}");
                }
            }
        }
    }

    #[test]
    fn switches_do_not_click() {
        let mut p = OpenClipMultiband::default();
        p.prepare(48_000.0, 64, 2);
        let mut prev = 0.0f32;
        let mut worst = 0.0f32;
        for b in 0..400 {
            match b {
                80 => p.set_param("zeroLatency", 1.0),
                160 => p.set_param("bandCount", 5.0),
                240 => p.set_param("blend", 0.0),
                280 => p.set_param("mix", 0.0),
                320 => p.set_param_index(P_ALGORITHM, engine("Ember")),
                360 => p.set_param("outCeilingOn", 0.0),
                _ => true,
            };
            let mut l: Vec<f32> = (0..64).map(|i| ((b * 64 + i) as f32 * 0.02).sin() * 0.4).collect();
            let mut r = l.clone();
            block(&mut p, &mut l, &mut r);
            for v in l {
                worst = worst.max((v - prev).abs());
                prev = v;
            }
        }
        assert_eq!(p.latency(), 0);
        assert_eq!(p.bands_active, 6);
        assert!(worst < 0.03, "click step {worst}");
    }

    #[test]
    fn history_shows_each_band_before_and_after_its_clipper() {
        let mut p = OpenClipMultiband::default();
        p.set_param("b1.ceiling", -12.0);
        p.prepare(48_000.0, 256, 2);
        let sr = 48_000.0;
        let n = 48_000;
        let mut l: Vec<f32> = (0..n).map(|i| 0.6 * (2.0 * std::f32::consts::PI * 60.0 * i as f32 / sr).sin()).collect();
        let mut r = l.clone();
        block(&mut p, &mut l, &mut r);
        let cols = p.shared.read_history(50);
        let last = cols.last().expect("history");
        // Band 1 (60 Hz) is clipped to -12 dB: its output range sits under its input range.
        let (inp, out) = (last[1][1] - last[1][0], last[1][3] - last[1][2]);
        assert!(inp > 0.9 && out < 2.0 * db_to_gain(-12.0) + 0.02, "band 1 in {inp} out {out}");
        // The whole lane: dry input against the final output.
        assert!(last[0][1] > 0.5 && last[0][3] > 0.1, "{:?}", last[0]);
    }

    #[test]
    fn all_bands_set_adds_to_each_band() {
        let mut p = OpenClipMultiband::default();
        p.set_param("allDrive", 6.0);
        p.set_param("b2.drive", 4.0);
        p.set_param("allCeiling", -20.0);
        p.set_param("b2.ceiling", -10.0);
        p.set_param("allGain", 3.0);
        assert_eq!(OpenClipMultiband::band_settings(&p.values, 0), [6.0, -20.0, 3.0]);
        assert_eq!(OpenClipMultiband::band_settings(&p.values, 1), [10.0, -30.0, 3.0]);
        // A band pulled 24 dB under an All Bands set at 0 dB: no drive into its clipper at -24 dB.
        p.set_param("allDrive", 0.0);
        p.set_param("b3.drive", -24.0);
        p.set_param("b3.ceiling", 24.0);
        assert_eq!(OpenClipMultiband::band_settings(&p.values, 2), [-24.0, 0.0, 3.0], "ceiling stops at 0 dBFS");
        // The one set clips the band: a 60 Hz tone comes out at the all-bands ceiling.
        let mut q = OpenClipMultiband::default();
        q.set_param("outCeilingOn", 0.0);
        q.set_param("aa", 2.0);
        q.set_param("allCeiling", -12.0);
        q.set_param("bandCount", 0.0);
        q.prepare(48_000.0, 256, 2);
        let n = 9600;
        let mut l: Vec<f32> = (0..n).map(|i| 0.9 * (2.0 * std::f32::consts::PI * 60.0 * i as f32 / 48_000.0).sin()).collect();
        let mut r = l.clone();
        block(&mut q, &mut l, &mut r);
        let pk = peak(&l[4800..]);
        assert!(pk <= db_to_gain(-12.0) + 1e-4, "{pk}");
    }

    #[test]
    fn drawn_curve_reaches_every_clipper() {
        let run = |on: bool| {
            let mut p = OpenClipMultiband::default();
            p.set_param("outCeilingOn", 0.0);
            p.set_param("aa", 2.0);
            p.set_param("bandCount", 0.0);
            for k in 1..=CURVE_POINTS {
                p.set_param(&format!("curve{k}"), 25.0);
            }
            p.set_param("curveDraw", if on { 1.0 } else { 0.0 });
            p.prepare(48_000.0, 256, 2);
            let src = tones(4096, 0.8);
            let (mut l, mut r) = (src.clone(), src.clone());
            block(&mut p, &mut l, &mut r);
            peak(&l[2048..])
        };
        assert!(run(true) < 0.26 && run(false) > 0.5, "{} {}", run(true), run(false));
    }

    #[test]
    fn spectrum_taps_line_up_at_unity() {
        let mut p = OpenClipMultiband::default();
        p.set_param("outCeilingOn", 0.0);
        p.prepare(48_000.0, 512, 2);
        for b in 0..8 {
            let mut l: Vec<f32> = (0..512).map(|i| ((b * 512 + i) as f32 * 0.03).sin() * 0.5).collect();
            let mut r = l.clone();
            block(&mut p, &mut l, &mut r);
        }
        let (mut pre, mut post) = (vec![0.0f32; 2048], vec![0.0f32; 2048]);
        p.shared.read_tap(0, &mut pre);
        p.shared.read_tap(2, &mut post);
        assert!(post.iter().any(|v| *v != 0.0));
        let max_err = pre.iter().zip(&post).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        assert!(max_err < 1e-5, "tap alignment error {max_err}");
    }

    /// Every control's text at its minimum, middle and maximum (knob display rules: at most three
    /// digits, whole dB except ceilings, no 0.x values).
    #[test]
    fn display_texts_follow_the_rules() {
        let mut bad = Vec::new();
        for p in INFO.params.iter().filter(|p| !p.group.starts_with("Band ") || p.group == "Band 1") {
            if matches!(p.unit, Unit::Toggle | Unit::Choice) {
                continue;
            }
            for v in [p.min, p.from_normalized(0.5), p.max, p.default] {
                let text = p.format(v);
                let digits = text.chars().filter(|c| c.is_ascii_digit()).count();
                let fraction = text.trim_start_matches('-').starts_with("0.") && !p.id.to_lowercase().ends_with("ceiling");
                if digits > 3 || fraction || text.starts_with("-0") && !text.starts_with("-0.") {
                    bad.push(format!("{}: {v} -> {text:?}", p.id));
                }
            }
        }
        assert!(bad.is_empty(), "{}", bad.join("\n"));
    }

    /// A render repeats bit for bit after a reset at any block size, and a host re-sending every
    /// value mid-render (as the VST3 shell does after main-thread writes) changes nothing audible.
    #[test]
    fn renders_repeat_at_any_block_size() {
        let n = 48_000;
        let mut seed = 9u32;
        let all: Vec<f32> = (0..n)
            .map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let burst = if (i / 6000) % 2 == 1 { 0.45 * ((seed >> 8) as f32 / (1u32 << 23) as f32 - 1.0) } else { 0.0 };
                burst + 0.5 * (i as f32 * 0.02).sin()
            })
            .collect();
        let mut p = OpenClipMultiband::default();
        p.set_param("allDrive", 6.0);
        p.prepare(48_000.0, 1024, 2);
        let render = |p: &mut OpenClipMultiband, blocks: &[usize], resend_at: Option<usize>| {
            p.reset();
            let (mut l, mut r) = (all.clone(), all.clone());
            let (mut at, mut k) = (0, 0);
            while at < n {
                if resend_at == Some(k) {
                    for (i, info) in INFO.params.iter().enumerate() {
                        let norm = info.to_normalized(p.values[i]);
                        p.set_param_index(i, info.from_normalized(norm));
                    }
                }
                let len = blocks[k % blocks.len()].min(n - at);
                block(p, &mut l[at..at + len], &mut r[at..at + len]);
                at += len;
                k += 1;
            }
            l
        };
        let first = render(&mut p, &[1024], None);
        let worst = |out: &[f32]| out.iter().zip(&first).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
        for blocks in [vec![1024], vec![512], vec![64], vec![1000, 24, 333, 1024]] {
            assert_eq!(worst(&render(&mut p, &blocks, None)), 0.0, "{blocks:?}");
        }
        let resent = worst(&render(&mut p, &[1024], Some(20)));
        assert!(resent < 1e-5, "re-sent values moved the output by {resent}");
    }

    /// The latency a host reads right after activation is the one the first block runs with, so a
    /// fresh engine never announces a change (the SDK reports any move it sees in a block).
    #[test]
    fn latency_is_final_before_the_first_block() {
        for (rate, aa, os, zero) in [(48_000.0, 0.0, 0.0, 0.0), (44_100.0, 1.0, 2.0, 0.0), (96_000.0, 2.0, 1.0, 0.0), (48_000.0, 0.0, 3.0, 1.0)] {
            let mut p = OpenClipMultiband::default();
            p.set_param("aa", aa);
            p.set_param("oversampling", os);
            p.set_param("zeroLatency", zero);
            p.prepare(rate, 256, 2);
            let at_prepare = p.latency();
            p.reset();
            let at_reset = p.latency();
            let (mut l, mut r) = (vec![0.1f32; 256], vec![0.1f32; 256]);
            block(&mut p, &mut l, &mut r);
            assert_eq!((at_prepare, at_reset), (p.latency(), p.latency()), "rate {rate} aa {aa} os {os} zero {zero}");
        }
    }

    /// The constant block passes of `run` must equal the plain per-sample loops bit for bit
    /// while their smoothers stand still.
    #[test]
    fn steady_block_passes_match_per_sample() {
        let smooth = 0.25f32;
        // One more step rounds away, so these values stand still without equalling their targets.
        let up2 = |x: f32| f32::from_bits(x.to_bits() + 2);
        let (gain, gain_to) = (1.0f32, up2(1.0));
        let (aud, aud_to) = (0.5f32, up2(0.5));
        assert!(steady(gain, gain_to, smooth) && steady(aud, aud_to, smooth));
        let n = 70;
        let bl: Vec<f32> = (0..n).map(|i| ((i * 37) % 101) as f32 / 50.0 - 1.0).collect();
        let br: Vec<f32> = (0..n).map(|i| ((i * 53) % 97) as f32 / 40.0 - 1.2).collect();
        let dl: Vec<f32> = (0..n).map(|i| ((i * 29) % 83) as f32 / 60.0 - 0.7).collect();
        let dr: Vec<f32> = (0..n).map(|i| ((i * 61) % 79) as f32 / 30.0 - 1.3).collect();
        let (mut g, mut a) = (gain, aud);
        let (mut hin, mut hout) = (vec![0.0f32; n], vec![0.0f32; n]);
        let (mut pl, mut pr) = (vec![0.0f32; n], vec![0.0f32; n]);
        let mut peak_plain = 0.0f32;
        for i in 0..n {
            hin[i] = 0.5 * (dl[i] + dr[i]) * gain;
            hout[i] = 0.5 * (bl[i] + br[i]);
            g += (gain_to - g) * smooth;
            a += (aud_to - a) * smooth;
            let al = bl[i] * g;
            let ar = br[i] * g;
            let wl = (al + (dl[i] - al) * 0.25) * a;
            let wr = (ar + (dr[i] - ar) * 0.25) * a;
            peak_plain = peak_plain.max(wl.abs()).max(wr.abs());
            pl[i] = wl;
            pr[i] = wr;
        }
        let mut hin2 = vec![0.0f32; n];
        let mut hout2 = vec![0.0f32; n];
        for (h, (l, r)) in hin2.iter_mut().zip(dl.iter().zip(dr.iter())) {
            *h = 0.5 * (l + r) * gain;
        }
        for (h, (l, r)) in hout2.iter_mut().zip(bl.iter().zip(br.iter())) {
            *h = 0.5 * (l + r);
        }
        let (mut pl2, mut pr2) = (bl.clone(), br.clone());
        for (x, d) in [(&mut pl2, &dl), (&mut pr2, &dr)] {
            x.iter_mut().zip(d).for_each(|(x, d)| {
                let al = *x * gain;
                *x = (al + (*d - al) * 0.25) * aud;
            });
        }
        let peak_block = peak(&pl2).max(peak(&pr2));
        let bits = |a: &[f32], b: &[f32]| a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits());
        assert!(bits(&hin, &hin2) && bits(&hout, &hout2) && bits(&pl, &pl2) && bits(&pr, &pr2));
        assert_eq!(peak_plain.to_bits(), peak_block.to_bits());
        // Blend/mix: a steady smoother is one constant over the whole block.
        let (blend, mix) = (0.5f32, 0.25f32);
        let (blend_to, mix_to) = (up2(blend), up2(mix));
        assert!(steady(blend, blend_to, smooth) && steady(mix, mix_to, smooth));
        let single: Vec<f32> = (0..n).map(|i| (i as f32 * 0.11).sin()).collect();
        let dry: Vec<f32> = (0..n).map(|i| (i as f32 * 0.07).cos()).collect();
        let sum: Vec<f32> = (0..n).map(|i| (i as f32 * 0.13).sin() * 0.5).collect();
        let (mut b, mut m) = (blend, mix);
        let mut plain = vec![0.0f32; n];
        for i in 0..n {
            b += (blend_to - b) * smooth;
            m += (mix_to - m) * smooth;
            let wet = single[i] + (sum[i] - single[i]) * b;
            plain[i] = dry[i] + (wet - dry[i]) * m;
        }
        let fast: Vec<f32> = single
            .iter()
            .zip(&sum)
            .zip(&dry)
            .map(|((s, u), d)| {
                let wet = s + (u - s) * blend;
                d + (wet - d) * mix
            })
            .collect();
        assert!(bits(&plain, &fast));
    }

    use openplugin::core::DenormalGuard;

    fn same_f32(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }

    fn guard(on: bool) -> Option<DenormalGuard> {
        if on && DenormalGuard::SUPPORTED { Some(DenormalGuard::new()) } else { None }
    }

    fn compare_block(on: &mut OpenClipMultiband, off: &mut OpenClipMultiband, l: &[f32], r: &[f32], what: &str) {
        let (mut l1, mut r1, mut l2, mut r2) = (l.to_vec(), r.to_vec(), l.to_vec(), r.to_vec());
        block(on, &mut l1, &mut r1);
        block(off, &mut l2, &mut r2);
        assert!(same_f32(&l1, &l2) && same_f32(&r1, &r2), "output differs: {what}");
    }

    fn shared_of(p: &OpenClipMultiband) -> std::sync::Arc<Shared> {
        p.editor_state().unwrap().downcast::<Shared>().ok().unwrap()
    }

    fn assert_meters_equal(on: &OpenClipMultiband, off: &OpenClipMultiband, what: &str) {
        let (a, b) = (on.meters(), off.meters());
        assert_eq!(a.reduction_db.to_bits(), b.reduction_db.to_bits(), "{what}: reduction");
        assert_eq!(a.input_db.map(f32::to_bits), b.input_db.map(f32::to_bits), "{what}: input");
        assert_eq!(a.output_db.map(f32::to_bits), b.output_db.map(f32::to_bits), "{what}: output");
        assert_eq!(a.true_peak_db.map(f32::to_bits), b.true_peak_db.map(f32::to_bits), "{what}: true peak");
        assert_eq!(a.short_loudness_db.to_bits(), b.short_loudness_db.to_bits(), "{what}: short");
        assert_eq!(a.integrated_loudness_db.to_bits(), b.integrated_loudness_db.to_bits(), "{what}: integrated");
        assert_eq!(a.correlation.to_bits(), b.correlation.to_bits(), "{what}: correlation");
        assert_eq!(a.sidechain_db.map(f32::to_bits), b.sidechain_db.map(f32::to_bits), "{what}: sidechain");
        assert_eq!(a.clip, b.clip, "{what}: clip");
    }

    fn assert_shared_equal(on: &OpenClipMultiband, off: &OpenClipMultiband, what: &str) {
        let (a, b) = (shared_of(on), shared_of(off));
        assert_eq!(a.ring_heads(), b.ring_heads(), "{what}: ring heads");
        assert_eq!(a.auto_gain_db().to_bits(), b.auto_gain_db().to_bits(), "{what}: auto gain");
        let (pa, pb) = (a.params(), b.params());
        assert_eq!(pa.len(), pb.len(), "{what}: params length");
        assert!(pa.iter().zip(&pb).all(|(x, y)| x.to_bits() == y.to_bits()), "{what}: params");
        let (ha, hb) = (a.read_history(shared::HIST_COLS), b.read_history(shared::HIST_COLS));
        assert_eq!(ha.len(), hb.len(), "{what}: history length");
        for (ca, cb) in ha.iter().zip(&hb) {
            for lane in 0..shared::HIST_LANES {
                for k in 0..4 {
                    assert_eq!(ca[lane][k].to_bits(), cb[lane][k].to_bits(), "{what}: history bits");
                }
            }
        }
        let (mut ta, mut tb) = (vec![0.0f32; shared::TAP_LEN], vec![0.0f32; shared::TAP_LEN]);
        for c in 0..4 {
            a.read_tap(c, &mut ta);
            b.read_tap(c, &mut tb);
            assert!(same_f32(&ta, &tb), "{what}: taps channel {c}");
        }
        assert_meters_equal(on, off, what);
    }

    // The bench's beat, kept here so the skip tests settle on the same music.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
        }
    }
    struct Beat {
        n: usize,
        rng: Rng,
    }
    impl Beat {
        fn new() -> Self {
            Self { n: 0, rng: Rng(0xC11F) }
        }
        fn fill(&mut self, frames: usize) -> (Vec<f32>, Vec<f32>) {
            let (mut l, mut r) = (vec![0.0f32; frames], vec![0.0f32; frames]);
            for i in 0..frames {
                let (t, beat) = (self.n as f32 / 48_000.0, (self.n % 24_000) as f32 / 48_000.0);
                let sine = |f: f32, t: f32| (std::f32::consts::TAU * f * t).sin();
                let kick = 0.8 * (std::f32::consts::TAU * (50.0 + 120.0 * (-beat * 30.0).exp()) * beat).sin() * (-beat * 7.0).exp();
                let hat = 0.25 * self.rng.next() * (-((self.n % 6_000) as f32) / 900.0).exp();
                let body = 0.18 * sine(220.0, t % 1.0) + 0.12 * sine(1_760.0, t % 1.0);
                l[i] = kick + body + hat;
                r[i] = 0.9 * kick + 0.8 * body - 0.7 * hat;
                self.n += 1;
            }
            (l, r)
        }
    }

    fn scene(algo: usize, label: &str, slope: usize) {
        let mut on = OpenClipMultiband::default();
        let mut off = OpenClipMultiband::default();
        off.skip_off = true;
        for p in [&mut on, &mut off] {
            p.set_param_index(P_ALGORITHM, algo as f32);
            p.set_param_index(P_BAND_COUNT, 2.0);
            p.set_param_index(P_XOVER_SLOPE, slope as f32);
            p.set_param_index(P_INPUT, 6.0);
            p.set_param_index(P_ALL_DRIVE, 9.0);
            p.set_param_index(P_ALL_CEILING, -3.0);
            p.set_param_index(P_SINGLE_DRIVE, 9.0);
            p.set_param_index(P_SINGLE_CEILING, -3.0);
            p.set_param_index(P_BLEND, 60.0);
            p.set_param_index(P_MIX, 85.0);
            p.set_param_index(P_AUTO_GAIN, 1.0);
            p.set_param_index(P_OVERSAMPLING, 0.0);
            p.prepare(48_000.0, 512, 2);
        }
        let mut step = 0usize;
        let mut feed = |on: &mut OpenClipMultiband, off: &mut OpenClipMultiband, l: &[f32], r: &[f32], tag: &str| {
            step += 1;
            compare_block(on, off, l, r, &format!("{label} slope {slope} {tag} block {step}"));
        };
        let loud = tones(4096, 1.2);
        let mut pos = 0;
        while pos < loud.len() {
            let n = (loud.len() - pos).min(173);
            feed(&mut on, &mut off, &loud[pos..pos + n], &loud[pos..pos + n], "loud");
            pos += n;
        }
        let odd = [173usize, 37, 511, 127, 251];
        let mut zi = 0usize;
        let mut zeros = 0usize;
        while on.skipped == 0 && zeros < 240_000 {
            let n = odd[zi % odd.len()];
            zi += 1;
            let l = vec![0.0f32; n];
            feed(&mut on, &mut off, &l, &l, "odd zeros");
            zeros += n;
        }
        let mut skipping = on.skipped > 0;
        if skipping {
            println!("scene {label} slope {slope}: first skip after {:.3} s zeros", zeros as f64 / 48_000.0);
        } else {
            println!("scene {label} slope {slope}: allowed exception, crossover period 6 output 4 flips 0x00000000 <-> 0x80000000; it computes normally");
        }
        let quiet: Vec<f32> = (0..2048).map(|i| if i % 2 == 0 { 1e-20 } else { -1e-20 }).collect();
        let before = on.skipped;
        let mut pos = 0;
        while pos < quiet.len() {
            let n = (quiet.len() - pos).min(173);
            feed(&mut on, &mut off, &quiet[pos..pos + n], &quiet[pos..pos + n], "1e-20 quiet");
            pos += n;
        }
        assert_eq!(on.skipped, before, "{label} slope {slope}: quiet input was skipped");
        let before = on.skipped;
        let mut zi = 0usize;
        let mut zeros = 0usize;
        while (skipping || zeros == 0) && on.skipped == before && zeros < 240_000 {
            let n = odd[zi % odd.len()];
            zi += 1;
            let l = vec![0.0f32; n];
            feed(&mut on, &mut off, &l, &l, "zeros after quiet");
            zeros += n;
            if !skipping { break; }
        }
        if skipping {
            assert!(on.skipped > before, "{label} slope {slope}: no skip after quiet");
        }
        for (tag, x) in [("minus zero sound", -0.0f32), ("denormal sound", f32::from_bits(1))] {
            let before = on.skipped;
            let l = vec![x; 173];
            feed(&mut on, &mut off, &l, &l, tag);
            assert_eq!(on.skipped, before, "{label} slope {slope}: {tag} was skipped");
        }
        let before = on.skipped;
        let mut zi = 0usize;
        let mut zeros = 0usize;
        while skipping && on.skipped == before && zeros < 240_000 {
            let n = odd[zi % odd.len()];
            zi += 1;
            let l = vec![0.0f32; n];
            feed(&mut on, &mut off, &l, &l, "zeros after -0/denormal");
            zeros += n;
        }
        if skipping && on.skipped == before {
            println!("scene {label} slope {slope}: allowed exception after -0/denormal sound, crossover period 6 output 4 flips 0x00000000 <-> 0x80000000; it computes normally");
        }
        if !skipping {
            let l = vec![0.0f32; 173];
            feed(&mut on, &mut off, &l, &l, "zeros after -0/denormal");
        }
        skipping = on.skipped > 0;
        let shape = on.param("shape").unwrap();
        for p in [&mut on, &mut off] {
            p.set_param_index(P_SHAPE, shape);
        }
        let before = on.skipped;
        let l = vec![0.0f32; 173];
        feed(&mut on, &mut off, &l, &l, "same value set_param");
        if skipping {
            assert_eq!(on.skipped, before, "{label} slope {slope}: same-value set_param did not clear skip");
            let mut zeros = 0usize;
            while on.skipped == before && zeros < 10_000 {
                let n = odd[zeros % odd.len()];
                let z = vec![0.0f32; n];
                feed(&mut on, &mut off, &z, &z, "zeros after same value");
                zeros += n;
            }
            assert!(on.skipped > before, "{label} slope {slope}: skip did not resume after same value");
        } else {
            feed(&mut on, &mut off, &l, &l, "zeros after same value");
        }
        skipping = on.skipped > 0;
        for p in [&mut on, &mut off] {
            p.set_param_index(P_SHAPE, (shape + 11.0) % 100.0);
        }
        let before = on.skipped;
        let mut zi = 0usize;
        let mut zeros = 0usize;
        while skipping && on.skipped == before && zeros < 100_000 {
            let n = odd[zi % odd.len()];
            zi += 1;
            let l = vec![0.0f32; n];
            feed(&mut on, &mut off, &l, &l, "zeros after param change");
            zeros += n;
        }
        if skipping {
            assert!(on.skipped > before, "{label} slope {slope}: skip did not resume after param change");
        } else {
            for n in [173usize, 37, 511, 127, 251] {
                let l = vec![0.0f32; n];
                feed(&mut on, &mut off, &l, &l, "zeros after param change");
            }
        }
        let loud2 = tones(2048, 1.2);
        let mut pos = 0;
        while pos < loud2.len() {
            let n = (loud2.len() - pos).min(173);
            feed(&mut on, &mut off, &loud2[pos..pos + n], &loud2[pos..pos + n], "loud again");
            pos += n;
        }
        assert_shared_equal(&on, &off, &format!("{label} slope {slope} end"));
    }

    #[test]
    fn silence_skip_matches_no_skip_for_every_algorithm_slope_and_block_size() {
        for ftz in [true, false] {
            let _g = guard(ftz);
            for band_param in [0.0f32, 1.0] {
                for (a, (label, _)) in clip::ENGINES.iter().enumerate() {
                    for (s, slope) in SLOPE_LABELS.iter().enumerate() {
                        let mut on = OpenClipMultiband::default();
                        let mut off = OpenClipMultiband::default();
                        off.skip_off = true;
                        for p in [&mut on, &mut off] {
                            p.set_param_index(P_ALGORITHM, a as f32);
                            p.set_param_index(P_BAND_COUNT, band_param);
                            p.set_param_index(P_XOVER_SLOPE, s as f32);
                            p.prepare(48_000.0, 512, 2);
                        }
                        for _ in 0..10 {
                            let l = vec![0.0f32; 512];
                            compare_block(&mut on, &mut off, &l, &l, &format!("{label} {slope} bands {band_param} warmup"));
                        }
                        assert!(on.skipped > 0, "{label} {slope} bands {band_param}: skip did not start");
                        for block in 1..=512usize {
                            let before = on.skipped;
                            for k in 0..2 {
                                let l = vec![0.0f32; block];
                                compare_block(&mut on, &mut off, &l, &l, &format!("{label} {slope} bands {band_param} block {block} step {k}"));
                            }
                            assert_eq!(on.skipped, before + 2, "{label} {slope} bands {band_param} block {block}: blocks were not skipped");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn silence_skip_matches_no_skip_through_the_whole_scene() {
        for ftz in [true, false] {
            let _g = guard(ftz);
            for (a, (label, _)) in clip::ENGINES.iter().enumerate() {
                for (s, _) in SLOPE_LABELS.iter().enumerate() {
                    scene(a, label, s);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn skip_after_sound(rate: f32, algo: f32, slope: f32, os: f32, bands: f32, bs: usize, change: bool, zero_latency: bool, music: &[Vec<f32>]) -> (usize, OpenClipMultiband) {
        let mut p = OpenClipMultiband::default();
        p.set_param_index(P_ALGORITHM, algo);
        p.set_param_index(P_XOVER_SLOPE, slope);
        p.set_param_index(P_OVERSAMPLING, os);
        p.set_param_index(P_BAND_COUNT, bands);
        p.set_param_index(P_ZERO_LATENCY, if zero_latency { 1.0 } else { 0.0 });
        p.prepare(rate, 512, 2);
        let frames = (2.0 * rate) as usize;
        let mut pos = 0;
        while pos < frames {
            let n = (frames - pos).min(bs);
            let (mut l, mut r) = (music[0][pos..pos + n].to_vec(), music[1][pos..pos + n].to_vec());
            block(&mut p, &mut l, &mut r);
            pos += n;
        }
        let mut zeros = 0usize;
        while zeros < 5 * rate as usize {
            let n = if change && zeros >= rate as usize / 2 { 32 } else { bs };
            let (mut l, mut r) = (vec![0.0f32; n], vec![0.0f32; n]);
            block(&mut p, &mut l, &mut r);
            zeros += n;
            if p.skipped > 0 { break; }
        }
        (if p.skipped > 0 { zeros } else { usize::MAX }, p)
    }

    fn sign_flip_note(ftz: bool, name: &str, bands: f32) -> &'static str {
        if ftz && bands == 4.0 {
            "period 2 output 8 (last band left) flips 0x00000000 <-> 0x80000000"
        } else if !ftz && name.contains("rate") && name.contains("slope 2") {
            "period 3 output 6 flips 0x00000000 <-> 0x80000000"
        } else if !ftz && bands == 5.0 {
            "period 2 output 4 flips 0x80000000 <-> 0x00000000"
        } else if !ftz && bands == 4.0 {
            "period 2 output 6 flips 0x80000000 <-> 0x00000000"
        } else {
            "period 2 output 9 (reference right) flips 0x80000000 <-> 0x00000000"
        }
    }

    #[test]
    fn silence_skip_starts_within_five_seconds_after_sound() {
        let mut beat = Beat::new();
        let music = beat.fill(192_000);
        let music = [music.0, music.1];
        for ftz in [true, false] {
            let _g = guard(ftz);
            let mut cases = Vec::new();
            cases.push(("default".into(), 48_000.0, 0.0, 1.0, 0.0, 3.0, 512, false, false));
            for s in 0..3 { cases.push((format!("slope {s}"), 48_000.0, 0.0, s as f32, 0.0, 3.0, 512, false, false)); }
            for a in 0..6 { cases.push((format!("algo {a}"), 48_000.0, a as f32, 1.0, 0.0, 3.0, 512, false, false)); }
            for os in 0..6 { cases.push((format!("os {os}"), 48_000.0, 0.0, 1.0, os as f32, 3.0, 512, false, false)); }
            for b in 0..6 { cases.push((format!("bands {}", b + 1), 48_000.0, 0.0, 1.0, 0.0, b as f32, 512, false, false)); }
            for bl in [32usize, 64, 512] { cases.push((format!("block {bl}"), 48_000.0, 0.0, 1.0, 0.0, 3.0, bl, false, false)); }
            cases.push(("block change".into(), 48_000.0, 0.0, 1.0, 0.0, 3.0, 512, true, false));
            cases.push(("A block 1 8k Magnet 5band 12dB zero latency".into(), 8_000.0, 4.0, 0.0, 0.0, 4.0, 1, false, true));
            for r in [44_100.0f32, 48_000.0, 96_000.0] { cases.push((format!("rate {r}"), r, 0.0, 1.0, 0.0, 3.0, 512, false, false)); }
            for r in [44_100.0f32, 96_000.0] {
                cases.push((format!("slope 2 rate {r}"), r, 0.0, 2.0, 0.0, 3.0, 512, false, false));
                cases.push((format!("os 5 rate {r}"), r, 0.0, 1.0, 5.0, 3.0, 512, false, false));
            }
            for (name, rate, algo, slope, os, bands, bs, change, zero_latency) in cases {
                let (zeros, p) = skip_after_sound(rate, algo, slope, os, bands, bs, change, zero_latency, &music);
                if zeros == usize::MAX {
                    assert!(p.crossover.silent_cycle().is_none(), "guard {ftz} {name}: no skip but crossover cycle exists");
                    let note = sign_flip_note(ftz, &name, bands);
                    println!("guard {ftz} {name}: allowed exception, crossover {note}; it computes normally");
                } else {
                    let secs = zeros as f64 / rate as f64;
                    println!("guard {ftz} {name}: first skip after {secs:.3} s of zeros");
                    assert!(secs <= 5.0, "guard {ftz} {name}: skip took {secs:.3} s");
                }
                if name.starts_with("A block 1") {
                    let (mut on, mut off) = (OpenClipMultiband::default(), OpenClipMultiband::default());
                    off.skip_off = true;
                    for q in [&mut on, &mut off] {
                        q.set_param_index(P_ALGORITHM, algo);
                        q.set_param_index(P_XOVER_SLOPE, slope);
                        q.set_param_index(P_OVERSAMPLING, os);
                        q.set_param_index(P_BAND_COUNT, bands);
                        q.set_param_index(P_ZERO_LATENCY, 1.0);
                        q.prepare(rate, 512, 2);
                    }
                    let frames = (2.0 * rate) as usize;
                    for (&ml, &mr) in music[0][..frames].iter().zip(&music[1][..frames]) {
                        let (l, r) = ([ml], [mr]);
                        compare_block(&mut on, &mut off, &l, &r, "A block 1 music");
                    }
                    let mut zeros = 0usize;
                    while zeros < 5 * rate as usize {
                        let l = [0.0f32];
                        let r = [0.0f32];
                        compare_block(&mut on, &mut off, &l, &r, "A block 1 zeros");
                        zeros += 1;
                    }
                    assert!(on.skipped > 0, "A block 1 case did not skip");
                    assert_shared_equal(&on, &off, "A block 1 end");
                }
            }
        }
    }

    #[test]
    fn silence_skip_matches_no_skip_in_lives() {
        let mut rng = Rng(0x5eed_1234_abcd_9876);
        let next = |r: &mut Rng| r.next() * 0.5 + 0.5;
        for ftz in [true, false] {
            let _g = guard(ftz);
            let mut total_skipped = 0usize;
            for life in 0..46usize {
                let tiny = life < 6;
                let mut on = OpenClipMultiband::default();
                let mut off = OpenClipMultiband::default();
                off.skip_off = true;
                let rate = if next(&mut rng) < 0.5 { 44_100.0 } else { 48_000.0 };
                let algo = next(&mut rng) * 6.0;
                let slope = next(&mut rng) * 3.0;
                let os = if tiny { next(&mut rng) * 4.0 } else { next(&mut rng) * 3.0 };
                let bands = if tiny { 0.0 } else { (next(&mut rng) * 6.0).floor().min(4.0) };
                let out_on = if tiny { 0.0 } else { if next(&mut rng) < 0.2 { 1.0 } else { 0.0 } };
                let ag_on = if next(&mut rng) < 0.5 { 1.0 } else { 0.0 };
                for p in [&mut on, &mut off] {
                    p.set_param_index(P_ALGORITHM, algo);
                    p.set_param_index(P_XOVER_SLOPE, slope);
                    p.set_param_index(P_OVERSAMPLING, os);
                    p.set_param_index(P_BAND_COUNT, bands);
                    p.set_param_index(P_OUT_CEILING_ON, out_on);
                    p.set_param_index(P_AUTO_GAIN, ag_on);
                    p.prepare(rate, 512, 2);
                }
                let mut step = 0usize;
                let mut feed = |on: &mut OpenClipMultiband, off: &mut OpenClipMultiband, l: &[f32], r: &[f32], tag: &str| {
                    step += 1;
                    compare_block(on, off, l, r, &format!("life {life} guard {ftz} {tag} block {step}"));
                };
                if tiny {
                    let burst: Vec<f32> = (0..250).map(|i| 1.2 * (i as f32 * 0.37).sin()).collect();
                    feed(&mut on, &mut off, &burst, &burst.clone(), "sound");
                    let mut zeros = 0usize;
                    while zeros < 3 * rate as usize {
                        let n = 1 + ((next(&mut rng) * 16.0) as usize).min(15);
                        let l = vec![0.0f32; n];
                        feed(&mut on, &mut off, &l, &l, "tiny zeros");
                        zeros += n;
                    }
                } else {
                    for k in 0..12usize {
                        let n = if next(&mut rng) < 0.35 {
                            1 + ((next(&mut rng) * 250.0) as usize).min(249)
                        } else {
                            [32usize, 64, 512][(next(&mut rng) * 3.0) as usize % 3]
                        };
                        let l: Vec<f32> = if k % 3 == 0 {
                            (0..n).map(|i| 1.1 * ((k * 37 + i) as f32 * 0.19).sin()).collect()
                        } else {
                            vec![0.0f32; n]
                        };
                        let r = l.clone();
                        feed(&mut on, &mut off, &l, &r, "mixed");
                    }
                }
                if tiny {
                    assert!(on.skipped > 0, "tiny life {life} guard {ftz}: no skip algo {algo} slope {slope} os {os} ag {ag_on} state {:?} cross {:?} single {}/{} twin {}/{} out {}/{} band {:?}",
                        on.state_settled(), on.crossover.silent_cycle(), on.single.settled(), on.single.rings_settled(), on.twin.settled(), on.twin.rings_settled(),
                        on.out_clip.settled(), on.out_clip.rings_settled(), (on.bands[0].clip.settled(), on.bands[0].clip.rings_settled()));
                }
                total_skipped += on.skipped;
                assert_shared_equal(&on, &off, &format!("life {life} guard {ftz} end"));
            }
            assert!(total_skipped > 0, "guard {ftz}: no life skipped");
        }
    }

    /// Writes docs/PARAMETERS.md for the manual.
    #[test]
    #[ignore]
    fn dump_manual_params() {
        let total = INFO.params.len();
        let per_band = BAND_STRIDE;
        let mut out = format!(
            "# OpenClip Multiband parameter reference\n\n\
             Generated from the plugin (`cargo test --release --lib dump_manual_params -- --ignored`). \
             OpenClip Multiband exposes **{total} host parameters**: {} global and {per_band} per band across {MAX_BANDS} bands. \
             Bands 2 through {MAX_BANDS} use the same names, ranges and defaults as Band 1.\n",
            P_BAND_BASE
        );
        let mut group = "";
        for p in INFO.params.iter() {
            if p.group.starts_with("Band ") && p.group != "Band 1" {
                continue;
            }
            if p.group != group {
                group = p.group;
                let heading = if group == "Band 1" { "Per band (Band 1 shown; identical for Bands 2 to 6)".to_string() } else { group.to_string() };
                out += &format!("\n## {heading}\n\n| Parameter | Range or choices | Default |\n|---|---|---|\n");
            }
            let (range, default) = match p.unit {
                Unit::Toggle => ("Off, On".to_string(), if p.default >= 0.5 { "On" } else { "Off" }.to_string()),
                Unit::Choice => (p.choices.join(", "), p.choices.get(p.default as usize).copied().unwrap_or("").to_string()),
                _ => (format!("{} to {}", p.format(p.min), p.format(p.max)), p.format(p.default)),
            };
            out += &format!("| {} | {range} | {default} |\n", p.name);
        }
        std::fs::create_dir_all(concat!(env!("CARGO_MANIFEST_DIR"), "/docs")).expect("docs dir");
        std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/PARAMETERS.md"), out).expect("write");
    }

    /// DSP cost on 64-sample blocks.
    #[test]
    #[ignore]
    fn dsp_profile() {
        for (name, bands, algorithm, aa, os) in [
            ("4 bands, Honey, B1 1x", 4, "Honey", 0.0, 0.0),
            ("6 bands, Ember, B1 1x", 6, "Ember", 0.0, 0.0),
            ("6 bands, Honey, B1 4x", 6, "Honey", 0.0, 1.0),
            ("6 bands, Honey, B1 16x", 6, "Honey", 0.0, 3.0),
            ("6 bands, Honey, B1 64x", 6, "Honey", 0.0, 5.0),
            ("6 bands, Flint, none 64x", 6, "Flint", 2.0, 5.0),
        ] {
            let mut p = OpenClipMultiband::default();
            p.set_param("bandCount", (bands - 1) as f32);
            p.set_param_index(P_ALGORITHM, engine(algorithm));
            p.set_param_index(P_AA, aa);
            p.set_param_index(P_OVERSAMPLING, os);
            p.set_param("blend", 50.0);
            p.prepare(48_000.0, 64, 2);
            let (mut l, mut r) = (vec![0.0f32; 64], vec![0.0f32; 64]);
            let blocks = 4000;
            let t0 = std::time::Instant::now();
            for b in 0..blocks {
                for i in 0..64 {
                    let s = ((b * 64 + i) as f32 * 0.04).sin() * 0.9;
                    l[i] = s;
                    r[i] = s * 0.9;
                }
                block(&mut p, &mut l, &mut r);
            }
            let us = t0.elapsed().as_secs_f64() * 1e6 / blocks as f64;
            let budget = 64.0 / 48_000.0 * 1e6;
            println!("{name:28}: {us:7.1} us/block ({:5.1}% of one core)", 100.0 * us / budget);
        }
    }

    #[test]
    fn silence_skip_proof_tick_rules() {
        let _g = guard(true);
        let run_zeros = |p: &mut OpenClipMultiband, n: usize, count: usize| {
            for _ in 0..count {
                let (mut l, mut r) = (vec![0.0f32; n], vec![0.0f32; n]);
                block(p, &mut l, &mut r);
            }
        };
        let fresh = || {
            let mut p = OpenClipMultiband::default();
            p.prepare(48_000.0, 512, 2);
            run_zeros(&mut p, 512, 4);
            assert!(p.silent_proven && !p.silent_ok && p.silent_zeros == 0);
            p
        };
        // a. Every event that clears silent_ok also drops the proof and the count.
        for ev in 0..6 {
            let mut p = fresh();
            match ev {
                0 | 1 => {
                    let x = if ev == 0 { 1.0f32 } else { -0.0f32 };
                    let (mut l, mut r) = (vec![x; 64], vec![x; 64]);
                    block(&mut p, &mut l, &mut r);
                }
                2 => { p.set_param_index(P_SHAPE, p.param("shape").unwrap()); }
                3 => p.prepare(48_000.0, 512, 2),
                4 => p.reset(),
                _ => p.apply_topology(),
            }
            assert!(!p.silent_ok && !p.silent_proven && p.silent_zeros == 0, "event {ev}");
        }
        for i in 0..INFO.params.len() {
            let mut p = fresh();
            let v = p.param(INFO.params[i].id).unwrap();
            p.set_param_index(i, v);
            assert!(!p.silent_ok && !p.silent_proven && p.silent_zeros == 0, "param {i}");
        }
        // b. A write before every block must not make the tick due.
        let mut p = OpenClipMultiband::default();
        p.prepare(48_000.0, 512, 2);
        let shape = p.param("shape").unwrap();
        for k in 0..50 {
            p.set_param_index(P_SHAPE, shape);
            run_zeros(&mut p, 512, 1);
            assert!(!p.silent_proven && !p.silent_ok && p.silent_zeros == 512 && p.skipped == 0, "write block {k}");
        }
        // c. An empty block is neither a tick nor a template.
        let mut p = fresh();
        p.run(&mut [], &mut []);
        assert!(p.silent_proven && !p.silent_ok && p.silent_zeros == 0);
        run_zeros(&mut p, 512, 4);
        assert!(p.silent_ok && !p.silent_proven);
        p.run(&mut [], &mut []);
        assert!(p.silent_ok && p.silent_zeros == 0);
        // d. A rejected template waits for the next tick, not the next block.
        let mut p = fresh();
        assert!(!p.finish_probe(&[1.0], &[1.0], 1));
        assert!(p.silent_proven && !p.silent_ok && p.silent_zeros == 0);
        run_zeros(&mut p, 16, 127);
        assert!(p.silent_proven && !p.silent_ok && p.silent_zeros == 2032 && p.skipped == 0, "template retried before next tick");
        run_zeros(&mut p, 16, 1);
        assert!(p.silent_ok && !p.silent_proven && p.silent_zeros == 0, "no template at next tick");
        let before = p.skipped;
        run_zeros(&mut p, 16, 1);
        assert!(p.skipped > before, "skip did not start after template tick");
    }

    #[test]
    fn silence_skip_history_matches_no_skip_after_bypass_fade_at_384k() {
        for ftz in [true, false] {
            let _g = guard(ftz);
            let mut on = OpenClipMultiband::default();
            let mut off = OpenClipMultiband::default();
            off.skip_off = true;
            for p in [&mut on, &mut off] {
                p.set_param_index(P_OUT_CEILING_ON, 0.0);
                p.set_param_index(P_XOVER_SLOPE, 0.0);
                p.set_param_index(P_BAND_COUNT, 1.0);
                p.set_param_index(P_XOVER_BASE, 8000.0);
                p.prepare(384_000.0, 512, 2);
            }
            // Negative sound leaves the low band resting at -0; silence lets it settle and skip.
            for _ in 0..8 {
                let l = vec![-0.5f32; 512];
                let (mut al, mut ar, mut bl, mut br) = (l.clone(), l.clone(), l.clone(), l.clone());
                block(&mut on, &mut al, &mut ar);
                block(&mut off, &mut bl, &mut br);
            }
            let mut blocks = 0usize;
            while on.skipped == 0 && blocks < 400 {
                let l = vec![0.0f32; 512];
                let (mut al, mut ar, mut bl, mut br) = (l.clone(), l.clone(), l.clone(), l.clone());
                block(&mut on, &mut al, &mut ar);
                block(&mut off, &mut bl, &mut br);
                blocks += 1;
            }
            assert!(on.skipped > 0, "silence did not skip");
            // Rest in silence, then switch band 1's bypass on: the fade ends inside tick 2's block.
            let before = on.skipped;
            for p in [&mut on, &mut off] {
                p.set_param_index(BANDS[0].bypass, 1.0);
            }
            for _ in 0..20 {
                let l = vec![0.0f32; 512];
                let (mut al, mut ar, mut bl, mut br) = (l.clone(), l.clone(), l.clone(), l.clone());
                block(&mut on, &mut al, &mut ar);
                block(&mut off, &mut bl, &mut br);
            }
            assert!(on.skipped > before, "skip did not resume after the bypass fade");
            assert_shared_equal(&on, &off, &format!("384k bypass fade ftz {ftz}"));
        }
    }

    /// An export that starts in skipped silence begins with a fresh Auto Gain, like one without the skip.
    #[test]
    fn silence_skip_matches_no_skip_when_an_export_starts_in_silence() {
        for reset in [false, true] {
            let _g = guard(true);
            let mut on = OpenClipMultiband::default();
            let mut off = OpenClipMultiband::default();
            off.skip_off = true;
            let both = |on: &mut OpenClipMultiband, off: &mut OpenClipMultiband, k: usize, gain: f32| {
                // Adding 0.0 turns -0.0 into 0.0: the skip takes only +0 for silence.
                let l: Vec<f32> = (0..512).map(|i| gain * ((k * 512 + i) as f32 * 0.05).sin() + 0.0).collect();
                let (mut al, mut ar, mut bl, mut br) = (l.clone(), l.clone(), l.clone(), l);
                block(on, &mut al, &mut ar);
                block(off, &mut bl, &mut br);
                assert!(al.iter().chain(&ar).map(|v| v.to_bits()).eq(bl.iter().chain(&br).map(|v| v.to_bits())), "reset {reset}: output, block {k}");
            };
            for p in [&mut on, &mut off] {
                p.set_param_index(P_AUTO_GAIN, 1.0);
                p.set_param("output", 12.0);
                p.prepare(48_000.0, 512, 2);
            }
            for k in 0..200 { both(&mut on, &mut off, k, 0.02); }
            for k in 0..400 { both(&mut on, &mut off, k, 0.0); }
            assert!(on.skipped > 0 && on.silent_ok, "silence did not skip");
            for p in [&mut on, &mut off] {
                p.set_offline(true);
                if reset { p.reset(); }
            }
            assert!(!on.silent_ok && !on.silent_proven && on.silent_zeros == 0, "the skip outlived the start of the export");
            let before = on.skipped;
            for k in 0..400 { both(&mut on, &mut off, k, 0.0); }
            assert!(on.skipped > before, "skip did not resume in the export");
            for k in 0..50 { both(&mut on, &mut off, k, 0.02); }
            assert_shared_equal(&on, &off, &format!("export in silence, reset {reset}"));
        }
    }

    #[test]
    fn silence_skip_tick_covers_the_largest_chain_latency() {
        let (mut largest, mut where_) = (0usize, String::new());
        for rate in [8_000.0f32, 44_100.0, 48_000.0, 96_000.0, 192_000.0, 384_000.0, 768_000.0] {
            for algo in 0..6 {
                for os in 0..6 {
                    for zero in [false, true] {
                        let mut p = OpenClipMultiband::default();
                        p.set_param_index(P_ALGORITHM, algo as f32);
                        p.set_param_index(P_OVERSAMPLING, os as f32);
                        p.set_param_index(P_ZERO_LATENCY, if zero { 1.0 } else { 0.0 });
                        p.prepare(rate, 512, 2);
                        let lat = p.latency().max(p.max_latency().unwrap_or(0));
                        if lat > largest {
                            largest = lat;
                            where_ = format!("rate {rate}, algo {algo}, os {os}, zero {zero}");
                        }
                    }
                }
            }
        }
        println!("largest chain latency/look-ahead: {largest} samples ({where_}); tick {SILENT_TICK}");
        assert!(largest <= SILENT_TICK, "chain latency {largest} exceeds tick {SILENT_TICK}");
    }

    /// Every algorithm, one band and four, Output Ceiling off and on, default and hot settings (Input Gain +24 dB,
    /// Drive +48 dB): a burst at the largest float, at infinity and at NaN, then a tone. Every output sample is
    /// finite, and from `SETTLE` samples (1 s) after the burst the output equals a fresh instance's on the same
    /// tone to 1e-6. Slowest is Ember or Volt at the largest float: the limited burst leaves a DC state that takes
    /// about 1 s to decay (within 2e-7 by then, 0 by 1.3 s). Slow in debug builds, so it runs in release only.
    #[test]
    #[cfg_attr(debug_assertions, ignore = "about 4 minutes in debug: run cargo test --release")]
    fn bursts_leave_every_algorithm_finite_and_recovered() {
        const PRE: usize = 4_800;
        const BURST: usize = 64;
        const SETTLE: usize = 48_000;
        const CHECK: usize = 4_800;
        let tone = |from: usize, n: usize| -> Vec<f32> {
            (from..from + n).map(|i| 0.3 * (std::f32::consts::TAU * 1000.0 * i as f32 / 48_000.0).sin()).collect()
        };
        let render = |p: &mut OpenClipMultiband, x: &[f32]| -> Vec<f32> {
            let mut out = Vec::with_capacity(x.len());
            for c in x.chunks(256) {
                let (mut l, mut r) = (c.to_vec(), c.to_vec());
                block(p, &mut l, &mut r);
                out.extend_from_slice(&l);
            }
            out
        };
        let setup = |algo: usize, bands: f32, ceiling: f32, hot: bool| {
            let mut p = OpenClipMultiband::default();
            p.set_param_index(P_ALGORITHM, algo as f32);
            p.set_param("bandCount", bands);
            p.set_param("outCeilingOn", ceiling);
            if hot {
                p.set_param("input", 24.0);
                p.set_param("drive", 48.0);
            }
            p.prepare(48_000.0, 256, 2);
            p
        };
        let after = tone(PRE + BURST, SETTLE + CHECK);
        for (algo, (label, _)) in clip::ENGINES.iter().enumerate() {
            for (bands, ceiling, hot) in [(0.0, 0.0, false), (0.0, 1.0, false), (3.0, 0.0, false), (3.0, 1.0, false), (0.0, 0.0, true), (0.0, 1.0, true), (3.0, 0.0, true), (3.0, 1.0, true)] {
                let fresh = render(&mut setup(algo, bands, ceiling, hot), &after);
                for burst in [f32::MAX, f32::INFINITY, f32::NAN] {
                    let mut x = tone(0, PRE);
                    x.extend(std::iter::repeat_n(burst, BURST));
                    x.extend_from_slice(&after);
                    let y = render(&mut setup(algo, bands, ceiling, hot), &x);
                    let tag = format!("{label} bands {} ceiling {ceiling} hot {hot} burst {burst:e}", bands + 1.0);
                    assert!(y.iter().all(|v| v.is_finite()), "{tag}: non-finite output");
                    let diff = (0..CHECK).fold(0.0f32, |m, j| m.max((y[PRE + BURST + SETTLE + j] - fresh[SETTLE + j]).abs()));
                    assert!(diff <= 1e-6, "{tag}: {diff:e} from the fresh output {SETTLE} samples after the burst");
                }
            }
        }
    }

    /// A Shape change glides in steps on the stream's 32-sample chunk grid, so the host's block size must not
    /// change the audio. A 16-sample block used to take a step of its own and glide twice as fast.
    #[test]
    fn shape_glide_is_the_same_at_every_block_size() {
        let render = |size: usize| {
            let mut p = OpenClipMultiband::default();
            p.set_param_index(P_ALGORITHM, engine("Magnet"));
            p.set_param("bandCount", 0.0);
            p.set_param("b1.drive", 14.0);
            p.prepare(48_000.0, 512, 2);
            let src = tones(4096, 0.5);
            let mut out = Vec::with_capacity(src.len());
            for (k, c) in src.chunks(size).enumerate() {
                if k * size == 512 {
                    p.set_param("shape", 100.0);
                }
                let (mut l, mut r) = (c.to_vec(), c.to_vec());
                block(&mut p, &mut l, &mut r);
                out.extend_from_slice(&l);
            }
            out
        };
        let diff = |x: &[f32], y: &[f32]| x.iter().zip(y).fold(0.0f32, |m, (p, q)| m.max((p - q).abs()));
        let (a, b, c) = (render(16), render(64), render(512));
        assert!(diff(&a, &b) <= 1e-6, "16 vs 64 samples per block: {:e}", diff(&a, &b));
        assert!(diff(&a, &c) <= 1e-6, "16 vs 512 samples per block: {:e}", diff(&a, &c));
    }


}
