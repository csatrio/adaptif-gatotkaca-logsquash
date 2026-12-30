use super::*;

/// A base64 run of letters and digits only (64 characters, no padding needed).
const B64_WORD: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789AB";

#[test]
fn search_symbols_give_the_text_of_runs_that_are_one_word() {
    let tokenizer = Tokenizer::new(Words::new(1 << 20), TokenizerOptions::default());
    let (camel, number, sha) = ("AbstractSingletonProxyFactoryBean", "12345678901234567890", "0123456789abcdef0123456789ABCDEF");
    let uuid = "123e4567-e89b-12d3-a456-426614174000";
    let slashed = format!("{}/{}", &B64_WORD[..39], &B64_WORD[..40]); // 80 characters: base64 that decodes
    let text = format!("at {camel} id {number} sha {sha} uuid {uuid} img {B64_WORD} path {slashed}.");
    let mut stream = BytesMut::new();
    tokenizer.encode(&text, &DefaultSplitter, &mut stream).unwrap();
    let (mut syms, mut runs) = (vec![Sym::Other; 3], Runs::default());
    search_symbols_into(&stream, &mut syms, &mut runs, usize::MAX).unwrap();
    let texts: Vec<&[u8]> = syms.iter().filter_map(|s| if let Sym::Run(n) = s { Some(runs.text(*n)) } else { None }).collect();
    // the mixed-case hex is no hex run: an opaque one, so its text is as written
    assert_eq!(texts, [camel.as_bytes(), number.as_bytes(), sha.as_bytes(), B64_WORD.as_bytes()]);
    assert_eq!(syms.iter().filter(|s| **s == Sym::Other).count(), 2, "the UUID and the base64 run with a slash");

    // a limit keeps the runs that are longer out, and a second stream starts from nothing
    search_symbols_into(&stream, &mut syms, &mut runs, number.len()).unwrap();
    let texts: Vec<&[u8]> = syms.iter().filter_map(|s| if let Sym::Run(n) = s { Some(runs.text(*n)) } else { None }).collect();
    assert_eq!(texts, [number.as_bytes()]);
    // the public symbols are the same, with every run as `Inline`
    let public = symbols(&stream).unwrap();
    assert_eq!(public.len(), syms.len());
    assert!(public.iter().zip(&syms).all(|(p, s)| matches!((p, s), (Symbol::Inline, Sym::Run(_) | Sym::Other))
        || matches!((p, s), (Symbol::Word(a), Sym::Word(b)) if a == b)
        || matches!((p, s), (Symbol::Char(a), Sym::Char(b)) if a == b)));
    // a stream that is cut off: an error
    assert!(search_symbols_into(&[2, 1], &mut syms, &mut runs, usize::MAX).is_err());
}

#[test]
fn a_base64_run_is_not_cut_out_of_a_longer_word() {
    let tokenizer = tokenizer(1 << 12);
    let mut stream = BytesMut::new();
    tokenizer.encode(&format!("{B64_WORD}é."), &DefaultSplitter, &mut stream).unwrap();
    let stats = analyze(&stream).unwrap();
    assert_eq!(stats.decoded_runs, 0, "{stats:?}");
    assert_eq!(tokenizer.decode_string(&stream).unwrap(), format!("{B64_WORD}é."));
}

proptest! {
    /// Every run the tokenizer stores inline as one word is one that a search scans for, in its case and folded.
    #[test]
    fn may_store_inline_holds_for_every_run_stored_inline(
        run in prop_oneof![
            "[0-9]{14,40}",
            "[0-9a-f]{14,40}",
            "[0-9A-F]{14,40}",
            "[A-Za-z0-9]{20,90}",
            "[A-Z][a-z]{3,8}([A-Z][a-z]{3,8}){2,6}",
            "[A-Za-z0-9ßéK]{20,40}",
        ]
    ) {
        let tokenizer = tokenizer(1 << 12);
        let mut stream = BytesMut::new();
        tokenizer.encode(&run, &DefaultSplitter, &mut stream).unwrap();
        let (mut syms, mut runs) = (Vec::new(), Runs::default());
        search_symbols_into(&stream, &mut syms, &mut runs, usize::MAX).unwrap();
        if syms == [Sym::Run(0)] {
            let options = TokenizerOptions::default();
            prop_assert_eq!(runs.text(0), run.as_bytes());
            prop_assert!(options.may_store_inline(&run));
            if run.is_ascii() {
                prop_assert!(options.may_store_inline_folded(&crate::helpers::caseless::default_case_fold_str(&run)));
            }
        } else {
            prop_assert!(syms.iter().all(|s| !matches!(s, Sym::Run(_) | Sym::Other)), "{:?}", syms);
        }
    }
}
use crate::dictionary::ENTRY_COST_BYTES;
use crate::splitter::{ColumnSplitter, DefaultSplitter, JsonEscapeSplitter};
use proptest::prelude::*;

fn tokenizer(max_entries: usize) -> Tokenizer {
    Tokenizer::new(Words::new(max_entries * ENTRY_COST_BYTES), TokenizerOptions::default())
}

fn encode<S: Splitter>(t: &Tokenizer, text: &str, splitter: &S) -> BytesMut {
    let mut out = BytesMut::new();
    t.encode(text, splitter, &mut out).unwrap();
    out
}

fn word_count(t: &Tokenizer) -> u32 {
    t.words().word_count()
}

/// Pseudo-random bytes without pulling in a random number crate.
fn noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as u8
        })
        .collect()
}

#[test]
fn plain_text_round_trips_and_deduplicates() {
    let t = tokenizer(100);
    let text = "the quick brown fox, the quick brown dog";
    let stream = encode(&t, text, &DefaultSplitter);
    assert_eq!(t.decode_string(&stream).unwrap(), text);
    // the, quick, brown, fox, dog (single characters and repeated words are not new words)
    assert_eq!(word_count(&t), 5);
    assert!(stream.len() < text.len());
}

#[test]
fn empty_string_and_unicode() {
    let t = tokenizer(100);
    for text in ["", " ", "héllo wörld — 日本語 😀", "tab\tnew\nline\r\n"] {
        assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
    }
}

#[test]
fn uuid_is_stored_as_16_bytes_and_never_enters_the_dictionary() {
    let t = tokenizer(100);
    for uuid in ["28cb7d12-4175-485f-8b91-02be9c532039", "28CB7D12-4175-485F-8B91-02BE9C532039"] {
        let text = format!("session {uuid} ended");
        let stream = encode(&t, &text, &DefaultSplitter);
        assert_eq!(t.decode_string(&stream).unwrap(), text);
    }
    assert_eq!(word_count(&t), 2); // "session", "ended"
    // mixed case is not a canonical UUID: it falls back to ordinary words
    let mixed = "28cb7d12-4175-485F-8b91-02be9c532039";
    assert_eq!(t.decode_string(&encode(&t, mixed, &DefaultSplitter)).unwrap(), mixed);
    assert!(word_count(&t) > 2);
    // a UUID glued to letters is not a UUID
    let glued = "x28cb7d12-4175-485f-8b91-02be9c532039";
    assert_eq!(t.decode_string(&encode(&t, glued, &DefaultSplitter)).unwrap(), glued);
}

#[test]
fn hex_runs_are_stored_as_bytes() {
    let t = tokenizer(100);
    for hex in ["4608ae6d1f0c9b2a", "4608AE6D1F0C9B2A3C5E", "0123456789012345"] {
        let stream = encode(&t, hex, &DefaultSplitter);
        assert_eq!(t.decode_string(&stream).unwrap(), hex);
        assert!(stream.len() <= hex.len() / 2 + 3);
    }
    assert_eq!(word_count(&t), 0);
    // mixed-case hex, odd length and short runs are ordinary words
    for text in ["4608aE6d1f0c9b2a", "4608ae6d1f0c9b2a1", "4608ae6"] {
        assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
    }
    assert_eq!(word_count(&t), 3);
}

#[test]
fn base64_in_all_four_variants_round_trips_as_bytes() {
    let t = tokenizer(1000);
    let raw = noise(300, 7);
    let forms = [
        STANDARD.encode(&raw),
        STANDARD_NO_PAD.encode(&raw),
        URL_SAFE.encode(&raw),
        URL_SAFE_NO_PAD.encode(&raw),
        STANDARD.encode(&raw[..299]),
    ];
    for form in forms {
        let text = format!("data:image/png;base64,{form} end");
        let stream = encode(&t, &text, &DefaultSplitter);
        assert_eq!(t.decode_string(&stream).unwrap(), text);
        assert!(stream.len() < text.len() * 8 / 10, "{} vs {}", stream.len(), text.len());
    }
    // only "data", "image", "png", "base64" and "end" are words
    assert_eq!(word_count(&t), 5);
}

#[test]
fn non_canonical_base64_falls_back_to_words() {
    let t = tokenizer(1000);
    let mut text = STANDARD_NO_PAD.encode(noise(100, 3)); // 134 characters, canonical
    text.pop();
    text.push('B'); // 133 characters; the last character carries non-zero trailing bits
    assert_eq!(t.decode_string(&encode(&t, &text, &DefaultSplitter)).unwrap(), text);
    assert!(word_count(&t) > 0);
}

#[test]
fn long_plain_text_without_spaces_is_not_mistaken_for_base64() {
    let t = tokenizer(1000);
    let text = "src/components/ui/forms/inputs/text_field/validation/rules/required-field-checks/index";
    assert_eq!(t.decode_string(&encode(&t, text, &DefaultSplitter)).unwrap(), text);
    assert!(word_count(&t) > 5);
}

#[test]
fn opaque_runs_skip_the_dictionary_unless_already_known() {
    let t = tokenizer(100);
    let id = "toolu_01UAgYH3kvbEkEaocV5KPN7N";
    let stream = encode(&t, id, &DefaultSplitter);
    assert_eq!(t.decode_string(&stream).unwrap(), id);
    assert_eq!(word_count(&t), 1); // only "toolu"; the 24-character id is inline
    // a known word is always an ordinal, even if it looks random
    let known = "01UAgYH3kvbEkEaocV5KPN7N";
    let mut writer = t.words().writer().unwrap();
    writer.intern(known).unwrap();
    writer.publish();
    drop(writer);
    let before = word_count(&t);
    let stream = encode(&t, known, &DefaultSplitter);
    assert_eq!((word_count(&t), stream.len()), (before, 2));
    assert_eq!(t.decode_string(&stream).unwrap(), known);
}

#[test]
fn json_escape_splitter_keeps_words_clean() {
    let t = tokenizer(100);
    let text = r#"{"text":"line one\nline two\n\"quoted\" é"}"#;
    for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
        assert_eq!(t.decode_string(&encode(&t, text, &splitter)).unwrap(), text);
    }
    let t2 = tokenizer(100);
    encode(&t2, text, &JsonEscapeSplitter);
    let words = t2.words();
    let all: Vec<_> = (0..words.word_count()).map(|i| words.get(i).unwrap().to_string()).collect();
    assert!(all.contains(&"\\n".to_string()) && !all.iter().any(|w| w.starts_with("nline")), "{all:?}");
}

#[test]
fn a_failed_encode_leaves_no_words_behind() {
    let t = tokenizer(2);
    assert!(matches!(t.encode("aa bb cc", &DefaultSplitter, &mut BytesMut::new()), Err(Error::DictionaryFull)));
    assert_eq!(word_count(&t), 0);
    assert!(t.encode("aa bb", &DefaultSplitter, &mut BytesMut::new()).is_ok());
}

#[test]
fn corrupt_streams_are_errors_not_panics() {
    let t = tokenizer(100);
    let stream = encode(&t, "hello 8f14e45fceea167a5a36dedd4bea2543 world", &DefaultSplitter);
    for cut in 0..stream.len() {
        let _ = t.decode_string(&stream[..cut]); // must not panic
    }
    let mut unknown = vec![1];
    varint::put(&mut unknown, 99 << 2); // word ordinal 99 does not exist
    assert!(t.decode_string(&unknown).is_err());
}

/// A `String` is built from checked pieces: an opaque run that is not UTF-8 (damage) fails it, short or long,
/// while the byte decoder copies the run as it is. Long text round-trips through both paths alike.
#[test]
fn a_damaged_opaque_run_fails_the_string_decoder_only() {
    let t = tokenizer(100);
    for len in [2usize, 63, 64, 200] {
        let mut run = vec![b'a'; len];
        run[len / 2] = 0xff;
        let mut stream = vec![1];
        varint::put(&mut stream, (len as u64) << 2 | TAG_OPAQUE);
        stream.extend_from_slice(&run);
        assert!(matches!(t.decode_string(&stream), Err(Error::Corrupt(_))), "{len}");
        let mut bytes = Vec::new();
        t.decode(&stream, &mut bytes).unwrap();
        assert_eq!(bytes, run);
    }
    let long = format!("{} {} 日本語 {}", "x".repeat(300), "8f14e45fceea167a5a36dedd4bea2543", "a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7R8");
    let stream = encode(&t, &long, &DefaultSplitter);
    let mut bytes = Vec::new();
    t.decode(&stream, &mut bytes).unwrap();
    assert_eq!((t.decode_string(&stream).unwrap(), bytes), (long.clone(), long.into_bytes()));
}

fn piece() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9]{1,30}",
        "[a-zA-Z0-9]{60,150}",
        "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
        "[0-9a-fA-F]{16,40}",
        prop::collection::vec(any::<u8>(), 40..200).prop_map(|b| STANDARD.encode(b)),
        prop::collection::vec(any::<u8>(), 40..200).prop_map(|b| URL_SAFE_NO_PAD.encode(b)),
        r"\\[a-z\\\x22]|\\u[0-9a-f]{4}",
        " |,|:|\n|\t|-|_|/|\\+|=|é|日",
        ".{0,10}",
    ]
}

proptest! {
    #[test]
    fn encode_decode_round_trips(parts in prop::collection::vec(piece(), 0..12)) {
        let text = parts.concat();
        for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
            let t = tokenizer(10_000);
            let stream = encode(&t, &text, &splitter);
            prop_assert_eq!(t.decode_string(&stream).unwrap(), text.clone());
            // a second encode of the same text adds no words and gives the same stream
            let count = word_count(&t);
            prop_assert_eq!(encode(&t, &text, &splitter), stream);
            prop_assert_eq!(word_count(&t), count);
        }
    }
}
