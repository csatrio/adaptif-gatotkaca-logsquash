use super::*;
use proptest::prelude::*;

#[test]
fn default_rules() {
    let w = split_words(&DefaultSplitter, "Hello, wörld_42!");
    assert_eq!(w, ["Hello", ",", " ", "wörld", "_", "42", "!"]);
}

#[test]
fn long_runs_are_chunked_at_64_characters() {
    let text = "a".repeat(130);
    let w = split_words(&DefaultSplitter, &text);
    assert_eq!(w.iter().map(|s| s.len()).collect::<Vec<_>>(), [64, 64, 2]);
}

#[test]
fn json_escapes_do_not_glue_onto_words() {
    assert_eq!(split_words(&DefaultSplitter, r"line1\nfoo"), ["line1", "\\", "nfoo"]);
    assert_eq!(split_words(&JsonEscapeSplitter, r"line1\nfoo"), ["line1", "\\n", "foo"]);
    assert_eq!(split_words(&JsonEscapeSplitter, r#"a\"b\\c\u00e9d"#), ["a", "\\\"", "b", "\\\\", "c", "\\u00e9", "d"]);
    assert_eq!(split_words(&JsonEscapeSplitter, "end\\"), ["end", "\\"]);
    assert_eq!(split_words(&JsonEscapeSplitter, r"\uZZZZ"), ["\\u", "ZZZZ"]);
}

proptest! {
    #[test]
    fn splitting_is_lossless(text in ".{0,300}") {
        for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
            let words = split_words(&splitter, &text);
            prop_assert!(words.iter().all(|w| !w.is_empty()));
            prop_assert_eq!(words.concat(), text.clone());
        }
    }

    #[test]
    fn lossless_with_escapes_and_long_runs(parts in prop::collection::vec(
        prop_oneof!["[a-zA-Z0-9]{1,100}", r"\\[a-z\\\x22]", r"\\u[0-9a-f]{0,5}", " |,|:|\n|é"], 0..20)) {
        let text = parts.concat();
        for splitter in [ColumnSplitter::Default, ColumnSplitter::JsonEscape] {
            prop_assert_eq!(split_words(&splitter, &text).concat(), text.clone());
        }
    }
}
