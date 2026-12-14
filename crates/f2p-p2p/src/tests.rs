//! Table-driven tests.
//!
//! Every case pins down one exact behaviour; the expected values are derived
//! from that behaviour rather than invented. Nothing here needs a network or a
//! running node — these are pure functions with precise, easily checked
//! results.

mod conn_info;
mod connmgr;
mod kad;
mod misc;
mod persistence;
