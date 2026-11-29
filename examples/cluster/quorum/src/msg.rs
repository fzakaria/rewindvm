//! What replicas and clients send each other: one JSON message per UDP
//! datagram.

use serde::{Deserialize, Serialize};

/// The UDP port every replica listens on.
pub const PORT: u16 = 7000;

/// The keys a client reads: the hot keys the writer puts all the time, and
/// one cold key it puts once, first, as a setting a store keeps for good.
pub const KEYS: u8 = 4;
pub const HOT_KEYS: u8 = 3;
pub const COLD_KEY: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// A candidate asks for a replica's vote in `term`.
    RequestVote {
        term: u64,
        candidate: usize,
        last_index: u64,
        last_term: u64,
    },
    /// The answer, in the term the voter was in when it answered.
    Vote {
        term: u64,
        from: usize,
        granted: bool,
    },
    /// A leader's entries after `prev_index`, or none as a heartbeat.
    /// `sent_us` is the leader's clock when it sent them, which the reply
    /// echoes so the leader knows how recently a majority followed it.
    Append {
        term: u64,
        leader: usize,
        prev_index: u64,
        prev_term: u64,
        entries: Vec<Entry>,
        commit: u64,
        sent_us: u64,
    },
    /// A follower's answer: whether its log matched at `prev_index`, and
    /// then how far it now matches the leader's (or, when it did not, the
    /// index the leader should try next).
    Appended {
        term: u64,
        from: usize,
        ok: bool,
        index: u64,
        sent_us: u64,
    },
    /// A leader's snapshot, for a follower so far behind that the leader no
    /// longer has the entries it needs: the state as of `index`, of
    /// `snapshot_term`.
    InstallSnapshot {
        term: u64,
        leader: usize,
        index: u64,
        snapshot_term: u64,
        kv: Vec<(u8, u64)>,
        sessions: Vec<(u32, u64)>,
        sent_us: u64,
    },
    /// A client's operation; `seq` grows by one per operation of a client,
    /// and a retry repeats it.
    Request { client: u32, seq: u64, op: Op },
    Reply {
        client: u32,
        seq: u64,
        outcome: Outcome,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Put { key: u8, value: u64 },
    Get { key: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    /// Done: a put's `None`, or what a get read (`None` for a key never
    /// written).
    Done(Option<u64>),
    /// Not the leader; try the one named, if the replica knows one.
    NotLeader(Option<usize>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub term: u64,
    pub cmd: Cmd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cmd {
    /// What a new leader appends first, to commit an entry of its own term.
    Noop,
    Put {
        client: u32,
        seq: u64,
        key: u8,
        value: u64,
    },
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a message serializes")
    }

    pub fn decode(bytes: &[u8]) -> Option<Msg> {
        serde_json::from_slice(bytes).ok()
    }
}
