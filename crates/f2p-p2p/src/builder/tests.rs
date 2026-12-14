use super::*;

// Defaults fill α, K and β before any user option runs, so zero never reaches
// the routing table. A `usize` field can hold 0; it means the same thing here.
#[test]
fn zero_dht_parameters_fall_back_to_defaults() {
    assert_eq!(nonzero_or(0, DEFAULT_CONCURRENCY).get(), 10);
    assert_eq!(nonzero_or(0, DEFAULT_BUCKET_SIZE).get(), 20);
    assert_eq!(nonzero_or(0, DEFAULT_RESILIENCY).get(), 3);
    // A real value is never replaced.
    assert_eq!(nonzero_or(4, DEFAULT_CONCURRENCY).get(), 4);
    assert_eq!(nonzero_or(1, DEFAULT_RESILIENCY).get(), 1);
}
