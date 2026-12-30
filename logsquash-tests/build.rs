//! Builds the copy of the crate that the unit tests and the loom models run against. The main crate holds no test line,
//! so its `src/` is copied to `OUT_DIR` here, and into the copy go:
//!
//! - `unit/<path>` as the `mod tests` of `src/<path>`: a child module, so it reaches private items;
//! - `unit/support/<path>`, the items only tests use, appended to `src/<path>`;
//! - [`PATCHES`], the few lines that tests need inside a function;
//! - [`LOOM_PATCHES`] under `--cfg logsquash_loom`: loom's types in place of `std`'s.

use std::fs;
use std::path::{Path, PathBuf};

/// `(file, anchor, replacement)`: the anchor must be in the file exactly once, or the build fails.
type Patch = (&'static str, &'static str, &'static str);

const PATCHES: &[Patch] = &[
    (
        "io/lock.rs",
        "let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;",
        "hook(\"before open\");\n let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;\n hook(\"after open\");",
    ),
    (
        "frame/segment.rs",
        "    /// What the reader keeps for reuse.\n",
        "    /// How often the rows were evaluated over pinned blocks (every round of every `with_blocks`).\n    pub(crate) evaluations: AtomicU64,\n    /// What the reader keeps for reuse.\n",
    ),
];

const LOOM_PATCHES: &[Patch] = &[
    (
        "lib.rs",
        "pub(crate) use concurrency::{gate, snapshot, sync};",
        "pub use concurrency::gate;\npub(crate) use concurrency::{snapshot, sync};",
    ),
    ("concurrency/mod.rs", "pub(crate) mod gate;", "pub mod gate;"),
    ("concurrency/gate.rs", "pub(super) use std::sync::Mutex;", "pub(super) use loom::sync::Mutex;"),
    ("concurrency/gate.rs", "pub(super) use std::sync::atomic::AtomicBool;", "pub(super) use loom::sync::atomic::AtomicBool;"),
    (
        "concurrency/gate.rs",
        "pub(super) use std::thread::{Thread, current, park};",
        "pub(super) use loom::thread::{Thread, current, park};",
    ),
    // loom's types are not made in a constant
    ("concurrency/gate.rs", "pub const fn new() -> Self {", "#[allow(clippy::new_without_default)]\n    pub fn new() -> Self {"),
    // Loom gives a `SeqCst` access no more than `AcqRel` and would report the close handshake as broken; it models
    // `fence(SeqCst)` exactly, so a fence between the store and the load of each half says what the two guarantee.
    (
        "ingest.rs",
        "pub(super) use std::sync::atomic::{AtomicBool, AtomicU64};",
        "pub(super) use loom::sync::atomic::{AtomicBool, AtomicU64};\n    pub(super) fn seq_cst() {\n        loom::sync::atomic::fence(super::ORDER);\n    }",
    ),
    ("ingest.rs", "!closed.load(ORDER)", "model::seq_cst();\n            !closed.load(ORDER)"),
    ("ingest.rs", "closed.store(true, ORDER);", "closed.store(true, ORDER);\n            model::seq_cst();"),
    ("ingest.rs", "use lane::{Flush, Lane};", "pub use lane::{Flush as LoomFlush, Lane as LoomLane};\nuse lane::{Flush, Lane};"),
];

/// Patches found by the line that follows: `(file, anchor, line put before it)`.
const BEFORE: &[Patch] = &[
    ("frame/segment.rs", "cells: cache.register(index.column_blocks.len(), index.heap_blocks.len()),", "evaluations: AtomicU64::new(0),"),
    ("frame/segment.rs", "let result = read(&pins);", "self.evaluations.fetch_add(1, Ordering::Relaxed);"),
];

fn patch(file: &str, text: &mut String, (_, anchor, new): &Patch) {
    let found = text.matches(anchor).count();
    assert!(found == 1, "{file}: `{anchor}` is there {found} times, not once; update logsquash-tests/build.rs");
    *text = text.replacen(anchor, new, 1);
}

fn copy(root: &Path, dir: &Path, out: &Path, manifest: &Path, loom: bool) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            copy(root, &path, out, manifest, loom);
            continue;
        }
        let relative = path.strip_prefix(root).unwrap();
        let name = relative.to_str().unwrap().replace('\\', "/");
        let mut text = fs::read_to_string(&path).unwrap();
        if name == "lib.rs" {
            // `include!` takes no inner attribute or inner doc comment; `src/lib.rs` of this crate states them again
            text = text.lines().filter(|l| !l.starts_with("//!") && !l.starts_with("#![")).map(|l| format!("{l}\n")).collect();
        }
        for p in PATCHES.iter().filter(|p| p.0 == name) {
            patch(&name, &mut text, p);
        }
        for p in BEFORE.iter().filter(|p| p.0 == name) {
            let found = text.matches(p.1).count();
            assert!(found == 1, "{name}: `{}` is there {found} times, not once; update logsquash-tests/build.rs", p.1);
            text = text.replacen(p.1, &format!("{}\n{}", p.2, p.1), 1);
        }
        for p in LOOM_PATCHES.iter().filter(|p| loom && p.0 == name) {
            patch(&name, &mut text, p);
        }
        if let Ok(support) = fs::read_to_string(manifest.join("unit/support").join(relative)) {
            text.push('\n');
            text.push_str(&support);
        }
        let tests = manifest.join("unit").join(relative);
        if tests.is_file() {
            // the two modules that other modules' tests use
            let visibility = if matches!(name.as_str(), "concurrency/gate.rs" | "io/fs.rs") { "pub(crate) " } else { "" };
            text.push_str(&format!("\n#[cfg(test)]\n#[path = {:?}]\n{visibility}mod tests;\n", tests.display().to_string()));
        }
        let target = out.join(relative);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
}

fn main() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("src");
    let root = manifest.join("../src");
    let loom = std::env::var_os("CARGO_CFG_LOGSQUASH_LOOM").is_some();
    println!("cargo::rerun-if-changed=../src");
    println!("cargo::rerun-if-changed=unit");
    println!("cargo::rerun-if-changed=build.rs");
    let _ = fs::remove_dir_all(&out);
    copy(&root, &root, &out, &manifest, loom);
}
