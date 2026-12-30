use super::TokenBucket;

impl TokenBucket {
    /// The bucket's tokens: input, output, cache read and cache write, saturating. Reasoning is not
    /// added: it is already counted in `output`.
    pub fn total(&self) -> u64 {
        [self.input, self.output, self.cache_read, self.cache_write]
            .into_iter()
            .fold(0, u64::saturating_add)
    }
}
