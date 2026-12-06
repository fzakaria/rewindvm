//! The paravirtual network device: the monitor's side of a guest's NICs.
//!
//! The guest puts the frames it sends into its send buffer and writes
//! [`pv::PORT_NET`]. The monitor takes them out and, after the machine's
//! turn, gives them to the [`Switch`](crate::cluster::Switch) at the time
//! of that write. Frames for the machine wait in [`Net::rx`] until the
//! machine's clock reaches their arrival. Then the monitor writes them
//! into the guest's receive buffer, when it is empty, and raises
//! [`pv::PENDING_NET`].
//!
//! The buffers' layout is in [`pv`] at [`pv::SHARED_NET_TX`].

use std::collections::VecDeque;

use anyhow::{Result, bail};

use crate::cluster::Frame;
use crate::pv;

/// One NIC of a guest: the network segment it is on and its MAC address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nic {
    pub vlan: usize,
    pub mac: [u8; 6],
}

impl Nic {
    /// The MAC address that QEMU gives NIC `vlan` of machine `machine` in
    /// a NixOS test, so the guest's network configuration stays the same.
    pub fn qemu(vlan: usize, machine: usize) -> Nic {
        Nic {
            vlan,
            mac: [0x52, 0x54, 0x00, 0x12, vlan as u8, machine as u8],
        }
    }
}

/// A frame the guest sent, with its time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub now: u64,
    pub vlan: usize,
    pub data: Vec<u8>,
}

/// A machine's network state.
#[derive(Clone, Debug, Default)]
pub struct Net {
    pub nics: Vec<Nic>,
    /// Frames for this machine, in delivery order, during its turn.
    pub rx: VecDeque<Frame>,
    /// Frames the guest sent during its turn, in the order sent. Only a
    /// linked machine keeps them.
    pub tx: Vec<Sent>,
    /// Whether the machine is in a cluster: a machine that replays a
    /// cluster run without its peers sends its frames nowhere.
    pub linked: bool,
    /// Frames are in the receive buffer and the VM's APIC has not taken
    /// their interrupt yet.
    pub sent: bool,
}

impl Net {
    pub fn new(nics: Vec<Nic>) -> Result<Net> {
        if nics.len() > pv::NET_NICS_MAX {
            bail!(
                "{} NICs, but a guest can have at most {}",
                nics.len(),
                pv::NET_NICS_MAX
            );
        }
        Ok(Net {
            nics,
            ..Net::default()
        })
    }

    /// The NIC on segment `vlan`.
    fn nic_on(&self, vlan: usize) -> Option<usize> {
        self.nics.iter().position(|nic| nic.vlan == vlan)
    }

    /// The NICs' count and MAC addresses, as the shared page has them at
    /// [`pv::SHARED_NET_NICS`].
    pub fn setup_bytes(&self) -> Vec<u8> {
        let mut bytes = (self.nics.len() as u32).to_le_bytes().to_vec();
        for nic in &self.nics {
            bytes.extend_from_slice(&nic.mac);
            bytes.extend_from_slice(&[0, 0]);
        }
        bytes
    }

    /// Takes the frames in the guest's send buffer `buf`, sent at `now`.
    /// An unlinked machine drops them, after it checks them as a linked
    /// one does.
    pub fn take_sent(&mut self, buf: &[u8], now: u64) -> Result<()> {
        let frames = parse_tx(buf, self.nics.len())?;
        if !self.linked {
            return Ok(());
        }
        for (nic, data) in frames {
            self.tx.push(Sent {
                now,
                vlan: self.nics[nic].vlan,
                data: data.to_vec(),
            });
        }
        Ok(())
    }

    /// The frames that have arrived by `now` and fit in a receive buffer
    /// of `size` bytes, as the buffer has them, taken from [`Net::rx`].
    /// Empty when none has arrived.
    pub fn fill_rx(&mut self, now: u64, size: usize) -> Vec<u8> {
        let size = size.min(pv::NET_BUF_MAX);
        let mut buf = Vec::new();
        while let Some(frame) = self.rx.front() {
            if frame.arrival > now {
                break;
            }
            // The switch connects a machine only to the segments of its
            // NICs, so each frame has a NIC.
            let nic = self.nic_on(frame.vlan).unwrap_or_default();
            let record = pv::NET_HEADER + frame.data.len().next_multiple_of(4);
            if buf.len() + record > size {
                break;
            }
            let frame = self.rx.pop_front().unwrap_or_else(|| unreachable!());
            buf.extend_from_slice(&(frame.data.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(nic as u16).to_le_bytes());
            buf.extend_from_slice(&[0, 0]);
            buf.extend_from_slice(&frame.data);
            buf.resize(buf.len().next_multiple_of(4), 0);
        }
        buf
    }

    /// When the next frame arrives.
    pub fn rx_at(&self) -> Option<u64> {
        self.rx.front().map(|frame| frame.arrival)
    }
}

/// The frames in a send buffer, with the NIC of each, in the order sent.
/// `nics` is the guest's count of NICs.
pub fn parse_tx(buf: &[u8], nics: usize) -> Result<Vec<(usize, &[u8])>> {
    let mut frames = Vec::new();
    let mut at = 0;
    while at < buf.len() {
        let Some(header) = buf.get(at..at + pv::NET_HEADER) else {
            bail!("the send buffer ends in a frame header at {at}");
        };
        let len = u32::from_le_bytes(header[0..4].try_into()?) as usize;
        let nic = u16::from_le_bytes(header[4..6].try_into()?) as usize;
        if len > pv::NET_FRAME_MAX {
            bail!("a frame of {len} bytes at {at} in the send buffer");
        }
        if nic >= nics {
            bail!("a frame for NIC {nic} at {at}, but the guest has {nics}");
        }
        let start = at + pv::NET_HEADER;
        let Some(data) = buf.get(start..start + len) else {
            bail!("the send buffer ends in the frame at {at}");
        };
        frames.push((nic, data));
        at = (start + len).next_multiple_of(4);
    }
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(nic: u16, data: &[u8]) -> Vec<u8> {
        let mut bytes = (data.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&nic.to_le_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes
    }

    fn frame(arrival: u64, vlan: usize, data: &[u8]) -> Frame {
        Frame {
            arrival,
            sender: 0,
            seq: arrival,
            vlan,
            data: data.to_vec(),
        }
    }

    #[test]
    fn parse_tx_reads_the_frames_in_order() {
        let mut buf = record(0, b"abcde");
        buf.extend(record(1, b"xyzw"));
        let frames = parse_tx(&buf, 2).unwrap();
        assert_eq!(frames, vec![(0, &b"abcde"[..]), (1, &b"xyzw"[..])]);
        assert!(parse_tx(&[], 0).unwrap().is_empty());
    }

    #[test]
    fn parse_tx_refuses_a_bad_buffer() {
        // A NIC the guest does not have.
        assert!(parse_tx(&record(2, b"a"), 2).is_err());
        // A frame that is too long.
        let long = vec![0; pv::NET_FRAME_MAX + 1];
        assert!(parse_tx(&record(0, &long), 1).is_err());
        // A cut header and a cut frame.
        assert!(parse_tx(&record(0, b"abcd")[..4], 1).is_err());
        assert!(parse_tx(&record(0, b"abcdef")[..10], 1).is_err());
    }

    #[test]
    fn take_sent_stamps_the_time_and_segment() {
        let mut net = Net::new(vec![Nic::qemu(1, 0), Nic::qemu(3, 0)]).unwrap();
        // An unlinked machine sends nothing, but checks the buffer.
        net.take_sent(&record(1, b"hi"), 41).unwrap();
        assert!(net.tx.is_empty());
        assert!(net.take_sent(&record(2, b"hi"), 41).is_err());
        net.linked = true;
        net.take_sent(&record(1, b"hi"), 42).unwrap();
        assert_eq!(
            net.tx,
            vec![Sent {
                now: 42,
                vlan: 3,
                data: b"hi".to_vec()
            }]
        );
    }

    #[test]
    fn fill_rx_writes_what_has_arrived_and_fits() {
        let mut net = Net::new(vec![Nic::qemu(1, 0), Nic::qemu(2, 0)]).unwrap();
        net.rx.extend([
            frame(10, 2, b"abc"),
            frame(20, 1, b"defgh"),
            frame(30, 1, b"late"),
        ]);
        // Nothing has arrived yet.
        assert!(net.fill_rx(5, 4096).is_empty());
        assert_eq!(net.rx_at(), Some(10));

        // Two have arrived, but only one fits.
        let buf = net.fill_rx(25, 8 + 4 + 8);
        assert_eq!(buf, record(1, b"abc"));
        let buf = net.fill_rx(25, 4096);
        assert_eq!(buf, record(0, b"defgh"));
        assert_eq!(net.rx_at(), Some(30));
        assert_eq!(parse_tx(&buf, 2).unwrap(), vec![(0, &b"defgh"[..])]);
    }

    #[test]
    fn setup_bytes_list_the_macs() {
        let net = Net::new(vec![Nic::qemu(1, 2)]).unwrap();
        assert_eq!(
            net.setup_bytes(),
            vec![1, 0, 0, 0, 0x52, 0x54, 0x00, 0x12, 1, 2, 0, 0]
        );
        assert!(Net::new(vec![Nic::qemu(1, 0); pv::NET_NICS_MAX + 1]).is_err());
    }
}
