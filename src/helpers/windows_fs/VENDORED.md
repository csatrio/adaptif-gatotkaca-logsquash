# windows_fs (from fs4)

Copied from [fs4](https://github.com/al8n/fs4) 1.1.1, as published on crates.io (SHA-256 of the `.crate`:
`77ef21c1191fc66f6f0b6d38ce4b22d589e42980abb4e27bb6c94e4ff4076d5a`). Copyright (c) 2015 The Rust Project Developers;
authors Dan Burkert and Al Liu. Licensed `MIT OR Apache-2.0`: `LICENSE-MIT` and `LICENSE-APACHE` here.

Only `allocate` for `std::fs::File` on Windows was copied. Unix has its own code in `io/sys.rs`, whose `allocate` follows
the logic of this release; the Windows writer lock is `std`'s (`io/lock_windows.rs`).

Changes from upstream, none to the logic:

- The macros that upstream expands for each file type are written out for `File`, and the method of the `FileExt`
  trait is a free function.
- Removed: every other function, platform and file type, the async runtimes, the file system statistics and the tests.
- The module is built with the feature `mmap` only, its one caller.

## `ffi.rs`: from windows-sys

`fs4` called Windows through [windows-sys](https://github.com/microsoft/windows-rs). `ffi.rs` holds the declarations that
`windows.rs` needs, copied from 0.61.2 (Copyright (c) Microsoft Corporation, `MIT OR Apache-2.0`: `LICENSE-MIT-windows-sys` here, `LICENSE-APACHE` for the other): two functions of
`kernel32`, two structures, two constants and three type aliases. Changed: the functions are declared in one
`#[link(name = "kernel32")]` block instead of through `windows_link::link!`, and the derives are left out. Their sizes,
field offsets, values and signatures were compared with `windows-sys` by the compiler for x86_64 Windows.

The files are not linted
(`src/helpers/mod.rs`). To update, copy the new release the same way and read the diff between the two releases; upstream
fixes do not arrive by `cargo update` any more.
