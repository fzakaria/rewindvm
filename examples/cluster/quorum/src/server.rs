//! A replica: Raft's leader election and log replication over UDP, a
//! key-value map applied from the committed log, reads a leader serves
//! from its map while a majority has followed it recently (a lease), and
//! log compaction: every replica snapshots its state every
//! [`COMPACT_EVERY`] entries and drops the entries before its second-latest
//! snapshot, and a leader sends a follower behind that its snapshot instead.
//!
//! With `Bug::None` it is meant to be correct under partitions, pauses,
//! delays, duplicates and reordering (but not crashes: nothing is kept on
//! disk, so a node that restarts has forgotten its votes). Each other `Bug`
//! plants one mistake real Raft implementations have made.
//!
//! Probes mark the rare things a replica can go through, where a developer
//! would put FoundationDB's CODE_PROBE, and BUGGIFY sites vary what the
//! environment does to it (isolation from its peers, slow votes, duplicate
//! messages), as FoundationDB's simulation does.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rewind_sdk::{buggify, probe};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::log::Log;
use crate::msg::{Cmd, Entry, Msg, Op, Outcome, PORT};
use crate::rng::Rng;

const HEARTBEAT: Duration = Duration::from_millis(20);
const ELECTION_MIN_MS: u64 = 75;
const ELECTION_MAX_MS: u64 = 150;
/// How long a leader serves reads after a majority last followed it.
/// Shorter than the least election timeout, so no other leader can have
/// been elected in the meantime.
const LEASE: Duration = Duration::from_millis(60);
const BATCH: usize = 16;
/// Entries between snapshots; a replica keeps one to two times this many
/// entries in its log.
const COMPACT_EVERY: u64 = 32;

/// The mistake planted in a replica.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bug {
    None,
    /// A leader extends its lease when it sends heartbeats, not when a
    /// majority answers them, so a leader cut off from its peers but not
    /// from clients goes on serving reads after another was elected.
    Lease,
    /// A candidate counts a granted vote from an earlier term, so it can
    /// win a term in which the voter voted for someone else.
    StaleVote,
    /// A follower truncates its log to the end of every append it gets,
    /// even one older than what it already has, losing entries a majority
    /// had acknowledged.
    Truncate,
    /// A replica keeps, with each snapshot, only the keys that changed
    /// since its previous one (as an incremental snapshot would), and a
    /// leader sends that to a follower as if it were the whole state, so a
    /// follower that catches up from it loses the keys nobody wrote lately.
    DeltaSnapshot,
}

impl Bug {
    pub fn parse(s: &str) -> Option<Bug> {
        Some(match s {
            "none" => Bug::None,
            "lease" => Bug::Lease,
            "stale-vote" => Bug::StaleVote,
            "truncate" => Bug::Truncate,
            "delta-snapshot" => Bug::DeltaSnapshot,
            _ => return None,
        })
    }
}

pub struct Config {
    pub id: usize,
    pub peers: Vec<SocketAddr>,
    pub bug: Bug,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Follower,
    Candidate,
    Leader,
}

/// A replica's state as of a log index.
#[derive(Clone, Debug, Default)]
struct Snapshot {
    index: u64,
    term: u64,
    kv: BTreeMap<u8, u64>,
    sessions: HashMap<u32, u64>,
    /// The keys whose values differ from the snapshot before this one's.
    changed: BTreeMap<u8, u64>,
}

/// A client's read, waiting for the leader's lease.
struct Read {
    to: SocketAddr,
    client: u32,
    seq: u64,
    key: u8,
}

struct Node {
    id: usize,
    peers: Vec<SocketAddr>,
    bug: Bug,
    sock: Arc<UdpSocket>,
    rng: Rng,
    epoch: Instant,

    term: u64,
    voted_for: Option<usize>,
    role: Role,
    leader: Option<usize>,
    log: Log,
    /// The state at the log's base.
    base: Snapshot,
    /// The latest snapshot, past the base: the base when the next is taken.
    pending: Option<Snapshot>,
    /// Whether this replica's state came from a leader's snapshot.
    from_snapshot: bool,
    commit: u64,
    applied: u64,
    kv: BTreeMap<u8, u64>,
    /// The last put of each client applied, so a retried put applies once.
    sessions: HashMap<u32, u64>,

    tick_at: Instant,
    election_at: Instant,
    heard_leader_at: Option<Instant>,
    isolated_until: Option<Instant>,

    votes: Vec<bool>,

    next: Vec<u64>,
    matched: Vec<u64>,
    /// For each peer, the latest send time of an append it acknowledged.
    acked_sent_us: Vec<u64>,
    lease_until: Option<Instant>,
    /// When this replica last became leader.
    leader_since: Instant,
    /// The index of the no-op this leader appended when it was elected.
    term_start: u64,
    /// The client waiting on each entry this leader appended.
    proposals: BTreeMap<u64, (SocketAddr, u32, u64)>,
    reads: Vec<Read>,
}

pub fn run(cfg: Config) -> std::io::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(serve(cfg))
}

async fn serve(cfg: Config) -> std::io::Result<()> {
    let sock = Arc::new(UdpSocket::bind(("0.0.0.0", PORT)).await?);
    let mut node = Node::new(cfg, sock.clone());
    let mut buf = vec![0u8; 65536];
    loop {
        let deadline = node.deadline();
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline) => node.on_timer(),
            r = sock.recv_from(&mut buf) => {
                let (n, from) = r?;
                if let Some(msg) = Msg::decode(&buf[..n]) {
                    node.on_msg(msg, from);
                }
            }
        }
    }
}

impl Node {
    fn new(cfg: Config, sock: Arc<UdpSocket>) -> Node {
        let n = cfg.peers.len();
        let mut rng = Rng::open();
        let now = Instant::now();
        let election_at = now + rng.ms(ELECTION_MIN_MS, ELECTION_MAX_MS);
        Node {
            id: cfg.id,
            peers: cfg.peers,
            bug: cfg.bug,
            sock,
            rng,
            epoch: now,
            term: 0,
            voted_for: None,
            role: Role::Follower,
            leader: None,
            log: Log::default(),
            base: Snapshot::default(),
            pending: None,
            from_snapshot: false,
            commit: 0,
            applied: 0,
            kv: BTreeMap::new(),
            sessions: HashMap::new(),
            tick_at: now + HEARTBEAT,
            election_at,
            heard_leader_at: None,
            isolated_until: None,
            votes: vec![false; n],
            next: vec![1; n],
            matched: vec![0; n],
            acked_sent_us: vec![0; n],
            lease_until: None,
            leader_since: now,
            term_start: 0,
            proposals: BTreeMap::new(),
            reads: Vec::new(),
        }
    }

    fn majority(&self) -> usize {
        self.peers.len() / 2 + 1
    }

    fn last_index(&self) -> u64 {
        self.log.last_index()
    }

    fn last_term(&self) -> u64 {
        self.log.last_term()
    }

    fn us(&self, at: Instant) -> u64 {
        at.duration_since(self.epoch).as_micros() as u64
    }

    fn isolated(&self) -> bool {
        self.isolated_until.is_some()
    }

    /// Sends to a peer, unless BUGGIFY has cut this replica off from them.
    fn send(&self, to: usize, msg: &Msg) {
        if self.isolated() {
            return;
        }
        let _ = self.sock.try_send_to(&msg.encode(), self.peers[to]);
    }

    /// Sends to a peer after `delay`, as a message held up in the network
    /// or behind a slow disk would arrive.
    fn send_later(&self, to: usize, msg: &Msg, delay: Duration) {
        if self.isolated() {
            return;
        }
        let sock = self.sock.clone();
        let bytes = msg.encode();
        let addr = self.peers[to];
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = sock.send_to(&bytes, addr).await;
        });
    }

    fn reply(&self, to: SocketAddr, client: u32, seq: u64, outcome: Outcome) {
        let msg = Msg::Reply {
            client,
            seq,
            outcome,
        };
        let _ = self.sock.try_send_to(&msg.encode(), to);
    }

    fn deadline(&self) -> Instant {
        if self.role == Role::Leader {
            self.tick_at
        } else {
            self.tick_at.min(self.election_at)
        }
    }

    fn on_timer(&mut self) {
        let now = Instant::now();
        if now >= self.tick_at {
            self.tick_at = now + HEARTBEAT;
            self.on_tick(now);
        }
        if self.role != Role::Leader && now >= self.election_at {
            self.start_election(now);
        }
    }

    fn on_tick(&mut self, now: Instant) {
        if self.isolated_until.is_some_and(|until| now >= until) {
            self.isolated_until = None;
            probe!("isolation-ended");
        }
        if !self.isolated() && buggify!("isolate-from-peers", 0.02) {
            self.isolated_until = Some(now + self.rng.ms(150, 350));
            probe!("isolated-from-peers");
            if self.role == Role::Leader {
                probe!("leader-isolated-from-peers");
            }
        }
        if self.role == Role::Leader {
            if buggify!("skip-heartbeat", 0.1) {
                probe!("heartbeat-skipped");
            } else {
                self.broadcast(now);
                if self.bug == Bug::Lease {
                    self.lease_until = Some(now + LEASE);
                }
            }
            self.serve_reads(now);
        }
    }

    fn start_election(&mut self, now: Instant) {
        self.term += 1;
        self.role = Role::Candidate;
        self.voted_for = Some(self.id);
        self.leader = None;
        self.votes = vec![false; self.peers.len()];
        self.votes[self.id] = true;
        self.election_at = now + self.rng.ms(ELECTION_MIN_MS, ELECTION_MAX_MS);
        probe!("election-started");
        let msg = Msg::RequestVote {
            term: self.term,
            candidate: self.id,
            last_index: self.last_index(),
            last_term: self.last_term(),
        };
        for p in 0..self.peers.len() {
            if p != self.id {
                self.send(p, &msg);
            }
        }
    }

    /// Whether this replica has heard from a leader too recently to let
    /// another be elected: a follower within the least election timeout of
    /// the leader's last append, or a leader whose lease holds.
    fn leader_alive(&self, now: Instant) -> bool {
        match self.role {
            Role::Leader => self.lease_until.is_some_and(|until| now < until),
            _ => self
                .heard_leader_at
                .is_some_and(|at| now < at + Duration::from_millis(ELECTION_MIN_MS)),
        }
    }

    fn step_down(&mut self, term: u64, leader: Option<usize>, now: Instant) {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
        }
        if self.role == Role::Leader {
            probe!("stepped-down");
            self.election_at = now + self.rng.ms(ELECTION_MIN_MS, ELECTION_MAX_MS);
            for (_, (to, client, seq)) in std::mem::take(&mut self.proposals) {
                self.reply(to, client, seq, Outcome::NotLeader(leader));
            }
            for r in std::mem::take(&mut self.reads) {
                self.reply(r.to, r.client, r.seq, Outcome::NotLeader(leader));
            }
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.lease_until = None;
    }

    fn become_leader(&mut self, now: Instant) {
        probe!("became-leader");
        if self.from_snapshot {
            probe!("leader-elected-from-a-snapshot");
        }
        self.role = Role::Leader;
        self.leader = Some(self.id);
        let n = self.peers.len();
        self.next = vec![self.last_index() + 1; n];
        self.matched = vec![0; n];
        self.acked_sent_us = vec![0; n];
        self.lease_until = None;
        self.leader_since = now;
        self.log.push(Entry {
            term: self.term,
            cmd: Cmd::Noop,
        });
        self.term_start = self.last_index();
        self.matched[self.id] = self.last_index();
        self.broadcast(now);
    }

    fn broadcast(&mut self, now: Instant) {
        for p in 0..self.peers.len() {
            if p != self.id {
                // How far behind a follower is, once it has answered this
                // leader: before that, its match is the 0 an election
                // starts from, not a lag.
                let behind = if self.acked_sent_us[p] > 0 {
                    self.last_index().saturating_sub(self.matched[p])
                } else {
                    0
                };
                if behind > BATCH as u64 {
                    probe!("follower-more-than-a-batch-behind");
                }
                // It needs a snapshot if this leader compacts again before
                // it catches up.
                let held = self.last_index() - self.log.base();
                if held >= COMPACT_EVERY && behind > held / 2 {
                    probe!("follower-behind-half-the-log");
                }
                self.send_append(p, now);
            }
        }
    }

    fn send_append(&mut self, to: usize, now: Instant) {
        let prev = self.next[to] - 1;
        if prev < self.log.base() {
            self.send_snapshot(to, now);
            return;
        }
        let batch = if buggify!("append-one-entry", 0.5) {
            1
        } else {
            BATCH
        };
        let msg = Msg::Append {
            term: self.term,
            leader: self.id,
            prev_index: prev,
            prev_term: self
                .log
                .term_at(prev)
                .expect("prev is at the base or after"),
            entries: self.log.slice(prev, prev + batch as u64),
            commit: self.commit,
            sent_us: self.us(now),
        };
        self.send(to, &msg);
        if buggify!("duplicate-append", 0.1) {
            probe!("append-duplicated");
            let delay = self.rng.ms(2, 30);
            self.send_later(to, &msg, delay);
        }
    }

    /// Sends a follower too far behind for the log the state at its base.
    fn send_snapshot(&mut self, to: usize, now: Instant) {
        probe!("follower-needs-a-snapshot");
        let kv = match self.bug {
            Bug::DeltaSnapshot => &self.base.changed,
            _ => &self.base.kv,
        };
        let msg = Msg::InstallSnapshot {
            term: self.term,
            leader: self.id,
            index: self.base.index,
            snapshot_term: self.base.term,
            kv: kv.iter().map(|(k, v)| (*k, *v)).collect(),
            sessions: self.base.sessions.iter().map(|(c, s)| (*c, *s)).collect(),
            sent_us: self.us(now),
        };
        self.send(to, &msg);
    }

    fn on_msg(&mut self, msg: Msg, from: SocketAddr) {
        let now = Instant::now();
        if self.isolated() && !matches!(msg, Msg::Request { .. }) {
            return;
        }
        match msg {
            Msg::RequestVote {
                term,
                candidate,
                last_index,
                last_term,
            } => self.on_request_vote(term, candidate, last_index, last_term, now),
            Msg::Vote {
                term,
                from,
                granted,
            } => self.on_vote(term, from, granted, now),
            Msg::Append {
                term,
                leader,
                prev_index,
                prev_term,
                entries,
                commit,
                sent_us,
            } => self.on_append(
                term, leader, prev_index, prev_term, entries, commit, sent_us, now,
            ),
            Msg::Appended {
                term,
                from,
                ok,
                index,
                sent_us,
            } => self.on_appended(term, from, ok, index, sent_us, now),
            Msg::InstallSnapshot {
                term,
                leader,
                index,
                snapshot_term,
                kv,
                sessions,
                sent_us,
            } => self.on_install_snapshot(
                term,
                leader,
                Snapshot {
                    index,
                    term: snapshot_term,
                    changed: kv.iter().copied().collect(),
                    kv: kv.into_iter().collect(),
                    sessions: sessions.into_iter().collect(),
                },
                sent_us,
                now,
            ),
            Msg::Request { client, seq, op } => self.on_request(from, client, seq, op, now),
            Msg::Reply { .. } => {}
        }
    }

    fn on_request_vote(
        &mut self,
        term: u64,
        candidate: usize,
        last_index: u64,
        last_term: u64,
        now: Instant,
    ) {
        // Leader stickiness: while a leader is alive, grant no vote and take
        // no term from a candidate, whatever term this replica has reached
        // (a stale reply can carry it to the candidate's).
        if self.leader_alive(now) {
            probe!("vote-ignored-leader-alive");
            return;
        }
        if term > self.term {
            self.step_down(term, None, now);
        }
        let up_to_date = (last_term, last_index) >= (self.last_term(), self.last_index());
        let free = self.voted_for.is_none_or(|v| v == candidate);
        let granted = term == self.term && free && up_to_date;
        if granted {
            self.voted_for = Some(candidate);
            self.election_at = now + self.rng.ms(ELECTION_MIN_MS, ELECTION_MAX_MS);
            probe!("vote-granted");
        } else if !up_to_date {
            probe!("vote-denied-log-behind");
        } else if !free {
            probe!("vote-denied-already-voted");
        }
        let vote = Msg::Vote {
            term: self.term,
            from: self.id,
            granted,
        };
        // Persisting a vote before answering can take a while on a slow
        // disk.
        if buggify!("slow-vote-persist", 0.5) {
            probe!("vote-reply-delayed");
            let delay = self.rng.ms(50, 125);
            self.send_later(candidate, &vote, delay);
        } else {
            self.send(candidate, &vote);
        }
    }

    fn on_vote(&mut self, term: u64, from: usize, granted: bool, now: Instant) {
        if term > self.term {
            self.step_down(term, None, now);
            return;
        }
        if self.role != Role::Candidate {
            return;
        }
        if term < self.term {
            probe!("stale-vote-reply");
        }
        let counts = match self.bug {
            Bug::StaleVote => term <= self.term,
            _ => term == self.term,
        };
        if granted && counts {
            self.votes[from] = true;
            if self.votes.iter().filter(|v| **v).count() >= self.majority() {
                self.become_leader(now);
            }
        }
    }

    /// Takes a message from `leader` in `term`: answers one from an old
    /// term with this replica's and returns false, or follows the leader
    /// and returns true.
    fn accept_leader(&mut self, term: u64, leader: usize, sent_us: u64, now: Instant) -> bool {
        if term < self.term {
            probe!("append-from-old-term");
            let msg = Msg::Appended {
                term: self.term,
                from: self.id,
                ok: false,
                index: 0,
                sent_us,
            };
            self.send(leader, &msg);
            return false;
        }
        if self.role == Role::Leader && term == self.term {
            // Two leaders in one term: impossible unless a vote counted
            // twice.
            probe!("append-from-another-leader-in-my-term");
        }
        if term == self.term && self.leader.is_some_and(|l| l != leader) {
            probe!("leader-changed-within-term");
        }
        if term > self.term || self.role != Role::Follower || self.leader != Some(leader) {
            self.step_down(term, Some(leader), now);
        }
        self.heard_leader_at = Some(now);
        self.election_at = now + self.rng.ms(ELECTION_MIN_MS, ELECTION_MAX_MS);
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn on_append(
        &mut self,
        term: u64,
        leader: usize,
        mut prev_index: u64,
        mut prev_term: u64,
        mut entries: Vec<Entry>,
        commit: u64,
        sent_us: u64,
        now: Instant,
    ) {
        if !self.accept_leader(term, leader, sent_us, now) {
            return;
        }
        let matched = prev_index + entries.len() as u64;
        if prev_index < self.log.base() {
            // Entries this replica's snapshot holds are committed, so
            // agree with the leader's: skip them.
            let skip = (self.log.base() - prev_index) as usize;
            if skip >= entries.len() {
                self.send(
                    leader,
                    &Msg::Appended {
                        term: self.term,
                        from: self.id,
                        ok: true,
                        index: matched,
                        sent_us,
                    },
                );
                return;
            }
            entries.drain(..skip);
            prev_index = self.log.base();
            prev_term = self.log.term_at(prev_index).expect("the base is held");
        }
        if self.log.term_at(prev_index) != Some(prev_term) {
            probe!("append-mismatch");
            let msg = Msg::Appended {
                term: self.term,
                from: self.id,
                ok: false,
                index: prev_index.min(self.last_index() + 1),
                sent_us,
            };
            self.send(leader, &msg);
            return;
        }
        match self.bug {
            Bug::Truncate => {
                if self.last_index() > matched {
                    probe!("log-shortened");
                }
                self.log.truncate_after(prev_index);
                for e in entries {
                    self.log.push(e);
                }
            }
            _ => {
                for (i, e) in entries.into_iter().enumerate() {
                    let index = prev_index + 1 + i as u64;
                    if index <= self.last_index() {
                        if self.log.term_at(index) != Some(e.term) {
                            probe!("log-conflict-truncated");
                            self.log.truncate_after(index - 1);
                            self.log.push(e);
                        }
                    } else {
                        self.log.push(e);
                    }
                }
            }
        }
        if commit > self.commit {
            self.commit = commit.min(matched).max(self.commit);
        }
        let msg = Msg::Appended {
            term: self.term,
            from: self.id,
            ok: true,
            index: matched,
            sent_us,
        };
        self.send(leader, &msg);
        self.apply(now);
    }

    /// Installs a leader's snapshot past what this replica has committed.
    fn on_install_snapshot(
        &mut self,
        term: u64,
        leader: usize,
        snap: Snapshot,
        sent_us: u64,
        now: Instant,
    ) {
        if !self.accept_leader(term, leader, sent_us, now) {
            return;
        }
        let index = snap.index;
        if index > self.commit {
            probe!("snapshot-installed");
            if self.log.reset_to_snapshot(index, snap.term) {
                probe!("snapshot-kept-the-log-after-it");
            }
            self.kv = snap.kv.clone();
            self.sessions = snap.sessions.clone();
            self.commit = index;
            self.applied = index;
            self.base = snap;
            self.pending = None;
            self.from_snapshot = true;
        }
        let msg = Msg::Appended {
            term: self.term,
            from: self.id,
            ok: true,
            index,
            sent_us,
        };
        self.send(leader, &msg);
        self.apply(now);
    }

    fn on_appended(
        &mut self,
        term: u64,
        from: usize,
        ok: bool,
        index: u64,
        sent_us: u64,
        now: Instant,
    ) {
        if term > self.term {
            self.step_down(term, None, now);
            return;
        }
        if self.role != Role::Leader || term != self.term {
            return;
        }
        if ok {
            self.matched[from] = self.matched[from].max(index);
            self.next[from] = self.next[from].max(index + 1);
            self.acked_sent_us[from] = self.acked_sent_us[from].max(sent_us);
            if self.bug != Bug::Lease {
                self.renew_lease();
            }
            self.advance_commit(now);
            self.serve_reads(now);
        } else {
            probe!("follower-behind");
            if index <= self.matched[from] {
                // It had acknowledged entries it no longer has.
                probe!("follower-lost-acknowledged-entries");
            }
            self.next[from] = index.clamp(1, self.last_index() + 1);
            self.send_append(from, now);
        }
    }

    /// The latest send time of an append a majority (this leader included)
    /// has acknowledged, in microseconds; 0 before any.
    fn majority_acked_us(&self) -> u64 {
        let mut acked: Vec<u64> = (0..self.peers.len())
            .filter(|&p| p != self.id)
            .map(|p| self.acked_sent_us[p])
            .collect();
        acked.sort_unstable_by(|a, b| b.cmp(a));
        acked[self.majority() - 2]
    }

    /// The lease runs from the latest send time a majority has
    /// acknowledged.
    fn renew_lease(&mut self) {
        let from_us = self.majority_acked_us();
        if from_us > 0 {
            let until = self.epoch + Duration::from_micros(from_us) + LEASE;
            self.lease_until = Some(self.lease_until.map_or(until, |u| u.max(until)));
        }
    }

    /// Whether no majority has followed this leader for as long as a
    /// follower waits before it stands for election.
    fn out_of_touch(&self, now: Instant) -> bool {
        let heard =
            (self.epoch + Duration::from_micros(self.majority_acked_us())).max(self.leader_since);
        now > heard + Duration::from_millis(ELECTION_MIN_MS)
    }

    fn advance_commit(&mut self, now: Instant) {
        for index in (self.commit + 1..=self.last_index()).rev() {
            if self.log.term_at(index) != Some(self.term) {
                break;
            }
            let replicas = self.matched.iter().filter(|m| **m >= index).count();
            if replicas >= self.majority() {
                self.commit = index;
                probe!("commit-advanced");
                break;
            }
        }
        self.apply(now);
    }

    fn apply(&mut self, now: Instant) {
        let upto = self.commit.min(self.last_index());
        while self.applied < upto {
            self.applied += 1;
            let entry = self.log.entry(self.applied).clone();
            let mut applied_put = None;
            if let Cmd::Put {
                client,
                seq,
                key,
                value,
            } = entry.cmd
            {
                if self.sessions.get(&client).is_some_and(|last| *last >= seq) {
                    probe!("duplicate-put-skipped");
                } else {
                    self.kv.insert(key, value);
                    self.sessions.insert(client, seq);
                }
                applied_put = Some((client, seq));
            }
            if let Some((to, client, seq)) = self.proposals.remove(&self.applied) {
                let outcome = if applied_put == Some((client, seq)) {
                    Outcome::Done(None)
                } else {
                    Outcome::NotLeader(self.leader)
                };
                self.reply(to, client, seq, outcome);
            }
            if self.applied.is_multiple_of(COMPACT_EVERY) {
                self.snapshot();
            }
        }
        if self.role == Role::Leader {
            self.serve_reads(now);
        }
    }

    /// Snapshots the state as of the entry just applied; the snapshot
    /// before it becomes the log's base, and the entries up to it go.
    fn snapshot(&mut self) {
        let before = &self.pending.as_ref().unwrap_or(&self.base).kv;
        let changed = self
            .kv
            .iter()
            .filter(|(k, v)| before.get(k) != Some(v))
            .map(|(k, v)| (*k, *v))
            .collect();
        let snap = Snapshot {
            index: self.applied,
            term: self
                .log
                .term_at(self.applied)
                .expect("the applied entry is held"),
            kv: self.kv.clone(),
            sessions: self.sessions.clone(),
            changed,
        };
        // A log a planted truncation cut short may no longer hold the older
        // snapshot's entry; it then stays uncompacted.
        if let Some(older) = self
            .pending
            .replace(snap)
            .filter(|older| older.index <= self.log.last_index())
        {
            self.log.compact_to(older.index);
            self.base = older;
            probe!("log-compacted");
            if self.role == Role::Leader
                && (0..self.peers.len()).any(|p| {
                    p != self.id && self.acked_sent_us[p] > 0 && self.matched[p] < self.log.base()
                })
            {
                probe!("compacted-past-a-follower");
            }
        }
    }

    fn serve_reads(&mut self, now: Instant) {
        if self.reads.is_empty() {
            return;
        }
        let lease = self.lease_until.is_some_and(|until| now < until);
        if !(lease && self.commit >= self.term_start && self.applied >= self.commit) {
            probe!("read-waits-for-lease");
            return;
        }
        let out_of_touch = self.out_of_touch(now);
        for r in std::mem::take(&mut self.reads) {
            probe!("lease-read");
            if out_of_touch {
                probe!("read-served-out-of-touch");
            }
            let value = self.kv.get(&r.key).copied();
            self.reply(r.to, r.client, r.seq, Outcome::Done(value));
        }
    }

    fn on_request(&mut self, from: SocketAddr, client: u32, seq: u64, op: Op, now: Instant) {
        if self.role != Role::Leader {
            probe!("client-redirected");
            self.reply(from, client, seq, Outcome::NotLeader(self.leader));
            return;
        }
        match op {
            Op::Put { key, value } => {
                if self.sessions.get(&client).is_some_and(|last| *last >= seq) {
                    probe!("put-already-applied");
                    self.reply(from, client, seq, Outcome::Done(None));
                    return;
                }
                self.log.push(Entry {
                    term: self.term,
                    cmd: Cmd::Put {
                        client,
                        seq,
                        key,
                        value,
                    },
                });
                self.matched[self.id] = self.last_index();
                self.proposals
                    .insert(self.last_index(), (from, client, seq));
                self.broadcast(now);
            }
            Op::Get { key } => {
                self.reads.push(Read {
                    to: from,
                    client,
                    seq,
                    key,
                });
                self.serve_reads(now);
            }
        }
    }
}
