//! ARM64 guest physical memory map shared by Hypervisor.framework and ARM64 KVM.
//!
//! Guest RAM starts at 1 GiB (`0x4000_0000`, matching QEMU `virt` and Linux
//! arm64 conventions). The Rewind paravirtual MMIO register page lives at
//! `0x0900_0000` (4 KiB). Persistent-memory devices (input image and optional
//! extras slot) are placed above RAM and advertised in the FDT as
//! `compatible = "pmem-region"` nodes.

/// Guest architectural page size (Linux arm64 4 KiB granule).
pub const PAGE_SIZE: usize = 4096;

/// Alignment required for host memory mappings (16 KiB covers both 4 KiB and
/// 16 KiB ARM64 hosts, including Apple Silicon macOS and Asahi Linux).
pub const HOST_PAGE_SIZE: usize = 16384;

/// Guest physical address of RAM byte 0 (1 GiB).
pub const RAM_BASE: u64 = 0x4000_0000;

/// Guest physical address of the Rewind paravirtual MMIO register page.
pub const REWIND_MMIO_BASE: u64 = 0x0900_0000;

/// Length of the Rewind paravirtual MMIO register page.
pub const REWIND_MMIO_SIZE: u64 = PAGE_SIZE as u64;

/// Guest physical address of the VirtIO-MMIO `virtio-fs` device for coverage DAX.
pub const VIRTIO_FS_MMIO_BASE: u64 = 0x0901_0000;

/// Length of the VirtIO-MMIO `virtio-fs` register page.
pub const VIRTIO_FS_MMIO_SIZE: u64 = PAGE_SIZE as u64;

/// Guest physical address of the VirtIO-MMIO `virtio-vsock` device.
pub const VIRTIO_VSOCK_MMIO_BASE: u64 = 0x0902_0000;

/// Length of the VirtIO-MMIO `virtio-vsock` register page.
pub const VIRTIO_VSOCK_MMIO_SIZE: u64 = PAGE_SIZE as u64;

/// Guest physical addresses and sizes of VirtIO-MMIO net, GPU, and input devices.
pub const VIRTIO_NET_MMIO_BASE: u64 = 0x0903_0000;
pub const VIRTIO_NET_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_GPU_MMIO_BASE: u64 = 0x0904_0000;
pub const VIRTIO_GPU_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_INPUT_PTR_MMIO_BASE: u64 = 0x0905_0000;
pub const VIRTIO_INPUT_PTR_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_INPUT_KBD_MMIO_BASE: u64 = 0x0906_0000;
pub const VIRTIO_INPUT_KBD_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_BLK_MMIO_BASE: u64 = 0x0907_0000;
pub const VIRTIO_BLK_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_CONSOLE_MMIO_BASE: u64 = 0x0908_0000;
pub const VIRTIO_CONSOLE_MMIO_SIZE: u64 = PAGE_SIZE as u64;
pub const VIRTIO_RNG_MMIO_BASE: u64 = 0x0909_0000;
pub const VIRTIO_RNG_MMIO_SIZE: u64 = PAGE_SIZE as u64;

/// Monitor-private read-only page holding architectural AArch64 `TLBI`
/// trampolines executed during in-place restore/rewind to invalidate stale
/// Stage-1 (and EL2/Stage-2 when `nested_kvm` is active) TLB entries.
pub const TLBI_TRAMPOLINE_IPA: u64 = 0x090f_0000;

/// Unmapped IPA written by the `TLBI` trampoline to trap straight back to the
/// VMM once TLB invalidation completes.
pub const TLBI_EXIT_IPA: u64 = TLBI_TRAMPOLINE_IPA + HOST_PAGE_SIZE as u64;

/// Byte offset of the EL2 (`nested_kvm`) `TLBI` trampoline inside
/// [`TLBI_TRAMPOLINE_IPA`].
pub const TLBI_TRAMPOLINE_EL2_OFFSET: u64 = 16;

/// Architectural AArch64 `TLBI` trampolines written to [`TLBI_TRAMPOLINE_IPA`]:
/// - Offset 0 (EL1): `tlbi vmalle1is; dsb ish; isb; str xzr, [x0]`
/// - Offset 16 (EL2): `tlbi alle2is; tlbi alle1is; dsb ish; isb; str xzr, [x0]`
pub const TLBI_TRAMPOLINE_WORDS: [u32; 9] = [
    0xd508_831f, // tlbi vmalle1is
    0xd503_3b9f, // dsb ish
    0xd503_3fdf, // isb
    0xf900_001f, // str xzr, [x0]
    0xd50c_831f, // tlbi alle2is
    0xd50c_839f, // tlbi alle1is
    0xd503_3b9f, // dsb ish
    0xd503_3fdf, // isb
    0xf900_001f, // str xzr, [x0]
];

/// Guest physical address of the ARM GICv3 distributor (`GICD`) when nested
/// virtualization / GICv3 is enabled (64 KiB aligned).
pub const GIC_DIST_BASE: u64 = 0x0800_0000;

/// Architectural size of the GICv3 distributor register frame (64 KiB).
pub const GIC_DIST_SIZE: u64 = 0x1_0000;

/// Guest physical address of the ARM GICv3 redistributor region (`GICR`),
/// placed above `REWIND_MMIO_BASE` (`0x0900_0000`) and well below `RAM_BASE`
/// (`0x4000_0000`) with 32 MiB alignment so HVF's full redistributor region
/// never overlaps Rewind's MMIO page.
pub const GIC_REDIST_BASE: u64 = 0x0a00_0000;

/// SPI number (0-based, relative to INTID 32) used by Rewind's paravirtual
/// event interrupt when GICv3 is enabled (`INTID = 32 + 1 = 33`).
pub const REWIND_GIC_SPI: u32 = 1;

/// Full GIC INTID for Rewind's paravirtual event interrupt (`32 + REWIND_GIC_SPI`).
pub const REWIND_GIC_SPI_INTID: u32 = 32 + REWIND_GIC_SPI;

/// SPI number (0-based, relative to INTID 32) used by VirtIO-MMIO `virtio-fs`.
pub const VIRTIO_FS_SPI: u32 = 2;

/// Full GIC INTID for VirtIO-MMIO `virtio-fs` (`32 + VIRTIO_FS_SPI`).
pub const VIRTIO_FS_SPI_INTID: u32 = 32 + VIRTIO_FS_SPI;

/// GIC SPI number used by VirtIO-MMIO `virtio-vsock` (INTID 35 = SPI 3).
pub const VIRTIO_VSOCK_SPI: u32 = 3;

/// Full GIC INTID for VirtIO-MMIO `virtio-vsock` (`32 + VIRTIO_VSOCK_SPI`).
pub const VIRTIO_VSOCK_SPI_INTID: u32 = 32 + VIRTIO_VSOCK_SPI;

pub const VIRTIO_NET_SPI: u32 = 4;
pub const VIRTIO_NET_SPI_INTID: u32 = 32 + VIRTIO_NET_SPI;
pub const VIRTIO_GPU_SPI: u32 = 5;
pub const VIRTIO_GPU_SPI_INTID: u32 = 32 + VIRTIO_GPU_SPI;
pub const VIRTIO_INPUT_PTR_SPI: u32 = 6;
pub const VIRTIO_INPUT_PTR_SPI_INTID: u32 = 32 + VIRTIO_INPUT_PTR_SPI;
pub const VIRTIO_INPUT_KBD_SPI: u32 = 7;
pub const VIRTIO_INPUT_KBD_SPI_INTID: u32 = 32 + VIRTIO_INPUT_KBD_SPI;
pub const VIRTIO_BLK_SPI: u32 = 8;
pub const VIRTIO_BLK_SPI_INTID: u32 = 32 + VIRTIO_BLK_SPI;
pub const VIRTIO_CONSOLE_SPI: u32 = 9;
pub const VIRTIO_CONSOLE_SPI_INTID: u32 = 32 + VIRTIO_CONSOLE_SPI;
pub const VIRTIO_RNG_SPI: u32 = 10;
pub const VIRTIO_RNG_SPI_INTID: u32 = 32 + VIRTIO_RNG_SPI;

/// 8-byte aligned paravirtual MMIO register offsets inside `REWIND_MMIO_BASE`.
pub const MMIO_EMIT: u16 = 0x00;
pub const MMIO_CLOCK: u16 = 0x08;
pub const MMIO_TIMER: u16 = 0x10;
pub const MMIO_IDLE: u16 = 0x18;
pub const MMIO_EXIT: u16 = 0x20;
pub const MMIO_SETUP: u16 = 0x28;
pub const MMIO_IRQ_ACK: u16 = 0x30;
pub const MMIO_SERIAL: u16 = 0x38;
pub const MMIO_NET_TX: u16 = 0x40;
pub const MMIO_BLK_REQ: u16 = 0x48;

/// Maps an ARM64 Rewind MMIO register offset to the shared `pv::PORT_*` /
/// `pv::HVC_IRQ_ACK` constant.
pub const fn mmio_offset_to_port(offset: u16) -> Option<u16> {
    use crate::pv;
    match offset {
        MMIO_EMIT => Some(pv::PORT_EMIT),
        MMIO_CLOCK => Some(pv::PORT_CLOCK),
        MMIO_TIMER => Some(pv::PORT_TIMER),
        MMIO_IDLE => Some(pv::PORT_IDLE),
        MMIO_EXIT => Some(pv::PORT_EXIT),
        MMIO_SETUP => Some(pv::PORT_SETUP),
        MMIO_IRQ_ACK => Some(pv::HVC_IRQ_ACK),
        MMIO_SERIAL => Some(pv::PORT_COM1),
        MMIO_NET_TX => Some(pv::PORT_NET_TX),
        MMIO_BLK_REQ => Some(pv::PORT_BLK_REQ),
        _ => None,
    }
}

/// Maximum guest RAM supported on ARM64 (16 GiB).
pub const MEM_MAX: u64 = 16 << 30;

/// Guest physical address reserved for the extras image slot (32 GiB).
/// Fits comfortably within a 36-bit IPA space (`0 .. 64 GiB`).
pub const EXTRAS_START: u64 = 0x8_0000_0000;

/// Size of the reserved extras slot (16 GiB).
pub const EXTRAS_LEN: u64 = 16 << 30;

/// Minimum IPA width needed to reach the end of the extras slot (`32 + 16 = 48 GiB < 64 GiB`).
pub const EXTRAS_ADDRESS_BITS: u32 = 36;

/// Unmapped space between two persistent memory regions.
pub const PMEM_GAP: u64 = 2 << 20;

/// Guest physical address where the input image (`pmem0`) starts, 2 MiB aligned
/// above RAM.
pub const fn pmem_start(ram_len: u64) -> u64 {
    let align = 2 << 20;
    let end = RAM_BASE + ram_len;
    (end + align - 1) & !(align - 1)
}

/// Guest physical start addresses for the input image and each store layer,
/// placed sequentially above RAM with a [`PMEM_GAP`] between regions.
pub fn pmem_starts(ram_len: u64, lens: &[u64]) -> Vec<u64> {
    let mut at = pmem_start(ram_len);
    lens.iter()
        .map(|len| {
            let start = at;
            at = (start + len).next_multiple_of(PMEM_GAP) + PMEM_GAP;
            start
        })
        .collect()
}

/// Length of the RAM backing mapping for `mem_bytes` of guest RAM.
pub const fn ram_span(mem_bytes: u64) -> u64 {
    mem_bytes
}
