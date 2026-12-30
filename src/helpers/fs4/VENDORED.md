# fs4

Copied from [fs4](https://github.com/al8n/fs4) 1.1.1, as published on crates.io (SHA-256 of the `.crate`:
`77ef21c1191fc66f6f0b6d38ce4b22d589e42980abb4e27bb6c94e4ff4076d5a`). Copyright (c) 2015 The Rust Project Developers;
authors Dan Burkert and Al Liu. Licensed `MIT OR Apache-2.0`: `LICENSE-MIT` and `LICENSE-APACHE` here.

Only the calls this crate makes on `std::fs::File` were copied: `allocate` (Unix and Windows), and `try_lock` and
`unlock` on Windows (on Unix the writer lock is a POSIX record lock of `io/lock.rs`).

Changes from upstream:

- The macros that upstream expands for each file type are written out for `File`, and the methods of the `FileExt`
  trait are free functions.
- Removed: every other function and file type, the async runtimes, the file system statistics, the tests, and the
  `Display`, `Error` and `From` impls of `TryLockError`.
- **Unix `allocate` calls `nix`, not `rustix`** (rewritten by us, same system calls): `fallocate` on Linux,
  `posix_fallocate` on FreeBSD, Android, Fuchsia and Emscripten, and `F_PREALLOCATE` then `set_len` on Apple systems.
  It has no `unsafe`. The target `nacl`, which the compiler no longer knows, was dropped.
- The Windows functions of `allocate` are behind the feature `mmap`, which is their only caller here.

`windows-sys` (Windows), which `fs4` used, is now a direct dependency. The files are not linted
(`src/helpers/mod.rs`). To update, copy the new release the same way and read the diff between the two releases; upstream
fixes do not arrive by `cargo update` any more.
