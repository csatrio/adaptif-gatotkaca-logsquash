use super::*;

/// Inputs around the chunk size, whole and damaged at every place, with every kind of sequence across a boundary.
fn inputs() -> impl Iterator<Item = Vec<u8>> {
    let text = "ascii only, then é, € and 🦀, then ascii again. ".repeat(8).into_bytes();
    (0..=200).flat_map(move |len| {
        let whole = text[..len].to_vec();
        let damaged = (0..len).flat_map({
            let whole = whole.clone();
            move |at| {
                [0x80u8, 0xC0, 0xED, 0xF4, 0xFF].map(|byte| {
                    let mut bytes = whole.clone();
                    bytes[at] = byte;
                    bytes
                })
            }
        });
        std::iter::once(whole).chain(damaged)
    })
}

#[test]
#[cfg_attr(miri, ignore = "too many inputs")]
fn agrees_with_std() {
    for bytes in inputs() {
        assert_eq!(basic::from_utf8(&bytes).is_ok(), std::str::from_utf8(&bytes).is_ok(), "{bytes:?}");
    }
}

// a CPU with AVX2 never takes this path through `from_utf8`
#[test]
#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[cfg_attr(miri, ignore = "too many inputs")]
fn the_sse42_check_agrees_with_std() {
    if !std::is_x86_feature_detected!("sse4.2") {
        return;
    }
    for bytes in inputs() {
        // SAFETY: the CPU has SSE4.2
        #[allow(unsafe_code)]
        let valid = unsafe { sse42::validate_utf8_basic(&bytes) }.is_ok();
        assert_eq!(valid, std::str::from_utf8(&bytes).is_ok(), "{bytes:?}");
    }
}
