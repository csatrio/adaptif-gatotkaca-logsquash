use std::ops::Deref;

impl CounterFile {
    /// A counter file as writers before the checksums made it (the tests of what such a file still does).
    pub(crate) fn create_without_sums(path: &Path, slots: usize) -> Result<Self> {
        Self::create_as(path, slots, FORMAT)
    }
}

/// Published bytes of a region, borrowed from a chunk mapping (which stays mapped while this exists).
pub(crate) struct MappedSlice {
    chunk: Arc<Chunk>,
    offset: usize,
    len: usize,
}

impl Deref for MappedSlice {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the range was checked to be inside the chunk's data capacity and below a published length when this
        // slice was made; published bytes are never written again, and the `Arc` keeps the mapping alive.
        unsafe { std::slice::from_raw_parts(self.chunk.data().add(self.offset), self.len) }
    }
}

impl std::fmt::Debug for MappedSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MappedSlice").field("start", &(self.chunk.start + self.offset as u64)).field("len", &self.len).finish()
    }
}

/// A range of published bytes: borrowed when it lies in one chunk, copied when it spans several.
#[derive(Debug)]
pub(crate) enum RegionBytes {
    Mapped(MappedSlice),
    Owned(Vec<u8>),
}

impl Deref for RegionBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            RegionBytes::Mapped(slice) => slice,
            RegionBytes::Owned(bytes) => bytes,
        }
    }
}

impl Region {
    /// Opens the region at `base` whose length and chunk count are in slots `len_slot` and `chunks_slot` of `counters`.
    /// A new region is opened the same way (its counters are 0).
    ///
    /// A writable open recovers: it maps the published chunks writable, deletes chunk files the counters do not publish
    /// (and leftover temporary files), and returns the writer, which continues at the published length.
    pub(crate) fn open(
        base: &Path,
        counters: Arc<CounterFile>,
        len_slot: usize,
        chunks_slot: usize,
        sizes: ChunkSizes,
        writable: bool,
    ) -> Result<(Self, Option<RegionWriter>)> {
        Self::open_with_sum(base, counters, (len_slot, chunks_slot, None), sizes, writable)
    }

    /// Number of mapped chunks (the writer's unpublished ones too).
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.load().len()
    }

    /// The chunk holding `offset` and the logical end of the readable bytes in it (at most `limit`).
    fn locate(&self, offset: u64, limit: u64) -> Result<(Arc<Chunk>, u64)> {
        let limit = limit.min(self.published_len());
        let chunks = self.chunks.load();
        let index = chunks.partition_point(|c| c.start <= offset);
        let chunk = index.checked_sub(1).map(|i| &chunks[i]).ok_or_else(|| Error::Corrupt("mapped offset"))?;
        let next = chunks.get(index).map_or(u64::MAX, |c| c.start);
        let end = next.min(limit).min(chunk.end());
        if offset >= end {
            return Err(Error::Corrupt("mapped offset past the published bytes"));
        }
        Ok((chunk.clone(), end))
    }

    /// The published bytes from `offset` to the end of its chunk (or `limit`, or the published length, whichever comes
    /// first). An entry never crosses a chunk, so a whole entry starting at `offset` is in the result.
    pub(crate) fn slice_from(&self, offset: u64, limit: u64) -> Result<MappedSlice> {
        let (chunk, end) = self.locate(offset, limit)?;
        let start = offset - chunk.start;
        Ok(MappedSlice { len: (end - offset) as usize, offset: start as usize, chunk })
    }

    /// The `len` published bytes at `offset`, which must lie in one chunk (one entry, or part of one).
    pub(crate) fn read(&self, offset: u64, len: u64, limit: u64) -> Result<MappedSlice> {
        if len == 0 {
            return Err(Error::Corrupt("empty mapped read"));
        }
        let mut slice = self.slice_from(offset, limit)?;
        if (slice.len as u64) < len {
            return Err(Error::Corrupt("mapped read past the end of its chunk"));
        }
        slice.len = len as usize;
        Ok(slice)
    }

    /// The published bytes `start..end`, borrowed when they lie in one chunk and copied otherwise.
    pub(crate) fn range(&self, start: u64, end: u64, limit: u64) -> Result<RegionBytes> {
        if start >= end {
            return Ok(RegionBytes::Owned(Vec::new()));
        }
        let first = self.slice_from(start, limit)?;
        if first.len as u64 >= end - start {
            return Ok(RegionBytes::Mapped(self.read(start, end - start, limit)?));
        }
        let mut out = Vec::with_capacity((end - start) as usize);
        let mut at = start;
        while at < end {
            let slice = self.slice_from(at, limit)?;
            let take = (slice.len as u64).min(end - at) as usize;
            out.extend_from_slice(&slice[..take]);
            at += take as u64;
        }
        Ok(RegionBytes::Owned(out))
    }
}
