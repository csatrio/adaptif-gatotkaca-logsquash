impl StoreCache {
    /// Empties every cell of `cells` and takes its bytes out of the sums.
    fn empty(&self, cells: &Cells) {
        cells.empty();
    }
}

impl<F: FsBase> SegmentReader<F> {
    /// Sets how many bytes of decoded blocks the reader may keep (default 32 MiB), in a cache of its own.
    pub(crate) fn with_own_cache(self, bytes: usize) -> Self {
        self.with_cache(&StoreCache::per_segment(bytes))
    }
}

impl<F: FsBase> SegmentReader<F> {
    /// Column blocks and row-heap blocks of the segment.
    pub(crate) fn block_count(&self) -> usize {
        self.index.column_blocks.len() + self.index.heap_blocks.len()
    }
}

impl<F: FsBase> SegmentReader<F> {
    /// Smallest and largest non-null cell of a column in a block, and the number of non-null cells.
    pub(crate) fn column_block_stats(&self, block: u64, column: usize) -> (u64, u64, u32) {
        let cb = &self.index.column_blocks[block as usize * self.index.columns as usize + column];
        (cb.min, cb.max, cb.non_null)
    }
}
