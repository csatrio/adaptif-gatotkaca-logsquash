//! What a phase of a benchmark costs, measured in the process and without a benchmark crate: the instructions and the
//! cycles of the calling thread in user space (`perf_event_open`, Linux), its CPU time (`getrusage`), the wall-clock
//! time, the most bytes the Rust allocator had handed out beyond those at the start (a counting allocator, when the
//! example installs [`Counting`]) and the most anonymous memory of the process beyond that at the start (`RssAnon` of
//! `/proc/self/status`, sampled every 2 ms by another thread, which also sees what zstd takes with `malloc`).
//!
//! Instructions are the figure to compare two builds by: they do not change with what else the machine does. CPU time
//! and cycles change a little with it (caches, frequency), wall-clock time a lot. Where the counters cannot be opened
//! (another system, `kernel.perf_event_paranoid` above 2) they print as `n/a`.

// each example uses a part of this file
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The system allocator, counting the bytes that are allocated now and their peak. Install it with
/// `#[global_allocator] static ALLOCATOR: Counting = Counting;`.
pub struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add(size: usize) {
    let now = NOW.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every call goes to `System` unchanged; the counters are atomics.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        // SAFETY: the caller's contract is the one of `System.alloc`
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: the caller's contract is the one of `System.dealloc`
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            add(new_size - layout.size());
        } else {
            NOW.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: the caller's contract is the one of `System.realloc`
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// `RssAnon` of this process in bytes (0 where `/proc` has none).
pub fn rss_anon() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find(|line| line.starts_with("RssAnon:")).unwrap_or("");
    line.split_whitespace().nth(1).and_then(|kb| kb.parse::<usize>().ok()).unwrap_or(0) * 1024
}

#[cfg(target_os = "linux")]
mod sys {
    /// A counter of the calling thread in user space: `config` 1 counts instructions, 0 cycles.
    pub struct Counter(libc::c_int);

    impl Counter {
        pub fn open(config: u64) -> Option<Self> {
            // `struct perf_event_attr`, as far as its first version goes (64 bytes): type (hardware, 0) and size, the
            // config, three fields that stay zero, and the flags: exclude_kernel (bit 5) and exclude_hv (bit 6)
            let mut attr = [0u64; 8];
            attr[0] = 64 << 32;
            attr[1] = config;
            attr[5] = (1 << 5) | (1 << 6);
            // SAFETY: the kernel reads `size` (64) bytes of `attr`, which lives through the call; this thread (0), any
            // CPU (-1), no group (-1), no flags
            let fd = unsafe { libc::syscall(libc::SYS_perf_event_open, attr.as_ptr(), 0, -1, -1, 0) };
            (fd >= 0).then_some(Self(fd as libc::c_int))
        }

        pub fn read(&self) -> u64 {
            let mut value = 0u64;
            // SAFETY: reads the 8 bytes of the count into `value`
            let read = unsafe { libc::read(self.0, (&raw mut value).cast(), 8) };
            if read == 8 { value } else { 0 }
        }
    }

    impl Drop for Counter {
        fn drop(&mut self) {
            // SAFETY: the descriptor is this counter's own
            unsafe { libc::close(self.0) };
        }
    }

    /// User and system CPU time of the calling thread, in seconds.
    pub fn thread_cpu_seconds() -> f64 {
        // SAFETY: `getrusage` fills the structure it is given
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_THREAD, &raw mut usage);
            usage
        };
        let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
        seconds(usage.ru_utime) + seconds(usage.ru_stime)
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    pub struct Counter;

    impl Counter {
        pub fn open(_config: u64) -> Option<Self> {
            None
        }

        pub fn read(&self) -> u64 {
            0
        }
    }

    pub fn thread_cpu_seconds() -> f64 {
        0.0
    }
}

/// What one phase cost.
#[derive(Debug, Clone, Copy, Default)]
pub struct Cost {
    pub instructions: Option<u64>,
    pub cycles: Option<u64>,
    pub cpu_seconds: f64,
    pub wall_seconds: f64,
    /// The peak of the Rust allocator above its level at the start (0 without [`Counting`]).
    pub peak_rust_bytes: usize,
    /// The level of the Rust allocator at the end, against the start.
    pub kept_rust_bytes: isize,
    pub peak_rss_anon_bytes: usize,
}

/// Runs `run` on this thread and tells what it cost.
pub fn measure<R>(run: impl FnOnce() -> R) -> (Cost, R) {
    let (instructions, cycles) = (sys::Counter::open(1), sys::Counter::open(0));
    let (rust_before, anon_before) = (NOW.load(Ordering::Relaxed), rss_anon());
    PEAK.store(rust_before, Ordering::Relaxed);
    let (stop, anon_peak) = (AtomicBool::new(false), AtomicUsize::new(anon_before));
    let started = Instant::now();
    let (cpu_before, counts_before) =
        (sys::thread_cpu_seconds(), (instructions.as_ref().map(sys::Counter::read), cycles.as_ref().map(sys::Counter::read)));
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                anon_peak.fetch_max(rss_anon(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let result = run();
        stop.store(true, Ordering::Relaxed);
        result
    });
    let since =
        |counter: &Option<sys::Counter>, before: Option<u64>| counter.as_ref().zip(before).map(|(counter, before)| counter.read() - before);
    let cost = Cost {
        instructions: since(&instructions, counts_before.0),
        cycles: since(&cycles, counts_before.1),
        cpu_seconds: sys::thread_cpu_seconds() - cpu_before,
        wall_seconds: started.elapsed().as_secs_f64(),
        peak_rust_bytes: PEAK.load(Ordering::Relaxed).saturating_sub(rust_before),
        kept_rust_bytes: NOW.load(Ordering::Relaxed) as isize - rust_before as isize,
        peak_rss_anon_bytes: anon_peak.load(Ordering::Relaxed).saturating_sub(anon_before),
    };
    (cost, result)
}

fn count(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |value| value.to_string())
}

impl Cost {
    /// One line: `phase=<name> instructions=.. cycles=.. cpu_ms=.. wall_ms=.. peak_rust_mib=.. kept_rust_mib=..
    /// peak_rss_anon_mib=..`, then `more` (what the example adds: bytes on disk, reads).
    pub fn print(&self, phase: &str, more: &str) {
        println!(
            "phase={phase} instructions={} cycles={} cpu_ms={:.1} wall_ms={:.1} peak_rust_mib={:.1} kept_rust_mib={:.1} peak_rss_anon_mib={:.1} {more}",
            count(self.instructions),
            count(self.cycles),
            self.cpu_seconds * 1000.0,
            self.wall_seconds * 1000.0,
            self.peak_rust_bytes as f64 / 1048576.0,
            self.kept_rust_bytes as f64 / 1048576.0,
            self.peak_rss_anon_bytes as f64 / 1048576.0,
        );
    }
}
