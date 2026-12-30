//! The stored hashes must never change: these values come from `xxhash-rust` 0.8.21 itself.

use super::xxh3::{Xxh3, xxh3_64_with_seed};

/// Length, then the hash of that many bytes with the seeds 0, 1 and 2.
#[rustfmt::skip]
const VECTORS: &[(usize, [u64; 3])] = &[
    (0, [0x2d06800538d394c2, 0x4dc5b0cc826f6703, 0xf36cf7ecd1fcfda0]),
    (1, [0xc44bdff4074eecdb, 0x5eaac1f7b17ef730, 0x1cddf8f8475304c7]),
    (3, [0xe14090f554a5ea90, 0x4c85558010bba0eb, 0x4dc8cd7085dce222]),
    (4, [0x2e8d078a566e9749, 0x1a63befdba9c9aa2, 0xf04fd638aad7b272]),
    (8, [0xcd1c7f88482fcaef, 0xc5eca4408852d02c, 0x69cd3a1505f8850c]),
    (9, [0xbfe43def699fa9e3, 0xf56baf133a74f92c, 0x4793feca5a30fe4e]),
    (16, [0x81e9eb8634460bb9, 0xb829ede96922a123, 0x57cd6e683ef0795e]),
    (17, [0x9998430fd0a655be, 0x83b2d79a7bb981eb, 0xc10c6a2a78362aac]),
    (128, [0x75eca5c5d5594884, 0x52dfe200d0de3ee6, 0x8e0f7d1106c22eeb]),
    (129, [0xa05da42e7a4e4667, 0x51e918cdec40a0bf, 0xa5e0e4aa59e7abf9]),
    (240, [0x5eb2467c8c9e3969, 0x194661e65be96b58, 0x1e53f6860a837db5]),
    (241, [0x2d431e984c441f15, 0xccfead76053a786a, 0xf4eb11d35a2d5499]),
    (256, [0x1369aaf85f8b805a, 0x020cfc22c99e24e2, 0x37e2a701cc87d451]),
    (257, [0x53d08d96173615de, 0x3498088e35163d58, 0xb597ed20f375b8ec]),
    (1023, [0x4e30bb611faa8f67, 0xb1d91bee31deb96b, 0x6d639538c5001576]),
    (1024, [0xe99def1145f12936, 0x43244b063299d799, 0x2dfac935c239f4e1]),
    (1025, [0x83cba9b371e4e7f4, 0x81293efb2ec05c8d, 0x4a1eb683d3d82dcc]),
    (5000, [0xb9daede5f99f736e, 0x8dd7ea9f5cd46ce1, 0xd23b88490fcef931]),
];

fn data() -> Vec<u8> {
    (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
}

#[test]
fn one_shot_hashes_are_those_of_upstream() {
    let data = data();
    for &(len, hashes) in VECTORS {
        for (seed, hash) in (0..).zip(hashes) {
            assert_eq!(xxh3_64_with_seed(&data[..len], seed), hash, "len {len} seed {seed}");
        }
    }
}

#[test]
fn streaming_gives_the_one_shot_hash() {
    let data = data();
    for &(len, [hash, ..]) in VECTORS {
        for step in [1, 7, 64, 255, 256, 257, 5000] {
            let mut stream = Xxh3::new();
            data[..len].chunks(step).for_each(|part| stream.update(part));
            assert_eq!(stream.digest(), hash, "len {len} step {step}");
        }
    }
}
