impl Compressor {
    /// Bytes of memory the zstd context holds now (its tables, sized by the largest input it has compressed).
    pub(crate) fn context_bytes(&mut self) -> usize {
        self.0.context_mut().sizeof()
    }
}
