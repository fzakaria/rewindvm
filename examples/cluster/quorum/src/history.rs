//! What a client saw, and the check that it is something a single copy of
//! each key could have shown it.
//!
//! Every put writes a value no other put writes, so each read names the put
//! it observed (or `None` for the initial state). We run the exact
//! Gibbons-Korach unique-write single-register linearizability checker per
//! key: each observed or acknowledged write forms a cluster with its reads,
//! real-time order induces a directed precedence graph between clusters, and
//! a history is linearizable if and only if that graph is acyclic.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Put {
        value: u64,
    },
    /// What the read returned; only answered reads are recorded.
    Get {
        read: Option<u64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub client: u32,
    pub key: u8,
    pub kind: Kind,
    /// Microseconds on the client's clock, which all its workers share.
    pub sent_us: u64,
    /// When the answer came; None for a put that got none.
    pub answered_us: Option<u64>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Violation {
    NeverWritten {
        get: Record,
    },
    FromTheFuture {
        get: Record,
        put: Record,
    },
    /// The read returned `seen` (a put, or None for nothing) although
    /// `newer` took effect before the read was sent and after `seen` did.
    Stale {
        get: Record,
        seen: Option<Record>,
        newer: Record,
    },
    /// Precedence cycle among values of `key`: no total order of writes and
    /// reads is consistent with real-time order.
    Cycle {
        key: u8,
        ops: Vec<Record>,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::NeverWritten { get } => {
                write!(
                    f,
                    "read of key {} returned a value no put wrote: {get:?}",
                    get.key
                )
            }
            Violation::FromTheFuture { get, put } => write!(
                f,
                "read of key {} returned a put sent after the read was answered: {get:?} saw {put:?}",
                get.key
            ),
            Violation::Stale { get, seen, newer } => write!(
                f,
                "stale read of key {}: {get:?} saw {seen:?}, but {newer:?} was acknowledged before the read was sent",
                get.key
            ),
            Violation::Cycle { key, ops } => write!(
                f,
                "non-linearizable precedence cycle on key {key}: {ops:?}"
            ),
        }
    }
}

struct WriteCluster {
    put: Record,
    reads: Vec<Record>,
    /// Latest time the write could have taken effect: the minimum of its own
    /// acknowledgement (if any) and every completed read that observed it.
    zone_end: u64,
    /// Earliest time this value's entire cluster (write + all reads of it)
    /// could have finished: `max(put.sent_us, max_{r in reads} r.sent_us)`.
    must_live_until: u64,
}

/// Checks exact unique-write single-register linearizability per key.
pub fn check(history: &[Record]) -> Result<(), Box<Violation>> {
    let mut gets: Vec<&Record> = history
        .iter()
        .filter(|r| matches!(r.kind, Kind::Get { .. }))
        .collect();
    gets.sort_by_key(|r| (r.sent_us, r.client));

    let mut puts_by_key_val: HashMap<(u8, u64), &Record> = HashMap::new();
    let mut puts_by_key: BTreeMap<u8, Vec<&Record>> = BTreeMap::new();
    for r in history {
        if let Kind::Put { value } = r.kind {
            puts_by_key_val.insert((r.key, value), r);
            puts_by_key.entry(r.key).or_default().push(r);
        }
    }

    // 1. Validate every completed Get references a real Put sent before the
    // read completed, and group reads by key and observed value.
    let mut init_reads_by_key: BTreeMap<u8, Vec<Record>> = BTreeMap::new();
    let mut reads_by_key_val: HashMap<(u8, u64), Vec<Record>> = HashMap::new();
    for &get in &gets {
        let Kind::Get { read } = get.kind else {
            unreachable!("filtered to gets")
        };
        let answered = get.answered_us.expect("only answered reads are recorded");
        match read {
            None => init_reads_by_key.entry(get.key).or_default().push(*get),
            Some(v) => {
                let Some(&put) = puts_by_key_val.get(&(get.key, v)) else {
                    return Err(Box::new(Violation::NeverWritten { get: *get }));
                };
                if put.sent_us > answered {
                    return Err(Box::new(Violation::FromTheFuture {
                        get: *get,
                        put: *put,
                    }));
                }
                reads_by_key_val.entry((get.key, v)).or_default().push(*get);
            }
        }
    }

    // 2. For each key, build Gibbons-Korach read-from clusters and verify the
    // induced precedence graph is acyclic.
    for (key, key_puts) in puts_by_key {
        let mut clusters: Vec<WriteCluster> = Vec::new();
        for put in key_puts {
            let Kind::Put { value } = put.kind else {
                unreachable!()
            };
            let reads = reads_by_key_val.remove(&(key, value)).unwrap_or_default();
            if put.answered_us.is_none() && reads.is_empty() {
                // Unacknowledged and never observed: may have never taken effect.
                continue;
            }
            let mut zone_end = put.answered_us;
            let mut must_live_until = put.sent_us;
            for r in &reads {
                let ans = r.answered_us.expect("only answered reads are recorded");
                zone_end = Some(zone_end.map_or(ans, |b| b.min(ans)));
                must_live_until = must_live_until.max(r.sent_us);
            }
            clusters.push(WriteCluster {
                put: *put,
                reads,
                zone_end: zone_end.expect("included put is either acked or read"),
                must_live_until,
            });
        }

        // Check cycles through the initial value `Init` (which must precede
        // every write): an edge `u -> Init` exists iff `zone_end(u) < r.sent_us`
        // for some completed read `r` returning `None`.
        if let Some(init_reads) = init_reads_by_key.get(&key) {
            for &get in init_reads {
                if let Some(newer) = clusters.iter().find(|u| u.zone_end < get.sent_us) {
                    return Err(Box::new(Violation::Stale {
                        get,
                        seen: None,
                        newer: newer.put,
                    }));
                }
            }
        }

        // Build directed edges among write clusters: `u -> v` iff
        // `zone_end(u) < must_live_until(v)`.
        let n = clusters.len();
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (u, cu) in clusters.iter().enumerate() {
            for (v, cv) in clusters.iter().enumerate() {
                if u != v && cu.zone_end < cv.must_live_until {
                    adj[u].push(v);
                }
            }
        }

        if let Some(cycle) = find_cycle(&adj) {
            return Err(Box::new(classify_cycle(key, &clusters, &cycle)));
        }
    }

    Ok(())
}

/// Returns the vertex indices of a directed cycle in `adj`, if one exists.
fn find_cycle(adj: &[Vec<usize>]) -> Option<Vec<usize>> {
    // 0 = unvisited, 1 = on recursion stack, 2 = finished.
    let mut color = vec![0u8; adj.len()];
    let mut stack = Vec::new();
    let mut iter_pos = vec![0usize; adj.len()];

    for start in 0..adj.len() {
        if color[start] != 0 {
            continue;
        }
        color[start] = 1;
        stack.push(start);
        while let Some(&u) = stack.last() {
            if iter_pos[u] < adj[u].len() {
                let v = adj[u][iter_pos[u]];
                iter_pos[u] += 1;
                if color[v] == 0 {
                    color[v] = 1;
                    stack.push(v);
                } else if color[v] == 1 {
                    let pos = stack.iter().position(|&x| x == v).expect("v on stack");
                    return Some(stack[pos..].to_vec());
                }
            } else {
                color[u] = 2;
                stack.pop();
            }
        }
    }
    None
}

fn classify_cycle(key: u8, clusters: &[WriteCluster], cycle: &[usize]) -> Violation {
    // Report a classic direct stale read (`seen -> newer -> seen` where `seen`
    // took effect before `newer` was sent and a read of `seen` started after
    // `newer` took effect) as `Violation::Stale` for concise diagnostics.
    if cycle.len() == 2 {
        let (a, b) = (cycle[0], cycle[1]);
        for (seen_i, newer_i) in [(a, b), (b, a)] {
            let seen = &clusters[seen_i];
            let newer = &clusters[newer_i];
            if seen.zone_end < newer.put.sent_us
                && let Some(&get) = seen.reads.iter().find(|r| r.sent_us > newer.zone_end)
            {
                return Violation::Stale {
                    get,
                    seen: Some(seen.put),
                    newer: newer.put,
                };
            }
        }
    }
    let mut ops = Vec::new();
    for (idx, &u) in cycle.iter().enumerate() {
        let v = cycle[(idx + 1) % cycle.len()];
        ops.push(clusters[u].put);
        if let Some(&witness_get) = clusters[v]
            .reads
            .iter()
            .find(|r| r.sent_us > clusters[u].zone_end)
        {
            ops.push(witness_get);
        }
    }
    Violation::Cycle { key, ops }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(value: u64, sent_us: u64, answered_us: Option<u64>) -> Record {
        Record {
            client: 0,
            key: 0,
            kind: Kind::Put { value },
            sent_us,
            answered_us,
        }
    }

    fn get(read: Option<u64>, sent_us: u64, answered_us: u64) -> Record {
        Record {
            client: 1,
            key: 0,
            kind: Kind::Get { read },
            sent_us,
            answered_us: Some(answered_us),
        }
    }

    #[test]
    fn a_read_of_the_latest_put_is_fine() {
        let h = [
            put(1, 0, Some(10)),
            put(2, 20, Some(30)),
            get(Some(2), 40, 50),
        ];
        assert_eq!(check(&h), Ok(()));
    }

    #[test]
    fn a_read_of_an_overwritten_put_is_stale() {
        let h = [
            put(1, 0, Some(10)),
            put(2, 20, Some(30)),
            get(Some(1), 40, 50),
        ];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::Stale {
                get: h[2],
                seen: Some(h[0]),
                newer: h[1],
            }))
        );
    }

    #[test]
    fn a_read_of_nothing_after_an_acknowledged_put_is_stale() {
        let h = [put(1, 0, Some(10)), get(None, 40, 50)];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::Stale {
                get: h[1],
                seen: None,
                newer: h[0],
            }))
        );
    }

    /// The newer put was answered after the read was sent, so the two
    /// overlap and the read may come first.
    #[test]
    fn a_read_overlapping_the_newer_put_may_see_the_older() {
        let h = [
            put(1, 0, Some(10)),
            put(2, 20, Some(45)),
            get(Some(1), 40, 50),
        ];
        assert_eq!(check(&h), Ok(()));
    }

    /// A put with no answer may take effect at any time after it was sent,
    /// even after a later put.
    #[test]
    fn an_unanswered_put_may_land_late() {
        let h = [put(1, 0, None), put(2, 20, Some(30)), get(Some(1), 40, 50)];
        assert_eq!(check(&h), Ok(()));
    }

    /// Two puts that overlap may land in either order.
    #[test]
    fn overlapping_puts_land_in_either_order() {
        let h = [
            put(1, 0, Some(25)),
            put(2, 20, Some(30)),
            get(Some(1), 40, 50),
        ];
        assert_eq!(check(&h), Ok(()));
    }

    #[test]
    fn a_value_no_put_wrote_is_wrong() {
        let h = [put(1, 0, Some(10)), get(Some(7), 40, 50)];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::NeverWritten { get: h[1] }))
        );
    }

    #[test]
    fn a_put_sent_after_the_read_was_answered_cannot_be_seen() {
        let h = [get(Some(1), 0, 10), put(1, 20, Some(30))];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::FromTheFuture {
                get: h[0],
                put: h[1],
            }))
        );
    }

    #[test]
    fn other_keys_do_not_count() {
        let mut other = put(2, 20, Some(30));
        other.key = 1;
        let h = [put(1, 0, Some(10)), other, get(Some(1), 40, 50)];
        assert_eq!(check(&h), Ok(()));
    }

    /// Finding #1299: an unacknowledged write observed by one completed read
    /// took effect by that read's completion, so a later non-overlapping read
    /// returning None (lost value) must be flagged as stale.
    #[test]
    fn unacked_write_seen_then_lost_in_later_read_is_stale() {
        let h = [put(1, 0, None), get(Some(1), 10, 20), get(None, 30, 40)];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::Stale {
                get: h[2],
                seen: None,
                newer: h[0],
            }))
        );
    }

    #[test]
    fn unacked_writes_ordered_by_completed_reads_catch_rollback() {
        let h = [
            put(1, 0, None),
            get(Some(1), 10, 15),
            put(2, 20, None),
            get(Some(2), 25, 30),
            get(Some(1), 40, 50),
        ];
        assert_eq!(
            check(&h),
            Err(Box::new(Violation::Stale {
                get: h[4],
                seen: Some(h[0]),
                newer: h[2],
            }))
        );
    }

    /// Finding #1361: two overlapping writes both finish before two successive
    /// reads return A and then B. Whichever write took effect last must supply
    /// both reads; the Gibbons-Korach cycle check rejects this.
    #[test]
    fn overlapping_writes_with_contradictory_reads_are_rejected() {
        let h = [
            put(1, 0, Some(25)),
            put(2, 20, Some(30)),
            get(Some(1), 40, 50),
            get(Some(2), 60, 70),
        ];
        assert!(
            matches!(check(&h), Err(v) if matches!(*v, Violation::Cycle { key: 0, .. })),
            "expected Cycle violation, got {:?}",
            check(&h)
        );
    }

    /// Overlapping writes finishing before two concurrent reads that disagree
    /// on the final value are also non-linearizable.
    #[test]
    fn overlapping_writes_with_concurrent_contradictory_reads_are_rejected() {
        let h = [
            put(1, 0, Some(25)),
            put(2, 20, Some(30)),
            get(Some(1), 40, 60),
            get(Some(2), 45, 55),
        ];
        assert!(check(&h).is_err());
    }

    /// Three overlapping writes whose reads induce a 3-cycle A -> B -> C -> A
    /// must be rejected even though no pair directly conflicts.
    #[test]
    fn three_way_precedence_cycle_is_rejected() {
        let h = [
            put(1, 0, Some(20)),
            put(2, 10, Some(30)),
            put(3, 25, Some(40)),
            // Forces 1 -> 2 (zone_end(1)=20 < 25) and 2 -> 3 (zone_end(2)=30 < 35)
            // and 3 -> 1 (zone_end(3)=40 < 50).
            get(Some(2), 25, 35),
            get(Some(3), 35, 45),
            get(Some(1), 50, 60),
        ];
        assert!(check(&h).is_err());
    }

    /// Valid overlapping writes with concurrent reads must be accepted with
    /// zero false positives.
    #[test]
    fn valid_overlapping_writes_and_concurrent_reads_are_accepted() {
        // Linearization: Get(None)@5, Put(1)@15, Get(1)@22, Put(2)@28, Get(2)@45.
        let h = [
            get(None, 0, 20),
            put(1, 10, Some(25)),
            put(2, 20, Some(50)),
            get(Some(1), 22, 30),
            get(Some(2), 45, 60),
        ];
        assert_eq!(check(&h), Ok(()));
    }
}
