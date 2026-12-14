/// Deterministic xorshift64 generator for reproducible workloads.
pub struct Rng {
    state: u64,
}

impl Rng {
    /// Creates a generator with a non-zero seed.
    pub fn new(seed: u64) -> Self {
        Self { state: seed.max(1) }
    }

    /// Generates the next pseudo-random integer.
    pub fn next_u64(&mut self) -> u64 {
        let mut x: u64 = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    /// Generates a value in `0..bound`.
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound
    }
}
