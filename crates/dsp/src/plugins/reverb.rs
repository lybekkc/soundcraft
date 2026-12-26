//! Room Reverb and Plate Reverb: pre-delay → allpass input diffusion → 8-line feedback delay
//! network (Hadamard mixing, per-line RT60 gains, in-loop HF damping, gentle delay modulation).

use crate::biquad::{Biquad, FilterType};
use crate::params::{Params, lin, log};
use crate::util::{DelayLine, GONE, Smoother, flush, frames_in, is_silent, ms_to_samples, sane_channels, sane_sr, wrote_nothing};
use crate::{Category, ParamInfo, Plugin, PluginInfo, Unit};

const LINES: usize = 8;
const DIFFUSERS: usize = 4;
/// Most frames rendered one stage at a time.
const RUN: usize = 64;
const MAX_PREDELAY_MS: f32 = 250.0;
const SIZE_MIN: f32 = 0.35;
const SIZE_MAX: f32 = 1.6;

struct Config {
    delays_ms: [f32; LINES],
    diffusers_ms: [f32; DIFFUSERS],
    mod_ms: f32,
    mod_hz: f32,
}

const ROOM: Config = Config {
    delays_ms: [23.13, 27.71, 31.87, 36.29, 41.33, 45.67, 51.09, 56.93],
    diffusers_ms: [4.71, 3.59, 12.73, 9.31],
    mod_ms: 0.25,
    mod_hz: 0.7,
};

const PLATE: Config =
    Config { delays_ms: [13.71, 17.93, 21.07, 24.73, 28.31, 32.89, 36.13, 40.31], diffusers_ms: [3.13, 4.27, 7.93, 11.29], mod_ms: 0.4, mod_hz: 1.1 };

macro_rules! reverb_params {
    ($mix:expr, $pre:expr, $decay:expr, $damp:expr, $diff:expr) => {
        [
            lin("mix", "Mix", 0.0, 100.0, $mix, Unit::Percent),
            lin("pre_delay", "Pre-Delay", 0.0, MAX_PREDELAY_MS, $pre, Unit::Ms),
            log("decay", "Decay", 0.1, 20.0, $decay, Unit::Seconds),
            lin("size", "Size", 0.0, 100.0, 50.0, Unit::Percent),
            log("damping", "HF Damping", 1000.0, 20000.0, $damp, Unit::Hz),
            lin("diffusion", "Diffusion", 0.0, 100.0, $diff, Unit::Percent),
            lin("width", "Width", 0.0, 100.0, 100.0, Unit::Percent),
            log("low_cut", "Low Cut", 20.0, 1000.0, 20.0, Unit::Hz),
        ]
    };
}

static ROOM_PARAMS: [ParamInfo; 8] = reverb_params!(25.0, 10.0, 1.2, 6000.0, 70.0);
static PLATE_PARAMS: [ParamInfo; 8] = reverb_params!(30.0, 20.0, 2.5, 10000.0, 85.0);

pub static ROOM_INFO: PluginInfo = PluginInfo {
    id: "room_reverb",
    name: "Room Reverb",
    short_name: "Room",
    category: Category::Reverb,
    params: &ROOM_PARAMS,
    is_instrument: false,
    audiosuite: true,
};

pub static PLATE_INFO: PluginInfo = PluginInfo {
    id: "plate_reverb",
    name: "Plate Reverb",
    short_name: "Plate",
    category: Category::Reverb,
    params: &PLATE_PARAMS,
    is_instrument: false,
    audiosuite: true,
};

/// Schroeder allpass section with a fixed delay.
#[derive(Default)]
struct Allpass {
    buf: Vec<f32>,
    pos: usize,
}

impl Allpass {
    fn allocate(&mut self, len: usize) {
        self.buf = vec![0.0; len.max(1)];
        self.pos = 0;
    }

    fn process(&mut self, io: &mut [f32], g: f32) {
        let mut io = io;
        while !io.is_empty() && !self.buf.is_empty() {
            // Up to the end of the ring: no slot comes twice.
            let slots = self.buf.get_mut(self.pos..).unwrap_or_default();
            let n = slots.len().min(io.len());
            let (now, later) = io.split_at_mut(n);
            for (x, slot) in now.iter_mut().zip(slots) {
                let d = *slot;
                let v = *x + g * d;
                *slot = flush(v);
                *x = d - g * v;
            }
            self.pos += n;
            if self.pos >= self.buf.len() {
                self.pos = 0;
            }
            io = later;
        }
    }
}

/// Normalized 8-point fast Walsh–Hadamard transform (an orthogonal mixing matrix).
#[inline]
fn hadamard8(v: &mut [f32; LINES]) {
    let [a, b, c, d, e, f, g, h] = *v;
    let [a, b, c, d, e, f, g, h] = [a + b, a - b, c + d, c - d, e + f, e - f, g + h, g - h];
    let [a, b, c, d, e, f, g, h] = [a + c, b + d, a - c, b - d, e + g, f + h, e - g, f - h];
    let s = 1.0 / (LINES as f32).sqrt();
    *v = [a + e, b + f, c + g, d + h, a - e, b - f, c - g, d - h].map(|x| x * s);
}

/// The size on its slow way to a new setting, one step per sample. In `f64`: the last steps are too small for an
/// `f32`, which would stop short of the setting and never settle.
#[derive(Debug, Clone, Copy)]
struct SizeGlide {
    cur: f64,
    target: f64,
    coef: f64,
}

impl SizeGlide {
    fn new(v: f32) -> Self {
        Self { cur: f64::from(v), target: f64::from(v), coef: 0.0 }
    }

    fn set_time(&mut self, ms: f32, sr: f32) {
        self.coef = (-1000.0 / (f64::from(ms) * f64::from(sr))).exp();
    }

    fn snap(&mut self) {
        self.cur = self.target;
    }

    fn settling(&self) -> bool {
        self.cur != self.target
    }

    fn value(&self) -> f32 {
        self.cur as f32
    }

    fn next(&mut self) -> f32 {
        self.cur = self.target + (self.cur - self.target) * self.coef;
        if (self.cur - self.target).abs() <= 2.0e-6 {
            self.snap();
        }
        self.value()
    }
}

/// The delay and gain of every line for each sample of a run, while the size moves.
struct Glide {
    base: [[f32; LINES]; RUN],
    gains: [[f32; LINES]; RUN],
}

/// FDN reverb shared by the room and plate models.
pub struct Reverb {
    info: &'static PluginInfo,
    cfg: &'static Config,
    p: Params,
    sr: f32,
    ch: usize,
    pre: [DelayLine; 2],
    diff: [[Allpass; DIFFUSERS]; 2],
    lines: [DelayLine; LINES],
    lp: [f32; LINES],
    gains: [f32; LINES],
    damp: f32,
    lowcut: [Biquad; 2],
    mix: Smoother,
    size: SizeGlide,
    pre_ms: Smoother,
    width: Smoother,
    lfo: f32,
    /// Frames in a row in which only silence came in and nothing that can be heard went round.
    quiet: usize,
}

impl Reverb {
    pub fn room() -> Self {
        Self::build(&ROOM_INFO, &ROOM)
    }

    pub fn plate() -> Self {
        Self::build(&PLATE_INFO, &PLATE)
    }

    fn build(info: &'static PluginInfo, cfg: &'static Config) -> Self {
        let mut r = Self {
            info,
            cfg,
            p: Params::new(info.params),
            sr: 48_000.0,
            ch: 0,
            pre: Default::default(),
            diff: Default::default(),
            lines: Default::default(),
            lp: [0.0; LINES],
            gains: [0.0; LINES],
            damp: 0.0,
            lowcut: [Biquad::default(); 2],
            mix: Smoother::new(0.0),
            size: SizeGlide::new(1.0),
            pre_ms: Smoother::new(0.0),
            width: Smoother::new(1.0),
            lfo: 0.0,
            quiet: 0,
        };
        r.update();
        r.mix.snap();
        r.size.snap();
        r.pre_ms.snap();
        r.width.snap();
        r
    }

    fn size_factor(&self) -> f32 {
        SIZE_MIN + (SIZE_MAX - SIZE_MIN) * self.p.v(3) / 100.0
    }

    fn update(&mut self) {
        self.mix.set(self.p.v(0) / 100.0);
        self.pre_ms.set(self.p.v(1));
        self.size.target = f64::from(self.size_factor());
        self.width.set(self.p.v(6) / 100.0);
        let lc = self.p.v(7);
        let sr = self.sr;
        for b in &mut self.lowcut {
            b.set(FilterType::HighPass, lc, std::f32::consts::FRAC_1_SQRT_2, 0.0, sr);
        }
        self.damp = (-std::f32::consts::TAU * self.p.v(4) / sr).exp();
        self.update_gains();
    }

    /// Per-line feedback gain for the target RT60 at the current (smoothed) size.
    fn update_gains(&mut self) {
        let rt60 = self.p.v(2).max(0.05);
        let size = self.size.value();
        for (g, ms) in self.gains.iter_mut().zip(self.cfg.delays_ms) {
            let secs = ms * size * 0.001;
            *g = 10f32.powf(-3.0 * secs / rt60).min(0.9999);
        }
    }

    /// Whether the last `frames` left nothing that can be heard in the diffusers, the lines and their filters.
    fn went_quiet(&self, frames: usize) -> bool {
        self.lp.iter().all(|v| v.abs() < GONE)
            && self.lowcut.iter().all(|b| b.is_below(GONE))
            && self.lines.iter().all(|l| l.pushed_nothing(frames))
            && self.diff.iter().flatten().all(|ap| wrote_nothing(&ap.buf, ap.pos, frames))
    }

    /// Whether the tail has ended and no setting is on its way: silence then only moves the modulation.
    fn at_rest(&self) -> bool {
        let longest = self.lines.iter().chain(&self.pre).map(DelayLine::room).max().unwrap_or(0);
        self.quiet >= longest && self.mix.is_still() && !self.size.settling() && self.pre_ms.is_still() && self.width.is_still()
    }

    /// Moves the modulation one sample on.
    #[inline]
    fn turn(&mut self, inc: f32) {
        self.lfo += inc;
        if self.lfo >= 1.0 {
            self.lfo -= 1.0;
        }
    }

    fn render(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let ch = self.ch.min(io.len());
        if ch == 0 {
            return;
        }
        let frames = frames_in(io, frames, ch);
        let mut from = 0;
        while from < frames {
            // No line is read where the same run writes it: the shortest delay on the way is longer than the run.
            let smallest = self.size.value().min(self.size.target as f32);
            let shortest = self.delays(smallest).into_iter().fold(f32::MAX, f32::min) as usize;
            let n = RUN.min(shortest.saturating_sub(1)).max(1).min(frames - from);
            if self.size.settling() {
                // The delays and gains are new for every sample.
                let mut glide = Glide { base: [[0.0; LINES]; RUN], gains: [[0.0; LINES]; RUN] };
                for (base, gains) in glide.base.iter_mut().zip(&mut glide.gains).take(n) {
                    if self.size.settling() {
                        self.size.next();
                        self.update_gains();
                    }
                    *base = self.delays(self.size.value());
                    *gains = self.gains;
                }
                self.render_run(io, ch, from, n, Some(&glide));
            } else {
                self.render_run(io, ch, from, n, None);
            }
            from += n;
        }
    }

    /// The delay of each line at `size`, in samples.
    fn delays(&self, size: f32) -> [f32; LINES] {
        self.cfg.delays_ms.map(|ms| ms_to_samples(ms * size, self.sr))
    }

    /// Renders `n` frames, at most [`RUN`] and fewer than the shortest delay, one stage after the other.
    fn render_run(&mut self, io: &mut [Vec<f32>], ch: usize, from: usize, n: usize, glide: Option<&Glide>) {
        let mut ins = [[0.0f32; RUN]; 2];
        // A mono input feeds both sides.
        for (out, c) in ins.iter_mut().zip([0, ch.min(2) - 1]) {
            let x = io.get(c).and_then(|b| b.get(from..from + n)).unwrap_or_default();
            out.iter_mut().zip(x).for_each(|(o, x)| *o = finite(*x));
        }
        self.delay_and_diffuse(&mut ins, n);
        let raw = self.read_lines(n, glide);
        self.feed_lines(&raw, &ins, n, glide);
        let mut wet = [[0.0f32; RUN]; 3];
        let [mid, left, right] = &mut wet;
        let [mut cut_l, mut cut_r] = self.lowcut;
        for k in 0..n {
            let wl = 0.4 * (raw[0][k] - raw[2][k] + raw[4][k] - raw[6][k]);
            let wr = 0.4 * (raw[1][k] - raw[3][k] + raw[5][k] - raw[7][k]);
            let wl = cut_l.process_sample(wl);
            let wr = cut_r.process_sample(wr);
            let w = self.width.next();
            let side = 0.5 * (wl - wr) * w;
            mid[k] = 0.5 * (wl + wr);
            left[k] = mid[k] + side;
            right[k] = mid[k] - side;
        }
        self.lowcut = [cut_l, cut_r];
        let mut mix = [0.0f32; RUN];
        mix.iter_mut().take(n).for_each(|m| *m = self.mix.next());
        for (c, b) in io.iter_mut().take(ch).enumerate() {
            let wet = if ch == 1 { &wet[0] } else { &wet[1 + c % 2] };
            for ((x, wet), m) in b.iter_mut().skip(from).take(n).zip(wet).zip(&mix) {
                *x = finite(*x) * (1.0 - m) + wet * m;
            }
        }
    }

    /// The pre-delay and the diffusers of both sides.
    fn delay_and_diffuse(&mut self, ins: &mut [[f32; RUN]; 2], n: usize) {
        let sr = self.sr;
        if self.pre_ms.is_still() {
            let pre = ms_to_samples(self.pre_ms.value(), sr);
            for (x, line) in ins.iter_mut().zip(&mut self.pre) {
                line.push_all(&x[..n]);
                if pre >= 1.0 {
                    line.read_run(pre, 1 - n as isize, &mut x[..n]);
                }
            }
        } else {
            for k in 0..n {
                let pre = ms_to_samples(self.pre_ms.next(), sr);
                for (x, line) in ins.iter_mut().zip(&mut self.pre) {
                    line.push(x[k]);
                    if pre >= 1.0 {
                        x[k] = line.read(pre);
                    }
                }
            }
        }
        let g = 0.7 * self.p.v(5) / 100.0;
        for (aps, x) in self.diff.iter_mut().zip(ins) {
            aps.iter_mut().for_each(|ap| ap.process(&mut x[..n], g));
        }
    }

    /// What each line gives for the next `n` samples. Every other one is modulated.
    fn read_lines(&mut self, n: usize, glide: Option<&Glide>) -> [[f32; RUN]; LINES] {
        let depth = ms_to_samples(self.cfg.mod_ms, self.sr);
        let inc = self.cfg.mod_hz / self.sr;
        let (mut sin, mut cos) = ([0.0f32; RUN], [0.0f32; RUN]);
        for (s, c) in sin.iter_mut().zip(&mut cos).take(n) {
            self.turn(inc);
            (*s, *c) = (self.lfo * std::f32::consts::TAU).sin_cos();
        }
        let mut raw = [[0.0f32; RUN]; LINES];
        let still = self.delays(self.size.value());
        for (i, (out, line)) in raw.iter_mut().zip(&self.lines).enumerate() {
            let wave = match i {
                1 | 5 => Some(&sin),
                3 | 7 => Some(&cos),
                _ => None,
            };
            let sign = if i > 4 { -1.0 } else { 1.0 };
            match (wave, glide) {
                (None, None) => line.read_run(still[i] + depth, 0, &mut out[..n]),
                (None, Some(g)) => {
                    for (k, (o, base)) in out.iter_mut().zip(&g.base).take(n).enumerate() {
                        *o = line.read_after(base[i] + depth, k);
                    }
                }
                (Some(wave), None) => {
                    for (k, (o, w)) in out.iter_mut().zip(wave).take(n).enumerate() {
                        *o = line.read_after(still[i] + depth * (1.0 + sign * w), k);
                    }
                }
                (Some(wave), Some(g)) => {
                    for (k, ((o, w), base)) in out.iter_mut().zip(wave).zip(&g.base).take(n).enumerate() {
                        *o = line.read_after(base[i] + depth * (1.0 + sign * w), k);
                    }
                }
            }
        }
        raw
    }

    /// Damps what the lines gave, mixes it and sends it round again with the input. The damping needs the sample
    /// before, so it takes all lines at once, one sample after the other.
    fn feed_lines(&mut self, raw: &[[f32; RUN]; LINES], ins: &[[f32; RUN]; 2], n: usize, glide: Option<&Glide>) {
        let mut back = [[0.0f32; RUN]; LINES];
        let (mut lp, gains, damp) = (self.lp, self.gains, self.damp);
        for k in 0..n {
            let o: [f32; LINES] = std::array::from_fn(|i| raw[i][k]);
            for (z, o) in lp.iter_mut().zip(o) {
                *z = flush(o + (*z - o) * damp);
            }
            let gains = glide.map_or(&gains, |g| &g.gains[k]);
            let mut fb: [f32; LINES] = std::array::from_fn(|i| lp[i] * gains[i]);
            hadamard8(&mut fb);
            for (i, (b, f)) in back.iter_mut().zip(fb).enumerate() {
                b[k] = flush(f + ins[i % 2][k] * 0.5);
            }
        }
        self.lp = lp;
        for (line, b) in self.lines.iter_mut().zip(&back) {
            line.push_all(&b[..n]);
        }
    }
}

/// The value, or 0 for one that is not finite.
#[inline]
fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

impl Plugin for Reverb {
    fn info(&self) -> &'static PluginInfo {
        self.info
    }

    fn set_param(&mut self, id: &str, value: f32) -> bool {
        if self.p.set(id, value).is_some() {
            self.update();
            true
        } else {
            false
        }
    }

    fn param(&self, id: &str) -> Option<f32> {
        self.p.get(id)
    }

    fn prepare(&mut self, sample_rate: f32, _max_block: usize, channels: usize) {
        self.sr = sane_sr(sample_rate);
        self.ch = sane_channels(channels);
        let sr = self.sr;
        // A whole run is written before it is read.
        let pre_max = ms_to_samples(MAX_PREDELAY_MS, sr) as usize + 4 + RUN;
        self.pre.iter_mut().for_each(|d| d.allocate(pre_max));
        for (side, aps) in self.diff.iter_mut().enumerate() {
            let spread = if side == 0 { 1.0 } else { 1.071 };
            for (ap, ms) in aps.iter_mut().zip(self.cfg.diffusers_ms) {
                ap.allocate(ms_to_samples(ms * spread, sr) as usize);
            }
        }
        let mod_max = ms_to_samples(self.cfg.mod_ms, sr) + 4.0;
        for (l, ms) in self.lines.iter_mut().zip(self.cfg.delays_ms) {
            l.allocate((ms_to_samples(ms * SIZE_MAX, sr) + mod_max) as usize);
        }
        self.mix.set_time(30.0, sr);
        self.size.set_time(200.0, sr);
        self.pre_ms.set_time(100.0, sr);
        self.width.set_time(30.0, sr);
        self.update();
        self.reset();
    }

    fn reset(&mut self) {
        self.pre.iter_mut().for_each(DelayLine::clear);
        for aps in &mut self.diff {
            for ap in aps.iter_mut() {
                ap.buf.iter_mut().for_each(|v| *v = 0.0);
            }
        }
        self.lines.iter_mut().for_each(DelayLine::clear);
        self.lp = [0.0; LINES];
        self.lowcut.iter_mut().for_each(Biquad::reset);
        self.mix.snap();
        self.size.snap();
        self.pre_ms.snap();
        self.width.snap();
        self.update_gains();
        self.lfo = 0.0;
        self.quiet = usize::MAX;
    }

    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let ch = self.ch.min(io.len());
        let silent = is_silent(io, frames, ch);
        let frames = frames_in(io, frames, ch);
        if silent && self.at_rest() {
            // Silence stays silent, but the modulation goes on for the sound after it.
            let inc = self.cfg.mod_hz / self.sr;
            (0..frames).for_each(|_| self.turn(inc));
            return;
        }
        self.render(io, frames);
        self.quiet = if silent && self.went_quiet(frames) { self.quiet.saturating_add(frames) } else { 0 };
    }

    fn tail_samples(&self) -> usize {
        let secs = self.p.v(2) * 1.3 + self.p.v(1) * 0.001 + 0.1;
        (secs * self.sr) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::rest_tests::rests_once_the_tail_has_ended;
    use crate::util::Rng;

    // A short decay leaves the two copies in the same state before the next sound. After a long one they differ by a
    // rest far below hearing, and the 20 Hz low cut then rounds differently: noise near -90 dB that it always had.
    #[test]
    fn resting_after_the_tail_does_not_change_the_sound() {
        for new in [Reverb::room, Reverb::plate] {
            rests_once_the_tail_has_ended(new, Reverb::render, Reverb::at_rest, &[("decay", 0.4)]);
        }
    }

    /// In-place normalized 8-point fast Walsh–Hadamard transform (an orthogonal mixing matrix).
    #[inline]
    fn hadamard8_one(v: &mut [f32; LINES]) {
        let mut h = 1;
        while h < LINES {
            let mut i = 0;
            while i < LINES {
                for j in i..i + h {
                    let (a, b) = (v[j], v[j + h]);
                    v[j] = a + b;
                    v[j + h] = a - b;
                }
                i += h * 2;
            }
            h *= 2;
        }
        let s = 1.0 / (LINES as f32).sqrt();
        v.iter_mut().for_each(|x| *x *= s);
    }

    /// Input sample `n` of the left and right channels (a mono input feeds both); non-finite reads as 0.
    fn input_pair(io: &[Vec<f32>], ch: usize, n: usize) -> (f32, f32) {
        let xl = io.first().and_then(|b| b.get(n)).copied().filter(|v| v.is_finite()).unwrap_or(0.0);
        let xr = if ch > 1 { io.get(1).and_then(|b| b.get(n)).copied().filter(|v| v.is_finite()).unwrap_or(0.0) } else { xl };
        (xl, xr)
    }

    /// Blend the wet signal `[mid, left, right]` into sample `n` of the first `ch` channels at mix `m`.
    fn mix_out(io: &mut [Vec<f32>], ch: usize, n: usize, wet: [f32; 3], m: f32) {
        let [mid, wl, wr] = wet;
        for (c, b) in io.iter_mut().take(ch).enumerate() {
            let wet = if ch == 1 {
                mid
            } else if c % 2 == 0 {
                wl
            } else {
                wr
            };
            if let Some(x) = b.get_mut(n) {
                let dry = if x.is_finite() { *x } else { 0.0 };
                *x = dry * (1.0 - m) + wet * m;
            }
        }
    }

    /// One sample of an allpass section, as first written.
    fn one(ap: &mut Allpass, x: f32, g: f32) -> f32 {
        let Some(slot) = ap.buf.get_mut(ap.pos) else { return x };
        let d = *slot;
        let v = x + g * d;
        *slot = flush(v);
        ap.pos += 1;
        if ap.pos >= ap.buf.len() {
            ap.pos = 0;
        }
        d - g * v
    }

    /// The render as first written: all of it for one sample after the other.
    fn every_sample(r: &mut Reverb, io: &mut [Vec<f32>], frames: usize) {
        let ch = r.ch.min(io.len());
        if ch == 0 {
            return;
        }
        let frames = frames_in(io, frames, ch);
        let sr = r.sr;
        let g_diff = 0.7 * r.p.v(5) / 100.0;
        let mod_depth = ms_to_samples(r.cfg.mod_ms, sr);
        let lfo_inc = r.cfg.mod_hz / sr;
        let damp = r.damp;
        let delays = |size: f32| r.cfg.delays_ms.map(|ms| ms_to_samples(ms * size, sr));
        let mut base: [f32; LINES] = delays(r.size.value());
        for n in 0..frames {
            // Once per sample, not per block: the delays would jump, and by another amount at
            // every block size.
            if r.size.settling() {
                base = delays(r.size.next());
                r.update_gains();
            }
            let (xl, xr) = input_pair(io, ch, n);
            let pre = ms_to_samples(r.pre_ms.next(), sr);
            let mut ins = [xl, xr];
            for (side, x) in ins.iter_mut().enumerate() {
                let d = &mut r.pre[side];
                d.push(*x);
                let mut v = if pre < 1.0 { *x } else { d.read(pre) };
                for ap in &mut r.diff[side] {
                    v = one(ap, v, g_diff);
                }
                *x = v;
            }
            r.turn(lfo_inc);
            let (s, c) = (r.lfo * std::f32::consts::TAU).sin_cos();
            let mods = [0.0, s, 0.0, c, 0.0, -s, 0.0, -c];
            let mut o = [0.0f32; LINES];
            for i in 0..LINES {
                let raw = r.lines[i].read(base[i] + mod_depth * (1.0 + mods[i]));
                r.lp[i] = flush(raw + (r.lp[i] - raw) * damp);
                o[i] = raw;
            }
            let mut fb: [f32; LINES] = std::array::from_fn(|i| r.lp[i] * r.gains[i]);
            hadamard8_one(&mut fb);
            for (i, (line, f)) in r.lines.iter_mut().zip(fb).enumerate() {
                let inj = if i % 2 == 0 { ins[0] } else { ins[1] };
                line.push(flush(f + inj * 0.5));
            }
            let wl = 0.4 * (o[0] - o[2] + o[4] - o[6]);
            let wr = 0.4 * (o[1] - o[3] + o[5] - o[7]);
            let wl = r.lowcut[0].process_sample(wl);
            let wr = r.lowcut[1].process_sample(wr);
            let w = r.width.next();
            let mid = 0.5 * (wl + wr);
            let side = 0.5 * (wl - wr) * w;
            let (wl, wr) = (mid + side, mid - side);
            let m = r.mix.next();
            mix_out(io, ch, n, [mid, wl, wr], m);
        }
    }

    #[test]
    fn rendering_in_runs_does_not_change_a_sample() {
        let mut rng = Rng::new(11);
        // At the lowest rate the shortest delay is a few samples.
        for (sr, ch) in [(1_000.0, 2), (8_000.0, 1), (48_000.0, 2), (96_000.0, 3)] {
            for new in [Reverb::room, Reverb::plate] {
                let (mut a, mut b) = (new(), new());
                for r in [&mut a, &mut b] {
                    r.prepare(sr, 300, ch);
                }
                for block in 0..400usize {
                    // Now and then a setting moves, with time in between for it to arrive.
                    if block % 40 < 3 {
                        let i = rng.next_u32() as usize % a.info.params.len();
                        let p = &a.info.params[i];
                        let to = p.min + (p.max - p.min) * (rng.bipolar() + 1.0) * 0.5;
                        a.set_param(p.id, to);
                        b.set_param(p.id, to);
                    }
                    let frames = [300, 1, 64, 77, 128][block % 5];
                    let mut x: Vec<Vec<f32>> = (0..ch).map(|_| (0..frames).map(|_| rng.bipolar() * 0.5).collect()).collect();
                    if block % 50 == 0 {
                        x[0][0] = [f32::NAN, f32::INFINITY][block / 50 % 2];
                    }
                    let mut y = x.clone();
                    a.render(&mut x, frames);
                    every_sample(&mut b, &mut y, frames);
                    assert_eq!(x, y, "{sr} Hz, block {block}");
                }
            }
        }
    }
}
