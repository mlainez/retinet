// SPDX-License-Identifier: MIT
//! The macOS sender for macOS 15 and newer, shared by the command line
//! (tdm-send) and the menu bar app (Retinet.app).
//!
//! macOS gets a virtual display (the iMac); ScreenCaptureKit captures it,
//! VideoToolbox encodes H.264 in its low-latency mode, and the frames go to
//! the iMac as RTP with the same heartbeat, keyframe requests and clock
//! probes as the Linux sender (tdm-proto). The pointer is drawn into the
//! picture.
#![cfg(target_os = "macos")]

mod audio;
mod capture;
mod cursor;
mod display;
mod encoder;
pub mod disks;
pub mod session;

pub use encoder::bench;
mod tap;
