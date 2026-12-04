//! Slips onto the keys around the letters: take clean sentences, and in one
//! word per sentence hit the digit / ';' ',' '.' '[' '/' key next to a letter
//! instead of it (or as well as it). Was the word restored, and was anything
//! else changed? QK_KEYSLIP=0 for the engine without the repair.
//!   cargo run --release --example keyslip_eval -- data/eval/test.txt [max]
use quipkeys::decoder::{Config, Engine};
use quipkeys::keyboard::Keyboard;
use quipkeys::stream::Stream;

fn main() {
    let path = std::env::args().nth(1).unwrap_or_else(|| "data/eval/test.txt".into());
    let max: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(600);
    let show = std::env::var_os("QK_SHOW").is_some();
    let e = Engine::new(Config::default());
    let kb = Keyboard::qwerty();
    let keys = b"1234567890;,.[/";
    let mut rng: u64 = 12345;
    let mut next = |n: usize| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % n as u64) as usize
    };
    let (mut n, mut fixed, mut other_changed, mut words) = (0, 0, 0, 0);
    let mut by_key = std::collections::BTreeMap::<u8, (u32, u32)>::new();
    for line in std::fs::read_to_string(path).unwrap().lines().take(max) {
        let toks: Vec<&str> = line.split_whitespace().collect();
        // Words (letters only, 3+) with a letter that has a slip key next to it.
        let cands: Vec<usize> = (0..toks.len())
            .filter(|&i| toks[i].len() >= 3 && toks[i].bytes().all(|c| c.is_ascii_lowercase()))
            .filter(|&i| toks[i].bytes().any(|c| keys.iter().any(|&k| kb.adjacent(c, k))))
            .collect();
        if cands.is_empty() {
            continue;
        }
        let wi = cands[next(cands.len())];
        let w = toks[wi].as_bytes();
        let pos: Vec<usize> = (0..w.len()).filter(|&j| keys.iter().any(|&k| kb.adjacent(w[j], k))).collect();
        let j = pos[next(pos.len())];
        let ks: Vec<u8> = keys.iter().copied().filter(|&k| kb.adjacent(w[j], k)).collect();
        let k = ks[next(ks.len())];
        let mut typo = w.to_vec();
        if next(4) == 0 {
            typo.insert(j + next(2), k); // hit both keys
        } else {
            typo[j] = k;
        }
        let typo = String::from_utf8(typo).unwrap();
        let mut typed: Vec<String> = toks.iter().map(|s| s.to_string()).collect();
        typed[wi] = typo.clone();
        let mut s = Stream::new(&e);
        for t in &typed {
            s.push(t, None);
        }
        let out: Vec<String> = s.text().split_whitespace().map(String::from).collect();
        n += 1;
        let ent = by_key.entry(k).or_default();
        ent.0 += 1;
        if out.len() == toks.len() {
            if out[wi].eq_ignore_ascii_case(toks[wi]) {
                fixed += 1;
                ent.1 += 1;
            } else if show {
                println!("MISS {typo} -> {} (meant {})", out[wi], toks[wi]);
            }
            for i in 0..toks.len() {
                if i != wi {
                    words += 1;
                    if !out[i].eq_ignore_ascii_case(toks[i]) && out[i] != toks[i] {
                        other_changed += 1;
                    }
                }
            }
        } else if show {
            println!("SPLIT {} => {}", typed.join(" "), out.join(" "));
        }
    }
    println!("{n} slipped words: restored {:.1}%; other words changed {other_changed}/{words}", 100.0 * fixed as f64 / n as f64);
    let per: Vec<String> = by_key.iter().map(|(k, (a, b))| format!("'{}' {}/{}", *k as char, b, a)).collect();
    println!("by key: {}", per.join("  "));
}
