# mapped_windows (from memmap2)

Copied from [memmap2](https://github.com/RazrFalcon/memmap2-rs) 0.9.12, as published on crates.io. Licensed
`MIT OR Apache-2.0`: `LICENSE-MIT` and `LICENSE-APACHE` here.

Only what this crate does with a map on Windows was taken from `src/windows.rs`: a shared view of a file or of a range of
it, read-only or writable. This is a reduced rewrite, not a verbatim copy:

- One type, `Map`, instead of `MmapOptions`, `Mmap`, `MmapRaw` and `MmapInner`.
- The protection is the one asked for; upstream probes what the handle allows and lowers it with `VirtualProtect`.
- The file handle is duplicated with `File::try_clone`.
- Left out: executable, copy-on-write and anonymous maps, flushing, advice and locking.
- `ffi.rs` holds the declarations of `windows.rs` that are still used.

Unix does not use this: see `io/sys.rs`. Upstream fixes do not arrive by `cargo update`: check for them by hand.
