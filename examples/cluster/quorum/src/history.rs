//! What a client saw, and the check that it is something a single copy of
//! each key could have shown it.
//!
//! Every put writes a value no other put writes, so a read names the put it
//! saw. A read is wrong if it saw a put that real time says was overwritten
//! before the read began: a put A acknowledged before a put B of the same
//! key was sent, and B acknowledged before the read was sent, means the
//! read must not return A (or nothing). A put with no answer may have taken
//! effect at any time after it was sent, so it never makes a read wrong,
//! and a read with no answer says nothing. A read also may not return a
//! value no put wrote, or one whose put was sent after the read was
//! answered.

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
    /// `newer` was acknowledged before the read was sent and after `seen`
    /// was.
    Stale {
        get: Record,
        seen: Option<Record>,
        newer: Record,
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
        }
    }
}

/// The first wrong read in `history`, in the order the reads were sent.
pub fn check(history: &[Record]) -> Result<(), Box<Violation>> {
    let mut gets: Vec<&Record> = history
        .iter()
        .filter(|r| matches!(r.kind, Kind::Get { .. }))
        .collect();
    gets.sort_by_key(|r| (r.sent_us, r.client));

    // A write took effect no later than its own acknowledgement OR the
    // completion of any read that returned its value.
    let effective_by = |put: &Record| -> Option<u64> {
        let Kind::Put { value } = put.kind else {
            return None;
        };
        let mut bound = put.answered_us;
        for g in &gets {
            if g.key == put.key
                && g.kind == (Kind::Get { read: Some(value) })
                && let Some(ans) = g.answered_us
            {
                bound = Some(bound.map_or(ans, |b| b.min(ans)));
            }
        }
        bound
    };

    for &get in &gets {
        let Kind::Get { read } = get.kind else {
            unreachable!("filtered to gets")
        };
        let answered = get.answered_us.expect("only answered reads are recorded");
        let puts = || {
            history
                .iter()
                .filter(move |r| r.key == get.key && matches!(r.kind, Kind::Put { .. }))
        };
        let seen = match read {
            None => None,
            Some(v) => {
                let Some(put) = puts().find(|r| r.kind == Kind::Put { value: v }) else {
                    return Err(Box::new(Violation::NeverWritten { get: *get }));
                };
                if put.sent_us > answered {
                    return Err(Box::new(Violation::FromTheFuture {
                        get: *get,
                        put: *put,
                    }));
                }
                Some(put)
            }
        };
        let overwritten_by = |newer: &Record| {
            let Some(eff) = effective_by(newer) else {
                return false;
            };
            if eff >= get.sent_us {
                return false;
            }
            match seen {
                None => true,
                Some(s) => s != newer && effective_by(s).is_some_and(|a| a < newer.sent_us),
            }
        };
        if let Some(newer) = puts().find(|p| overwritten_by(p)) {
            return Err(Box::new(Violation::Stale {
                get: *get,
                seen: seen.copied(),
                newer: *newer,
            }));
        }
    }
    Ok(())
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
}
