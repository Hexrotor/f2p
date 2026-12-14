// Copyright 2021 Protocol Labs.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the "Software"),
// to deal in the Software without restriction, including without limitation
// the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    task::{Context, Poll},
    time::Duration,
};

use futures::FutureExt;
use futures_timer::Delay;
use libp2p_core::Multiaddr;
use libp2p_identity::PeerId;
use libp2p_request_response::{self as request_response, OutboundFailure, OutboundRequestId};
use libp2p_swarm::{ConnectionId, ListenAddresses, ToSwarm};
use rand::seq::IndexedRandom;
use web_time::Instant;

use super::{
    Action, AutoNatCodec, Config, DialRequest, DialResponse, Event, HandleInnerEvent, NatStatus,
    ProbeId,
};
use crate::ResponseError;

/// Outbound probe failed or was aborted.
#[derive(Debug)]
pub enum OutboundProbeError {
    /// Probe was aborted because no server is known, or all servers
    /// are throttled through [`Config::throttle_server_period`].
    NoServer,
    ///  Probe was aborted because the local peer has no listening or
    /// external addresses.
    NoAddresses,
    /// Sending the dial-back request or receiving a response failed.
    OutboundRequest(OutboundFailure),
    /// The server refused or failed to dial us.
    Response(ResponseError),
}

#[derive(Debug)]
pub enum OutboundProbeEvent {
    /// A dial-back request was sent to a remote peer.
    Request {
        probe_id: ProbeId,
        /// Peer to which the request is sent.
        peer: PeerId,
    },
    /// The remote successfully dialed one of our addresses.
    Response {
        probe_id: ProbeId,
        /// Id of the peer that sent the response.
        peer: PeerId,
        /// The address at which the remote succeeded to dial us.
        address: Multiaddr,
    },
    /// The outbound request failed, was rejected, or the remote could dial
    /// none of our addresses.
    Error {
        probe_id: ProbeId,
        /// Id of the peer used for the probe.
        /// `None` if the probe was aborted due to no addresses or no qualified server.
        peer: Option<PeerId>,
        error: OutboundProbeError,
    },
}

/// View over [`super::Behaviour`] in a client role.
pub(crate) struct AsClient<'a> {
    pub(crate) inner: &'a mut request_response::Behaviour<AutoNatCodec>,
    pub(crate) local_peer_id: PeerId,
    pub(crate) config: &'a Config,
    pub(crate) connected: &'a HashMap<PeerId, HashMap<ConnectionId, Option<Multiaddr>>>,
    pub(crate) probe_id: &'a mut ProbeId,
    pub(crate) servers: &'a HashSet<PeerId>,
    pub(crate) throttled_servers: &'a mut Vec<(PeerId, Instant)>,
    pub(crate) nat_status: &'a mut NatStatus,
    pub(crate) confidence: &'a mut usize,
    pub(crate) ongoing_outbound: &'a mut HashMap<OutboundRequestId, ProbeId>,
    pub(crate) last_probe: &'a mut Option<Instant>,
    pub(crate) schedule_probe: &'a mut Delay,
    pub(crate) listen_addresses: &'a ListenAddresses,
    pub(crate) other_candidates: &'a HashSet<Multiaddr>,
}

impl HandleInnerEvent for AsClient<'_> {
    fn handle_event(
        &mut self,
        event: request_response::Event<DialRequest, DialResponse>,
    ) -> VecDeque<Action> {
        match event {
            request_response::Event::Message {
                peer,
                message:
                    request_response::Message::Response {
                        request_id,
                        response,
                    },
                ..
            } => {
                tracing::debug!(?response, "Outbound dial-back request returned response");

                let probe_id = self
                    .ongoing_outbound
                    .remove(&request_id)
                    .expect("OutboundRequestId exists.");

                let event = match response.result.clone() {
                    Ok(address) => OutboundProbeEvent::Response {
                        probe_id,
                        peer,
                        address,
                    },
                    Err(e) => OutboundProbeEvent::Error {
                        probe_id,
                        peer: Some(peer),
                        error: OutboundProbeError::Response(e),
                    },
                };

                let mut actions = VecDeque::with_capacity(3);

                actions.push_back(ToSwarm::GenerateEvent(Event::OutboundProbe(event)));

                // A refused dial is not recorded as an observation; it only
                // schedules a retry. A server that rate-limited us says
                // nothing about our reachability, so it must not erode the
                // confidence that gates the service.
                if matches!(response.result, Err(ResponseError::DialRefused)) {
                    self.schedule_next_probe(self.config.retry_interval);
                } else if let Some(old) = self.handle_reported_status(response.result.clone().into())
                {
                    actions.push_back(ToSwarm::GenerateEvent(Event::StatusChanged {
                        old,
                        new: self.nat_status.clone(),
                    }));
                }

                if let Ok(address) = response.result {
                    actions.push_back(ToSwarm::ExternalAddrConfirmed(address));
                }

                actions
            }
            request_response::Event::OutboundFailure {
                peer,
                error,
                request_id,
                ..
            } => {
                tracing::debug!(
                    %peer,
                    "Outbound Failure {} when on dial-back request to peer.",
                    error,
                );
                let probe_id = self
                    .ongoing_outbound
                    .remove(&request_id)
                    .unwrap_or_else(|| self.probe_id.next());

                self.schedule_probe.reset(Duration::ZERO);

                VecDeque::from([ToSwarm::GenerateEvent(Event::OutboundProbe(
                    OutboundProbeEvent::Error {
                        probe_id,
                        peer: Some(peer),
                        error: OutboundProbeError::OutboundRequest(error),
                    },
                ))])
            }
            _ => VecDeque::default(),
        }
    }
}

impl AsClient<'_> {
    pub(crate) fn poll_auto_probe(&mut self, cx: &mut Context<'_>) -> Poll<OutboundProbeEvent> {
        match self.schedule_probe.poll_unpin(cx) {
            Poll::Ready(()) => {
                self.schedule_probe.reset(self.config.retry_interval);

                let addresses = self
                    .other_candidates
                    .iter()
                    .chain(self.listen_addresses.iter())
                    .cloned()
                    .collect();

                let probe_id = self.probe_id.next();
                let event = match self.do_probe(probe_id, addresses) {
                    Ok(peer) => OutboundProbeEvent::Request { probe_id, peer },
                    // When there is no peer available to probe, no
                    // observation is recorded: a probe that never happened is
                    // not evidence about our reachability.
                    Err(error) => OutboundProbeEvent::Error {
                        probe_id,
                        peer: None,
                        error,
                    },
                };
                Poll::Ready(event)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    // An inbound connection can indicate that we are public; adjust the delay to the next probe.
    pub(crate) fn on_inbound_connection(&mut self) {
        if *self.confidence == self.config.confidence_max {
            if self.nat_status.is_public() {
                self.schedule_next_probe(self.config.refresh_interval * 2);
            } else {
                self.schedule_next_probe(self.config.refresh_interval / 5);
            }
        }
    }

    pub(crate) fn on_new_address(&mut self) {
        if !self.nat_status.is_public() {
            // New address could be publicly reachable, trigger retry.
            if *self.confidence > 0 {
                *self.confidence -= 1;
            }
            self.schedule_next_probe(self.config.retry_interval);
        }
    }

    pub(crate) fn on_expired_address(&mut self, addr: &Multiaddr) {
        if let NatStatus::Public(public_address) = self.nat_status
            && public_address == addr
        {
            *self.confidence = 0;
            *self.nat_status = NatStatus::Unknown;
            self.schedule_next_probe(Duration::ZERO);
        }
    }

    // Select a random server for the probe.
    fn random_server(&mut self) -> Option<PeerId> {
        // Update list of throttled servers.
        let i = self.throttled_servers.partition_point(|(_, time)| {
            *time + self.config.throttle_server_period < Instant::now()
        });
        self.throttled_servers.drain(..i);

        let mut servers: Vec<&PeerId> = self.servers.iter().collect();

        if self.config.use_connected {
            servers.extend(self.connected.iter().filter_map(|(id, addrs)| {
                // Filter servers for which no qualified address is known.
                // This is the case if the connection is relayed or the address is
                // not global (in case of Config::only_global_ips).
                addrs.values().any(|a| a.is_some()).then_some(id)
            }));
        }

        servers.retain(|s| !self.throttled_servers.iter().any(|(id, _)| s == &id));

        servers.choose(&mut rand::rng()).map(|&&p| p)
    }

    // Send a dial-request to a randomly selected server.
    // Returns the server that is used in this probe.
    // `Err` if there are no qualified servers or no addresses.
    fn do_probe(
        &mut self,
        probe_id: ProbeId,
        addresses: Vec<Multiaddr>,
    ) -> Result<PeerId, OutboundProbeError> {
        let _ = self.last_probe.insert(Instant::now());
        if addresses.is_empty() {
            tracing::debug!("Outbound dial-back request aborted: No dial-back addresses");
            return Err(OutboundProbeError::NoAddresses);
        }

        let server = self.random_server().ok_or(OutboundProbeError::NoServer)?;

        let request_id = self.inner.send_request(
            &server,
            DialRequest {
                peer_id: self.local_peer_id,
                addresses,
            },
        );
        self.throttled_servers.push((server, Instant::now()));
        tracing::debug!(peer=%server, "Send dial-back request to peer");
        self.ongoing_outbound.insert(request_id, probe_id);
        Ok(server)
    }

    // Set the delay to the next probe based on the time of our last probe
    // and the specified delay.
    fn schedule_next_probe(&mut self, delay: Duration) {
        let Some(last_probe_instant) = self.last_probe else {
            return;
        };
        let schedule_next = *last_probe_instant + delay;
        self.schedule_probe
            .reset(schedule_next.saturating_duration_since(Instant::now()));
    }

    // Adapt current confidence and NAT status to the status reported by the latest probe.
    // Return the old status if it flipped.
    fn handle_reported_status(&mut self, reported_status: NatStatus) -> Option<NatStatus> {
        self.schedule_next_probe(self.config.retry_interval);
        let flipped = record_observation(
            self.nat_status,
            self.confidence,
            reported_status,
            self.config.confidence_max,
        );
        // Delay with the (usually longer) refresh interval once the status is
        // settled, i.e. confidence reached its maximum.
        if flipped.is_none() && *self.confidence >= self.config.confidence_max {
            self.schedule_next_probe(self.config.refresh_interval);
        }
        flipped
    }
}

/// Updates the NAT status and confidence from a single observation and
/// returns the previous status when the status flipped.
///
/// The three observations are intentionally asymmetric:
///
/// * `Public` flips **immediately**, ignoring confidence;
/// * `Private` erodes confidence first and flips at zero;
/// * `Unknown` also erodes confidence and flips at zero; a flip to `Unknown`
///   enables the service.
pub(crate) fn record_observation(
    nat_status: &mut NatStatus,
    confidence: &mut usize,
    reported_status: NatStatus,
    confidence_max: usize,
) -> Option<NatStatus> {
    let old_status = nat_status.clone();

    if reported_status.is_public() {
        if !nat_status.is_public() {
            // A change to Public flips regardless of confidence.
            *confidence = 0;
            *nat_status = reported_status;
            return Some(old_status);
        }
        // Same status, possibly a different public address: count the
        // confirmation and adopt the address.
        if *confidence < confidence_max {
            *confidence += 1;
        }
        *nat_status = reported_status;
        return None;
    }

    if matches!(reported_status, NatStatus::Private) {
        if !matches!(nat_status, NatStatus::Private) {
            if *confidence > 0 {
                // Don't flip to private immediately; erode confidence first.
                *confidence -= 1;
                return None;
            }
            *confidence = 0;
            *nat_status = NatStatus::Private;
            return Some(old_status);
        }
        // Already private: count the confirmation.
        if *confidence < confidence_max {
            *confidence += 1;
        }
        *nat_status = NatStatus::Private;
        return None;
    }

    // Unknown: don't flip immediately; erode confidence first.
    if *confidence > 0 {
        *confidence -= 1;
        return None;
    }
    if !matches!(nat_status, NatStatus::Unknown) {
        *nat_status = NatStatus::Unknown;
        return Some(old_status);
    }
    None
}

impl From<Result<Multiaddr, ResponseError>> for NatStatus {
    fn from(result: Result<Multiaddr, ResponseError>) -> Self {
        match result {
            Ok(addr) => NatStatus::Public(addr),
            Err(ResponseError::DialError) => NatStatus::Private,
            _ => NatStatus::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(s: &str) -> Multiaddr {
        s.parse().unwrap()
    }

    /// Replays the observation-state transition sequence through
    /// [`record_observation`].
    #[test]
    fn record_observation_matches_expected() {
        const MAX: usize = 3;
        // Confidence starts at 0 and status is Unknown.
        let mut status = NatStatus::Unknown;
        let mut confidence = 0usize;

        // A single recording leaves confidence at 0 and transitions to
        // Private quickly.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Private, MAX),
            Some(NatStatus::Unknown)
        );
        assert!(matches!(status, NatStatus::Private));
        assert_eq!(confidence, 0);

        // Stronger public confidence should be harder to undo: the first
        // Public ignores confidence and flips immediately.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Public(addr("/ip4/1.2.3.4/tcp/1")), MAX),
            Some(NatStatus::Private)
        );
        assert!(status.is_public());
        assert_eq!(confidence, 0);
        // Two more confirmations raise it to max.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Public(addr("/ip4/1.2.3.4/tcp/1")), MAX),
            None
        );
        assert_eq!(confidence, 1);
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Public(addr("/ip4/1.2.3.4/tcp/1")), MAX),
            None
        );
        assert_eq!(confidence, 2);

        // A single Private observation only erodes confidence.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Private, MAX),
            None
        );
        assert!(status.is_public());
        assert_eq!(confidence, 1);

        // Unknown erodes confidence too.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Unknown, MAX),
            None
        );
        assert_eq!(confidence, 0);
        assert!(status.is_public());

        // With confidence at zero the next Unknown flips and enables the
        // service.
        assert_eq!(
            record_observation(&mut status, &mut confidence, NatStatus::Unknown, MAX),
            Some(NatStatus::Public(addr("/ip4/1.2.3.4/tcp/1")))
        );
        assert!(matches!(status, NatStatus::Unknown));
    }

    #[test]
    fn public_flip_ignores_confidence() {
        // Switching to public is aggressive and ignores confidence: full
        // confidence in Private does not stop it.
        let mut status = NatStatus::Private;
        let mut confidence = 3usize;
        let public = NatStatus::Public(addr("/ip4/5.6.7.8/tcp/9"));
        assert_eq!(
            record_observation(&mut status, &mut confidence, public.clone(), 3),
            Some(NatStatus::Private)
        );
        assert_eq!(status, public);
        assert_eq!(confidence, 0, "confidence drops to 0 on a flip");
    }

    #[test]
    fn same_public_address_does_not_report_a_flip() {
        // A different public address updates the status without emitting an
        // event.
        let old = NatStatus::Public(addr("/ip4/1.1.1.1/tcp/1"));
        let mut status = old.clone();
        let mut confidence = 0usize;
        let new = NatStatus::Public(addr("/ip4/2.2.2.2/tcp/2"));
        assert_eq!(record_observation(&mut status, &mut confidence, new.clone(), 3), None);
        assert_eq!(status, new);
        assert_eq!(confidence, 1);
    }
}
