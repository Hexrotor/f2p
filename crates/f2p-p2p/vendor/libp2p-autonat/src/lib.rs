// rustc 1.100's MIR analysis can prove the `libp2p_core::util::unreachable`
// branches (`Either::Left`/`Either::Right`) truly unreachable, and fires
// `unreachable_code` on them. That helper exists precisely to mark a
// type-level-impossible branch, so the warning is expected.
#![allow(unreachable_code)]
#![cfg_attr(docsrs, feature(doc_auto_cfg))]

#[cfg(feature = "v1")]
pub mod v1;

#[cfg(feature = "v2")]
pub mod v2;

#[cfg(feature = "v1")]
pub use v1::*;
