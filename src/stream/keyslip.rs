//! Slips onto the keys around the letters: a digit, ';', ',', '.', '[' or '/'
//! typed for the letter next to it ("wi;;" for "will", "h3llo", "pe0ple",
//! "[lease", "it;s" for "it's").
//!
//! The rest of the engine reads such keys as punctuation (or protects the
//! word because of the digit), so this runs first and hands the decoder the
//! letters instead. It is careful about the cases where those keys are meant:
//! a semicolon or comma after a word ("hello;", "wi,"), ordinals and units
//! ("4th", "3pm"), model names ("mp3", "covid19"), a missed space after a
//! comma ("yes,but"), URLs and numbers.

use crate::decoder::Engine;

/// Keys next to letters that are never part of a word themselves.
fn slip_key(c: u8) -> bool {
    c.is_ascii_digit() || b";,.[/".contains(&c)
}

/// The letters (or apostrophe) a finger aiming there could have meant.
fn meant(e: &Engine, c: u8) -> Vec<u8> {
    e.ch.kb.neighbours(c)
}

/// Above this un-wordlikeness a guess is not worth handing on.
const UNWORDLIKE: f32 = 5.0;
/// A repaired word must be at least this common (share of all words); short
/// words more so, since any three letters are some rare word.
fn min_p(len: usize) -> f64 {
    match len {
        0..=3 => 2e-5,
        4 => 3e-6,
        _ => 5e-7,
    }
}

/// The repaired token, or None to leave it as typed.
pub fn repair(e: &Engine, raw: &str) -> Option<String> {
    let b = raw.as_bytes();
    if !raw.is_ascii() || raw.contains("://") || raw.bytes().any(|c| b"@\\_#$%&*=+<>|~`{}:]".contains(&c)) {
        return None;
    }
    // A whole hand one key over ("vpi;f" for "could", "jr;;p" for "hello")
    // has its own reading; leave it to that.
    let body = raw.trim_end_matches(['!', '?']);
    if [body, body.trim_end_matches(['.', ','])].iter().any(|b| b.len() >= 4 && e.hand_shift(b).is_some()) {
        return None;
    }
    let is_letter = |c: u8| c.is_ascii_alphabetic();
    let nletters = b.iter().filter(|&&c| is_letter(c)).count();
    if nletters < 2 {
        return None;
    }
    // The word: letters, apostrophes and slip keys, after any opening
    // brackets or quotes; closing punctuation after it stays.
    let s = b.iter().position(|&c| is_letter(c) || slip_key(c))?;
    if s > 0 && !b[..s].iter().all(|c| b"\"'(".contains(c)) {
        return None;
    }
    let mut end = b.len();
    while end > s && b"\"')!?".contains(&b[end - 1]) {
        end -= 1;
    }
    // A single comma, full stop or semicolon at the very end is punctuation;
    // so is "...". (A run like ";;" is not.)
    let first_l = b.iter().position(|&c| is_letter(c))?;
    let last_l = b.iter().rposition(|&c| is_letter(c))?;
    if last_l < s {
        return None;
    }
    let tail = &b[last_l + 1..end];
    let tail_slip_len = tail.iter().take_while(|&&c| slip_key(c)).count();
    if tail_slip_len != tail.len() {
        return None; // something else after the slip keys
    }
    let mut keep_tail = 0; // bytes of the tail that stay as punctuation
    if tail.iter().all(|&c| c == b'.') {
        keep_tail = tail.len();
    } else if b",.".contains(&tail[tail.len() - 1]) {
        keep_tail = 1;
        // "Pa.,": the rest of the tail is punctuation too.
        if tail[..tail.len() - 1].iter().any(|c| b",.".contains(c)) {
            return None;
        }
    }
    let word_end = end - keep_tail;
    let word = &b[s..word_end];
    let core = &b[first_l..=last_l];
    if !word.iter().all(|&c| is_letter(c) || c == b'\'' || slip_key(c)) {
        return None;
    }
    let slips: Vec<usize> = (0..word.len()).filter(|&i| slip_key(word[i])).collect();
    if slips.is_empty() || slips.len() > 3 {
        return None;
    }
    let lead_len = first_l - s;
    let tail_len = word_end - (last_l + 1);
    let digits = slips.iter().filter(|&&i| word[i].is_ascii_digit()).count();
    let lower_core = String::from_utf8_lossy(core).to_ascii_lowercase();
    let lx = &e.lx;
    let known = |w: &str| lx.id(w).map(|id| lx.unigram_p(id)).filter(|&p| p >= min_p(w.len()));
    // Before the letters: one digit (not "4th", "3pm", "10am"), or ';' ',' '['.
    // A '.' or '/' there is ".net", "/usr".
    if lead_len > 0 {
        let lead = &word[..lead_len];
        if lead_len > 1 || lead.iter().any(|c| b"./".contains(c)) {
            return None;
        }
        const UNITS: &[&str] = &[
            "st", "nd", "rd", "th", "am", "pm", "km", "kg", "mb", "gb", "kb", "tb", "ml", "mm", "cm", "hr", "hrs", "min",
            "mins", "yo", "in", "ft", "lb", "lbs", "oz", "mph", "fps", "px", "ms", "pc", "pcs", "rgb", "sec", "secs",
        ];
        if lead[0].is_ascii_digit() && UNITS.contains(&lower_core.as_str()) {
            return None;
        }
    }
    // After the letters: one digit ("mp3", "covid19" stay), or a run of ';'.
    if tail_len > 0 && word[word.len() - tail_len..].iter().any(|c| c.is_ascii_digit()) && tail_len > 1 {
        return None;
    }
    let interior: Vec<usize> = slips.iter().copied().filter(|&i| i >= lead_len && i < word.len() - tail_len).collect();
    // A comma or full stop between two words is a missed space ("yes,but").
    for &i in &interior {
        if b",.".contains(&word[i]) {
            let (l, r) = (&word[..i], &word[i + 1..]);
            let l = String::from_utf8_lossy(l).to_ascii_lowercase();
            let r = String::from_utf8_lossy(r).to_ascii_lowercase();
            if l.len() >= 2 && r.len() >= 2 && lx.id(&l).is_some() && lx.id(&r).is_some() {
                return None;
            }
            // "U.S", "e.g", "Ph.D": a full stop next to a lone letter.
            if word[i] == b'.' && (l.len() < 2 || r.len() < 2) {
                return None;
            }
        }
    }
    // A single ';' after a word is a semicolon ("hello;"); a doubled ";;" is
    // never punctuation, nor is a stray key before a word, and a digit after
    // one only counts if it makes a word ("he5" for "her", not "web3").
    let edge = slips.len() - interior.len();
    let tail_semis = tail_len > 0 && word[word.len() - tail_len..].iter().all(|&c| c == b';');
    if tail_semis && tail_len == 1 && interior.is_empty() && lead_len == 0 && lx.id(&lower_core).is_some() {
        return None;
    }
    // Every reading of the slip keys: a neighbouring letter, or (inside or
    // before the word) nothing: the key was hit as well as the letter.
    const DELETE: u8 = 0;
    let options: Vec<Vec<u8>> = slips
        .iter()
        .map(|&i| {
            let mut o = meant(e, word[i]);
            // ("2day", "4ever": text speak, not a slip.)
            if i < word.len() - tail_len && !(i < lead_len && b"24".contains(&word[i])) {
                o.push(DELETE);
            }
            o
        })
        .collect();
    if options.iter().any(|o| o.is_empty()) {
        return None;
    }
    let mut best_word: Option<(f64, Vec<u8>)> = None;
    let mut best_guess: Option<(f32, Vec<u8>)> = None;
    let mut idx = vec![0usize; slips.len()];
    loop {
        let mut w = word.to_vec();
        for (k, &i) in slips.iter().enumerate() {
            w[i] = options[k][idx[k]];
        }
        let dels = w.iter().filter(|&&c| c == DELETE).count() as i32;
        let lw: String = String::from_utf8_lossy(&w).chars().filter(|&c| c != '\0').collect::<String>().to_ascii_lowercase();
        // An apostrophe at either end is a quote, not part of the word.
        if lw.len() >= 2 && !lw.starts_with('\'') && !lw.ends_with('\'') {
            if let Some(p) = known(&lw) {
                let p = p * 0.5f64.powi(dels);
                if best_word.as_ref().is_none_or(|b| p > b.0) {
                    best_word = Some((p, w.clone()));
                }
            } else if !lw.contains('\'') && dels == 0 {
                let wl = e.wordlikeness(&lw);
                if best_guess.as_ref().is_none_or(|b| wl < b.0) {
                    best_guess = Some((wl, w.clone()));
                }
            }
        }
        // Next combination.
        let mut k = 0;
        loop {
            if k == idx.len() {
                break;
            }
            idx[k] += 1;
            if idx[k] < options[k].len() {
                break;
            }
            idx[k] = 0;
            k += 1;
        }
        if k == idx.len() {
            break;
        }
    }
    let fixed = match (best_word, best_guess) {
        (Some((_, w)), _) => w,
        // No reading is a word: hand the decoder the likeliest letters, but
        // only for keys inside the word that can't be punctuation there.
        (None, Some((wl, w)))
            if edge == 0 && digits + interior.iter().filter(|&&i| word[i] == b';' || word[i] == b'[').count() == slips.len()
                && wl < UNWORDLIKE && word.len() >= 5 =>
        {
            w
        }
        _ => return None,
    };
    // Case: a letter put in a capitalised run is capitalised.
    let mut fixed = fixed;
    for &i in &slips {
        let up = |j: Option<usize>| j.and_then(|j| word.get(j)).is_some_and(|c| c.is_ascii_uppercase());
        let left = (0..i).rev().find(|&j| is_letter(word[j]));
        let right = (i + 1..word.len()).find(|&j| is_letter(word[j]));
        let right2 = right.and_then(|r| (r + 1..word.len()).find(|&j| is_letter(word[j])));
        let caps = match (left, right) {
            (Some(_), None) => up(left) && (0..i).filter(|&j| is_letter(word[j])).all(|j| word[j].is_ascii_uppercase()),
            (Some(_), Some(_)) => up(left) && up(right),
            (None, Some(_)) => up(right) && up(right2),
            (None, None) => false,
        };
        if caps {
            fixed[i] = fixed[i].to_ascii_uppercase();
        }
    }
    fixed.retain(|&c| c != DELETE);
    let mut out = raw[..s].to_string();
    out.push_str(&String::from_utf8_lossy(&fixed));
    out.push_str(&raw[word_end..]);
    (out != raw).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slipped_keys() {
        let e = Engine::new(crate::decoder::Config::default());
        let r = |s: &str| repair(&e, s);
        assert_eq!(r("wi;;").as_deref(), Some("will"));
        assert_eq!(r("rea;;y").as_deref(), Some("really"));
        assert_eq!(r("he;p").as_deref(), Some("help"));
        assert_eq!(r("h3llo").as_deref(), Some("hello"));
        assert_eq!(r("pe0ple,").as_deref(), Some("people,"));
        assert_eq!(r("it;s").as_deref(), Some("it's"));
        assert_eq!(r("[lease").as_deref(), Some("please"));
        assert_eq!(r("wi;;,").as_deref(), Some("will,"));
        assert_eq!(r("y6et").as_deref(), Some("yet"));
        assert_eq!(r("5he").as_deref(), Some("the"));
        assert_eq!(r("he5").as_deref(), Some("her"));
        assert_eq!(r("0lay").as_deref(), Some("play"));
        for keep in ["hello;", "wi,", "4th", "3pm", "mp3", "covid19", "yes,but", "1,000", "3.5", "google.com", "e.g.", "U.S.", "b4", "2day", "l8r", "x86", "http://a.b", "a;", "fine.", "so...", "Pa.,", "etc.,", "Ph.D.", "i.e.", "a.m.", ".net", "/usr", "web3", "win7", "top5", "ps5", "10am", "5km", "2nd", "3rd", "1st", "4ever", "2night", "4get", "gr8", "vpi;f", "jr;;p"] {
            assert_eq!(r(keep), None, "{keep}");
        }
    }
}
