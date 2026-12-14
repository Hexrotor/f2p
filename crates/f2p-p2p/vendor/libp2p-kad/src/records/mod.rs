//! Default KAD-DHT record validators.
//!
//! - `validators.rs`: namespace dispatch and the `/pk` validator.
//! - `ipns.rs`: the `/ipns` validator.
//! - `dag_cbor.rs`: the DAG-CBOR subset `ipns.rs` decodes.
//!
//! Only `validators` is re-exported from the crate root; `ipns` and `dag_cbor`
//! are implementation detail of it, so their items are crate-visible rather
//! than `pub` — `pub` inside a private module is what `unreachable_pub` flags.

pub(crate) mod dag_cbor;
pub(crate) mod ipns;
pub mod validators;