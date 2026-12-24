//! Headless WebRTC test client for end-to-end testing of lumen.
//!
//! `lumen-e2e` implements the browser role that [`web/lumen-client.mjs`] plays:
//! it connects to the signaling WebSocket, creates an SDP offer with recvonly
//! video/audio transceivers and an `input` data channel, exchanges ICE
//! candidates, receives H.264/Opus media, and sends [`InputEvent`] JSON over
//! the data channel exactly like the real browser client.
//!
//! The crate is a test harness only (`publish = false`) and is not part of the
//! shipped lumen binary.

pub mod client;
pub mod input;
pub mod metrics_sink;

pub use client::{E2eClient, E2eEvent};
