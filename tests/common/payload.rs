use bytes::Bytes;

/// Text that compresses about as well as JSON does, so deflate output stays large.
pub fn large_payload() -> Bytes {
    const LARGE_SIZE: usize = 256 * 1024;
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let text: String = (0..LARGE_SIZE / 16)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            format!("{state:016x}")
        })
        .collect();
    Bytes::from(text)
}
