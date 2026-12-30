use super::*;

#[test]
fn short_and_long_inputs_are_checked_alike() {
    for len in [0, 1, SIMD_MIN_LEN - 1, SIMD_MIN_LEN, SIMD_MIN_LEN + 1, 1000] {
        let ascii = "a".repeat(len);
        assert_eq!(str_of(ascii.as_bytes(), "x").unwrap(), ascii);
        // a character of 3 bytes across the boundary of the two paths, and at the end
        let mixed: String = "€".repeat(len / 3 + 1);
        assert_eq!(string_of(mixed.as_bytes(), "x").unwrap(), mixed);
        let mut cut = mixed.clone().into_bytes();
        cut.pop(); // the last character loses its last byte
        assert!(matches!(str_of(&cut, "cut"), Err(Error::Corrupt("cut"))), "{len}");
        let mut bad = ascii.into_bytes();
        bad.push(0xff);
        assert!(matches!(str_of(&bad, "bad"), Err(Error::Corrupt("bad"))), "{len}");
        bad.insert(0, 0xc0); // an overlong start
        assert!(str_of(&bad, "bad").is_err());
    }
}

#[test]
fn a_word_is_at_most_the_longest_the_splitter_makes() {
    let longest = "日".repeat(crate::splitter::MAX_WORD_CHARS); // 3 bytes each
    assert_eq!(word_of(longest.as_bytes(), "w").unwrap(), longest);
    assert_eq!(word_of(&[b'a'; MAX_WORD_BYTES], "w").unwrap().len(), MAX_WORD_BYTES);
    assert!(matches!(word_of(&[b'a'; MAX_WORD_BYTES + 1], "w"), Err(Error::Corrupt("w"))));
}
