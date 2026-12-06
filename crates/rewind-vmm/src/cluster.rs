//! Many machines in one deterministic run, joined by a network.
//!
//! A cluster runs its machines on one thread, one turn at a time, in
//! conservative discrete-event order. Virtual time is the only axis that
//! machines share: step counts of two machines cannot be compared.
//!
//! Each frame takes at least the link latency `L` to arrive. So a machine
//! can run without a check until its horizon, the earliest time a peer can
//! still send it a frame. The cluster picks the machine that is furthest
//! behind and lets it run to its horizon. The order is a function of the
//! state only, and frames arrive at times that the senders' clocks give,
//! not the host, so the same inputs give the same run.
//!
//! An idle machine cannot send before it wakes. So the cluster counts the
//! time of an idle machine as the time it wakes, and when all machines are
//! idle, the next turn jumps to the earliest wake.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// One frame on the network, as a receiver gets it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    /// When the frame arrives at the receiver.
    pub arrival: u64,
    /// The index of the machine that sent it.
    pub sender: usize,
    /// The sender's count of frames before this one.
    pub seq: u64,
    /// The network segment it went on.
    pub vlan: usize,
    pub data: Vec<u8>,
}

/// A hub per network segment: each frame goes to each other port on its
/// segment. Guests drop the frames that are not for them.
///
/// A frame sent at `t` arrives at `t + latency + jitter`. The jitter is a
/// function of the seed, the sender and the sequence number, so a seed can
/// change the order of frames from different senders, as it changes
/// preemption. Frames from one sender to one receiver keep their order.
/// The receive queues have no limit: a frame never drops, so no run
/// depends on how full a queue was.
///
/// Its state, the frames in flight with it, serializes with serde, for a
/// cluster's keyframe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switch {
    latency: u64,
    jitter: u64,
    seed: u64,
    /// The machines on each segment.
    vlans: Vec<Vec<usize>>,
    /// Per receiver, the frames not delivered yet, in delivery order.
    queues: Vec<BTreeMap<(u64, usize, u64), Frame>>,
    /// Per sender, the count of frames sent.
    seq: Vec<u64>,
    /// Per sender and receiver, the arrival of the last frame.
    last: BTreeMap<(usize, usize), u64>,
}

impl Switch {
    /// A switch for `machines` machines. `latency` must be more than 0: it
    /// is the lookahead that lets a machine run alone. Each frame arrives
    /// up to `jitter` later than the latency.
    pub fn new(machines: usize, latency: u64, jitter: u64, seed: u64) -> Result<Switch> {
        if latency == 0 {
            bail!("the link latency must be more than 0");
        }
        Ok(Switch {
            latency,
            jitter,
            seed,
            vlans: Vec::new(),
            queues: vec![BTreeMap::new(); machines],
            seq: vec![0; machines],
            last: BTreeMap::new(),
        })
    }

    /// Puts `machine` on segment `vlan`.
    pub fn connect(&mut self, vlan: usize, machine: usize) {
        if self.vlans.len() <= vlan {
            self.vlans.resize(vlan + 1, Vec::new());
        }
        if !self.vlans[vlan].contains(&machine) {
            self.vlans[vlan].push(machine);
            self.vlans[vlan].sort_unstable();
        }
    }

    pub fn latency(&self) -> u64 {
        self.latency
    }

    /// Whether `other` has the same machines, segments, latency, jitter
    /// and seed, whatever frames are in flight in each.
    pub fn same_links(&self, other: &Switch) -> bool {
        self.latency == other.latency
            && self.jitter == other.jitter
            && self.seed == other.seed
            && self.vlans == other.vlans
            && self.queues.len() == other.queues.len()
    }

    /// Sends a frame from `sender` at its time `now` on segment `vlan`.
    pub fn send(&mut self, sender: usize, vlan: usize, now: u64, data: &[u8]) {
        let seq = self.seq[sender];
        self.seq[sender] += 1;
        let delay = self.latency + self.jitter_for(sender, seq);
        let receivers = self.vlans.get(vlan).map(Vec::as_slice).unwrap_or(&[]);
        for &receiver in receivers.iter().filter(|&&r| r != sender) {
            let last = self.last.entry((sender, receiver)).or_default();
            let arrival = (now + delay).max(*last);
            *last = arrival;
            self.queues[receiver].insert(
                (arrival, sender, seq),
                Frame {
                    arrival,
                    sender,
                    seq,
                    vlan,
                    data: data.to_vec(),
                },
            );
        }
    }

    fn jitter_for(&self, sender: usize, seq: u64) -> u64 {
        if self.jitter == 0 {
            return 0;
        }
        mix(self.seed ^ mix(((sender as u64) << 48) ^ seq)) % (self.jitter + 1)
    }

    /// When the next frame for `machine` arrives.
    pub fn rx_at(&self, machine: usize) -> Option<u64> {
        self.queues[machine].keys().next().map(|&(at, _, _)| at)
    }

    /// The next frame for `machine` that has arrived by `now`.
    pub fn take_due(&mut self, machine: usize, now: u64) -> Option<Frame> {
        let entry = self.queues[machine].first_entry()?;
        if entry.key().0 > now {
            return None;
        }
        Some(entry.remove())
    }

    /// Takes all the frames queued for `machine`, in delivery order.
    pub fn take_queue(&mut self, machine: usize) -> Vec<Frame> {
        std::mem::take(&mut self.queues[machine])
            .into_values()
            .collect()
    }

    /// Puts back frames that [`Switch::take_queue`] took for `machine` and
    /// that it did not deliver.
    pub fn requeue(&mut self, machine: usize, frames: impl IntoIterator<Item = Frame>) {
        for frame in frames {
            self.queues[machine].insert((frame.arrival, frame.sender, frame.seq), frame);
        }
    }

    /// Drops the frames queued for `machine`, for a machine that stopped.
    pub fn drop_queue(&mut self, machine: usize) {
        self.queues[machine].clear();
    }
}

/// splitmix64, as in the schedule.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The view of the switch that a machine gets for its turn.
#[derive(Debug)]
pub struct Port<'a> {
    switch: &'a mut Switch,
    index: usize,
}

impl Port<'_> {
    pub fn index(&self) -> usize {
        self.index
    }

    /// When the next frame for this machine arrives.
    pub fn rx_at(&self) -> Option<u64> {
        self.switch.rx_at(self.index)
    }

    /// The next frame that has arrived by `now`.
    pub fn take_due(&mut self, now: u64) -> Option<Frame> {
        self.switch.take_due(self.index, now)
    }

    pub fn send(&mut self, vlan: usize, now: u64, data: &[u8]) {
        self.switch.send(self.index, vlan, now, data);
    }

    /// Takes all the frames queued for this machine.
    pub fn take_queue(&mut self) -> Vec<Frame> {
        self.switch.take_queue(self.index)
    }

    /// Puts back the frames that this machine did not take.
    pub fn requeue(&mut self, frames: impl IntoIterator<Item = Frame>) {
        self.switch.requeue(self.index, frames);
    }

    /// Drops the frames queued for this machine.
    pub fn drop_queue(&mut self) {
        self.switch.drop_queue(self.index);
    }
}

/// How a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    /// The machine is at its horizon and can run on.
    Busy,
    /// The machine is idle at its horizon and wakes at its timer, if one
    /// is armed, or when a frame arrives.
    Idle { deadline: Option<u64> },
    /// The machine stopped for good.
    Stopped,
}

/// A machine as the cluster sees it.
pub trait Node {
    /// The machine's virtual time.
    fn now(&self) -> u64;

    /// Runs the machine until its time reaches `horizon` or it stops.
    /// The machine takes its frames from the port as they arrive and
    /// sends its frames to it.
    ///
    /// The last step of a turn can end past `horizon`: a step is one guest
    /// exit, and time moves in steps. A frame can thus arrive at a time
    /// that the machine has passed. The machine takes it at its next step.
    /// This is deterministic, and the delay is at most one step.
    fn turn(&mut self, horizon: u64, port: &mut Port) -> Result<Turn>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum State {
    Busy,
    Idle { deadline: Option<u64> },
    Stopped,
}

/// How a call to `Cluster::run` ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// Each machine stopped.
    Stopped,
    /// Each machine that has not stopped is idle, with no timer armed and
    /// no frame queued: nothing can wake any of them.
    Stalled,
    /// The limit of turns was reached.
    Paused,
}

/// Machines and the switch between them.
#[derive(Debug)]
pub struct Cluster<N> {
    pub nodes: Vec<N>,
    pub switch: Switch,
    states: Vec<State>,
    /// The count of turns so far, a key for the cluster's state that all
    /// machines share.
    pub turns: u64,
}

/// A cluster between turns, without its machines: the switch with the
/// frames in flight, how the cluster sees each machine, and the count of
/// turns. Between turns, each frame that no guest has is in the switch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterState {
    pub turns: u64,
    pub switch: Switch,
    states: Vec<State>,
}

impl<N: Node> Cluster<N> {
    pub fn new(nodes: Vec<N>, switch: Switch) -> Cluster<N> {
        let states = vec![State::Busy; nodes.len()];
        Cluster {
            nodes,
            switch,
            states,
            turns: 0,
        }
    }

    /// The cluster's state without its machines. Call it between turns.
    pub fn state(&self) -> ClusterState {
        ClusterState {
            turns: self.turns,
            switch: self.switch.clone(),
            states: self.states.clone(),
        }
    }

    /// A cluster that continues from `state`, with `nodes` restored to
    /// the same cut. `switch` is the switch as the run's configuration
    /// makes it: its links must be those of the recorded switch.
    pub fn resume(nodes: Vec<N>, switch: &Switch, state: ClusterState) -> Result<Cluster<N>> {
        if nodes.len() != state.states.len() {
            bail!(
                "{} machines, but the cluster state has {}",
                nodes.len(),
                state.states.len()
            );
        }
        if !switch.same_links(&state.switch) {
            bail!("the network is not the one of the cluster state");
        }
        Ok(Cluster {
            nodes,
            switch: state.switch,
            states: state.states,
            turns: state.turns,
        })
    }

    /// The earliest time machine `i` can send a frame: now when it runs,
    /// when it wakes when it is idle, and never when it stopped or never
    /// wakes.
    fn send_floor(&self, i: usize) -> Option<u64> {
        let now = self.nodes[i].now();
        match self.states[i] {
            State::Busy => Some(now),
            State::Idle { deadline } => {
                let wake = match (deadline, self.switch.rx_at(i)) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                wake.map(|w| w.max(now))
            }
            State::Stopped => None,
        }
    }

    /// The machine to run next: the one with the lowest send floor, with
    /// ties to the lowest index. None when no machine can run.
    pub fn next(&self) -> Option<usize> {
        (0..self.nodes.len())
            .filter_map(|i| self.send_floor(i).map(|t| (t, i)))
            .min()
            .map(|(_, i)| i)
    }

    /// The horizon of machine `i` for a turn that starts at `start`: no
    /// frame can arrive before it. A peer that is idle can be woken by a
    /// frame from `i`, which arrives no earlier than `start + L`, so the
    /// peer counts as sending no later than that.
    pub fn horizon(&self, i: usize, start: u64) -> u64 {
        let latency = self.switch.latency();
        (0..self.nodes.len())
            .filter(|&j| j != i && self.states[j] != State::Stopped)
            .map(|j| {
                let floor = self.send_floor(j).unwrap_or(u64::MAX);
                floor.min(start + latency).saturating_add(latency)
            })
            .min()
            .unwrap_or(u64::MAX)
    }

    /// Whether machine `i` has stopped.
    pub fn stopped(&self, i: usize) -> bool {
        self.states[i] == State::Stopped
    }

    /// Runs one turn. None when no machine can run.
    pub fn step(&mut self) -> Result<Option<usize>> {
        let Some(i) = self.next() else {
            return Ok(None);
        };
        let start = self
            .send_floor(i)
            .expect("next() picks a machine that can run");
        let horizon = self.horizon(i, start);
        let mut port = Port {
            switch: &mut self.switch,
            index: i,
        };
        let turn = self.nodes[i].turn(horizon, &mut port)?;
        self.turns += 1;
        self.states[i] = match turn {
            Turn::Busy => State::Busy,
            Turn::Idle { deadline } => State::Idle { deadline },
            Turn::Stopped => {
                self.switch.drop_queue(i);
                State::Stopped
            }
        };
        let now = self.nodes[i].now();
        if turn != Turn::Stopped && now < horizon && horizon != u64::MAX {
            bail!("machine {i} ended its turn at {now}, before its horizon {horizon}");
        }
        Ok(Some(i))
    }

    /// Runs turns until each machine stops or stalls, or `limit` turns ran.
    pub fn run(&mut self, limit: Option<u64>) -> Result<Ending> {
        let mut ran = 0;
        loop {
            if limit.is_some_and(|l| ran >= l) {
                return Ok(Ending::Paused);
            }
            if self.step()?.is_none() {
                return Ok(if self.states.iter().all(|s| *s == State::Stopped) {
                    Ending::Stopped
                } else {
                    Ending::Stalled
                });
            }
            ran += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pv::{Clock, Idle};

    const L: u64 = 100_000;

    /// A machine that pings: at each of its `pings` it sends a frame and
    /// works for `work` ns. A frame it gets makes it work for `work` ns
    /// and send an answer, unless the frame is an answer.
    #[derive(Clone, Default)]
    struct Fake {
        clock: Clock,
        pings: Vec<u64>,
        work: u64,
        busy_until: u64,
        answers: Vec<Vec<u8>>,
        log: Vec<(u64, usize, Vec<u8>)>,
        stop_at: Option<u64>,
    }

    impl Fake {
        fn new(pings: &[u64], work: u64) -> Fake {
            let mut fake = Fake {
                clock: Clock::new(1),
                pings: pings.iter().rev().copied().collect(),
                work,
                ..Fake::default()
            };
            fake.arm_next_ping();
            fake
        }

        fn arm_next_ping(&mut self) {
            self.clock.deadline = self.pings.last().copied();
        }
    }

    impl Node for Fake {
        fn now(&self) -> u64 {
            self.clock.now
        }

        fn turn(&mut self, horizon: u64, port: &mut Port) -> Result<Turn> {
            self.clock.horizon = Some(horizon);
            loop {
                if self.stop_at.is_some_and(|s| self.clock.now >= s) {
                    return Ok(Turn::Stopped);
                }
                while let Some(frame) = port.take_due(self.clock.now) {
                    self.log
                        .push((self.clock.now, frame.sender, frame.data.clone()));
                    if !frame.data.starts_with(b"re:") {
                        let mut answer = b"re:".to_vec();
                        answer.extend(&frame.data);
                        self.answers.push(answer);
                        self.busy_until = self.clock.now + self.work;
                    }
                }
                if self.clock.due() {
                    self.pings.pop();
                    let data = format!("ping {} at {}", port.index(), self.clock.now);
                    port.send(0, self.clock.now, data.as_bytes());
                    self.busy_until = self.clock.now + self.work;
                    self.arm_next_ping();
                }
                if self.busy_until <= self.clock.now {
                    for answer in std::mem::take(&mut self.answers) {
                        port.send(0, self.clock.now, &answer);
                    }
                }
                if self.clock.at_horizon() {
                    return Ok(if self.busy_until > self.clock.now {
                        Turn::Busy
                    } else {
                        Turn::Idle {
                            deadline: self.clock.deadline,
                        }
                    });
                }
                if self.busy_until > self.clock.now {
                    // Work in steps, so a frame can arrive in the middle.
                    let to = self.busy_until.min(horizon).min(self.clock.now + 1000);
                    let to = self
                        .clock
                        .rx_at
                        .map_or(to, |r| to.min(r.max(self.clock.now)));
                    self.clock.now = to.max(self.clock.now + 1);
                    continue;
                }
                self.clock.rx_at = port.rx_at();
                match self.clock.idle() {
                    Idle::Woken | Idle::Parked => {}
                    Idle::Never => return Ok(Turn::Stopped),
                }
            }
        }
    }

    fn cluster(fakes: Vec<Fake>, jitter: u64, seed: u64) -> Cluster<Fake> {
        let mut switch = Switch::new(fakes.len(), L, jitter, seed).unwrap();
        for i in 0..fakes.len() {
            switch.connect(0, i);
        }
        Cluster::new(fakes, switch)
    }

    fn logs(c: &Cluster<Fake>) -> Vec<Vec<(u64, usize, Vec<u8>)>> {
        c.nodes.iter().map(|n| n.log.clone()).collect()
    }

    #[test]
    fn a_ping_is_answered_after_two_latencies() {
        let mut c = cluster(
            vec![Fake::new(&[1_000_000], 5000), Fake::new(&[], 5000)],
            0,
            0,
        );
        assert_eq!(c.run(Some(10_000)).unwrap(), Ending::Stalled);
        let b = &c.nodes[1].log;
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].0, 1_000_000 + L, "b gets the ping one latency later");
        let a = &c.nodes[0].log;
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, 1_000_000 + L + 5000 + L);
        assert_eq!(a[0].2, b"re:ping 0 at 1000000");
    }

    #[test]
    fn idle_machines_jump_and_do_not_take_a_turn_per_latency() {
        // Ten seconds of idle with a lookahead of 100 us would be 100000
        // turns per machine if idle machines only moved to their horizon.
        let mut c = cluster(
            vec![Fake::new(&[10_000_000_000], 0), Fake::new(&[], 0)],
            0,
            0,
        );
        assert_eq!(c.run(Some(10_000)).unwrap(), Ending::Stalled);
        assert_eq!(c.nodes[1].log.len(), 1);
        assert!(c.turns < 20, "{} turns", c.turns);
    }

    #[test]
    fn the_same_seed_gives_the_same_run() {
        let make = |seed| {
            let mut c = cluster(
                vec![
                    Fake::new(&[1_000, 50_000, 51_000], 3000),
                    Fake::new(&[1_000, 2_000], 7000),
                    Fake::new(&[40_000], 1000),
                ],
                30_000,
                seed,
            );
            assert_eq!(c.run(Some(100_000)).unwrap(), Ending::Stalled);
            (logs(&c), c.turns)
        };
        let one = make(7);
        assert_eq!(one, make(7));
        let total: usize = one.0.iter().map(Vec::len).sum();
        // Each of the 6 pings reaches 2 peers. Each of those answers, and
        // the hub gives each answer to the 2 machines that did not send it.
        assert_eq!(total, 6 * (2 + 2 * 2));
        assert!(
            (0..20).any(|seed| make(seed).0 != one.0),
            "the seed has no effect"
        );
    }

    #[test]
    fn frames_arrive_in_arrival_sender_seq_order() {
        // Two senders whose pings arrive at b at the same time: the lower
        // sender is first.
        let mut c = cluster(
            vec![
                Fake::new(&[], 0),
                Fake::new(&[5_000], 0),
                Fake::new(&[5_000], 0),
            ],
            0,
            0,
        );
        c.run(Some(10_000)).unwrap();
        let pings: Vec<_> = c.nodes[0]
            .log
            .iter()
            .filter(|(_, _, d)| d.starts_with(b"ping"))
            .map(|&(t, s, _)| (t, s))
            .collect();
        assert_eq!(pings, vec![(5_000 + L, 1), (5_000 + L, 2)]);
    }

    #[test]
    fn frames_from_one_sender_keep_their_order() {
        let mut switch = Switch::new(2, L, 50_000, 3).unwrap();
        switch.connect(0, 0);
        switch.connect(0, 1);
        for t in 0..200 {
            switch.send(0, 0, t * 10, &(t as u32).to_le_bytes());
        }
        let mut got = Vec::new();
        while let Some(f) = switch.take_due(1, u64::MAX) {
            assert!(f.arrival >= f.seq * 10 + L);
            got.push(u32::from_le_bytes(f.data.try_into().unwrap()));
        }
        assert_eq!(got, (0..200).collect::<Vec<_>>());
    }

    #[test]
    fn a_hub_skips_the_sender_and_other_segments() {
        let mut switch = Switch::new(3, L, 0, 0).unwrap();
        switch.connect(0, 0);
        switch.connect(0, 1);
        switch.connect(1, 2);
        switch.send(0, 0, 0, b"x");
        assert_eq!(switch.rx_at(0), None);
        assert_eq!(switch.rx_at(1), Some(L));
        assert_eq!(switch.rx_at(2), None);
        assert_eq!(switch.take_due(1, L - 1), None);
        assert_eq!(switch.take_due(1, L).unwrap().vlan, 0);
    }

    #[test]
    fn a_zero_latency_is_refused() {
        assert!(Switch::new(2, 0, 0, 0).is_err());
    }

    #[test]
    fn the_machine_furthest_behind_runs_first() {
        let mut c = cluster(vec![Fake::new(&[], 0), Fake::new(&[], 0)], 0, 0);
        c.nodes[0].clock.now = 500;
        c.nodes[1].clock.now = 200;
        assert_eq!(c.next(), Some(1));
        c.nodes[0].clock.now = 200;
        assert_eq!(c.next(), Some(0));
        // A horizon is always past the start, so each turn moves time.
        assert_eq!(c.horizon(0, 200), 200 + L);
    }

    #[test]
    fn a_stopped_machine_drops_its_frames_and_the_rest_run_on() {
        let mut b = Fake::new(&[], 0);
        b.stop_at = Some(1);
        let mut c = cluster(vec![Fake::new(&[10_000, 20_000], 0), b], 0, 0);
        c.nodes[1].clock.now = 1;
        assert_eq!(c.run(Some(10_000)).unwrap(), Ending::Stalled);
        assert!(c.nodes[1].log.is_empty());
        assert_eq!(c.switch.rx_at(1), None);
        assert!(c.nodes[0].pings.is_empty());
    }

    fn three(seed: u64) -> Cluster<Fake> {
        cluster(
            vec![
                Fake::new(&[1_000, 50_000, 51_000], 3000),
                Fake::new(&[1_000, 2_000], 7000),
                Fake::new(&[40_000], 1000),
            ],
            30_000,
            seed,
        )
    }

    #[test]
    fn a_resumed_cluster_continues_as_the_recording_did() {
        let mut whole = three(7);
        assert_eq!(whole.run(Some(100_000)).unwrap(), Ending::Stalled);

        // Stop at the first cut with frames in flight.
        let mut cut = (1..whole.turns)
            .map(|turns| {
                let mut c = three(7);
                assert_eq!(c.run(Some(turns)).unwrap(), Ending::Paused);
                c
            })
            .find(|c| c.switch.queues.iter().any(|q| !q.is_empty()))
            .expect("no cut has frames in flight");
        let state = cut.state();
        let bytes = bincode::serialize(&state).unwrap();
        let read: ClusterState = bincode::deserialize(&bytes).unwrap();
        assert_eq!(read, state);

        let fresh = three(7).switch;
        let mut resumed = Cluster::resume(cut.nodes.clone(), &fresh, read).unwrap();
        assert_eq!(resumed.run(Some(100_000)).unwrap(), Ending::Stalled);
        assert_eq!(logs(&resumed), logs(&whole));
        assert_eq!(resumed.turns, whole.turns);

        // The cut itself continues the same way.
        assert_eq!(cut.run(Some(100_000)).unwrap(), Ending::Stalled);
        assert_eq!(logs(&cut), logs(&whole));
    }

    #[test]
    fn resume_refuses_another_network_or_count() {
        let c = three(7);
        let state = c.state();
        let other_seed = three(8).switch;
        assert!(Cluster::resume(c.nodes.clone(), &other_seed, state.clone()).is_err());
        let two = c.nodes[..2].to_vec();
        assert!(Cluster::resume(two, &c.switch, state.clone()).is_err());
        assert!(Cluster::resume(c.nodes.clone(), &c.switch, state).is_ok());
    }
}
