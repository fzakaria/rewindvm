//! Where things live in guest physical memory.
//!
//! The low structures follow the layout Firecracker and most minimal
//! monitors use for the 64-bit Linux boot protocol, so the addresses are
//! ones the kernel has been booted from many times before.

/// The global descriptor table the vCPU starts with.
pub const GDT: u64 = 0x500;

/// An empty interrupt descriptor table; the kernel installs its own before
/// it enables interrupts.
pub const IDT: u64 = 0x520;

/// The boot stack pointer handed to the kernel's 64-bit entry.
pub const BOOT_STACK: u64 = 0x8ff0;

/// The zero page: `struct boot_params`.
pub const BOOT_PARAMS: u64 = 0x7000;

/// Identity page tables for the first gigabyte: one PML4, one PDPT, one page
/// directory of 2 MiB pages.
pub const PML4: u64 = 0x9000;
pub const PDPT: u64 = 0xa000;
pub const PD: u64 = 0xb000;

/// The kernel command line.
pub const CMDLINE: u64 = 0x20000;
pub const CMDLINE_MAX: usize = 4096;

/// The `setup_data` chain: the RNG seed the kernel credits at boot.
pub const SETUP_DATA: u64 = 0x21000;

/// End of conventional memory. The kernel treats the range above it, up to
/// 1 MiB, as firmware.
pub const EBDA_START: u64 = 0x9fc00;

/// Where RAM resumes above the firmware hole. The kernel's segments go
/// above it, at the physical addresses its vmlinux names (16 MiB).
pub const RAM_START: u64 = 0x10_0000;

/// Low RAM stops below the 32-bit MMIO hole, where the local APIC and I/O
/// APIC live.
pub const RAM_MAX: u64 = 0xc000_0000;

/// Guest physical address of the VirtIO-MMIO `virtio-fs` device in the 32-bit
/// MMIO hole.
pub const VIRTIO_FS_MMIO_BASE: u64 = 0xd000_0000;

/// Length of the VirtIO-MMIO `virtio-fs` register page.
pub const VIRTIO_FS_MMIO_SIZE: u64 = 4096;

/// Legacy PIC / GSI IRQ line used by VirtIO-MMIO `virtio-fs` on x86_64.
pub const VIRTIO_FS_IRQ: u32 = 5;

/// Guest physical address of the VirtIO-MMIO `virtio-vsock` device.
pub const VIRTIO_VSOCK_MMIO_BASE: u64 = 0xd000_1000;

/// Length of the VirtIO-MMIO `virtio-vsock` register page.
pub const VIRTIO_VSOCK_MMIO_SIZE: u64 = 4096;

/// Legacy PIC / GSI IRQ line used by VirtIO-MMIO `virtio-vsock` on x86_64.
pub const VIRTIO_VSOCK_IRQ: u32 = 6;

/// Guest physical address of the VirtIO-MMIO `virtio-net` device.
pub const VIRTIO_NET_MMIO_BASE: u64 = 0xd000_2000;
pub const VIRTIO_NET_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_NET_IRQ: u32 = 10;

/// Guest physical address of the VirtIO-MMIO `virtio-gpu` device.
pub const VIRTIO_GPU_MMIO_BASE: u64 = 0xd000_3000;
pub const VIRTIO_GPU_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_GPU_IRQ: u32 = 11;

/// Guest physical address of the VirtIO-MMIO `virtio-input` pointer device.
pub const VIRTIO_INPUT_PTR_MMIO_BASE: u64 = 0xd000_4000;
pub const VIRTIO_INPUT_PTR_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_INPUT_PTR_IRQ: u32 = 12;

/// Guest physical address of the VirtIO-MMIO `virtio-input` keyboard device.
pub const VIRTIO_INPUT_KBD_MMIO_BASE: u64 = 0xd000_5000;
pub const VIRTIO_INPUT_KBD_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_INPUT_KBD_IRQ: u32 = 14;

/// Guest physical address of the VirtIO-MMIO `virtio-blk` device.
pub const VIRTIO_BLK_MMIO_BASE: u64 = 0xd000_6000;
pub const VIRTIO_BLK_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_BLK_IRQ: u32 = 7;

/// Guest physical address of the VirtIO-MMIO `virtio-console` device.
pub const VIRTIO_CONSOLE_MMIO_BASE: u64 = 0xd000_7000;
pub const VIRTIO_CONSOLE_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_CONSOLE_IRQ: u32 = 9;

/// Guest physical address of the VirtIO-MMIO `virtio-rng` device.
pub const VIRTIO_RNG_MMIO_BASE: u64 = 0xd000_8000;
pub const VIRTIO_RNG_MMIO_SIZE: u64 = 4096;
pub const VIRTIO_RNG_IRQ: u32 = 15;

/// Where RAM resumes above the 32-bit MMIO hole, for a guest with more
/// memory than fits below it.
pub const HIGH_RAM_START: u64 = 0x1_0000_0000;

/// The most memory a guest can have, so that the RAM and then the input
/// image stay well below the extras slot.
pub const MEM_MAX: u64 = 32 << 30;

/// The span of guest physical addresses that `mem` bytes of RAM take, from
/// 0: all of it below the MMIO hole when it fits, else the low part, the
/// hole, and the rest from 4 GiB. The monitor maps this span as one range
/// indexed by guest physical address; the hole in it is never touched, so
/// it costs no host memory.
pub const fn ram_span(mem: u64) -> u64 {
    if mem <= RAM_MAX {
        mem
    } else {
        HIGH_RAM_START + (mem - RAM_MAX)
    }
}

/// The guest RAM below and above the MMIO hole, as (start, length) pairs,
/// for RAM of span `span` ([`ram_span`]). The high part is empty unless
/// the RAM goes past [`RAM_MAX`].
pub const fn ram_parts(span: u64) -> [(u64, u64); 2] {
    if span <= HIGH_RAM_START {
        [(0, span), (HIGH_RAM_START, 0)]
    } else {
        [(0, RAM_MAX), (HIGH_RAM_START, span - HIGH_RAM_START)]
    }
}

/// Where the input image goes, mapped as legacy persistent memory: at 4 GiB
/// when the RAM stays below the hole, else at the first GiB above the RAM.
/// A run without high RAM thus keeps the layout it was recorded with.
pub const fn pmem_start(span: u64) -> u64 {
    if span <= HIGH_RAM_START {
        HIGH_RAM_START
    } else {
        span.next_multiple_of(1 << 30)
    }
}

/// Where each persistent memory region goes, for RAM of span `span` and
/// regions of lengths `lens`: the first at [`pmem_start`], each next one
/// a [`PMEM_GAP`] after the end of the one before. Linux makes one
/// `/dev/pmemN` for each memory map entry of legacy persistent memory,
/// numbered in the order of the entries' addresses, so the devices are in
/// the order of `lens`. Linux does not merge two such entries that touch
/// (`e820_type_mergeable` in arch/x86/kernel/e820.c), and the gap keeps
/// the regions apart all the same.
pub fn pmem_starts(span: u64, lens: &[u64]) -> Vec<u64> {
    let mut at = pmem_start(span);
    lens.iter()
        .map(|len| {
            let start = at;
            at = (start + len).next_multiple_of(PMEM_GAP) + PMEM_GAP;
            start
        })
        .collect()
}

/// The unmapped space between two persistent memory regions.
pub const PMEM_GAP: u64 = 2 << 20;

/// The extras slot: persistent memory a run reserves at boot, empty, which
/// `rewind shell --with` fills in a fork with an image of more Nix
/// packages. Far above any input image, and inside the 39 physical address
/// bits the CPU model shows.
pub const EXTRAS_START: u64 = 0x40_0000_0000;
pub const EXTRAS_LEN: u64 = 64 << 30;

/// The physical address bits that reach the extras slot's last byte. KVM
/// refuses a memory slot that ends past what the host's CPU reaches.
pub const EXTRAS_ADDRESS_BITS: u32 = u64::BITS - (EXTRAS_START + EXTRAS_LEN - 1).leading_zeros();

/// The local APIC's architectural base, and the vector the monitor's
/// interrupt arrives on (Linux's HYPERVISOR_CALLBACK_VECTOR).
pub const APIC_BASE: u64 = 0xfee0_0000;
pub const CALLBACK_VECTOR: u32 = 0xf3;

/// Where guest RAM starts in guest physical memory (0 on x86-64).
pub const RAM_BASE: u64 = 0;

/// Page size, for dirty logging and the page store.
pub const PAGE_SIZE: usize = 4096;

#[cfg(test)]
mod tests {
    use super::*;

    /// RAM that fits below the MMIO hole keeps the layout of before: one
    /// part, and the input image at 4 GiB.
    #[test]
    fn low_ram_stays_below_the_hole() {
        let span = ram_span(RAM_MAX);
        assert_eq!(span, RAM_MAX);
        assert_eq!(ram_parts(span), [(0, RAM_MAX), (HIGH_RAM_START, 0)]);
        assert_eq!(pmem_start(span), 0x1_0000_0000);
    }

    /// RAM past the hole resumes at 4 GiB, and the input image goes at
    /// the first GiB after it.
    #[test]
    fn high_ram_resumes_above_the_hole() {
        let mem = 8 << 30;
        let span = ram_span(mem);
        let [(low_start, low), (high_start, high)] = ram_parts(span);
        assert_eq!((low_start, low), (0, RAM_MAX));
        assert_eq!(high_start, HIGH_RAM_START);
        assert_eq!(low + high, mem);
        assert_eq!(span, HIGH_RAM_START + high);
        assert_eq!(pmem_start(span), span);
        assert_eq!(pmem_start(span + PAGE_SIZE as u64), span + (1 << 30));
    }

    /// The most memory, with an image of the same size, stays below the
    /// extras slot.
    #[test]
    fn the_most_memory_stays_below_the_extras_slot() {
        assert!(pmem_start(ram_span(MEM_MAX)) + MEM_MAX <= EXTRAS_START);
    }

    /// Regions follow one another with a gap between them, so no two are
    /// adjacent, and the first is where a single image goes.
    #[test]
    fn pmem_regions_have_a_gap_between_them() {
        let span = ram_span(1 << 30);
        let lens = [4 << 20, (6 << 20) + 4096, 2 << 20];
        let starts = pmem_starts(span, &lens);
        assert_eq!(starts[0], pmem_start(span));
        assert_eq!(starts[1], starts[0] + (4 << 20) + PMEM_GAP);
        assert_eq!(starts[2], starts[1] + (8 << 20) + PMEM_GAP);
        assert!(pmem_starts(span, &[]).is_empty());
    }
}
