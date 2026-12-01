/// A contiguous suffix of consumed bytes. The limit is fixed at capture start;
/// decoding belongs to the caller so the display's old decoder stays intact.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) bytes: Vec<u8>,
    pub(crate) dropped: bool,
    pub(crate) limit: usize,
}

impl Context {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            dropped: false,
            limit,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        let excess = self
            .bytes
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(self.limit);
        self.dropped |= excess > 0;
        if bytes.len() >= self.limit {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&bytes[bytes.len() - self.limit..]);
        } else {
            self.bytes.drain(..excess);
            self.bytes.extend_from_slice(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Context;

    #[test]
    fn suffix_storage_is_bounded_independently_of_chunking() {
        let input = "ordinary line\n".repeat(10_000).into_bytes();
        for size in [1, 3, 8192, input.len()] {
            let mut context = Context::new(8200);
            for chunk in input.chunks(size) {
                context.push(chunk);
                assert!(
                    context.bytes.len() <= context.limit,
                    "context exceeded its bound"
                );
            }
            assert!(context.dropped, "expected earlier bytes to be dropped");
            assert!(
                context.bytes == input[input.len() - 8200..],
                "context was not a contiguous suffix"
            );
        }
    }
}
