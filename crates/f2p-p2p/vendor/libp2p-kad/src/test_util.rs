//! Helpers shared by the crate's `#[cfg(test)]` modules.
//!
//! `quickcheck 1.1` made `Gen::random_range` private, and `Gen` implements no
//! RNG trait. The upstream libp2p-kad tests are written against the old
//! `Gen::gen_range`, so this trait restores the method on top of `rand`'s
//! public API instead of forking every call site.
//!
//! The values are *not* derived from quickcheck's seed: they come from
//! `rand::rng()`. That is acceptable here because these tests assert
//! invariants that hold for every input (ordering, capacity, termination),
//! not specific generated values, and `Arbitrary::arbitrary(g)` calls that do
//! need reproducibility still go through `g`.

use quickcheck::Gen;
use rand::RngExt;
use rand::seq::IndexedRandom;

pub(crate) trait GenRange {
    fn random_range<T, R>(&mut self, range: R) -> T
    where
        T: rand::distr::uniform::SampleUniform,
        R: rand::distr::uniform::SampleRange<T>;

    /// `SliceRandom::choose_multiple`, which quickcheck's `Gen` used to expose.
    /// Returns a `Vec` of references, like the pre-1.1 quickcheck did.
    fn choose_multiple<'a, T>(&mut self, slice: &'a [T], amount: usize) -> Vec<&'a T> {
        slice.sample(&mut rand::rng(), amount).into_iter().collect()
    }

    /// `SliceRandom::shuffle`, which quickcheck's `Gen` used to expose.
    fn shuffle<T>(&mut self, slice: &mut [T]) {
        use rand::seq::SliceRandom as _;
        slice.shuffle(&mut rand::rng())
    }
}

impl GenRange for Gen {
    fn random_range<T, R>(&mut self, range: R) -> T
    where
        T: rand::distr::uniform::SampleUniform,
        R: rand::distr::uniform::SampleRange<T>,
    {
        // Touch `size()` so the `Gen` argument is not silently unused: a caller
        // that widens ranges with the size budget keeps that behaviour.
        let _size = self.size();
        rand::rng().random_range(range)
    }
}
