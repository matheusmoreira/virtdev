#![cfg_attr(not(test), no_std)]

//! Linux transport for the replacement egress backend.
//!
//! System calls come from the sibling, in-development liblinux checkout.
//! The packet parser remains in the platform-independent `network` crate.

pub mod io;
pub mod monitor;
pub mod reactor;
pub mod tcp;

pub mod udp;

pub mod route;

pub mod icmp;
