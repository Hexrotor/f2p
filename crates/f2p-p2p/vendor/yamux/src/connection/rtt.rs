// Copyright (c) 2023 Protocol Labs.
//
// Licensed under the Apache License, Version 2.0 or MIT license, at your option.
//
// A copy of the Apache License, Version 2.0 is included in the software as
// LICENSE-APACHE and a copy of the MIT license is included in the software
// as LICENSE-MIT. You may also obtain a copy of the Apache License, Version 2.0
// at https://www.apache.org/licenses/LICENSE-2.0 and a copy of the MIT license
// at https://opensource.org/licenses/MIT.

//! Connection round-trip time measurement

use std::sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
};

use parking_lot::Mutex;
use web_time::{Duration, Instant};

use crate::connection::Action;
use crate::frame::{header::Ping, Frame};

const PING_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub(crate) struct Rtt {
    inner: Arc<Mutex<RttInner>>,
    /// Next ping identifier, used for matching pongs.
    next_id: Arc<AtomicU32>,
}

impl Rtt {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RttInner {
                rtt: None,
                keep_alive_ping: false,
                state: RttState::Waiting {
                    next: Instant::now(),
                },
            })),
            next_id: Arc::new(AtomicU32::new(0)),
        }
    }

    pub(crate) fn next_ping(&mut self) -> Option<Frame<Ping>> {
        let mut inner = self.inner.lock();

        match &inner.state {
            RttState::AwaitingPong { .. } => return None,
            RttState::Waiting { next } => {
                if *next > Instant::now() {
                    return None;
                }
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        inner.keep_alive_ping = false;
        inner.state = RttState::AwaitingPong {
            sent_at: Instant::now(),
            id,
        };
        log::debug!("sending ping {id}");
        Some(Frame::ping(id))
    }

    /// Sends a ping regardless of the RTT schedule, unless one is already
    /// outstanding. Used by go-yamux's idle keep-alive (`EnableKeepAlive`).
    pub(crate) fn force_ping(&mut self) -> Option<Frame<Ping>> {
        let inner = &mut self.inner.lock();
        if matches!(inner.state, RttState::AwaitingPong { .. }) {
            return None;
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        inner.keep_alive_ping = true;
        inner.state = RttState::AwaitingPong {
            sent_at: Instant::now(),
            id,
        };
        log::debug!("sending keep-alive ping {id}");
        Some(Frame::ping(id))
    }

    /// Whether a ping (RTT or keep-alive) is waiting for its pong.
    pub(crate) fn awaiting_pong(&self) -> bool {
        matches!(self.inner.lock().state, RttState::AwaitingPong { .. })
    }

    /// Treat the outstanding ping as the keep-alive probe. go's keep-alive
    /// `Ping()` proves liveness with whichever ping is in flight; if an RTT
    /// ping is already waiting, it becomes the probe instead of being skipped.
    pub(crate) fn mark_keep_alive_awaiting(&mut self) {
        let mut inner = self.inner.lock();
        if matches!(inner.state, RttState::AwaitingPong { .. }) {
            inner.keep_alive_ping = true;
        }
    }

    /// Whether the outstanding **keep-alive** ping has waited longer than
    /// `timeout`. go only closes on a missed keep-alive PONG; a missed RTT
    /// measurement PONG is logged and ignored (`session.go:468-471` vs
    /// `doMeasureRTT`).
    pub(crate) fn keep_alive_pong_overdue(&self, timeout: Duration) -> bool {
        let inner = self.inner.lock();
        match &inner.state {
            RttState::AwaitingPong { sent_at, .. } => {
                inner.keep_alive_ping && sent_at.elapsed() > timeout
            }
            RttState::Waiting { .. } => false,
        }
    }

    pub(crate) fn handle_pong(&mut self, received_id: u32) -> Action {        let inner = &mut self.inner.lock();

        let (sent_at, expected_id) = match inner.state {
            RttState::Waiting { .. } => {
                log::error!("received unexpected pong {received_id}");
                return Action::Terminate(Frame::protocol_error());
            }
            RttState::AwaitingPong { sent_at, id } => (sent_at, id),
        };

        if received_id != expected_id {
            log::error!("received pong with {received_id} but expected {expected_id}");
            return Action::Terminate(Frame::protocol_error());
        }

        let rtt = sent_at.elapsed();
        inner.rtt = Some(rtt);
        inner.keep_alive_ping = false;
        log::debug!("received pong {received_id}, estimated round-trip-time {rtt:?}");

        inner.state = RttState::Waiting {
            next: Instant::now() + PING_INTERVAL,
        };

        Action::None
    }

    pub(crate) fn get(&self) -> Option<Duration> {
        self.inner.lock().rtt
    }
}

#[cfg(test)]
impl quickcheck::Arbitrary for Rtt {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RttInner::arbitrary(g))),
            next_id: Arc::new(AtomicU32::new(0)),
        }
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
struct RttInner {
    state: RttState,
    rtt: Option<Duration>,
    /// Whether the outstanding ping was sent by the idle keep-alive. Only
    /// those close the connection on a missed PONG.
    keep_alive_ping: bool,
}

#[cfg(test)]
impl quickcheck::Arbitrary for RttInner {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        Self {
            state: RttState::arbitrary(g),
            rtt: if bool::arbitrary(g) {
                Some(Duration::arbitrary(g))
            } else {
                None
            },
            keep_alive_ping: bool::arbitrary(g),
        }
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
enum RttState {
    AwaitingPong { sent_at: Instant, id: u32 },
    Waiting { next: Instant },
}

#[cfg(test)]
impl quickcheck::Arbitrary for RttState {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        if bool::arbitrary(g) {
            RttState::AwaitingPong {
                sent_at: Instant::now(),
                id: u32::arbitrary(g),
            }
        } else {
            RttState::Waiting {
                next: Instant::now(),
            }
        }
    }
}
