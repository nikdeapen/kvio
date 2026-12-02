/// A random number generator for tests.
///
/// # Note
/// - The same seed gives the same numbers.
#[derive(Debug)]
pub(crate) struct Random {
    state: u64,
}

impl Random {
    //! Construction

    /// Creates the [Random] with the `seed`.
    pub(crate) fn new(seed: u64) -> Self {
        Self { state: seed }
    }
}

impl Random {
    //! Numbers

    /// Gets the next number.
    fn next_u64(&mut self) -> u64 {
        // This is the SplitMix64 generator.
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed: u64 = self.state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^ (mixed >> 31)
    }

    /// Gets the next number below the `bound`.
    ///
    /// # Panics
    /// - If the `bound` is zero.
    pub(crate) fn next_below(&mut self, bound: usize) -> usize {
        debug_assert!(bound > 0);

        (self.next_u64() % bound as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_gives_same_numbers() {
        let mut first: Random = Random::new(7);
        let mut second: Random = Random::new(7);
        for index in 0..100 {
            assert_eq!(
                first.next_below(1000),
                second.next_below(1000),
                "index: {index}"
            );
        }
    }

    #[test]
    fn next_below() {
        let mut random: Random = Random::new(7);
        let mut seen: [bool; 4] = [false; 4];
        for index in 0..100 {
            let number: usize = random.next_below(4);
            assert!(number < 4, "index: {index}");
            seen[number] = true;
        }
        assert_eq!(seen, [true; 4]);
    }
}
