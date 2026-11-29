//! Native adapter for `hm-core`.

pub mod dht;
pub mod loopback;
pub mod node;
#[cfg(feature = "webrtc-direct")]
pub mod rtc;
pub mod store;
pub mod tcp;
#[cfg(feature = "utp")]
pub mod utp;
#[cfg(feature = "webrtc-direct")]
pub mod webrtc_direct;
