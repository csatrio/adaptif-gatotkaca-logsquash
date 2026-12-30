impl WordTable {
    /// The ordinal of `word`, by a binary search of the table. The store answers `lookup_word` from the chains of the
    /// word store, which is faster; this stays as what a test compares that with.
    pub(crate) fn lookup(&self, words: &Words, word: &str) -> Option<u32> {
        let i = self.lower_bound(words, word.as_bytes());
        (i < self.count).then(|| self.ordinal_at(i)).filter(|&o| words.get(o) == Some(word))
    }
}
