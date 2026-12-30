impl<F: FsBase> Frame<F> {
    /// Holds the writer token of the store, so that every `push_row` waits until the result is dropped.
    pub(crate) fn hold_writer_token(&self) -> impl Sized + '_ {
        self.writer.lock().unwrap()
    }
}
