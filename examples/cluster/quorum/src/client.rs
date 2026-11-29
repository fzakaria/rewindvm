//! The client: a writer and a reader putting and getting a few keys at once through
//! whichever replica leads, retrying elsewhere when one does not answer,
//! then a read of every key, and a check of everything they saw
//! (`history::check`). It exits 1 when the check fails, which is the bug
//! an exploration looks for.

use std::cell::RefCell;
use std::net::SocketAddr;
use std::time::Duration;

use rewind_sdk::{buggify, probe};
use tokio::net::UdpSocket;
use tokio::time::Instant;

use crate::history::{self, Kind, Record};
use crate::msg::{COLD_KEY, HOT_KEYS, KEYS, Msg, Op, Outcome};
use crate::rng::Rng;

const TIMEOUT: Duration = Duration::from_millis(75);
const SHORT_TIMEOUT: Duration = Duration::from_millis(20);
const ATTEMPTS: usize = 20;
const FINAL_ATTEMPTS: usize = 40;
/// How long the workers start new operations for. A long stretch without a
/// leader makes every operation retry to its limit, and the run must still
/// end well inside the cluster's virtual time limit, so that only a wrong
/// read fails it: an exploration looks for safety bugs here, not slowness.
const WORKLOAD_LIMIT: Duration = Duration::from_secs(8);

pub struct Config {
    pub peers: Vec<SocketAddr>,
    pub ops: usize,
}

pub fn run(cfg: Config) -> std::io::Result<i32> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(drive(cfg))
}

struct Worker<'a> {
    id: u32,
    sock: UdpSocket,
    peers: &'a [SocketAddr],
    leader: usize,
    seq: u64,
    rng: Rng,
    start: Instant,
    history: &'a RefCell<Vec<Record>>,
}

async fn drive(cfg: Config) -> std::io::Result<i32> {
    let start = Instant::now();
    let history = RefCell::new(Vec::new());
    let mut workers = Vec::new();
    for id in 0..2 {
        workers.push(Worker {
            id,
            sock: UdpSocket::bind("0.0.0.0:0").await?,
            peers: &cfg.peers,
            leader: id as usize % cfg.peers.len(),
            seq: 0,
            rng: Rng::open(),
            start,
            history: &history,
        });
    }
    let mut b = workers.pop().expect("two workers");
    let mut a = workers.pop().expect("two workers");
    tokio::join!(a.work(cfg.ops), b.work(cfg.ops));
    for key in 0..KEYS {
        probe!("final-read");
        a.call(Op::Get { key }, FINAL_ATTEMPTS).await;
    }
    let history = history.into_inner();
    let puts = history
        .iter()
        .filter(|r| matches!(r.kind, Kind::Put { .. }) && r.answered_us.is_some())
        .count();
    let gets = history
        .iter()
        .filter(|r| matches!(r.kind, Kind::Get { .. }))
        .count();
    match history::check(&history) {
        Ok(()) => {
            println!("ok: {puts} puts acknowledged, {gets} reads answered");
            Ok(0)
        }
        Err(v) => {
            println!("BUG: {v}");
            Ok(1)
        }
    }
}

impl Worker<'_> {
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    async fn work(&mut self, ops: usize) {
        for n in 0..ops {
            if self.start.elapsed() > WORKLOAD_LIMIT {
                probe!("workload-out-of-time");
                break;
            }
            // Worker 0 mostly writes and worker 1 mostly reads, as a
            // writer and a reader of one store would. The writer puts the
            // cold key once, first, and the hot keys after; both read any.
            let put_ppm = if self.id == 0 { 800_000 } else { 200_000 };
            let value = u64::from(self.id + 1) * 1_000_000 + self.seq + 1;
            let op = if self.id == 0 && n == 0 {
                Op::Put {
                    key: COLD_KEY,
                    value,
                }
            } else if self.rng.u64() % 1_000_000 < put_ppm {
                Op::Put {
                    key: self.rng.below(0, u64::from(HOT_KEYS)) as u8,
                    value,
                }
            } else {
                Op::Get {
                    key: self.rng.below(0, u64::from(KEYS)) as u8,
                }
            };
            self.call(op, ATTEMPTS).await;
            let think = if buggify!("client-think") {
                self.rng.ms(20, 80)
            } else {
                self.rng.ms(5, 15)
            };
            tokio::time::sleep(think).await;
        }
    }

    /// Runs `op` until a replica does it, trying at most `attempts` times,
    /// and records what came of it.
    async fn call(&mut self, op: Op, attempts: usize) {
        self.seq += 1;
        let seq = self.seq;
        let sent_us = self.now_us();
        let request = Msg::Request {
            client: self.id,
            seq,
            op,
        }
        .encode();
        let mut answer = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                probe!("client-retry");
            }
            let _ = self.sock.send_to(&request, self.peers[self.leader]).await;
            let timeout = if buggify!("client-short-timeout") {
                SHORT_TIMEOUT
            } else {
                TIMEOUT
            };
            match self.answer(seq, Instant::now() + timeout).await {
                Some(Outcome::Done(v)) => {
                    answer = Some(v);
                    break;
                }
                Some(Outcome::NotLeader(Some(l))) if l != self.leader && l < self.peers.len() => {
                    probe!("client-redirected-to-leader");
                    self.leader = l;
                }
                Some(Outcome::NotLeader(_)) => {
                    probe!("client-no-leader-known");
                    self.leader = (self.leader + 1) % self.peers.len();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                None => {
                    probe!("client-timeout");
                    self.leader = (self.leader + 1) % self.peers.len();
                }
            }
        }
        let answered_us = answer.map(|_| self.now_us());
        let (key, kind) = match op {
            Op::Put { key, value } => {
                if answered_us.is_some() {
                    probe!("put-acknowledged");
                } else {
                    probe!("put-gave-up");
                }
                (key, Kind::Put { value })
            }
            Op::Get { key } => match answer {
                Some(read) => {
                    probe!("get-answered");
                    (key, Kind::Get { read })
                }
                None => {
                    probe!("get-gave-up");
                    return;
                }
            },
        };
        self.history.borrow_mut().push(Record {
            client: self.id,
            key,
            kind,
            sent_us,
            answered_us,
        });
    }

    /// The first reply to request `seq` before `deadline`; replies to
    /// earlier requests are dropped.
    async fn answer(&self, seq: u64, deadline: Instant) -> Option<Outcome> {
        let mut buf = [0u8; 2048];
        loop {
            let (n, _) = tokio::time::timeout_at(deadline, self.sock.recv_from(&mut buf))
                .await
                .ok()?
                .ok()?;
            if let Some(Msg::Reply {
                client,
                seq: s,
                outcome,
            }) = Msg::decode(&buf[..n])
                && client == self.id
                && s == seq
            {
                return Some(outcome);
            }
        }
    }
}
