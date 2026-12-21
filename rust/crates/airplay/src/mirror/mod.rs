// SPDX-License-Identifier: GPL-3.0-or-later
//! Screen mirroring: FairPlay SAP, the RTSP SETUP sequence of a mirroring session, the H.264 data
//! stream (type 110) with its heartbeat and `/feedback` keep-alive, and the sound (type 96).
//!
//! Protocol knowledge from doubletake (<https://github.com/omarroth/doubletake>,
//! LGPL-3.0-or-later), rewritten; this code is distributed under GPL-3.0-or-later as part of
//! Farscreen. The FairPlay handshake itself is the crate `farscreen-fairplay`.
//!
//! - [`session`]: the set-up and the control of a session, on the core thread.
//! - [`stream`]: picture packets and the thread that writes them to the data connection.
//! - [`audio`]: sound packets and the thread that sends them.
//! - [`clock`]: the receiver's time line; [`policy`]: what features and display allow.

mod audio;
mod clock;
mod policy;
mod session;
mod stream;

pub(crate) use session::open;

use clock::Clock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// How far ahead of its capture a picture is due on screen. Sound plays as late, so the two stay
/// in step.
pub(crate) const VIDEO_LEAD_MS: f64 = 150.0;

/// What the control side and the two media threads share.
pub(crate) struct MediaState {
    pub(crate) clock: Clock,
    /// The session ended: writers take nothing more and losses are not reported.
    ended: AtomicBool,
    /// The threads let go of their sockets.
    stopped: AtomicBool,
    pub(crate) sent: AtomicU64,
    pub(crate) dropped: AtomicU64,
    /// Timing requests of the receiver that we answered (NTP).
    pub(crate) timing_requests: AtomicU64,
    /// Sound goes along.
    pub(crate) sound: AtomicBool,
    /// The first picture went out; receivers start the sound with it.
    pub(crate) picture_sent: AtomicBool,
    /// NTP: we answer the receiver's timing requests.
    pub(crate) answers_time: bool,
}

impl MediaState {
    fn new(clock: Clock) -> Self {
        let answers_time = clock.timing == clock::Timing::Ntp;
        Self {
            clock,
            ended: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            timing_requests: AtomicU64::new(0),
            sound: AtomicBool::new(false),
            picture_sent: AtomicBool::new(false),
            answers_time,
        }
    }

    pub(crate) fn is_ended(&self) -> bool {
        self.ended.load(Relaxed)
    }

    fn end(&self) {
        self.ended.store(true, Relaxed);
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Relaxed)
    }

    fn stop(&self) {
        self.ended.store(true, Relaxed);
        self.stopped.store(true, Relaxed);
    }
}
