//! The network datapath.
//!
//! QEMU's framed stream feeds a smoltcp interface acting as the guest gateway.
//! This module contains bounded frame, device, inspection, and interface
//! primitives. Host-socket flow management lives in the `network-linux` crate.

pub mod address;
pub mod datagram;
pub mod error;
pub mod frame;

mod device;
mod dhcp;
mod router;

pub mod netstack;

mod inspect;

pub use device::LoadError;
pub use inspect::{guest_ipv6, FlowKey, Protocol};
