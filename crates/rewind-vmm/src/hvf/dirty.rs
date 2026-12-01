//! Dirty page tracking on Hypervisor.framework via stage-2 write protection.
//!
//! HVF does not expose a KVM-style dirty page log. Instead, when dirty logging
//! is enabled, guest RAM is mapped `HV_MEMORY_READ | HV_MEMORY_EXEC`. Each
//! guest write triggers a stage-2 data abort; we record the canonical backing
//! 16 KiB host page in `bits`, record the faulting IPA page in `unprotected`,
//! flip the faulting IPA page to `RWX` with `hv_vm_protect`, and resume. On
//! capture, only the previously unprotected IPA pages are re-protected back to
//! `RX` (coalesced into contiguous runs) and the canonical backing pages are
//! expanded into 4 KiB guest page indices.
//!
//! Splitting `bits` (canonical backing pages) from `unprotected` (faulting IPA
//! pages) keeps non-identity `virtio-fs` DAX aliases exact: writing through an
//! alias unprotects the alias IPA while marking the canonical backing RAM page
//! dirty.

use anyhow::Result;

use crate::hvf::HvfVm;
use crate::hvf::layout::{HOST_PAGE_SIZE, PAGE_SIZE, RAM_BASE};
use crate::hvf::sys::{HV_MEMORY_EXEC, HV_MEMORY_READ, HV_MEMORY_WRITE};

const GUEST_PAGES_PER_HOST: usize = HOST_PAGE_SIZE / PAGE_SIZE;
const WORD_BITS: usize = u64::BITS as usize;

/// Bitmaps of 16 KiB host pages written by the guest since the last drain.
#[derive(Debug)]
pub(crate) struct DirtyTracker {
    host_pages: usize,
    /// Canonical backing host pages modified since the last drain.
    bits: Vec<u64>,
    /// Guest IPA host pages currently mapped `RWX` that must be re-protected to `RX`.
    unprotected: Vec<u64>,
    enabled: bool,
}

impl DirtyTracker {
    pub(crate) fn new(ram_len: usize, enabled: bool) -> Self {
        let host_pages = ram_len.div_ceil(HOST_PAGE_SIZE);
        let words = host_pages.div_ceil(WORD_BITS);
        DirtyTracker {
            host_pages,
            bits: vec![0; words],
            unprotected: vec![0; words],
            enabled,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Write-protects all of guest RAM and clears the dirty bitmaps only after
    /// `hv_vm_protect` succeeds.
    pub(crate) fn arm_all(&mut self, vm: &HvfVm) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        vm.protect(
            RAM_BASE,
            self.host_pages * HOST_PAGE_SIZE,
            HV_MEMORY_READ | HV_MEMORY_EXEC,
        )?;
        self.bits.fill(0);
        self.unprotected.fill(0);
        Ok(())
    }

    /// Clears `unprotected` bits for guest IPA range `[ipa, ipa + len)` after
    /// remapping that range `RX`, without touching accumulated canonical dirty
    /// bits in `bits`.
    pub(crate) fn mark_ipa_protected(&mut self, ipa: u64, len: usize) {
        if !self.enabled || len == 0 || ipa < RAM_BASE {
            return;
        }
        let start = ((ipa - RAM_BASE) as usize) / HOST_PAGE_SIZE;
        let end = (((ipa - RAM_BASE) as usize) + len)
            .div_ceil(HOST_PAGE_SIZE)
            .min(self.host_pages);
        for h in start..end {
            self.unprotected[h / WORD_BITS] &= !(1u64 << (h % WORD_BITS));
        }
    }

    /// Handles a stage-2 write fault at guest physical address `ipa`, whose
    /// canonical backing address in guest RAM is `backing_ipa`.
    /// Returns `Ok(true)` if `ipa` lies in RAM and was unprotected for retry.
    pub(crate) fn handle_write_fault(
        &mut self,
        vm: &HvfVm,
        ipa: u64,
        backing_ipa: u64,
    ) -> Result<bool> {
        if !self.enabled || ipa < RAM_BASE || backing_ipa < RAM_BASE {
            return Ok(false);
        }
        let fault_page = ((ipa - RAM_BASE) as usize) / HOST_PAGE_SIZE;
        let backing_page = ((backing_ipa - RAM_BASE) as usize) / HOST_PAGE_SIZE;
        if fault_page >= self.host_pages || backing_page >= self.host_pages {
            return Ok(false);
        }
        self.bits[backing_page / WORD_BITS] |= 1 << (backing_page % WORD_BITS);
        self.unprotected[fault_page / WORD_BITS] |= 1 << (fault_page % WORD_BITS);
        let page_ipa = RAM_BASE + (fault_page * HOST_PAGE_SIZE) as u64;
        vm.protect(
            page_ipa,
            HOST_PAGE_SIZE,
            HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC,
        )?;
        Ok(true)
    }

    /// Drains all dirtied canonical backing pages (as 4 KiB guest page numbers
    /// relative to `RAM_BASE`), re-protects all unprotected IPA pages back to
    /// `RX`, and clears tracking bits only after each `protect` call succeeds.
    pub(crate) fn drain(&mut self, vm: &HvfVm, ram_len: usize) -> Result<Vec<usize>> {
        let max_guest_pages = ram_len / PAGE_SIZE;

        // Collect currently unprotected IPA pages without clearing bookkeeping yet.
        let mut unprotected_hosts = Vec::new();
        for (word_idx, &word) in self.unprotected.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let h = word_idx * WORD_BITS + bits.trailing_zeros() as usize;
                if h < self.host_pages {
                    unprotected_hosts.push(h);
                }
                bits &= bits - 1;
            }
        }

        // Re-protect contiguous runs of host pages; clear each run's tracking
        // bits only after `vm.protect` succeeds so a failed call never leaves
        // writable pages untracked.
        let mut i = 0;
        while i < unprotected_hosts.len() {
            let start = unprotected_hosts[i];
            let mut end = start + 1;
            while i + 1 < unprotected_hosts.len() && unprotected_hosts[i + 1] == end {
                i += 1;
                end += 1;
            }
            let ipa = RAM_BASE + (start * HOST_PAGE_SIZE) as u64;
            let len = (end - start) * HOST_PAGE_SIZE;
            vm.protect(ipa, len, HV_MEMORY_READ | HV_MEMORY_EXEC)?;
            for h in start..end {
                self.unprotected[h / WORD_BITS] &= !(1u64 << (h % WORD_BITS));
            }
            i += 1;
        }

        let mut dirty_hosts = Vec::new();
        for (word_idx, word) in self.bits.iter_mut().enumerate() {
            let mut bits = *word;
            if bits == 0 {
                continue;
            }
            *word = 0;
            while bits != 0 {
                let h = word_idx * WORD_BITS + bits.trailing_zeros() as usize;
                if h < self.host_pages {
                    dirty_hosts.push(h);
                }
                bits &= bits - 1;
            }
        }

        let mut guest_pages = Vec::with_capacity(dirty_hosts.len() * GUEST_PAGES_PER_HOST);
        for h in dirty_hosts {
            let first = h * GUEST_PAGES_PER_HOST;
            let last = (first + GUEST_PAGES_PER_HOST).min(max_guest_pages);
            guest_pages.extend(first..last);
        }
        Ok(guest_pages)
    }
}
