//! The intent decoder: candidate generation + scoring + confidence gate for a
//! single word, given whatever context is available.

use crate::channel::{Channel, ChannelParams};
use crate::lexicon::{Lexicon, LmParams, WordId};
use crate::lexicon::NO_WORD;
use crate::search::{search, Candidate};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Spell-by-sound mode (a user setting): switches sounds-like matching on
/// (even when `Config::phonetic` is off) with `phon_base_sound` as its base
/// cost, i.e. spelling by ear is expected.
static SOUND_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_sound_mode(on: bool) {
    SOUND_MODE.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn sound_mode() -> bool {
    SOUND_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    /// Set by the stream while it judges the typist sloppy (rough aim).
    pub static SLOPPY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CACHE: RefCell<HashMap<String, Rc<Vec<Candidate>>>> = RefCell::new(HashMap::new());
}

#[derive(Clone, Debug)]
pub struct Config {
    pub channel: ChannelParams,
    /// Use the previous word (bigram) context.
    pub context: bool,
    /// Allow revising the previous word once the next word is known.
    pub right_context: bool,
    /// Switch to the sloppy error model when the share of recent words typed
    /// as non-words rises above `sloppy_on` (back below `sloppy_off`).
    /// 0 for both = never; set both to 0 and `sloppy_on` < 0 = always.
    pub sloppy_on: f32,
    pub sloppy_off: f32,
    /// Recent words looked at for that estimate.
    pub sloppy_window: usize,
    pub sloppy_sub_adjacent: f32,
    pub sloppy_sub_per_key: f32,
    pub sloppy_first_letter: f32,
    /// Preferred English: 1 = UK (default), 2 = US. When a typo is corrected,
    /// the other variety's spelling (color vs colour) costs `variety_cost` more.
    /// Correctly typed words are never changed either way.
    pub english: u8,
    pub variety_cost: f32,
    /// Neural look-ahead for real words: two words after a real word is typed,
    /// try its one-slip alternatives in place and let the neural LM score the
    /// words that follow (0 = off). `nn_look_tau` is the confidence needed.
    pub nn_lookahead: f32,
    pub nn_look_tau: f32,
    /// Only alternatives within this error cost (one slip) are tried.
    pub nn_look_max_channel: f32,
    /// Weight of the neural re-ranker on candidate readings (0 = off).
    pub nn_weight: f32,
    /// The real-word scorer (rwscorer.rs): judge typed real words with the
    /// words on both sides ("letter form the bank" -> "from").
    pub rw: bool,
    /// Probability the scorer needs before it changes a real word.
    pub rw_tau: f32,
    /// Added to the typed word's score: more = changes real words less often.
    pub rw_keep_bonus: f32,
    /// Which slip kinds the scorer may change a word for by itself (bit mask
    /// of rwscorer relation codes; hand-listed confusions always count). Off
    /// by default: on simulated typing, letting one-key slips through fixed
    /// more real-word slips but changed more correct words, for no net gain.
    /// The next-guess key always offers every kind.
    pub rw_rels: u8,
    /// Learned decision gate (None = fixed confidence thresholds).
    pub gate: Option<Gate>,
    /// Load the built-in learned gate (data/gate.txt) when constructing the engine.
    pub use_gate: bool,
    /// Decode a sliding window of chunks jointly (whole-sentence decoder)
    /// instead of word-by-word decisions with look-backs.
    pub lattice: bool,
    pub lattice_window: usize,
    pub lattice_beam: usize,
    pub lattice_cands: usize,
    /// Second look-back with two words of right context.
    pub lookback2: bool,
    /// Repair misplaced spaces between consecutive chunks.
    pub boundary: bool,
    /// Try splitting a run-together word ("thecat" -> "the cat").
    pub splits: bool,
    /// Bigram interpolation weight.
    pub lambda: f64,
    /// Use corpus trigrams (three-word context).
    pub trigrams: bool,
    /// Max trigram weight, and its confidence constant.
    pub lambda3: f64,
    pub k3: f64,
    /// Max 4-gram weight (0 = no 4-grams) and its confidence constant.
    pub lambda4: f64,
    pub k4: f64,
    /// Weight of the language model relative to the error model.
    pub lm_weight: f32,
    /// Largest channel cost considered (nats). Roughly "two slips".
    pub bound: f32,
    /// Extra search radius per letter beyond 5 (long words absorb more slips).
    pub bound_per_char: f32,
    /// Hard cap on the search radius (keeps the worst case fast).
    pub bound_max: f32,
    /// Confidence needed to correct a capitalised word mid-sentence (could be a name).
    pub tau_capital: f32,
    /// A capitalised word may be fixed to a known proper noun with the usual
    /// bar only if the slip costs less than this (one clean keyboard slip).
    pub proper_fix_max_channel: f32,
    /// Weight of the document cache in the context model (0 = off).
    pub doc_cache: f32,
    /// Prior weight of session-learned words.
    pub learned_weight: f32,
    /// Score of "this unknown word is exactly what the user meant".
    pub oov_keep_base: f32,
    pub oov_keep_per_char: f32,
    /// Letters beyond this don't make an unknown word less plausible
    /// (long unknown words are usually real technical terms).
    pub oov_len_cap: usize,
    /// Cost of an inflected form of a known word being exactly what was meant.
    pub morph_cost: f32,
    /// Extra cost for replacing a word that is already in the dictionary.
    pub real_word_extra: f32,
    /// Posterior probability the best candidate needs before we act.
    pub tau_nonword: f32,
    pub tau_realword: f32,
    pub tau_revise: f32,
    pub split_cost: f32,
    /// Cost of a misplaced space (pressed too early / late / extra).
    pub space_cost: f32,
    /// Extra evidence (nats) needed to merge two chunks that already read as real words.
    pub merge_margin: f32,
    /// Extra evidence needed to move a space through a correctly typed word.
    pub shift_margin: f32,
    /// Confidence needed to move word boundaries.
    pub tau_reseg: f32,
    /// `space_cost` when both chunks are gibberish and the typing is mashed
    /// ("gsop uvotygssu" -> "happy birthday"): moving the space is cheap next
    /// to a whole word of slipped letters.
    pub space_cost_mashed: f32,
    /// Read a digit or ';' ',' '.' '[' '/' typed for the letter next to it (stream/keyslip.rs).
    pub keyslip: bool,
    /// A hand-shifted word must be at least this common (LM cost, nats).
    pub hand_shift_max_cost: f32,
    /// Shortest typed word we will touch.
    pub min_len: usize,
    /// Neighbour-key reading for words typed almost blind ("jrkko" -> hello):
    /// same length, every letter the key typed or one beside it. Channel cost
    /// = `nb_base + nb_slip * slipped letters`, used when at least `nb_min_slips`
    /// letters slipped (fewer is the ordinary search's job). Off when false.
    /// Tuned on dev with --carry: +1.7 points at "smash", level elsewhere.
    pub neighbour: bool,
    /// Base cost while the stream judges the typist sloppy (see `sloppy_on`).
    pub nb_base: f32,
    /// Base cost otherwise: an accurate typist rarely mashes a whole word.
    pub nb_base_precise: f32,
    pub nb_slip: f32,
    pub nb_min_slips: usize,
    /// A typed word this un-wordlike (mean letter-pattern cost, nats per
    /// letter; see `wordlikeness`) counts as mashed even from a typist not
    /// yet judged sloppy: "jrkko" scores 5.3; "hasnat" 3.0, "nginx" 4.1, "wamt" 3.6.
    pub nb_unwordlike: f32,
    /// Sounds-like candidates for spelling by ear ("fone" -> phone): channel
    /// cost = `phon_base + phon_scale * sound distance`, for distances up to
    /// `phon_max`. Off when `phonetic` is false.
    pub phonetic: bool,
    pub phon_base: f32,
    pub phon_scale: f32,
    pub phon_max: f32,
    /// Typed words this short only take exact sound matches.
    pub phon_exact_len: usize,
    /// Base cost in spell-by-sound mode (see `set_sound_mode`).
    pub phon_base_sound: f32,
    /// A typed real word also takes sounds-like candidates that are at least
    /// this many times more common than it (0 = never).
    pub phon_real_ratio: f32,
    /// Base cost for those (the frequency gap is already strong evidence).
    pub phon_real_base: f32,
    /// Channel cost of a real word standing for its homophone (0 = never).
    pub phon_homophone: f32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            channel: ChannelParams::default(),
            context: true,
            right_context: true,
            splits: true,
            boundary: true,
            lookback2: true,
            sloppy_on: 0.45,
            sloppy_off: 0.35,
            sloppy_window: 50,
            sloppy_sub_adjacent: 3.0,
            sloppy_sub_per_key: 5.0,
            sloppy_first_letter: 0.5,
            english: 1,
            variety_cost: 2.5,
            nn_weight: 0.0,
            nn_lookahead: 0.0,
            nn_look_tau: 0.95,
            nn_look_max_channel: 6.5,
            rw: std::env::var("QK_RW").map(|v| v != "0").unwrap_or(true),
            rw_tau: std::env::var("QK_RW_TAU").ok().and_then(|v| v.parse().ok()).unwrap_or(0.9),
            rw_keep_bonus: std::env::var("QK_RW_KEEP").ok().and_then(|v| v.parse().ok()).unwrap_or(2.0),
            rw_rels: std::env::var("QK_RW_RELS").ok().and_then(|v| u8::from_str_radix(&v, 2).ok()).unwrap_or(0),
            gate: None,
            use_gate: true,
            lattice: true,
            lattice_window: 4,
            lattice_beam: 8,
            lattice_cands: 8,
            lambda: 0.6,
            trigrams: true,
            lambda3: 0.7,
            k3: 5.0,
            lambda4: 0.0,
            k4: 5.0,
            lm_weight: 1.0,
            bound: 13.0,
            bound_per_char: 2.5,
            bound_max: 19.0,
            tau_capital: 0.999,
            proper_fix_max_channel: 6.0,
            doc_cache: 0.0,
            learned_weight: 0.2,
            oov_keep_base: 12.0,
            oov_keep_per_char: 2.0,
            oov_len_cap: 10,
            morph_cost: 3.0,
            real_word_extra: 1.5,
            tau_nonword: 0.9,
            tau_realword: 0.98,
            tau_revise: 0.98,
            split_cost: 6.0,
            space_cost: 5.0,
            tau_reseg: 0.9,
            space_cost_mashed: std::env::var("QK_SPACE_MASHED").ok().and_then(|v| v.parse().ok()).unwrap_or(3.0),
            keyslip: std::env::var("QK_KEYSLIP").map(|v| v != "0").unwrap_or(true),
            merge_margin: 6.0,
            shift_margin: 2.0,
            hand_shift_max_cost: 14.0,
            min_len: 1,
            neighbour: true,
            nb_base: 4.0,
            nb_base_precise: 8.0,
            nb_slip: 2.0,
            nb_min_slips: 2,
            nb_unwordlike: 5.0,
            phonetic: false,
            phon_base: 5.0,
            phon_scale: 1.0,
            phon_max: 6.0,
            phon_base_sound: 5.0,
            phon_exact_len: 3,
            phon_real_ratio: 50.0,
            phon_real_base: 5.0,
            phon_homophone: 1.0,
        }
    }
}

/// Context for one decision. `prev`/`next` are dictionary ids of the
/// neighbouring words (already corrected), when known and in the dictionary.
/// Inputs to the learned gate for one candidate change.
pub struct GateInput {
    pub conf: f32,
    pub known: bool,
    pub morph: bool,
    pub span2: bool,
    pub newest: bool,
    pub back: usize,
    pub cost: f32,
    pub keep_cost: f32,
    pub cand_freq: f32,
    pub typed_len: usize,
    pub split: bool,
    pub learned: bool,
    pub n_readings: usize,
    pub capital: bool,
}

pub const GATE_FEATURES: &[&str] = &[
    "bias", "logit_conf", "known", "morph", "span2", "newest", "back", "cost", "keep_cost", "cand_freq",
    "typed_len", "split", "learned", "n_readings", "capital", "conf", "known_x_logit", "short",
];

pub fn gate_features(g: &GateInput) -> Vec<f32> {
    let c = g.conf.clamp(1e-6, 1.0 - 1e-6);
    let logit = (c / (1.0 - c)).ln().clamp(-12.0, 12.0);
    let b = |x: bool| if x { 1.0 } else { 0.0 };
    vec![
        1.0,
        logit / 4.0,
        b(g.known),
        b(g.morph),
        b(g.span2),
        b(g.newest),
        g.back as f32 / 3.0,
        g.cost / 10.0,
        g.keep_cost / 20.0,
        g.cand_freq / 20.0,
        g.typed_len as f32 / 10.0,
        b(g.split),
        b(g.learned),
        g.n_readings as f32 / 10.0,
        b(g.capital),
        g.conf,
        b(g.known) * logit / 4.0,
        b(g.typed_len <= 3),
    ]
}

/// Learned logistic gate: P(change is right) from the features above.
#[derive(Clone, Debug)]
pub struct Gate {
    pub w: Vec<f32>,
    pub threshold: f32,
}

impl Gate {
    pub fn prob(&self, f: &[f32]) -> f32 {
        let z: f32 = self.w.iter().zip(f).map(|(a, b)| a * b).sum();
        1.0 / (1.0 + (-z).exp())
    }

    /// Parse "name weight" lines plus "threshold t".
    pub fn parse(text: &str) -> Option<Gate> {
        let mut w = vec![0.0; GATE_FEATURES.len()];
        let mut threshold = 0.5;
        let mut any = false;
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut it = line.split_whitespace();
            let (Some(k), Some(v)) = (it.next(), it.next().and_then(|v| v.parse::<f32>().ok())) else { continue };
            if k == "threshold" {
                threshold = v;
            } else if let Some(i) = GATE_FEATURES.iter().position(|n| *n == k) {
                w[i] = v;
                any = true;
            }
        }
        any.then_some(Gate { w, threshold })
    }
}

const GATE: &str = include_str!("../data/gate.txt");

/// What has been typed so far in this document/session.
#[derive(Clone, Default, Debug)]
pub struct DocCache {
    /// Output word counts (dictionary words).
    pub counts: HashMap<WordId, u32>,
    pub total: u32,
    /// Words the user evidently means even though the dictionary lacks them
    /// (typed identically twice, or restored with undo): (lowercase, count).
    pub learned: Vec<(String, u32)>,
}

impl DocCache {
    pub fn add(&mut self, id: WordId, delta: i32) {
        let c = self.counts.entry(id).or_insert(0);
        *c = (*c as i32 + delta).max(0) as u32;
        self.total = (self.total as i32 + delta).max(0) as u32;
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Ctx<'a> {
    /// Document memory, if any.
    pub cache: Option<&'a DocCache>,
    /// Three words back (for 4-gram context).
    pub prev3: Option<WordId>,
    /// Two words back (for trigram context).
    pub prev2: Option<WordId>,
    pub prev: Option<WordId>,
    /// Two words ahead (only known when revising).
    pub next2: Option<WordId>,
    pub next: Option<WordId>,
    /// There is a following word, but it is not in the dictionary.
    pub next_unknown: bool,
    /// Capitalised mid-sentence (likely a name): keeping it unknown is cheap.
    pub name_like: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    /// Lowercase replacement (may contain a space for splits).
    pub text: String,
    /// Posterior probability of `text` among all hypotheses (incl. "keep").
    pub confidence: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Hyp {
    Keep,
    Word(WordId),
    /// Run-together words: "nicetomeetyou" -> nice to meet you.
    Seg(Vec<WordId>),
    /// A word learned in this session (not in the dictionary).
    Learned(String),
}

pub struct Engine {
    /// Optional neural re-ranker (data/en_nnlm.bin).
    pub nn: Option<crate::nnlm::NnLm>,
    pub lx: Lexicon,
    pub ch: Channel,
    /// Error model for rough aim (adjacent slips cheap, far keys steep),
    /// used while the stream judges the typist to be sloppy.
    pub ch_sloppy: Channel,
    pub cfg: Config,
    /// Sound codes and index, built on first use when `cfg.phonetic` is on.
    phon: std::sync::OnceLock<crate::phonetic::Phonetic>,
    /// Letter-trigram counts over the dictionary, for `wordlikeness`.
    tri: std::sync::OnceLock<(Vec<f32>, Vec<f32>)>,
    /// Distinguishes engines in the per-thread candidate cache: two engines
    /// with different settings must never share cached candidates.
    id: u64,
}

static NEXT_ENGINE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Engine {
    pub fn new(cfg: Config) -> Self {
        Self::with_lexicon(Lexicon::english(), cfg)
    }

    pub fn with_lexicon(lx: Lexicon, mut cfg: Config) -> Self {
        if cfg.use_gate && cfg.gate.is_none() {
            cfg.gate = Gate::parse(GATE);
        }
        // The neural LM is experimental and off by default; it is read from
        // disk (QK_NNLM, or data/en_nnlm.bin) only when switched on.
        let nn = if cfg.nn_weight > 0.0 || cfg.nn_lookahead > 0.0 {
            let path = std::env::var("QK_NNLM").unwrap_or_else(|_| "data/en_nnlm.bin".into());
            std::fs::read(path).ok().and_then(|b| crate::nnlm::NnLm::load(&b))
        } else {
            None
        };
        let mut sp = cfg.channel.clone();
        sp.sub_adjacent = cfg.sloppy_sub_adjacent;
        sp.sub_per_key = cfg.sloppy_sub_per_key;
        sp.first_letter = cfg.sloppy_first_letter;
        Engine { ch: Channel::new(cfg.channel.clone()), ch_sloppy: Channel::new(sp), lx, cfg, nn, phon: Default::default(), tri: Default::default(), id: NEXT_ENGINE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) }
    }

    fn lm_params(&self) -> LmParams {
        LmParams {
            lambda: self.cfg.lambda,
            lambda3: self.cfg.lambda3,
            k3: self.cfg.k3,
            trigrams: self.cfg.trigrams,
            lambda4: self.cfg.lambda4,
            k4: self.cfg.k4,
        }
    }

    /// Context cost of `w` after `prev2 prev`.
    /// Context cost of `w` after `prev3 prev2 prev` (4-gram where available).
    pub fn lm4(&self, prev3: Option<WordId>, prev2: Option<WordId>, prev: Option<WordId>, w: WordId) -> f32 {
        if !self.cfg.context || prev.is_none() || prev2.is_none() {
            return self.lm3(prev2, prev, w);
        }
        self.lx.cost4(prev3, prev2, prev, w, &self.lm_params()) as f32
    }

    pub fn lm3(&self, prev2: Option<WordId>, prev: Option<WordId>, w: WordId) -> f32 {
        if !self.cfg.context {
            return self.lx.cost3(None, None, w, &self.lm_params()) as f32;
        }
        let prev2 = if prev.is_some() { prev2 } else { None };
        self.lx.cost3(prev2, prev, w, &self.lm_params()) as f32
    }

    /// Left-context cost of `w`, mixed with how often it already appeared in
    /// this document (a cache language model).
    fn lm_doc(&self, ctx: &Ctx, w: WordId) -> f32 {
        let base = self.lm4(ctx.prev3, ctx.prev2, ctx.prev, w);
        match ctx.cache {
            Some(c) if self.cfg.doc_cache > 0.0 && c.total >= 10 => {
                let n = c.counts.get(&w).copied().unwrap_or(0);
                if n == 0 {
                    return base - (1.0 - self.cfg.doc_cache).ln();
                }
                let pc = n as f32 / c.total as f32;
                let p = (1.0 - self.cfg.doc_cache) * (-base).exp() + self.cfg.doc_cache * pc;
                -p.ln()
            }
            _ => base,
        }
    }

    fn lm(&self, prev: Option<WordId>, w: WordId) -> f32 {
        self.lm3(None, prev, w)
    }

    /// Cost of the following word given hypothesis `w` (right context).
    /// Cost of the following word(s) given hypothesis `w` (right context).
    fn right(&self, w: Option<WordId>, ctx: &Ctx) -> f32 {
        match ctx.next {
            Some(n) if self.cfg.context => {
                let mut c = self.lm4(ctx.prev2, ctx.prev, w, n);
                if let Some(n2) = ctx.next2 {
                    c += self.lm4(ctx.prev, w, Some(n), n2);
                }
                c
            }
            _ => 0.0,
        }
    }

    /// Extra cost of correcting *to* `w` given the preferred English.
    pub fn variety_cost(&self, w: WordId) -> f32 {
        let v = self.lx.variety(w);
        if v != 0 && v != self.cfg.english {
            self.cfg.variety_cost
        } else {
            0.0
        }
    }

    /// The error model in force (precise, or sloppy while the stream says so).
    pub fn chan(&self) -> &Channel {
        if SLOPPY.with(|s| s.get()) {
            &self.ch_sloppy
        } else {
            &self.ch
        }
    }

    /// Dictionary candidates for `core`, memoised: while typing, each chunk is
    /// searched again at the next space (boundary repair, look-back), so a
    /// small per-thread cache saves most repeat work.
    pub fn candidates(&self, core: &str, times: Option<&[f32]>) -> Rc<Vec<Candidate>> {
        let bound = (self.cfg.bound + self.cfg.bound_per_char * core.len().saturating_sub(5) as f32).min(self.cfg.bound_max);
        self.candidates_within(core, times, bound)
    }

    pub fn candidates_within(&self, core: &str, times: Option<&[f32]>, bound: f32) -> Rc<Vec<Candidate>> {
        let ch = self.chan();
        let tc = ch.typed_costs(core.as_bytes(), times);
        // Timing only matters through the transposition costs, so key on those.
        let mut key = core.to_string();
        key.push_str(&format!("|{}|{bound}|{}|{}|", self.id, SLOPPY.with(|s| s.get()) as u8, sound_mode() as u8));
        // Every per-key cost (timing and rhythm) is part of the key.
        for v in tc.trans.iter().chain(&tc.ins).chain(&tc.sub_adj).chain(&tc.del_adj) {
            key.push(char::from(b'A' + ((v * 4.0).round() as i32).clamp(-20, 40).wrapping_add(20) as u8));
        }
        if let Some(c) = CACHE.with(|m| m.borrow().get(&key).cloned()) {
            return c;
        }
        let mut found = search(&self.lx, ch, &tc, bound);
        if self.cfg.neighbour && core.len() >= 2 && self.lx.id(core).is_none() {
            self.add_neighbour_readings(core, &mut found);
        }
        // Sounds-like candidates for unknown words, and for very rare ones
        // ("gide", "sene"): those still face the real-word confidence bar.
        let rare = |id| self.lx.unigram_p(id) < 3e-7;
        let on = self.cfg.phonetic || sound_mode();
        if on && core.len() >= 3 && self.lx.id(core).is_none_or(rare) {
            self.add_phonetic(core, &mut found, 0.0);
        } else if let (true, Some(id)) = (on && self.cfg.phon_homophone > 0.0, self.lx.id(core)) {
            // An uncommon real word may be a sound-spelling of a far more
            // common one ("wether" -> weather, "wot" -> what).
            if core.len() >= 3 && self.cfg.phon_real_ratio > 0.0 {
                self.add_phonetic_with(core, &mut found, self.lx.unigram_p(id) * self.cfg.phon_real_ratio as f64, self.cfg.phon_real_base);
            }
            // A real word may stand for its homophone (sun/son, rite/write):
            // only context can tell, and the real-word bar still applies.
            for h in self.phonetic().homophones(id) {
                let cost = self.cfg.phon_homophone;
                match found.iter_mut().find(|c| c.word == h) {
                    Some(c) => c.channel = c.channel.min(cost),
                    None => found.push(Candidate { word: h, channel: cost }),
                }
            }
        }
        let c = Rc::new(found);
        CACHE.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() > 256 {
                m.clear();
            }
            m.insert(key, c.clone());
        });
        c
    }

    /// How un-wordlike a lowercase string is: the mean cost (nats per letter)
    /// of its letters under a letter-trigram model of the dictionary. Real
    /// words, names and ordinary typos score about 2-4; keyboard mash mostly above 5.
    pub fn wordlikeness(&self, word: &str) -> f32 {
        const A: usize = 28; // a-z, start, end
        let ix = |c: u8| if c.is_ascii_lowercase() { (c - b'a') as usize } else { 26 };
        let (c3, c2) = self.tri.get_or_init(|| {
            let (mut c3, mut c2) = (vec![0f32; A * A * A], vec![0f32; A * A]);
            for id in 0..self.lx.len() {
                let w = self.lx.word(id as u32).as_bytes();
                if !w.iter().all(|c| c.is_ascii_lowercase()) {
                    continue;
                }
                // Square-root weighting: common words count more, but don't swamp.
                let n = (self.lx.unigram_p(id as u32) * 1e9).sqrt() as f32;
                let (mut a, mut b) = (26, 26);
                for c in w.iter().map(|&c| ix(c)).chain(std::iter::once(27)) {
                    c3[(a * A + b) * A + c] += n;
                    c2[a * A + b] += n;
                    a = b;
                    b = c;
                }
            }
            (c3, c2)
        });
        let (mut a, mut b, mut total, mut n) = (26, 26, 0f32, 0);
        for c in word.bytes().map(ix).chain(std::iter::once(27)) {
            total -= ((c3[(a * A + b) * A + c] + 0.01) / (c2[a * A + b] + 0.01 * A as f32)).ln();
            n += 1;
            a = b;
            b = c;
        }
        total / n as f32
    }

    /// Add every dictionary word of the same length whose letters are each the
    /// key typed or a neighbour of it. A walk down the trie: at most ~7
    /// branches per letter, and most die within a few letters.
    fn add_neighbour_readings(&self, core: &str, found: &mut Vec<Candidate>) {
        let t = core.as_bytes();
        if t.len() > 24 || !t.iter().all(|c| c.is_ascii_lowercase()) {
            return;
        }
        let kb = &self.ch.kb;
        // Mashed = the typist is being sloppy, or this isn't word-shaped at all.
        let mashed = SLOPPY.with(|s| s.get()) || self.wordlikeness(core) > self.cfg.nb_unwordlike;
        let mut stack: Vec<(u32, usize, usize)> = vec![(0, 0, 0)]; // (trie node, letters matched, slips)
        while let Some((node, d, slips)) = stack.pop() {
            if d == t.len() {
                let id = self.lx.trie.node_word[node as usize];
                let sloppy = mashed;
                // Two slipped letters are the ordinary search's job unless the
                // typist is being sloppy; three or more are ours either way.
                let min = if sloppy { self.cfg.nb_min_slips } else { self.cfg.nb_min_slips + 1 };
                if id != NO_WORD && slips >= min {
                    let base = if sloppy { self.cfg.nb_base } else { self.cfg.nb_base_precise };
                    let cost = base + self.cfg.nb_slip * slips as f32;
                    match found.iter_mut().find(|c| c.word == id) {
                        Some(c) => c.channel = c.channel.min(cost),
                        None => found.push(Candidate { word: id, channel: cost }),
                    }
                }
                continue;
            }
            for (c, next) in self.lx.trie.children(node) {
                if c == t[d] {
                    stack.push((next, d + 1, slips));
                } else if kb.adjacent(c, t[d]) {
                    stack.push((next, d + 1, slips + 1));
                }
            }
        }
    }

    /// The sounds-like index (built once, on first use).
    pub fn phonetic(&self) -> &crate::phonetic::Phonetic {
        self.phon.get_or_init(|| crate::phonetic::Phonetic::build(&self.lx))
    }

    /// Add words that sound like `core` to the keyboard candidates, keeping
    /// the cheaper channel cost where a word is in both.
    /// `min_p`: only words at least this frequent (0 = any).
    fn add_phonetic(&self, core: &str, found: &mut Vec<Candidate>, min_p: f64) {
        let base = if sound_mode() { self.cfg.phon_base_sound } else { self.cfg.phon_base };
        self.add_phonetic_with(core, found, min_p, base)
    }

    fn add_phonetic_with(&self, core: &str, found: &mut Vec<Candidate>, min_p: f64, base: f32) {
        for (id, d) in self.phonetic().candidates(core, self.cfg.phon_max) {
            if self.lx.unigram_p(id) < min_p {
                continue;
            }
            // Short words: a keyboard slip easily sounds like another short
            // word ("tha" -> the), so only exact sound matches count.
            if core.len() <= self.cfg.phon_exact_len && d > 0.0 {
                continue;
            }
            let cost = base + self.cfg.phon_scale * d;
            match found.iter_mut().find(|c| c.word == id) {
                Some(c) => c.channel = c.channel.min(cost),
                None => found.push(Candidate { word: id, channel: cost }),
            }
        }
    }

    /// Score every hypothesis for `core`. Index 0 is always "keep as typed".
    /// Lower score = more likely (nats).
    pub fn hypotheses(&self, core: &str, times: Option<&[f32]>, ctx: &Ctx) -> Vec<(Hyp, f32)> {
        self.hypotheses_within(core, times, ctx, None)
    }

    pub fn hypotheses_within(&self, core: &str, times: Option<&[f32]>, ctx: &Ctx, bound: Option<f32>) -> Vec<(Hyp, f32)> {
        let typed_id = self.lx.id(core);
        let morph = if typed_id.is_none() { self.morph_stem(core) } else { None };
        let cands = match bound {
            Some(b) => self.candidates_within(core, times, b),
            None => self.candidates(core, times),
        };
        let w = self.cfg.lm_weight;
        let mut hyps = Vec::with_capacity(cands.len() + 4);
        let keep = match typed_id.or(morph) {
            // An inflection of a known word ("freewheelers") is scored like
            // the stem plus a small cost: it is almost certainly a real word.
            Some(t) if typed_id.is_none() => self.cfg.morph_cost + w * (self.lm_doc(ctx, t) + self.right(Some(t), ctx)),
            Some(t) => w * (self.lm_doc(ctx, t) + self.right(Some(t), ctx)),
            None => {
                let len = if ctx.name_like { 0 } else { core.len().min(self.cfg.oov_len_cap) };
                self.cfg.oov_keep_base + self.cfg.oov_keep_per_char * len as f32 + w * self.right(None, ctx)
            }
        };
        hyps.push((Hyp::Keep, keep));
        for c in cands.iter() {
            if Some(c.word) == typed_id {
                continue;
            }
            let extra = if typed_id.is_some() { self.cfg.real_word_extra } else { 0.0 };
            let s = c.channel + extra + self.variety_cost(c.word) + w * (self.lm_doc(ctx, c.word) + self.right(Some(c.word), ctx));
            hyps.push((Hyp::Word(c.word), s));
        }
        // Words learned in this session compete like dictionary words, with a
        // prior from how often they've been used here.
        if let Some(cache) = ctx.cache {
            if !cache.learned.is_empty() && typed_id.is_none() {
                let tc = self.chan().typed_costs(core.as_bytes(), times);
                let total = cache.total.max(10) as f32;
                for (lw, n) in &cache.learned {
                    if lw == core || lw.len().abs_diff(core.len()) > 2 {
                        continue;
                    }
                    let d = self.chan().distance(lw.as_bytes(), &tc);
                    if d <= self.cfg.bound {
                        let prior = -(self.cfg.learned_weight * *n as f32 / total).ln();
                        hyps.push((Hyp::Learned(lw.clone()), d + w * (prior + self.right(None, ctx))));
                    }
                }
            }
        }
        if self.cfg.splits && typed_id.is_none() && core.len() >= 3 {
            if let Some((ws, lm)) = self.segment(core, ctx.prev2, ctx.prev) {
                let s = self.cfg.split_cost * (ws.len() - 1) as f32
                    + w * (lm + self.right(ws.last().copied(), ctx));
                hyps.push((Hyp::Seg(ws), s));
            }
            if core.len() >= 5 && bound.is_none() {
                self.fuzzy_splits(core, ctx, &mut hyps);
            }
        }
        hyps
    }

    /// If `core` is a known word plus a regular prefix/suffix
    /// ("banquetings", "overnighters", "unfriendly"), return the known word.
    pub fn morph_stem(&self, core: &str) -> Option<WordId> {
        if core.len() < 6 {
            return None;
        }
        let known = |w: &str| if w.len() >= 3 { self.lx.id(w) } else { None };
        const SUFFIXES: &[(&str, &[&str])] = &[
            ("ings", &["", "e"]), ("ers", &["", "e"]), ("ships", &[""]), ("ship", &[""]), ("ments", &[""]),
            ("ment", &[""]), ("ness", &[""]), ("less", &[""]), ("ful", &[""]), ("ably", &["able"]),
            ("ally", &["", "al"]), ("ily", &["y"]), ("ly", &["", "le"]), ("ies", &["y"]), ("ied", &["y"]),
            ("ing", &["", "e"]), ("ed", &["", "e"]), ("er", &["", "e"]), ("es", &[""]), ("s", &[""]),
            ("ism", &[""]), ("ist", &[""]), ("ists", &[""]), ("ization", &["ize"]), ("isation", &["ise"]),
            ("izer", &["ize"]), ("izers", &["ize"]), ("iser", &["ise"]), ("isers", &["ise"]),
        ];
        for (suf, adds) in SUFFIXES {
            if let Some(stem) = core.strip_suffix(suf) {
                for add in *adds {
                    let cand = format!("{stem}{add}");
                    if let Some(id) = known(&cand) {
                        return Some(id);
                    }
                }
                // Doubled final consonant: "stopped" -> stop.
                let b = stem.as_bytes();
                if b.len() >= 4 && b[b.len() - 1] == b[b.len() - 2] && (*suf == "ed" || *suf == "ing" || *suf == "er") {
                    if let Some(id) = known(&stem[..stem.len() - 1]) {
                        return Some(id);
                    }
                }
            }
        }
        const PREFIXES: &[&str] =
            &["over", "under", "inter", "super", "counter", "non", "un", "re", "pre", "mis", "out", "sub", "anti", "semi", "multi"];
        for pre in PREFIXES {
            if let Some(rest) = core.strip_prefix(pre) {
                if rest.len() >= 4 {
                    if let Some(id) = known(rest).or_else(|| self.morph_stem(rest)) {
                        return Some(id);
                    }
                }
            }
        }
        None
    }

    /// Run-together words with a slip in one of them ("andfharts" -> and charts):
    /// cut where one side is an exact word and spell-correct the other side.
    fn fuzzy_splits(&self, core: &str, ctx: &Ctx, hyps: &mut Vec<(Hyp, f32)>) {
        let w = self.cfg.lm_weight;
        let ok_piece = |p: &str| p.len() >= 2 || p == "a" || p == "i";
        for k in 1..core.len() {
            let (x, y) = core.split_at(k);
            if !ok_piece(x) || !ok_piece(y) {
                continue;
            }
            let (ix, iy) = (self.lx.id(x), self.lx.id(y));
            if ix.is_some() == iy.is_some() {
                continue; // both exact: plain segmentation covers it; neither: too costly
            }
            let fuzzy = if ix.is_some() { y } else { x };
            if fuzzy.len() < 3 {
                continue;
            }
            for c in self.candidates_within(fuzzy, None, self.cfg.bound).iter() {
                let (a, b) = if let Some(a) = ix { (a, c.word) } else { (c.word, iy.unwrap()) };
                let unseen = if self.lx.seen_bigram(a, b) { 0.0 } else { 3.0 };
                let s = self.cfg.split_cost
                    + unseen
                    + c.channel
                    + w * (self.lm3(ctx.prev2, ctx.prev, a) + self.lm3(ctx.prev, Some(a), b) + self.right(Some(b), ctx));
                hyps.push((Hyp::Seg(vec![a, b]), s));
            }
        }
    }

    /// Best way to cut `core` into 2+ dictionary words (exact pieces),
    /// returning the words and their summed language-model cost.
    pub fn segment(&self, core: &str, prev2: Option<WordId>, prev: Option<WordId>) -> Option<(Vec<WordId>, f32)> {
        let n = core.len();
        let mut best: Vec<Option<(f32, Vec<WordId>)>> = vec![None; n + 1];
        best[0] = Some((0.0, Vec::new()));
        for j in 1..=n {
            let mut cur: Option<(f32, Vec<WordId>)> = None;
            for i in j.saturating_sub(20)..j {
                let piece = &core[i..j];
                if piece.len() == 1 && piece != "a" && piece != "i" {
                    continue;
                }
                let (Some(id), Some((s0, ws))) = (self.lx.id(piece), best[i].as_ref()) else { continue };
                let (q2, q1) = match ws.len() {
                    0 => (prev2, prev),
                    1 => (prev, Some(ws[0])),
                    k => (Some(ws[k - 2]), Some(ws[k - 1])),
                };
                let s = s0 + self.lm3(q2, q1, id) * self.cfg.lm_weight + if i > 0 { self.cfg.split_cost } else { 0.0 };
                if cur.as_ref().is_none_or(|c| s < c.0) {
                    let mut v = ws.clone();
                    v.push(id);
                    cur = Some((s, v));
                }
            }
            best[j] = cur;
        }
        let (s, ws) = best[n].take()?;
        if ws.len() < 2 {
            return None;
        }
        // Real run-together typing joins words people write next to each other
        // ("nice to meet you"); an unknown compound ("autofluorescence") rarely
        // splits into a frequent pair. Require every junction to be one.
        if !ws.windows(2).all(|p| self.lx.has_bigram(p[0], p[1])) {
            return None;
        }
        // Return the pure LM part; the caller adds split costs.
        let lm = (s - self.cfg.split_cost * (ws.len() - 1) as f32) / self.cfg.lm_weight.max(1e-6);
        Some((ws, lm))
    }

    pub fn hyp_text(&self, h: &Hyp, core: &str) -> String {
        match h {
            Hyp::Keep => core.to_string(),
            Hyp::Word(id) => self.lx.word(*id).to_string(),
            Hyp::Learned(w) => w.clone(),
            Hyp::Seg(ws) => ws.iter().map(|&w| self.lx.word(w)).collect::<Vec<_>>().join(" "),
        }
    }

    /// The single most likely reading of `core` and its score, with no
    /// confidence gate. Used to compare alternative word boundaries.
    pub fn best(&self, core: &str, times: Option<&[f32]>, ctx: &Ctx) -> (String, f32) {
        // Boundary alternatives use the base radius: keeps repair cheap.
        let hyps = self.hypotheses_within(core, times, ctx, Some(self.cfg.bound));
        let (h, s) = hyps.into_iter().min_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).unwrap();
        (self.hyp_text(&h, core), s)
    }

    /// Whole hand shifted one key left or right ("jr;;p" for "hello").
    /// Returns the intended word if the shifted reading is a common word and
    /// the typed text is not a word at all.
    pub fn hand_shift(&self, typed: &str) -> Option<String> {
        const ROWS: [&[u8]; 3] = [b"qwertyuiop[]", b"asdfghjkl;'", b"zxcvbnm,./"];
        let t = typed.to_ascii_lowercase();
        if t.len() < 3 || self.lx.id(&t).is_some() {
            return None;
        }
        let mut best: Option<(f32, String)> = None;
        for dir in [-1i32, 1] {
            let mut out = String::with_capacity(t.len());
            for c in t.bytes() {
                let mapped = ROWS.iter().find_map(|r| {
                    let i = r.iter().position(|&k| k == c)? as i32 + dir;
                    r.get(usize::try_from(i).ok()?).copied()
                });
                match mapped {
                    Some(m) if m.is_ascii_lowercase() || m == b'\'' => out.push(m as char),
                    _ => {
                        out.clear();
                        break;
                    }
                }
            }
            if let Some(id) = self.lx.id(&out) {
                let c = self.lm(None, id);
                if c < self.cfg.hand_shift_max_cost && best.as_ref().is_none_or(|b| c < b.0) {
                    best = Some((c, out));
                }
            }
        }
        best.map(|b| b.1)
    }

    /// Decide what the user meant by `core` (lowercase letters/apostrophes).
    /// Returns `Some` only when a *different* word wins with enough confidence.
    /// `tau` overrides the confidence threshold (used for revisions).
    pub fn decide(&self, core: &str, times: Option<&[f32]>, ctx: &Ctx, tau: Option<f32>) -> Option<Suggestion> {
        if core.len() < self.cfg.min_len {
            return None;
        }
        if let Some(full) = restore_apostrophe(core) {
            return Some(Suggestion { text: full.to_string(), confidence: 1.0 });
        }
        let hyps = self.hypotheses(core, times, ctx);
        if hyps.len() == 1 {
            return None;
        }
        let min = hyps.iter().map(|h| h.1).fold(f32::INFINITY, f32::min);
        let z: f32 = hyps.iter().map(|h| (min - h.1).exp()).sum();
        let best = hyps.iter().min_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).unwrap().clone();
        if best.0 == Hyp::Keep {
            return None;
        }
        let conf = 1.0 / z;
        let known = self.lx.id(core).is_some() || self.morph_stem(core).is_some();
        let tau = tau.unwrap_or(if known { self.cfg.tau_realword } else { self.cfg.tau_nonword });
        if conf < tau {
            return None;
        }
        Some(Suggestion { text: self.hyp_text(&best.0, core), confidence: conf })
    }
}

/// Contractions typed without the apostrophe. Forms that are also real words
/// ("wont", "cant", "ill", "were", "its", "shed", "hell", "well", "id") are
/// deliberately absent: those go through the normal real-word path.
pub fn restore_apostrophe(core: &str) -> Option<&'static str> {
    const TABLE: &[(&str, &str)] = &[
        ("dont", "don't"), ("im", "i'm"), ("ive", "i've"), ("didnt", "didn't"), ("doesnt", "doesn't"),
        ("isnt", "isn't"), ("wasnt", "wasn't"), ("werent", "weren't"), ("arent", "aren't"),
        ("havent", "haven't"), ("hasnt", "hasn't"), ("hadnt", "hadn't"), ("couldnt", "couldn't"),
        ("wouldnt", "wouldn't"), ("shouldnt", "shouldn't"), ("thats", "that's"), ("whats", "what's"),
        ("youre", "you're"), ("theyre", "they're"), ("youve", "you've"), ("theyve", "they've"),
        ("weve", "we've"), ("youll", "you'll"), ("theyll", "they'll"), ("itll", "it'll"),
        ("didn", "didn't"), ("doesn", "doesn't"), ("couldve", "could've"), ("wouldve", "would've"),
        ("shouldve", "should've"), ("theres", "there's"), ("heres", "here's"),
        ("aint", "ain't"), ("mustnt", "mustn't"), ("neednt", "needn't"),
    ];
    TABLE.iter().find(|(k, _)| *k == core).map(|(_, v)| *v)
}
