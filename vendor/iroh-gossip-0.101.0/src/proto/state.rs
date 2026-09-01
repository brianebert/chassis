//! The protocol state of the `iroh-gossip` protocol.

use std::collections::{hash_map, HashMap, HashSet};

use n0_future::time::{Duration, Instant};
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};
use tracing::trace;

use crate::{
    metrics::Metrics,
    proto::{
        topic::{self, Command},
        util::idbytes_impls,
        Config, PeerData, PeerIdentity, MIN_MAX_MESSAGE_SIZE,
    },
};

/// The identifier for a topic
#[derive(Clone, Copy, Eq, PartialEq, Hash, Serialize, Ord, PartialOrd, Deserialize)]
pub struct TopicId([u8; 32]);
idbytes_impls!(TopicId, "TopicId");

impl TopicId {
    /// Convert to a hex string limited to the first 5 bytes for a friendly string
    /// representation of the key.
    pub fn fmt_short(&self) -> String {
        data_encoding::HEXLOWER.encode(&self.as_bytes()[..5])
    }
}

/// Protocol wire message
///
/// This is the wire frame of the `iroh-gossip` protocol.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message<PI> {
    pub(crate) topic: TopicId,
    pub(crate) message: topic::Message<PI>,
}

impl<PI> Message<PI> {
    /// Get the kind of this message
    pub fn kind(&self) -> MessageKind {
        self.message.kind()
    }
}

impl<PI: Serialize> Message<PI> {
    pub(crate) fn postcard_header_size() -> usize {
        // We create a message that has no payload (gossip::Message::Prune), calculate the encoded size,
        // and subtract 1 for the discriminator of the inner gossip::Message enum.
        let m = Self {
            topic: TopicId(Default::default()),
            message: topic::Message::<PI>::Gossip(super::plumtree::Message::Prune),
        };
        postcard::experimental::serialized_size(&m).unwrap() - 1
    }
}

/// Whether this is a control or data message
#[derive(Debug)]
pub enum MessageKind {
    /// A data message.
    Data,
    /// A control message.
    Control,
}

impl<PI: Serialize> Message<PI> {
    /// Get the encoded size of this message
    pub fn size(&self) -> postcard::Result<usize> {
        postcard::experimental::serialized_size(&self)
    }
}

/// A timer to be registered into the runtime
///
/// As the implementation of the protocol is an IO-less state machine, registering timers does not
/// happen within the protocol implementation. Instead, these `Timer` structs are emitted as
/// [`OutEvent`]s. The implementer must register the timer in its runtime to be emitted on the specified [`Instant`],
/// and once triggered inject an [`InEvent::TimerExpired`] into the protocol state.
#[derive(Clone, Debug)]
pub struct Timer<PI> {
    topic: TopicId,
    timer: topic::Timer<PI>,
}

/// Input event to the protocol state.
#[derive(Clone, Debug)]
pub enum InEvent<PI> {
    /// Message received from the network.
    RecvMessage(PI, Message<PI>),
    /// Execute a command from the application.
    Command(TopicId, Command<PI>),
    /// Trigger a previously scheduled timer.
    TimerExpired(Timer<PI>),
    /// Peer disconnected on the network level.
    PeerDisconnected(PI),
    /// Update the opaque peer data about yourself.
    UpdatePeerData(PeerData),
}

/// Output event from the protocol state.
#[derive(Debug, Clone)]
pub enum OutEvent<PI> {
    /// Send a message on the network
    SendMessage(PI, Message<PI>),
    /// Emit an event to the application.
    EmitEvent(TopicId, topic::Event<PI>),
    /// Schedule a timer. The runtime is responsible for sending an [InEvent::TimerExpired]
    /// after the duration.
    ScheduleTimer(Duration, Timer<PI>),
    /// Close the connection to a peer on the network level.
    DisconnectPeer(PI),
    /// Updated peer data
    PeerData(PI, PeerData),
}

type ConnsMap<PI> = HashMap<PI, HashSet<TopicId>>;
type Outbox<PI> = Vec<OutEvent<PI>>;

enum InEventMapped<PI> {
    All(topic::InEvent<PI>),
    TopicEvent(TopicId, topic::InEvent<PI>),
}

impl<PI> From<InEvent<PI>> for InEventMapped<PI> {
    fn from(event: InEvent<PI>) -> InEventMapped<PI> {
        match event {
            InEvent::RecvMessage(from, Message { topic, message }) => {
                Self::TopicEvent(topic, topic::InEvent::RecvMessage(from, message))
            }
            InEvent::Command(topic, command) => {
                Self::TopicEvent(topic, topic::InEvent::Command(command))
            }
            InEvent::TimerExpired(Timer { topic, timer }) => {
                Self::TopicEvent(topic, topic::InEvent::TimerExpired(timer))
            }
            InEvent::PeerDisconnected(peer) => Self::All(topic::InEvent::PeerDisconnected(peer)),
            InEvent::UpdatePeerData(data) => Self::All(topic::InEvent::UpdatePeerData(data)),
        }
    }
}

/// The state of the `iroh-gossip` protocol.
///
/// The implementation works as an IO-less state machine. The implementer injects events through
/// [`Self::handle`], which returns an iterator of [`OutEvent`]s to be processed.
///
/// This struct contains a map of [`topic::State`] for each topic that was joined. It mostly acts as
/// a forwarder of [`InEvent`]s to matching topic state. Each topic's state is completely
/// independent; thus the actual protocol logic lives with [`topic::State`].
#[derive(Debug)]
pub struct State<PI, R> {
    me: PI,
    me_data: PeerData,
    config: Config,
    rng: R,
    states: HashMap<TopicId, topic::State<PI, R>>,
    outbox: Outbox<PI>,
    peer_topics: ConnsMap<PI>,
}

impl<PI: PeerIdentity, R: Rng + SeedableRng> State<PI, R> {
    /// Create a new protocol state instance.
    ///
    /// `me` is the [`PeerIdentity`] of the local node, `peer_data` is the initial [`PeerData`]
    /// (which can be updated over time).
    /// For the protocol to perform as recommended in the papers, the [`Config`] should be
    /// identical for all nodes in the network.
    ///
    /// ## Panics
    ///
    /// Panics if [`Config::max_message_size`] is below [`MIN_MAX_MESSAGE_SIZE`].
    pub fn new(me: PI, me_data: PeerData, config: Config, rng: R) -> Self {
        assert!(
            config.max_message_size >= MIN_MAX_MESSAGE_SIZE,
            "max_message_size must be at least {MIN_MAX_MESSAGE_SIZE}"
        );
        Self {
            me,
            me_data,
            config,
            rng,
            states: Default::default(),
            outbox: Default::default(),
            peer_topics: Default::default(),
        }
    }

    /// Get a reference to the node's [`PeerIdentity`]
    pub fn me(&self) -> &PI {
        &self.me
    }

    /// Get a reference to the protocol state for a topic.
    pub fn state(&self, topic: &TopicId) -> Option<&topic::State<PI, R>> {
        self.states.get(topic)
    }

    /// Resets the tracked stats for a topic.
    pub fn reset_stats(&mut self, topic: &TopicId) {
        if let Some(state) = self.states.get_mut(topic) {
            state.reset_stats();
        }
    }

    /// Get an iterator of all joined topics.
    pub fn topics(&self) -> impl Iterator<Item = &TopicId> {
        self.states.keys()
    }

    /// Get an iterator for the states of all joined topics.
    pub fn states(&self) -> impl Iterator<Item = (&TopicId, &topic::State<PI, R>)> {
        self.states.iter()
    }

    /// Check if a topic has any active (connected) peers.
    pub fn has_active_peers(&self, topic: &TopicId) -> bool {
        self.state(topic)
            .map(|s| s.has_active_peers())
            .unwrap_or(false)
    }

    /// Returns the maximum message size configured in the gossip protocol.
    pub fn max_message_size(&self) -> usize {
        self.config.max_message_size
    }

    /// Handle an [`InEvent`]
    ///
    /// This returns an iterator of [`OutEvent`]s that must be processed.
    pub fn handle(
        &mut self,
        event: InEvent<PI>,
        now: Instant,
        metrics: Option<&Metrics>,
    ) -> impl Iterator<Item = OutEvent<PI>> + '_ + use<'_, PI, R> {
        trace!("in : {event:?}");
        if let Some(metrics) = &metrics {
            track_in_event(&event, metrics);
        }

        let event: InEventMapped<PI> = event.into();

        match event {
            InEventMapped::TopicEvent(topic, event) => {
                // when receiving a join command, initialize state if it doesn't exist
                if matches!(&event, topic::InEvent::Command(Command::Join(_peers))) {
                    if let hash_map::Entry::Vacant(e) = self.states.entry(topic) {
                        e.insert(topic::State::with_rng(
                            self.me,
                            Some(self.me_data.clone()),
                            self.config.clone(),
                            R::from_rng(&mut self.rng),
                        ));
                    }
                }

                // when receiving a quit command, note this and drop the topic state after
                // processing this last event
                let quit = matches!(event, topic::InEvent::Command(Command::Quit));

                // pass the event to the state handler
                if let Some(state) = self.states.get_mut(&topic) {
                    // when receiving messages, update our conn map to take note that this topic state may want
                    // to keep this connection
                    if let topic::InEvent::RecvMessage(from, _message) = &event {
                        self.peer_topics.entry(*from).or_default().insert(topic);
                    }
                    let out = state.handle(event, now);
                    for event in out {
                        handle_out_event(topic, event, &mut self.peer_topics, &mut self.outbox);
                    }
                }

                if quit {
                    self.states.remove(&topic);
                }
            }
            // when a peer disconnected on the network level, forward event to all states
            InEventMapped::All(event) => {
                if let topic::InEvent::UpdatePeerData(data) = &event {
                    self.me_data = data.clone();
                }
                for (topic, state) in self.states.iter_mut() {
                    let out = state.handle(event.clone(), now);
                    for event in out {
                        handle_out_event(*topic, event, &mut self.peer_topics, &mut self.outbox);
                    }
                }
            }
        }

        // track metrics
        if let Some(metrics) = &metrics {
            track_out_events(&self.outbox, metrics);
        }

        self.outbox.drain(..)
    }
}

fn handle_out_event<PI: PeerIdentity>(
    topic: TopicId,
    event: topic::OutEvent<PI>,
    conns: &mut ConnsMap<PI>,
    outbox: &mut Outbox<PI>,
) {
    trace!("out: {event:?}");
    match event {
        topic::OutEvent::SendMessage(to, message) => {
            // chassis patch: register this topic as caring about `to` the
            // moment we send them anything, not only once they reply.
            // `conns` previously updated only on RecvMessage (see the
            // InEventMapped::TopicEvent branch above), which left every
            // peer we'd only ever dialed - never heard back from -
            // unregistered here. The very next DisconnectPeer for that
            // peer on this topic (e.g. the dial failing) would then find
            // no entry for it, assume some other topic must still want
            // it, and silently drop the disconnect instead of forwarding
            // it to net.rs. net.rs's own per-peer queue is only cleared
            // on a forwarded DisconnectPeer, so that peer's redial gate
            // (`if queue.is_empty() { queue_dial(...) }`) then stays
            // permanently blocked - confirmed in production logs as a
            // peer's queue going silently dead after its second
            // consecutive disconnect (its first one succeeded only
            // because an earlier RecvMessage had, coincidentally,
            // already registered it).
            conns.entry(to).or_default().insert(topic);
            outbox.push(OutEvent::SendMessage(to, Message { topic, message }))
        }
        topic::OutEvent::EmitEvent(event) => outbox.push(OutEvent::EmitEvent(topic, event)),
        topic::OutEvent::ScheduleTimer(delay, timer) => {
            outbox.push(OutEvent::ScheduleTimer(delay, Timer { topic, timer }))
        }
        topic::OutEvent::DisconnectPeer(peer) => {
            // chassis patch: `list.remove(&topic) || list.is_empty()` used
            // `remove`'s return value (whether *this* topic was present)
            // as part of the "no topics left" check - `||` short-circuits
            // to true whenever this topic was found, even if other topics
            // remain in the set afterward. That tears down a connection
            // still wanted by a sibling topic. The only thing that should
            // matter is the set's state *after* removing this topic.
            let empty = conns
                .get_mut(&peer)
                .map(|list| {
                    list.remove(&topic);
                    list.is_empty()
                })
                .unwrap_or(false);
            if empty {
                conns.remove(&peer);
                outbox.push(OutEvent::DisconnectPeer(peer));
            }
        }
        topic::OutEvent::PeerData(peer, data) => outbox.push(OutEvent::PeerData(peer, data)),
    }
}

fn track_out_events<PI: Serialize>(events: &[OutEvent<PI>], metrics: &Metrics) {
    for event in events {
        match event {
            OutEvent::SendMessage(_to, message) => match message.kind() {
                MessageKind::Data => {
                    metrics.msgs_data_sent.inc();
                    metrics
                        .msgs_data_sent_size
                        .inc_by(message.size().unwrap_or(0) as u64);
                }
                MessageKind::Control => {
                    metrics.msgs_ctrl_sent.inc();
                    metrics
                        .msgs_ctrl_sent_size
                        .inc_by(message.size().unwrap_or(0) as u64);
                }
            },
            OutEvent::EmitEvent(_topic, event) => match event {
                super::Event::NeighborUp(_peer) => {
                    metrics.neighbor_up.inc();
                }
                super::Event::NeighborDown(_peer) => {
                    metrics.neighbor_down.inc();
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn track_in_event<PI: Serialize>(event: &InEvent<PI>, metrics: &Metrics) {
    if let InEvent::RecvMessage(_from, message) = event {
        match message.kind() {
            MessageKind::Data => {
                metrics.msgs_data_recv.inc();
                metrics
                    .msgs_data_recv_size
                    .inc_by(message.size().unwrap_or(0) as u64);
            }
            MessageKind::Control => {
                metrics.msgs_ctrl_recv.inc();
                metrics
                    .msgs_ctrl_recv_size
                    .inc_by(message.size().unwrap_or(0) as u64);
            }
        }
    }
}

#[cfg(test)]
mod chassis_patch_tests {
    use rand::SeedableRng;

    use super::*;

    // Regression test for a real incident (2026-08-30/31, chassis project):
    // a peer we only ever dialed - never received a single message from -
    // had its DisconnectPeer silently dropped at this multi-topic
    // forwarding layer, because `conns` (`peer_topics`) was populated only
    // by RecvMessage. `handle_connection_closed` (see the chassis patch in
    // hyparview.rs) correctly emits a per-topic DisconnectPeer even for a
    // peer that never reached the active view - but that signal died right
    // here, before ever reaching net.rs, because `conns.get_mut(&peer)`
    // found no entry for a peer this topic had only sent to. net.rs's own
    // per-peer PeerState::Pending queue is only cleared by a *forwarded*
    // DisconnectPeer, so the redial gate stayed permanently blocked.
    // Confirmed in production logs across three real sidecars: each peer's
    // first post-incident disconnect worked (an earlier RecvMessage had,
    // coincidentally, already registered it), and every disconnect after
    // that was silently swallowed for the rest of the process's life. See
    // vendor/README-patch.md in the chassis repo for the full trace.
    #[test]
    fn send_only_peer_disconnect_reaches_transport_layer() {
        let rng = rand::rngs::StdRng::seed_from_u64(1);
        let mut state: State<u64, _> = State::new(0u64, PeerData::default(), Config::default(), rng);
        let topic = TopicId::from_bytes([1u8; 32]);
        let now = Instant::now();

        // Ask to join peer 1 on this topic - mirrors net.rs's join_peers
        // issuing a fresh dial in response to an application-level
        // join_peers/rejoin request. This sends peer 1 a Join message, but
        // peer 1 never replies with anything - the dial fails before any
        // RecvMessage ever arrives from it.
        let out: Vec<_> = state
            .handle(
                InEvent::Command(topic, Command::Join(vec![1u64])),
                now,
                None,
            )
            .collect();
        assert!(
            out.iter()
                .any(|e| matches!(e, OutEvent::SendMessage(peer, _) if *peer == 1u64)),
            "expected a Join message sent to peer 1"
        );

        // The dial fails - mirrors net.rs's dialer-failure branch feeding
        // PeerDisconnected back into the state machine. Peer 1 never sent
        // us anything, so `conns` has never been told this topic uses it.
        let out: Vec<_> = state
            .handle(InEvent::PeerDisconnected(1u64), now, None)
            .collect();

        assert!(
            out.iter()
                .any(|e| matches!(e, OutEvent::DisconnectPeer(peer) if *peer == 1u64)),
            "a peer we only ever sent messages to (never received a reply \
             from) must still have its DisconnectPeer forwarded to the \
             transport layer - without this, net.rs's PeerState::Pending \
             queue for that peer is never cleared and no future join/redial \
             attempt can ever succeed again."
        );
    }

    // Regression test for the second bug found alongside the one above:
    // the "is this peer still needed by another topic" check used
    // `list.remove(&topic) || list.is_empty()`, which short-circuits to
    // true whenever *this* topic was present in the set, even if other
    // topics remain in it afterward - tearing down a connection a sibling
    // topic still wants. The check must depend only on the set's state
    // after removing this topic.
    #[test]
    fn shared_peer_disconnect_on_one_topic_keeps_connection_for_sibling_topic() {
        let topic_a = TopicId::from_bytes([1u8; 32]);
        let topic_b = TopicId::from_bytes([2u8; 32]);

        // Peer 1 is registered as used by both topics, exactly as the
        // SendMessage fix above would have left `conns` after each topic
        // sent it something.
        let mut conns: ConnsMap<u64> = HashMap::new();
        conns.insert(1u64, [topic_a, topic_b].into_iter().collect());
        let mut outbox: Outbox<u64> = Vec::new();

        // Topic A alone decides to disconnect peer 1 - topic B still uses it.
        handle_out_event(
            topic_a,
            topic::OutEvent::DisconnectPeer(1u64),
            &mut conns,
            &mut outbox,
        );

        assert!(
            !outbox
                .iter()
                .any(|e| matches!(e, OutEvent::DisconnectPeer(peer) if *peer == 1u64)),
            "topic A disconnecting peer 1 must not tear down the shared \
             connection while topic B still uses it"
        );
        assert!(
            conns
                .get(&1u64)
                .map(|topics| topics.contains(&topic_b))
                .unwrap_or(false),
            "topic B's registration for peer 1 must survive topic A's own disconnect"
        );
    }
}
