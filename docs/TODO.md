# TODO

Work that was started and deliberately left for a later session. Each item says where it stopped, so nobody has to
find out again. Remove an item when it is done; design decisions go to `DESIGN.md` section 8, not here.

## Measurements not taken for 0.4.0

Listed in `DESIGN.md` section 16.13: the full criterion suite against 0.2.2, peak commit memory (a segment and its
index are now held whole in memory before the write), and reader scaling with 1 to 8 reader threads while one thread
pushes and one commits. The harnesses are `examples/contention.rs` and `examples/commit_memory.rs`. A noisy quick run
during the work suggested phrase and equals searches 2 to 16% slower and interning a new word about twice as slow,
with pushes and hydration faster: confirm or refute.

## Platforms

Linux x86_64 ran `just verify`, `just miri` and `just loom` green on 2026-12-03 (the time of each Miri group and loom
binary is in `DESIGN.md` 16.14); macOS on Apple silicon ran them during the 0.4.0 work. Windows is type-checked only (`cargo xwin check`, decision 123).
