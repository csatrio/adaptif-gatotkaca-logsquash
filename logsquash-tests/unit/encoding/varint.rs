use super::*;

#[test]
fn round_trips_boundaries() {
    for v in [0u64, 1, 127, 128, 16_383, 16_384, u32::MAX as u64, u64::MAX] {
        let mut buf = Vec::new();
        put(&mut buf, v);
        let mut pos = 0;
        assert_eq!(get(&buf, &mut pos).unwrap(), v);
        assert_eq!(pos, buf.len());
    }
}

#[test]
fn sizes() {
    let size = |v| {
        let mut b = Vec::new();
        put(&mut b, v);
        b.len()
    };
    assert_eq!((size(127), size(128), size(u64::MAX)), (1, 2, 10));
}

#[test]
fn rejects_truncated_and_overlong() {
    assert!(get(&[0x80], &mut 0).is_err());
    assert!(get(&[0xff; 11], &mut 0).is_err());
}
