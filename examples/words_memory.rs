//! Memory of the word store: interns N distinct words (4 to 12 ASCII letters and digits, from a fixed seed) and prints
//! the growth of the resident set per word, and the time per word to intern and to read back.
//!
//! `cargo run --release --example words_memory -- [N]` (default 1,000,000). The resident set is read with `ps`, so
//! this runs on Unix only; a page of 4 to 16 KiB is its resolution.

use adaptif_gatotkaca_logsquash::Words;
use std::time::Instant;

fn rss_bytes() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output().expect("ps runs");
    String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().expect("ps prints the resident set in KiB") * 1024
}

/// xorshift64: pseudo-random numbers without a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn main() {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let n: u32 = std::env::args().nth(1).map_or(1_000_000, |a| a.parse().expect("N is a number"));
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut word = String::new();
    let before = rss_bytes();
    let words = Words::new(usize::MAX);
    let started = Instant::now();
    let mut writer = words.writer().expect("a new store");
    while writer.word_count() < n {
        word.clear();
        let len = 4 + rng.next() % 9;
        (0..len).for_each(|_| word.push(ALPHABET[(rng.next() % 36) as usize] as char));
        writer.intern(&word).expect("no limit");
        // one word per row, as a store does it
        writer.publish();
    }
    drop(writer);
    let secs = started.elapsed().as_secs_f64();
    let after = rss_bytes();
    let count = f64::from(words.word_count());
    let text: usize = (0..words.word_count()).filter_map(|i| words.get(i)).map(str::len).sum();
    println!("words {} text bytes/word {:.2}", words.word_count(), text as f64 / count);
    println!("rss growth bytes/word {:.2}", after.saturating_sub(before) as f64 / count);
    println!("intern ns/word {:.1}", secs * 1e9 / count);
    let started = Instant::now();
    let hits = (0..words.word_count()).filter(|&i| words.get(i).and_then(|w| words.lookup(w)) == Some(i)).count();
    println!("get+lookup ns/word {:.1} ({hits} hits)", started.elapsed().as_secs_f64() * 1e9 / count);
}
