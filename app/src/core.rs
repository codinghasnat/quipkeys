//! Platform-independent heart of the background app: it mirrors what the
//! user has typed into the focused field (as far as it can be sure), feeds
//! finished words to the QuipKeys stream, and turns the stream's edits into
//! keyboard actions: "delete N characters, then type this".
//!
//! The platform layer (Windows hook, macOS event tap) converts OS key events
//! into [`Key`]s, asks [`Core::on_key`] what to do, and performs the answer.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use crate::stats;
use quipkeys::profile::Tallies;
use quipkeys::{Config, Engine, Stream};

/// A key event, already translated by the platform layer.
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    /// A printable character (letter, digit, punctuation), with key-down time in ms.
    Char(char, f64),
    Space(f64),
    Backspace,
    /// Enter, Tab, Escape, arrows, Home/End, a mouse click, a shortcut with
    /// Ctrl/Cmd/Alt, or a focus change: what's on screen is no longer what we
    /// think, so forget the tracked text.
    Reset,
    /// A character we can't model was typed into the current word (a dead
    /// key, an AltGr/Option character). The caret hasn't moved, but the rest
    /// of this word must be left alone: correcting only the letters typed
    /// after it would mangle the word ("naïve" -> "na" + fix of "ive").
    Unknown,
    /// The on/off hotkey.
    Toggle,
    /// The "next guess" hotkey: swap the word just typed for the next most
    /// likely reading ("ship" -> "shop"); press again for the one after.
    NextGuess,
    /// The "write it for me" hotkey: turn what was just typed into a prompt,
    /// with the clipboard as context (see compose.rs).
    Compose,
}

/// How the instruction for a compose request is on screen, so it can be
/// replaced by the reply.
#[derive(Clone, Debug, PartialEq)]
pub enum Grab {
    /// Typed just now, caret straight after it: delete this many characters.
    Typed(usize),
    /// Typed earlier, before a click or app switch (the user went to copy the
    /// context and came back). The caret is probably at its end again: select
    /// that many characters back and check the selection is exactly `text`
    /// before replacing it.
    Earlier(String),
    /// Nothing typed: insert at the caret.
    Nothing,
}

/// A compose request: the instruction (what the user typed) and where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct ComposeReq {
    pub instruction: String,
    pub grab: Grab,
}

/// What the platform layer should do with the key it just reported.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Let the key through untouched.
    Pass,
    /// Swallow the key; then delete `backspaces` characters and type `text`.
    Replace { backspaces: usize, text: String },
    /// Swallow the key and do nothing else (the toggle hotkey).
    Swallow,
    /// Swallow the key and start a compose request (see compose.rs).
    Compose(ComposeReq),
}

/// An earlier run of typing stays usable as an instruction for this long.
const PARKED_FOR: Duration = Duration::from_secs(10 * 60);
/// Longest instruction kept (characters); longer runs aren't instructions.
const RUN_MAX: usize = 2000;

/// How many recent words may still be changed on screen. Older edits from the
/// stream (rare) are ignored rather than reaching far back into the text.
const EDITABLE_WORDS: usize = 6;

pub struct Core {
    engine: &'static Engine,
    stream: Stream<'static>,
    /// Text of each committed chunk as currently on screen, in stream order.
    shown: Vec<String>,
    /// Index in `shown` of the first chunk we still trust to be on screen.
    anchor: usize,
    /// The word being typed, and its key times.
    cur: String,
    cur_times: Vec<f32>,
    /// Time origin (ms) for key times: platforms report absolute times,
    /// which lose precision as f32; the stream gets times relative to this.
    t0: Option<f64>,
    /// The last replacement, for one-key undo: (chunk indices changed,
    /// text that was on screen before, text typed instead).
    last: Option<(Vec<usize>, String, String)>,
    /// Cycling the last word with the next-guess key: (chunk index, readings
    /// with what was on screen first, position now).
    guess: Option<(usize, Vec<String>, usize)>,
    /// The pair learned from the current guess, so changing it can take it back.
    guess_learned: Option<(String, String)>,
    /// Changes made since the platform last asked (for the tray's "recent
    /// fixes" and the icon flash): (before, after).
    notes: Vec<(String, String)>,
    pub enabled: bool,
    /// Personal word list: words the user taught QuipKeys (by undoing a fix),
    /// kept in a text file so they survive restarts. One word per line.
    /// Leave everything up to the next space alone (see [`Key::Unknown`]).
    skip: bool,
    /// Words restored with undo: left alone for as long as the app runs.
    /// They are never saved from here (Backspace after a fix is too common
    /// a keystroke); the "My words" window offers to save them.
    undone: Vec<String>,
    /// What has been learned about this typist's slips (counts only, no
    /// text). Saved to `profile_path`; applied to the engine at start-up.
    tallies: Tallies,
    profile_path: Option<PathBuf>,
    pub learning: bool,
    /// Words learned from since the last save.
    unsaved: usize,
    /// The fix most recently learned from, so an undo can take it back out.
    last_learned: Option<(String, String)>,
    words_path: Option<PathBuf>,
    words_stamp: Option<SystemTime>,
    personal: Vec<String>,
    /// Exactly what has been typed into the field since the caret last moved
    /// (corrections included), for the compose hotkey. Memory only.
    run: String,
    /// False once the run stops matching the screen (deleted past its start,
    /// or grew too long).
    run_ok: bool,
    /// The previous run, kept for a few minutes after a click or app switch.
    parked: Option<(String, Instant)>,
    /// Bumped on every key, so a slow compose request can tell whether the
    /// user carried on typing (or clicked) while it waited.
    generation: u64,
    /// Time of the last typed key (ms), to measure typing speed for the stats.
    last_key_t: Option<f64>,
    /// The last fix as counted in the stats (words, ms credited), so an undo
    /// can take it back.
    last_saving: Option<(usize, u64)>,
}

/// The letters of a typed chunk that make it a word ("Hasnat," -> "hasnat").
fn word_core(chunk: &str) -> String {
    chunk.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}

impl Core {
    /// A core without a word file (tests).
    #[cfg(test)]
    pub fn new() -> Core {
        Core::with_words(None)
    }

    /// A core that loads the personal word list at `words_path` (tests).
    #[cfg(test)]
    pub fn with_words(words_path: Option<PathBuf>) -> Core {
        // Sounds-like matching is off unless the user switches on "Spell by
        // sound" (quipkeys::decoder::set_sound_mode), so ordinary typing is
        // corrected exactly as before.
        Core::build(Config::default(), words_path)
    }

    /// The app's core: the personal word list, plus the typing profile at
    /// `profile_path`. What was learned in earlier sessions shapes the engine
    /// now; what is learned in this one is saved for the next start.
    pub fn open(words_path: Option<PathBuf>, profile_path: Option<PathBuf>, learning: bool) -> Core {
        let tallies = profile_path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| Tallies::from_text(&t)).unwrap_or_default();
        let mut cfg = Config::default();
        if learning {
            tallies.apply(&mut cfg.channel);
        }
        let mut core = Core::build(cfg, words_path);
        core.tallies = tallies;
        core.profile_path = profile_path;
        core.learning = learning;
        core
    }

    /// Switch learning on or off (from the menu). Off keeps what was learned.
    pub fn set_learning(&mut self, on: bool) {
        self.learning = on;
        self.save_profile();
    }

    /// Forget everything learned about the typist.
    pub fn forget_profile(&mut self) {
        self.tallies = Tallies::default();
        self.last_learned = None;
        self.unsaved = 0;
        if let Some(p) = &self.profile_path {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Letters of typing learned from so far.
    pub fn learned_letters(&self) -> u64 {
        self.tallies.letters
    }

    fn save_profile(&mut self) {
        if let (Some(p), true) = (&self.profile_path, self.unsaved > 0) {
            let _ = std::fs::write(p, self.tallies.to_text());
            self.unsaved = 0;
        }
    }

    fn build(cfg: Config, words_path: Option<PathBuf>) -> Core {
        let engine: &'static Engine = Box::leak(Box::new(Engine::new(cfg)));
        let mut core = Core {
            engine,
            stream: Stream::new(engine),
            shown: Vec::new(),
            anchor: 0,
            cur: String::new(),
            cur_times: Vec::new(),
            t0: None,
            last: None,
            guess: None,
            guess_learned: None,
            notes: Vec::new(),
            enabled: true,
            skip: false,
            undone: Vec::new(),
            tallies: Tallies::default(),
            profile_path: None,
            learning: false,
            unsaved: 0,
            last_learned: None,
            words_path,
            words_stamp: None,
            personal: Vec::new(),
            run: String::new(),
            run_ok: true,
            parked: None,
            generation: 0,
            last_key_t: None,
            last_saving: None,
        };
        core.reset();
        // Build the engine's lazy tables now, off the keyboard hook's thread:
        // the first unknown word must not pay for them inside the hook.
        let engine = core.engine;
        std::thread::spawn(move || {
            engine.wordlikeness("warm");
            engine.phonetic();
        });
        core
    }

    /// Re-read the word list if the file changed (e.g. the user edited it).
    fn reload_words(&mut self) {
        let Some(path) = &self.words_path else { return };
        let stamp = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if stamp.is_some() && stamp == self.words_stamp {
            return;
        }
        self.words_stamp = stamp;
        self.personal = std::fs::read_to_string(path)
            .map(|t| {
                t.lines().filter(|l| !l.trim_start().starts_with('#')).map(word_core).filter(|w| !w.is_empty()).collect()
            })
            .unwrap_or_default();
    }

    /// Words undone this session and not (yet) in the saved list, newest last.
    pub fn undone_words(&self) -> Vec<String> {
        self.undone.iter().filter(|w| !self.personal.contains(w)).cloned().collect()
    }

    fn reset(&mut self) {
        if self.unsaved >= 20 {
            self.save_profile();
        }
        // The text is forgotten; what we know about the typist's sloppiness isn't.
        self.stream = Stream::with_typist(self.engine, self.stream.typist());
        self.reload_words();
        for w in self.personal.iter().chain(&self.undone) {
            self.stream.teach(w);
        }
        self.skip = false;
        self.shown.clear();
        self.anchor = 0;
        self.cur.clear();
        self.cur_times.clear();
        self.t0 = None;
        self.last = None;
        self.last_key_t = None;
    }

    /// Changes made since the last call: (what was on screen, what replaced it).
    pub fn take_notes(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.notes)
    }

    /// Increases with every key the core sees (see `generation` above).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn on_key(&mut self, key: Key) -> Action {
        self.generation += 1;
        if key == Key::Compose {
            return self.compose();
        }
        let action = self.on_key_inner(key.clone());
        self.track_run(&key, &action);
        action
    }

    /// Keep `run` equal to what this field shows since the caret last moved.
    fn track_run(&mut self, key: &Key, action: &Action) {
        match (key, action) {
            (Key::Reset | Key::Toggle, _) => {
                let run = std::mem::take(&mut self.run);
                if self.run_ok && !run.trim().is_empty() {
                    self.parked = Some((run, Instant::now()));
                }
                self.run_ok = true;
            }
            (_, Action::Replace { backspaces, text }) => {
                let keep = self.run.chars().count().checked_sub(*backspaces);
                match keep {
                    Some(k) => {
                        self.run = self.run.chars().take(k).collect();
                        self.run.push_str(text);
                    }
                    None => self.run_ok = false,
                }
            }
            (_, Action::Swallow | Action::Compose(_)) => {}
            (Key::Char(c, _), Action::Pass) => self.run.push(*c),
            (Key::Space(_), Action::Pass) => self.run.push(' '),
            // A character we can't read: the run still has the right length.
            (Key::Unknown, Action::Pass) => self.run.push('\u{FFFD}'),
            (Key::Backspace, Action::Pass) if self.run.pop().is_none() => self.run_ok = false,
            _ => {}
        }
        if self.run.chars().count() > RUN_MAX {
            self.run_ok = false;
        }
    }

    /// Time since the last typed key, for the typing-speed measurement.
    fn typing_gap(&mut self, t: f64) {
        if let Some(prev) = self.last_key_t {
            stats::with(|s| s.key(t - prev));
        }
        self.last_key_t = Some(t);
    }

    /// The compose hotkey: what was typed becomes the instruction.
    fn compose(&mut self) -> Action {
        let parked = self.parked.take().filter(|(_, at)| at.elapsed() < PARKED_FOR).map(|(t, _)| t);
        let req = if self.run_ok && !self.run.trim().is_empty() {
            ComposeReq { instruction: self.run.trim().to_string(), grab: Grab::Typed(self.run.chars().count()) }
        } else if self.run.is_empty() && parked.is_some() {
            let text = parked.unwrap();
            ComposeReq { instruction: text.trim().to_string(), grab: Grab::Earlier(text) }
        } else {
            ComposeReq { instruction: String::new(), grab: Grab::Nothing }
        };
        // The text on screen is about to change: start afresh.
        self.reset();
        self.run.clear();
        self.run_ok = true;
        Action::Compose(req)
    }

    fn on_key_inner(&mut self, key: Key) -> Action {
        if key != Key::NextGuess {
            self.guess = None;
            self.guess_learned = None;
        }
        if key == Key::Toggle {
            self.enabled = !self.enabled;
            self.reset();
            return Action::Swallow;
        }
        if !self.enabled {
            return Action::Pass;
        }
        match key {
            Key::Reset => {
                self.reset();
                Action::Pass
            }
            Key::Unknown => {
                self.reset();
                self.skip = true;
                Action::Pass
            }
            Key::Char(..) | Key::Backspace if self.skip => Action::Pass,
            Key::Space(_) if self.skip => {
                self.skip = false;
                Action::Pass
            }
            Key::Char(c, t) => {
                self.typing_gap(t);
                self.last = None;
                self.cur.push(c);
                let t0 = *self.t0.get_or_insert(t);
                self.cur_times.push((t - t0) as f32);
                Action::Pass
            }
            Key::Backspace => {
                // Backspace straight after a correction undoes it.
                if let Some((idxs, before, after)) = self.last.take() {
                    if let Some((n, ms)) = self.last_saving.take() {
                        stats::with(|s| s.undone(stats::today(), n, ms));
                    }
                    for &i in &idxs {
                        self.stream.reject(i);
                    }
                    // The fix was wrong: take what it taught back out.
                    if let Some((typed, meant)) = self.last_learned.take() {
                        self.tallies.observe(&self.engine.ch.kb, &typed, &meant, false);
                    }
                    // An undone word is protected until the app quits.
                    let typed: Vec<String> =
                        idxs.iter().filter_map(|&i| self.stream.words.get(i).map(|w| w.typed.clone())).collect();
                    for t in typed {
                        let w = word_core(&t);
                        if w.len() >= 2 && !self.undone.contains(&w) && !self.personal.contains(&w) {
                            self.undone.push(w);
                        }
                    }
                    let first = *idxs.iter().min().unwrap();
                    for (k, w) in self.stream.words.iter().enumerate().skip(first) {
                        if k < self.shown.len() {
                            self.shown[k] = w.output.clone();
                        }
                    }
                    // `after` ended with the space we typed; restore `before` + space.
                    return Action::Replace { backspaces: after.chars().count(), text: format!("{before} ") };
                }
                if self.cur.pop().is_some() {
                    self.cur_times.pop();
                    // Typing times stay aligned with the remaining letters.
                    self.cur_times.truncate(self.cur.chars().count());
                } else {
                    // Deleting into earlier text: we can no longer be sure what's on screen.
                    self.reset();
                }
                Action::Pass
            }
            Key::Space(t) => {
                self.typing_gap(t);
                self.commit()
            }
            Key::NextGuess => self.next_guess(),
            Key::Toggle | Key::Compose => unreachable!(),
        }
    }

    /// The current word is finished (space pressed): decode it and work out
    /// what, if anything, must change on screen.
    fn commit(&mut self) -> Action {
        self.last = None;
        if self.cur.is_empty() {
            // A second space in a row (or a space after a reset). The screen now
            // has a gap we don't track, so a later fix reaching back across it
            // would delete the wrong number of characters: start afresh.
            if !self.shown.is_empty() {
                self.reset();
            }
            return Action::Pass;
        }
        let word = std::mem::take(&mut self.cur);
        stats::with(|s| s.word(stats::today()));
        let times = std::mem::take(&mut self.cur_times);
        let times = (times.len() == word.len()).then_some(times);
        let before_all: Vec<String> = self.shown.clone();
        let edits = self.stream.push(&word, times);
        self.last_learned = None;
        if self.learning {
            self.last_learned = self.tallies.learn(self.engine, &self.stream, &edits);
            self.unsaved += 1;
            if self.unsaved >= 100 {
                self.save_profile();
            }
        }
        self.shown.push(word.clone());
        // Keep the editable window bounded.
        if self.shown.len() - self.anchor > EDITABLE_WORDS * 4 {
            self.anchor = self.shown.len() - EDITABLE_WORDS;
        }
        if edits.is_empty() {
            return Action::Pass;
        }
        // New on-screen text for every chunk, from the stream.
        let new: Vec<String> = self.stream.words.iter().map(|w| w.output.clone()).collect();
        let first = edits.iter().map(|e| e.index).min().unwrap();
        if first < self.anchor || self.shown.len() - first > EDITABLE_WORDS {
            // Too far back to touch safely: accept the stream's view, change nothing.
            self.shown = new;
            return Action::Pass;
        }
        let mut old_shown = before_all;
        old_shown.push(word);
        let before = join_nonempty(&old_shown[first..]);
        let after = join_nonempty(&new[first..]);
        self.shown = new;
        if before == after {
            return Action::Pass;
        }
        // The space was swallowed: delete what's on screen from `first`, type
        // the corrected text, then the space.
        let backspaces = before.chars().count();
        let text = format!("{after} ");
        let idxs: Vec<usize> = edits.iter().map(|e| e.index).collect();
        // For the stats: the characters a fix by hand would delete and retype.
        let typed: usize = idxs.iter().filter_map(|&i| old_shown.get(i)).map(|w| w.chars().count()).sum();
        let meant: usize = idxs.iter().filter_map(|&i| self.shown.get(i)).map(|w| w.chars().count()).sum();
        let ms = stats::with(|s| s.fixed(stats::today(), typed, meant, idxs.len())).unwrap_or(0);
        self.last_saving = Some((idxs.len(), ms));
        self.notes.push((before.clone(), after.clone()));
        self.last = Some((idxs, before, text.clone()));
        Action::Replace { backspaces, text }
    }

    /// Swap the word just typed for its next most likely reading. Works only
    /// straight after the space (nothing typed since); otherwise does nothing.
    fn next_guess(&mut self) -> Action {
        if !self.cur.is_empty() || self.skip {
            return Action::Swallow;
        }
        let Some(i) = self.shown.len().checked_sub(1) else { return Action::Swallow };
        if self.shown[i].is_empty() || i < self.anchor {
            return Action::Swallow;
        }
        if self.guess.is_none() {
            let mut options = vec![self.shown[i].clone()];
            options.extend(self.stream.alternatives(i, 4));
            if options.len() < 2 {
                return Action::Swallow;
            }
            // Cycling away from a fix means the fix was wrong: forget what it taught.
            if let Some((typed, meant)) = self.last_learned.take() {
                self.tallies.observe(&self.engine.ch.kb, &typed, &meant, false);
            }
            self.guess = Some((i, options, 0));
        }
        let (idx, options, pos) = self.guess.as_mut().unwrap();
        let from = options[*pos].clone();
        *pos = (*pos + 1) % options.len();
        let to = options[*pos].clone();
        let idx = *idx;
        self.stream.choose(idx, &to);
        self.shown[idx] = to.clone();
        self.last = None;
        // Learn from the user's pick (and only the latest one).
        if let Some((t, m)) = self.guess_learned.take() {
            self.tallies.observe(&self.engine.ch.kb, &t, &m, false);
        }
        if self.learning {
            let typed = word_core(&self.stream.words[idx].typed);
            let meant = word_core(&to);
            if !meant.contains(' ') && meant != typed {
                self.tallies.observe(&self.engine.ch.kb, &typed, &meant, true);
                self.guess_learned = Some((typed, meant));
            }
        }
        stats::with(|s| s.guessed(stats::today(), from.chars().count(), to.chars().count()));
        self.notes.push((from.clone(), to.clone()));
        Action::Replace { backspaces: from.chars().count() + 1, text: format!("{to} ") }
    }
}

/// Join chunks with single spaces, skipping chunks merged away ("").
fn join_nonempty(chunks: &[String]) -> String {
    chunks.iter().filter(|c| !c.is_empty()).cloned().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Type `text` through the core and return what the screen would show.
    pub(super) fn simulate(core: &mut Core, keys: &[Key]) -> String {
        let mut screen = String::new();
        for k in keys {
            match core.on_key(k.clone()) {
                Action::Pass => match k {
                    Key::Char(c, _) => screen.push(*c),
                    Key::Space(_) => screen.push(' '),
                    Key::Backspace => {
                        screen.pop();
                    }
                    Key::Unknown => screen.push('é'),
                    _ => {}
                },
                Action::Replace { backspaces, text } => {
                    for _ in 0..backspaces {
                        screen.pop();
                    }
                    screen.push_str(&text);
                }
                Action::Swallow | Action::Compose(_) => {}
            }
        }
        screen
    }

    pub(super) fn keys(s: &str) -> Vec<Key> {
        s.chars()
            .enumerate()
            .map(|(i, c)| match c {
                ' ' => Key::Space(1e9 + i as f64 * 120.0),
                '\u{8}' => Key::Backspace,
                c => Key::Char(c, 1e9 + i as f64 * 120.0),
            })
            .collect()
    }

    #[test]
    fn corrects_on_screen_as_you_type() {
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("I wamt to gp to the stpre ")), "I want to go to the store ");
    }

    #[test]
    fn keys_next_to_letters() {
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("I wi;; ca;; you, h3llo ")), "I will call you, hello ");
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("hello; meet at 3pm on the 4th ")), "hello; meet at 3pm on the 4th ");
    }

    #[test]
    fn boundary_repair_reaches_back() {
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("Hellon ice to mee tyou ")), "Hello nice to meet you ");
    }

    #[test]
    fn backspace_right_after_a_fix_undoes_it() {
        let mut c = Core::new();
        let mut k = keys("I wamt ");
        k.push(Key::Backspace);
        assert_eq!(simulate(&mut c, &k), "I wamt ");
        // ...and that spelling is now left alone.
        assert_eq!(simulate(&mut c, &keys("to wamt ")), "to wamt ");
    }

    #[test]
    fn toggle_and_reset() {
        let mut c = Core::new();
        let mut k = vec![Key::Toggle];
        k.extend(keys("I wamt "));
        assert_eq!(simulate(&mut c, &k), "I wamt ");
        let mut c = Core::new();
        let mut k = keys("I wa");
        k.push(Key::Reset);
        k.extend(keys("mt "));
        // After a reset (e.g. a click) the half-word before it is forgotten:
        // "mt" is judged alone, never rewritten as part of "wamt".
        assert!(!simulate(&mut c, &k).contains("want"));
    }
}

#[cfg(test)]
mod timing {
    use super::*;

    /// Run with: cargo test --release -- --ignored --nocapture space_latency
    #[test]
    #[ignore]
    fn space_latency() {
        let mut c = Core::new();
        let text = "teh quick brpwn fox jumsp ovr the lazy dpg and thrn it rna away intp the wodos beacuse it wsa scraed of teh hunetrs ";
        let mut worst = 0f64;
        let mut total = 0f64;
        let mut n = 0;
        for _ in 0..5 {
            for (i, ch) in text.chars().enumerate() {
                let t = i as f64 * 110.0;
                let k = if ch == ' ' { Key::Space(t) } else { Key::Char(ch, t) };
                let s = std::time::Instant::now();
                c.on_key(k.clone());
                if ch == ' ' {
                    let ms = s.elapsed().as_secs_f64() * 1000.0;
                    worst = worst.max(ms);
                    total += ms;
                    n += 1;
                }
            }
        }
        eprintln!("space: mean {:.2} ms, worst {:.2} ms over {n} words", total / n as f64, worst);
    }
}

#[cfg(test)]
mod pronoun {
    use super::tests::{keys, simulate};
    use super::*;

    /// "i"/"I" must always come out as "I", whatever surrounds it (a report
    /// of "I" turning into "il" was an injection problem, not the engine).
    #[test]
    fn i_is_always_i() {
        let mut c = Core::new();
        for w in ["the", "so", "when", "and", "what", "because", "maybe", "today"] {
            for after in ["think", "am", "was", "want", "like", "it", "know", "press"] {
                for i in ["i", "I"] {
                    c.on_key(Key::Reset);
                    let out = simulate(&mut c, &keys(&format!("{w} {i} {after} ok ")));
                    assert_eq!(out.split(' ').nth(1), Some("I"), "{w} {i} {after}: {out:?}");
                }
            }
        }
    }
}

#[cfg(test)]
mod personal {
    use super::tests::{keys, simulate};
    use super::*;

    #[test]
    fn undone_words_last_the_session_and_saved_words_persist() {
        let path = std::env::temp_dir().join(format!("qk-words-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut c = Core::with_words(Some(path.clone()));
        let mut k = keys("I wamt ");
        k.push(Key::Backspace);
        assert_eq!(simulate(&mut c, &k), "I wamt ");
        // Undo never writes the file: Backspace is too easy to hit by accident.
        assert!(!path.exists());
        assert_eq!(c.undone_words(), vec!["wamt".to_string()]);
        // ...but the word is left alone for the rest of the session, across resets.
        c.on_key(Key::Reset);
        assert_eq!(simulate(&mut c, &keys("we wamt ")), "we wamt ");

        // A word added to the file by hand: kept as typed, and typos of it fixed.
        std::fs::write(&path, "# mine\nquipkeys\n").unwrap();
        // (make sure the new mtime is seen even on coarse file systems)
        c.words_stamp = None;
        c.on_key(Key::Reset);
        assert_eq!(simulate(&mut c, &keys("I use quipkeys ")), "I use quipkeys ");
        c.on_key(Key::Reset);
        assert_eq!(simulate(&mut c, &keys("I use quipkeyd ")), "I use quipkeys ");
        // Once a word is saved, it no longer shows as "undone this session".
        std::fs::write(&path, "wamt\n").unwrap();
        c.words_stamp = None;
        c.on_key(Key::Reset);
        assert!(c.undone_words().is_empty());
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod sound {
    use super::tests::{keys, simulate};
    use super::*;

    #[test]
    fn spelling_by_sound_in_a_sentence() {
        // As with "Spell by sound" on (without touching the global switch,
        // which other tests running in parallel would see).
        let cfg = Config { phonetic: true, phon_base: Config::default().phon_base_sound, ..Config::default() };
        let mut c = Core::build(cfg, None);
        let out = simulate(&mut c, &keys("I took a pikcher of the new mashine "));
        assert!(out.contains("picture") && out.contains("machine"), "{out:?}");
    }
}

#[cfg(test)]
mod mashed {
    use super::tests::{keys, simulate};
    use super::*;

    /// Nearly every letter one key off: fixed from context, even as the first
    /// thing typed. Names and slang that only look odd are left alone.
    #[test]
    fn neighbour_keys_all_over() {
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("jrkko how are you ")), "hello how are you ");
        c.on_key(Key::Reset);
        assert_eq!(simulate(&mut c, &keys("I qamt feiends ")), "I want friends ");
        c.on_key(Key::Reset);
        let kept = simulate(&mut c, &keys("Hasnat likes kubectl and nginx and chatgpt "));
        assert_eq!(kept, "Hasnat likes kubectl and nginx and chatgpt ");
    }
}

#[cfg(test)]
mod edges {
    use super::tests::{keys, simulate};
    use super::*;

    /// Two spaces leave a gap we don't track, so nothing may reach back across
    /// it ("meetin  g" must not lose its first letter to a miscounted delete).
    #[test]
    fn double_space_never_miscounts() {
        let mut c = Core::new();
        let out = simulate(&mut c, &keys("nice to meetin  g you "));
        // Every typed letter survives, and the gap is still there.
        assert_eq!(out.replace(' ', ""), "nicetomeetingyou", "{out:?}");
        assert!(out.contains("  g "), "{out:?}");
        // The same slip with one space is still repaired.
        let mut c = Core::new();
        assert_eq!(simulate(&mut c, &keys("nice to meetin g you ")), "nice to meeting you ");
    }

    /// A character we can't model mid-word: the rest of that word is left alone.
    #[test]
    fn unknown_character_protects_the_word() {
        let mut c = Core::new();
        let mut k = keys("na");
        k.push(Key::Unknown);
        k.extend(keys("vw wamt "));
        // "vw" (the tail of the word) is untouched; the next word is corrected again.
        assert_eq!(simulate(&mut c, &k), "naévw want ");
    }
}

#[cfg(test)]
mod learning {
    use super::tests::{keys, simulate};
    use super::*;

    /// Kept fixes are learned from, an undone fix is taken back out, and what
    /// is saved is counts only: none of the words typed appear in the file.
    #[test]
    fn learns_slips_and_saves_only_counts() {
        let path = std::env::temp_dir().join(format!("qk-profile-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut c = Core::open(None, Some(path.clone()), true);
        simulate(&mut c, &keys("I wamt to go to the stpre "));
        let after_two = c.tallies.clone();
        assert!(after_two.letters > 15 && after_two.sub.iter().flatten().sum::<u32>() == 2, "{after_two:?}");
        // A fix that gets undone teaches nothing.
        let mut k = keys("teh ");
        k.push(Key::Backspace);
        simulate(&mut c, &k);
        assert_eq!(c.tallies.transpose, 0);
        c.set_learning(true); // forces a save
        let text = std::fs::read_to_string(&path).unwrap();
        for word in ["want", "wamt", "store", "stpre"] {
            assert!(!text.contains(word), "profile file contains {word:?}");
        }
        // A new core picks the tallies up again; forgetting removes the file.
        let mut c2 = Core::open(None, Some(path.clone()), true);
        assert_eq!(c2.learned_letters(), c.learned_letters());
        c2.forget_profile();
        assert!(!path.exists() && c2.learned_letters() == 0);
    }
}

#[cfg(test)]
mod guess {
    use super::tests::{keys, simulate};
    use super::*;

    /// The next-guess key swaps the word just typed for the next reading, and
    /// a full cycle brings back what was there.
    #[test]
    fn cycles_the_last_word() {
        let mut c = Core::new();
        let mut k = keys("go to the ship ");
        k.push(Key::NextGuess);
        assert_eq!(simulate(&mut c, &k), "go to the shop ");
        // Typing on keeps the choice.
        assert_eq!(simulate(&mut c, &keys("now ")), "now ");
        assert_eq!(c.shown.iter().rev().nth(1).map(String::as_str), Some("shop"));
        // Cycling all the way round gets back to the start.
        let mut c = Core::new();
        let mut k = keys("go to the ship ");
        for _ in 0..5 {
            k.push(Key::NextGuess);
        }
        assert_eq!(simulate(&mut c, &k), "go to the ship ");
        // Mid-word, it does nothing.
        let mut c = Core::new();
        let mut k = keys("go to the sh");
        k.push(Key::NextGuess);
        assert_eq!(simulate(&mut c, &k), "go to the sh");
        // It reports what changed, for the tray menu.
        let mut c = Core::new();
        let mut k = keys("I wamt ");
        k.push(Key::NextGuess);
        simulate(&mut c, &k);
        assert_eq!(c.take_notes(), vec![("wamt".to_string(), "want".to_string()), ("want".to_string(), "wait".to_string())]);
    }

    fn compose_req(core: &mut Core) -> ComposeReq {
        match core.on_key(Key::Compose) {
            Action::Compose(r) => r,
            a => panic!("expected a compose request, got {a:?}"),
        }
    }

    #[test]
    fn compose_takes_what_was_just_typed() {
        let mut c = Core::new();
        let screen = simulate(&mut c, &keys("say thanks and yes to friday "));
        let r = compose_req(&mut c);
        assert_eq!(r.instruction, screen.trim());
        // Deleting exactly what's on screen removes the instruction.
        assert_eq!(r.grab, Grab::Typed(screen.chars().count()));
    }

    #[test]
    fn compose_counts_corrected_text() {
        let mut c = Core::new();
        let screen = simulate(&mut c, &keys("tell tehm I wamt to come "));
        assert_ne!(screen, "tell tehm I wamt to come ", "the typos should have been fixed");
        let r = compose_req(&mut c);
        assert_eq!(r.grab, Grab::Typed(screen.chars().count()));
        assert_eq!(r.instruction, screen.trim());
    }

    #[test]
    fn compose_finds_instruction_typed_before_copying() {
        // Type the instruction, click away to copy the email, click back.
        let mut c = Core::new();
        let screen = simulate(&mut c, &keys("reply yes please"));
        c.on_key(Key::Reset);
        c.on_key(Key::Reset);
        let r = compose_req(&mut c);
        assert_eq!(r.instruction, "reply yes please");
        assert_eq!(r.grab, Grab::Earlier(screen));
        // Used once: a second press has nothing to work with.
        assert_eq!(compose_req(&mut c).grab, Grab::Nothing);
    }

    #[test]
    fn compose_prefers_new_typing_over_earlier() {
        let mut c = Core::new();
        simulate(&mut c, &keys("old idea"));
        c.on_key(Key::Reset);
        let screen = simulate(&mut c, &keys("new idea"));
        assert_eq!(compose_req(&mut c).grab, Grab::Typed(screen.chars().count()));
    }

    #[test]
    fn compose_with_nothing_typed_inserts_at_caret() {
        let mut c = Core::new();
        assert_eq!(compose_req(&mut c), ComposeReq { instruction: String::new(), grab: Grab::Nothing });
    }

    #[test]
    fn compose_gives_up_on_text_it_cannot_account_for() {
        // Backspacing into text typed before the caret moved: the run no
        // longer matches the screen, so nothing may be deleted.
        let mut c = Core::new();
        simulate(&mut c, &keys("ab"));
        c.on_key(Key::Reset);
        simulate(&mut c, &[Key::Backspace]);
        simulate(&mut c, &keys("xy"));
        assert_eq!(compose_req(&mut c).grab, Grab::Nothing);
    }

    #[test]
    fn generation_moves_with_every_key() {
        let mut c = Core::new();
        let g = c.generation();
        simulate(&mut c, &keys("a"));
        assert!(c.generation() > g);
    }
}

