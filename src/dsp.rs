use serde::{Deserialize, Serialize};
use std::f64::consts::PI;

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Params {
    pub bypass: bool,
    pub gate: GateParams,
    pub eq: EqParams,
    pub comp: CompParams,
    pub limiter: LimiterParams,
    pub output_gain_db: f32,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GateParams {
    pub enabled: bool,
    pub threshold_db: f32,
    pub range_db: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct EqParams {
    /// 0 = off
    pub low_cut_hz: f32,
    pub low_shelf_db: f32,
    pub low_shelf_hz: f32,
    pub mid_db: f32,
    pub mid_hz: f32,
    pub mid_q: f32,
    pub high_shelf_db: f32,
    pub high_shelf_hz: f32,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CompParams {
    pub enabled: bool,
    pub threshold_db: f32,
    pub ratio: f32,
    /// 0 = hard knee
    pub knee_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub makeup_db: f32,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct LimiterParams {
    pub enabled: bool,
    pub ceiling_db: f32,
    pub release_ms: f32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            bypass: false,
            gate: GateParams::default(),
            eq: EqPreset::LowCut.eq(),
            comp: CompParams::default(),
            limiter: LimiterParams::default(),
            output_gain_db: 0.0,
        }
    }
}

impl Default for GateParams {
    fn default() -> Self {
        Self { enabled: true, threshold_db: -50.0, range_db: -25.0, hold_ms: 150.0, release_ms: 150.0 }
    }
}

impl Default for EqParams {
    fn default() -> Self {
        EqPreset::Natural.eq()
    }
}

impl Default for CompParams {
    fn default() -> Self {
        Self { enabled: true, threshold_db: -30.0, ratio: 3.0, knee_db: 6.0, attack_ms: 5.0, release_ms: 120.0, makeup_db: 10.0 }
    }
}

impl Default for LimiterParams {
    fn default() -> Self {
        Self { enabled: true, ceiling_db: -10.0, release_ms: 250.0 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EqPreset {
    Natural,
    LowCut,
    LowCutMidBoost,
    MidBoost,
    Clarity,
}

impl EqPreset {
    pub const ALL: [EqPreset; 5] =
        [Self::Natural, Self::LowCut, Self::LowCutMidBoost, Self::MidBoost, Self::Clarity];

    pub fn name(self) -> &'static str {
        match self {
            Self::Natural => "Natural",
            Self::LowCut => "Low cut",
            Self::LowCutMidBoost => "Low cut + mid boost",
            Self::MidBoost => "Mid boost",
            Self::Clarity => "Clarity (crushed mics)",
        }
    }

    pub fn eq(self) -> EqParams {
        let (low_cut_hz, low_shelf_db, mid_db, mid_hz, high_shelf_db) = match self {
            Self::Natural => (0.0, 0.0, 0.0, 2500.0, 0.0),
            Self::LowCut => (100.0, 0.0, 0.0, 2500.0, 0.0),
            Self::LowCutMidBoost => (120.0, -2.0, 4.0, 2500.0, 0.0),
            Self::MidBoost => (0.0, 0.0, 4.0, 2500.0, 0.0),
            Self::Clarity => (150.0, -3.0, 5.0, 3000.0, 4.0),
        };
        EqParams {
            low_cut_hz,
            low_shelf_db,
            low_shelf_hz: 250.0,
            mid_db,
            mid_hz,
            mid_q: 1.0,
            high_shelf_db,
            high_shelf_hz: 6000.0,
        }
    }
}

pub fn matching_preset(eq: &EqParams) -> Option<EqPreset> {
    EqPreset::ALL.into_iter().find(|&p| p.eq() == *eq)
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

pub fn lin_to_db(x: f32) -> f32 {
    20.0 * x.max(1e-10).log10()
}

pub const LIMITER_LOOKAHEAD_FRAMES: usize = 64;

/// Values that move linearly from where they are to `target` across one `process` block.
#[derive(Clone, Copy)]
struct Ramp<const N: usize> {
    cur: [f32; N],
    step: [f32; N],
    target: [f32; N],
}

impl<const N: usize> Ramp<N> {
    fn new(v: [f32; N]) -> Self {
        Self { cur: v, step: [0.0; N], target: v }
    }

    fn begin(&mut self, frames: usize) {
        for i in 0..N {
            self.step[i] = (self.target[i] - self.cur[i]) / frames.max(1) as f32;
        }
    }

    fn advance(&mut self) {
        for i in 0..N {
            self.cur[i] += self.step[i];
        }
    }

    fn end(&mut self) {
        self.cur = self.target;
        self.step = [0.0; N];
    }
}

/// `[b0, b1, b2, a1, a2]`, normalised to `a0 = 1`.
type Coeffs = [f32; 5];
const UNITY: Coeffs = [1.0, 0.0, 0.0, 0.0, 0.0];

#[derive(Clone, Copy)]
struct Biquad {
    k: Ramp<5>,
    z: [[f32; 2]; 2],
}

enum Kind {
    HighPass,
    Peak,
    LowShelf,
    HighShelf,
}

/// RBJ Audio EQ Cookbook. At 0 dB the peak and shelves give `b == a`, an exact unity filter.
fn coeffs(kind: Kind, sr: f32, hz: f32, db: f32, q: f32) -> Coeffs {
    let w0 = 2.0 * PI * f64::from(hz) / f64::from(sr);
    let (sin, cos) = w0.sin_cos();
    let a = 10f64.powf(f64::from(db) / 40.0);
    let sa = a.sqrt();
    let (b0, b1, b2, a0, a1, a2) = match kind {
        Kind::HighPass => {
            let al = sin / (2.0 * f64::from(q));
            ((1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0, 1.0 + al, -2.0 * cos, 1.0 - al)
        }
        Kind::Peak => {
            let al = sin / (2.0 * f64::from(q));
            (1.0 + al * a, -2.0 * cos, 1.0 - al * a, 1.0 + al / a, -2.0 * cos, 1.0 - al / a)
        }
        // Shelf slope S = 1 makes the alpha term sin/2 * sqrt(2).
        Kind::LowShelf => {
            let k = 2.0 * sa * sin / 2.0 * 2f64.sqrt();
            (
                a * ((a + 1.0) - (a - 1.0) * cos + k),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - k),
                (a + 1.0) + (a - 1.0) * cos + k,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - k,
            )
        }
        Kind::HighShelf => {
            let k = 2.0 * sa * sin / 2.0 * 2f64.sqrt();
            (
                a * ((a + 1.0) + (a - 1.0) * cos + k),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - k),
                (a + 1.0) - (a - 1.0) * cos + k,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - k,
            )
        }
    };
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0].map(|v| v as f32)
}

/// The four EQ biquads in chain order. A low cut of 0 Hz is a unity filter.
fn eq_coeffs(e: &EqParams, sr: f32) -> [Coeffs; 4] {
    [
        if e.low_cut_hz > 0.0 { coeffs(Kind::HighPass, sr, e.low_cut_hz, 0.0, 0.707) } else { UNITY },
        coeffs(Kind::LowShelf, sr, e.low_shelf_hz, e.low_shelf_db, 0.0),
        coeffs(Kind::Peak, sr, e.mid_hz, e.mid_db, e.mid_q),
        coeffs(Kind::HighShelf, sr, e.high_shelf_hz, e.high_shelf_db, 0.0),
    ]
}

/// Combined magnitude response of the EQ at `freq_hz`, from the same coefficients the chain runs.
pub fn eq_response_db(eq: &EqParams, sample_rate: f32, freq_hz: f32) -> f32 {
    let w = 2.0 * PI * f64::from(freq_hz) / f64::from(sample_rate);
    let (z1, z2) = ((w.cos(), -w.sin()), ((2.0 * w).cos(), -(2.0 * w).sin()));
    let mag2 = |c: [f64; 3]| {
        let re = c[0] + c[1] * z1.0 + c[2] * z2.0;
        let im = c[1] * z1.1 + c[2] * z2.1;
        re * re + im * im
    };
    let db: f64 = eq_coeffs(eq, sample_rate)
        .into_iter()
        .map(|k| {
            let k = k.map(f64::from);
            10.0 * (mag2([k[0], k[1], k[2]]) / mag2([1.0, k[3], k[4]])).log10()
        })
        .sum();
    db as f32
}

impl Biquad {
    fn new(k: Coeffs) -> Self {
        Self { k: Ramp::new(k), z: [[0.0; 2]; 2] }
    }

    #[inline]
    fn run(&mut self, x: [f32; 2]) -> [f32; 2] {
        self.k.advance();
        let [b0, b1, b2, a1, a2] = self.k.cur;
        let mut y = [0.0; 2];
        for ch in 0..2 {
            let z = &mut self.z[ch];
            y[ch] = b0 * x[ch] + z[0];
            z[0] = b1 * x[ch] - a1 * y[ch] + z[1];
            z[1] = b2 * x[ch] - a2 * y[ch];
        }
        y
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meters {
    pub in_peak: f32,
    pub out_peak: f32,
    pub gate_open: bool,
    pub gain_reduction_db: f32,
}

pub struct Chain {
    sr: f32,
    p: Params,
    low_cut: Biquad,
    eq: [Biquad; 3],
    // Gate
    c_env10: f32,
    c_open: f32,
    c_gate_rel: f32,
    gate_thr: f32,
    gate_close: f32,
    gate_floor: f32,
    hold_frames: u32,
    gate_env: f32,
    gate_open: bool,
    below: u32,
    gate_gain: f32,
    // Compressor
    c_att: f32,
    c_rel: f32,
    comp_gr_db: f32,
    makeup: Ramp<1>,
    out_gain: Ramp<1>,
    // Limiter
    ceiling: f32,
    c_lim_rel: f32,
    req: [f32; LIMITER_LOOKAHEAD_FRAMES],
    rel: [f32; LIMITER_LOOKAHEAD_FRAMES],
    delay: [[f32; 2]; LIMITER_LOOKAHEAD_FRAMES],
    pos: usize,
    lim_gain: f32,
}

fn coef(ms: f32, sr: f32) -> f32 {
    (-1.0 / (ms.max(0.01) * 0.001 * sr)).exp()
}

impl Chain {
    pub fn new(sample_rate: f32) -> Self {
        let mut c = Self {
            sr: sample_rate,
            p: Params::default(),
            low_cut: Biquad::new(UNITY),
            eq: [Biquad::new(UNITY); 3],
            c_env10: 0.0,
            c_open: 0.0,
            c_gate_rel: 0.0,
            gate_thr: 0.0,
            gate_close: 0.0,
            gate_floor: 1.0,
            hold_frames: 0,
            gate_env: 0.0,
            gate_open: false,
            below: 0,
            gate_gain: 1.0,
            c_att: 0.0,
            c_rel: 0.0,
            comp_gr_db: 0.0,
            makeup: Ramp::new([1.0]),
            out_gain: Ramp::new([1.0]),
            ceiling: 1.0,
            c_lim_rel: 0.0,
            req: [1.0; LIMITER_LOOKAHEAD_FRAMES],
            rel: [1.0; LIMITER_LOOKAHEAD_FRAMES],
            delay: [[0.0; 2]; LIMITER_LOOKAHEAD_FRAMES],
            pos: 0,
            lim_gain: 1.0,
        };
        c.recompute();
        c.end_ramps();
        c
    }

    pub fn set_params(&mut self, p: &Params) {
        if *p != self.p {
            self.p = *p;
            self.recompute();
        }
    }

    fn ramps(&mut self) -> impl Iterator<Item = &mut Ramp<5>> {
        std::iter::once(&mut self.low_cut.k).chain(self.eq.iter_mut().map(|b| &mut b.k))
    }

    fn end_ramps(&mut self) {
        self.ramps().for_each(Ramp::end);
        self.makeup.end();
        self.out_gain.end();
    }

    fn recompute(&mut self) {
        let (sr, p) = (self.sr, self.p);
        for (r, k) in self.ramps().zip(eq_coeffs(&p.eq, sr)) {
            r.target = k;
        }

        self.c_env10 = coef(10.0, sr);
        self.c_open = coef(1.0, sr);
        self.c_gate_rel = coef(p.gate.release_ms, sr);
        self.gate_thr = db_to_lin(p.gate.threshold_db);
        self.gate_close = db_to_lin(p.gate.threshold_db - 6.0);
        self.gate_floor = db_to_lin(p.gate.range_db);
        self.hold_frames = (p.gate.hold_ms * 0.001 * sr) as u32;

        self.c_att = coef(p.comp.attack_ms, sr);
        self.c_rel = coef(p.comp.release_ms, sr);
        self.makeup.target = [db_to_lin(p.comp.makeup_db)];
        self.out_gain.target = [db_to_lin(p.output_gain_db)];

        self.ceiling = db_to_lin(p.limiter.ceiling_db);
        self.c_lim_rel = coef(p.limiter.release_ms, sr);
    }

    pub fn process(&mut self, buf: &mut [[f32; 2]]) -> Meters {
        let mut m = Meters::default();
        let n = buf.len();
        self.ramps().for_each(|r| r.begin(n));
        self.makeup.begin(n);
        self.out_gain.begin(n);
        let p = self.p;
        for f in buf.iter_mut() {
            m.in_peak = m.in_peak.max(f[0].abs()).max(f[1].abs());
            let (x, mut gr_db) = if p.bypass { (*f, 0.0) } else { self.stages(*f) };
            let d = self.lookahead(x);
            *f = if p.bypass || !p.limiter.enabled {
                d
            } else {
                gr_db += -lin_to_db(self.lim_gain);
                let c = self.ceiling;
                [(d[0] * self.lim_gain).clamp(-c, c), (d[1] * self.lim_gain).clamp(-c, c)]
            };
            m.out_peak = m.out_peak.max(f[0].abs()).max(f[1].abs());
            m.gain_reduction_db = m.gain_reduction_db.max(gr_db);
        }
        self.end_ramps();
        m.gate_open = !p.bypass && p.gate.enabled && self.gate_open;
        m
    }

    /// Low cut, gate, EQ, compressor, and output gain for one frame, with the compressor's
    /// gain reduction in dB.
    fn stages(&mut self, f: [f32; 2]) -> ([f32; 2], f32) {
        let p = self.p;
        let mut x = self.low_cut.run(f);

        if p.gate.enabled {
            let d = x[0].abs().max(x[1].abs());
            self.gate_env = d.max(self.gate_env * self.c_env10);
            if self.gate_env >= self.gate_thr {
                self.gate_open = true;
                self.below = 0;
            } else if self.gate_env < self.gate_close {
                self.below += 1;
                if self.below > self.hold_frames {
                    self.gate_open = false;
                }
            } else {
                self.below = 0;
            }
            let (target, c) = if self.gate_open { (1.0, self.c_open) } else { (self.gate_floor, self.c_gate_rel) };
            self.gate_gain = target + (self.gate_gain - target) * c;
            x = [x[0] * self.gate_gain, x[1] * self.gate_gain];
        }

        for b in &mut self.eq {
            x = b.run(x);
        }

        self.makeup.advance();
        let mut gr_db = 0.0;
        if p.comp.enabled {
            let lvl = lin_to_db(x[0].abs().max(x[1].abs()));
            let target = (1.0 - 1.0 / p.comp.ratio.max(1.0)) * knee_over(lvl - p.comp.threshold_db, p.comp.knee_db);
            let c = if target > self.comp_gr_db { self.c_att } else { self.c_rel };
            self.comp_gr_db = target + (self.comp_gr_db - target) * c;
            gr_db = self.comp_gr_db;
            let g = db_to_lin(-self.comp_gr_db) * self.makeup.cur[0];
            x = [x[0] * g, x[1] * g];
        }

        self.out_gain.advance();
        let g = self.out_gain.cur[0];
        ([x[0] * g, x[1] * g], gr_db)
    }

    /// The limiter's delay line of L - 1 frames, which every frame passes through in every state,
    /// and its gain detector. The averaged gain applied to a frame never exceeds that frame's
    /// required gain, because every value in the average saw it in its running-minimum window.
    fn lookahead(&mut self, x: [f32; 2]) -> [f32; 2] {
        let peak = x[0].abs().max(x[1].abs());
        let i = self.pos;
        self.req[i] = if peak > self.ceiling { self.ceiling / peak } else { 1.0 };
        let min = self.req.iter().copied().fold(1.0, f32::min);
        let prev = self.rel[(i + LIMITER_LOOKAHEAD_FRAMES - 1) % LIMITER_LOOKAHEAD_FRAMES];
        self.rel[i] = if min < prev { min } else { min + (prev - min) * self.c_lim_rel };
        self.lim_gain = self.rel.iter().sum::<f32>() / LIMITER_LOOKAHEAD_FRAMES as f32;
        // The slot about to be overwritten next holds the frame from L - 1 frames ago.
        self.delay[i] = x;
        self.pos = (i + 1) % LIMITER_LOOKAHEAD_FRAMES;
        self.delay[self.pos]
    }
}

/// Level above threshold after a soft knee of width `w` dB (0 = hard knee).
fn knee_over(x: f32, w: f32) -> f32 {
    if 2.0 * x <= -w {
        0.0
    } else if 2.0 * x.abs() < w {
        (x + w / 2.0).powi(2) / (2.0 * w)
    } else {
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48000.0;

    fn sine(hz: f32, db: f32, secs: f32) -> Vec<[f32; 2]> {
        let a = db_to_lin(db);
        (0..(secs * SR) as usize)
            .map(|n| {
                let v = a * (2.0 * std::f32::consts::PI * hz * n as f32 / SR).sin();
                [v, v]
            })
            .collect()
    }

    fn noise(db: f32, secs: f32) -> Vec<[f32; 2]> {
        let a = db_to_lin(db);
        let mut s: u32 = 0x1234_5678;
        let mut r = move || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (s as f32 / u32::MAX as f32) * 2.0 - 1.0
        };
        (0..(secs * SR) as usize).map(|_| [a * r(), a * r()]).collect()
    }

    fn rms(b: &[[f32; 2]]) -> f32 {
        (b.iter().map(|f| f[0] * f[0]).sum::<f32>() / b.len() as f32).sqrt()
    }

    fn peak(b: &[[f32; 2]]) -> f32 {
        b.iter().fold(0.0, |m, f| m.max(f[0].abs()).max(f[1].abs()))
    }

    fn all_off() -> Params {
        let mut p = Params::default();
        p.gate.enabled = false;
        p.eq = EqPreset::Natural.eq();
        p.comp.enabled = false;
        p.limiter.enabled = false;
        p
    }

    /// Runs `p` over `input` in 480-frame blocks and returns the output.
    fn run(p: Params, input: &[[f32; 2]]) -> Vec<[f32; 2]> {
        let mut c = Chain::new(SR);
        c.set_params(&p);
        let mut out = input.to_vec();
        for block in out.chunks_mut(480) {
            c.process(block);
        }
        out
    }

    /// Gain in dB from input to output, measured on the second half (after settling).
    fn gain_db(p: Params, input: &[[f32; 2]]) -> f32 {
        let out = run(p, input);
        let h = input.len() / 2;
        lin_to_db(rms(&out[h..])) - lin_to_db(rms(&input[h..]))
    }

    #[test]
    fn limiter_holds_ceiling_without_muting() {
        let mut p = all_off();
        p.limiter = LimiterParams { enabled: true, ceiling_db: -10.0, release_ms: 250.0 };
        let out = run(p, &sine(1000.0, 0.0, 1.0));
        let ceiling = db_to_lin(-10.0);
        assert!(peak(&out) <= ceiling + 1e-6, "peak {} over ceiling", peak(&out));
        let tail_peak_db = lin_to_db(peak(&out[24000..]));
        assert!(tail_peak_db > -11.0, "limited too hard: {tail_peak_db} dB");
    }

    #[test]
    fn gate_attenuates_noise_by_range() {
        let mut p = all_off();
        p.gate = GateParams { enabled: true, threshold_db: -50.0, range_db: -25.0, ..GateParams::default() };
        let g = gain_db(p, &noise(-70.0, 2.0));
        assert!((g + 25.0).abs() <= 2.0, "gate gain {g} dB");
    }

    #[test]
    fn compressor_lifts_quiet_and_holds_loud() {
        let mut p = all_off();
        p.comp.enabled = true;
        let makeup = p.comp.makeup_db;
        let quiet = gain_db(p, &sine(1000.0, -40.0, 1.0));
        assert!((quiet - makeup).abs() <= 1.0, "quiet gain {quiet} dB");
        let loud = gain_db(p, &sine(1000.0, -6.0, 1.0));
        assert!(loud <= makeup - 10.0, "loud gain {loud} dB");
    }

    #[test]
    fn low_cut_removes_rumble_keeps_voice() {
        let mut p = all_off();
        p.eq.low_cut_hz = 120.0;
        let rumble = gain_db(p, &sine(40.0, -6.0, 1.0));
        assert!(rumble <= -12.0, "40 Hz gain {rumble} dB");
        let voice = gain_db(p, &sine(1000.0, -6.0, 1.0));
        assert!(voice > -1.0, "1 kHz gain {voice} dB");
    }

    #[test]
    fn presets_round_trip_and_custom_is_none() {
        for p in EqPreset::ALL {
            assert_eq!(matching_preset(&p.eq()), Some(p));
            let mut e = p.eq();
            e.mid_db += 0.5;
            assert_eq!(matching_preset(&e), None);
        }
    }

    #[test]
    fn old_config_without_new_fields_loads_defaults() {
        let p: Params = serde_json::from_str(
            r#"{"eq":{"low_cut_hz":100.0,"low_shelf_db":0.0,"mid_db":0.0,"mid_hz":2500.0,"high_shelf_db":0.0},
                "comp":{"enabled":true,"threshold_db":-30.0,"ratio":3.0}}"#,
        )
        .unwrap();
        assert_eq!(matching_preset(&p.eq), Some(EqPreset::LowCut));
        assert_eq!(p.comp.knee_db, 6.0);
    }

    #[test]
    fn response_curve_matches_presets() {
        let natural = EqPreset::Natural.eq();
        for hz in [20.0, 100.0, 1000.0, 2500.0, 10000.0, 20000.0] {
            assert!(eq_response_db(&natural, SR, hz).abs() <= 0.01, "Natural at {hz} Hz");
        }
        let mid = eq_response_db(&EqPreset::MidBoost.eq(), SR, 2500.0);
        assert!((mid - 4.0).abs() <= 0.1, "Mid boost at 2.5 kHz: {mid} dB");
        let mut cut = natural;
        cut.low_cut_hz = 120.0;
        let rumble = eq_response_db(&cut, SR, 40.0);
        assert!(rumble <= -12.0, "120 Hz low cut at 40 Hz: {rumble} dB");
    }

    #[test]
    fn bypass_and_limiter_toggles_keep_time_alignment() {
        let input = noise(-20.0, 0.2);
        let expected: Vec<[f32; 2]> = std::iter::repeat_n([0.0; 2], LIMITER_LOOKAHEAD_FRAMES - 1)
            .chain(input.iter().copied())
            .take(input.len())
            .collect();
        assert_eq!(run(Params { bypass: true, ..Params::default() }, &input), expected, "bypass");

        // Unity stages and a ceiling above the noise, so any shift in time shows as a mismatch.
        let mut p = all_off();
        p.limiter.ceiling_db = 0.0;
        let mut c = Chain::new(SR);
        let mut out = input.clone();
        for (i, block) in out.chunks_mut(480).enumerate() {
            p.bypass = i % 3 == 0;
            p.limiter.enabled = i % 4 >= 2;
            c.set_params(&p);
            c.process(block);
        }
        assert_eq!(out, expected, "toggled");
    }

    fn max_step(b: &[[f32; 2]]) -> f32 {
        b.windows(2).map(|w| (w[1][0] - w[0][0]).abs()).fold(0.0, f32::max)
    }

    /// Switches from `from` to `to` 0.2 s into a 1 kHz sine and asserts that no sample step after
    /// settling exceeds 1.5 times the largest steady-state step of either setting.
    fn assert_no_click(from: Params, to: Params) {
        // Starting a quarter period in puts the switch on a peak, where a gain step is largest.
        let input = sine(1000.0, -12.0, 0.5)[12..].to_vec();
        let settle = 4800;
        let steady = max_step(&run(from, &input)[settle..]).max(max_step(&run(to, &input)[settle..]));
        let mut c = Chain::new(SR);
        c.set_params(&from);
        let mut out = input.clone();
        for (i, block) in out.chunks_mut(480).enumerate() {
            if i == 20 {
                c.set_params(&to);
            }
            c.process(block);
        }
        let step = max_step(&out[settle..]);
        assert!(step <= 1.5 * steady, "step {step} against steady {steady}");
    }

    #[test]
    fn parameter_changes_do_not_click() {
        let loud = Params { output_gain_db: 12.0, ..all_off() };
        assert_no_click(loud, all_off());
        let clarity = Params { eq: EqPreset::Clarity.eq(), ..all_off() };
        assert_no_click(all_off(), clarity);
    }

    #[test]
    fn sanitized_config_processes_without_nan() {
        let mut cfg: crate::sys::AppConfig =
            serde_json::from_str(r#"{"params":{"eq":{"mid_db":4.0,"mid_q":0.0}}}"#).unwrap();
        // JSON cannot carry NaN, so it is set here.
        cfg.params.comp.threshold_db = f32::NAN;
        let p = cfg.sanitized().params;
        assert!((0.3..=5.0).contains(&p.eq.mid_q), "mid_q {}", p.eq.mid_q);
        assert!((-60.0..=0.0).contains(&p.comp.threshold_db), "threshold {}", p.comp.threshold_db);
        let out = run(p, &noise(-20.0, 1.0));
        assert!(out.iter().flatten().all(|v| v.is_finite()), "NaN or infinity in the output");
    }
}
