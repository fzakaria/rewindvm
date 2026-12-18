//! Minimal, deterministic Flattened Device Tree (FDT v17) writer for
//! booting an ARM64 Linux guest on Hypervisor.framework and ARM64 KVM.

use std::collections::HashMap;

use crate::arm64::layout::{
    REWIND_GIC_SPI, REWIND_MMIO_BASE, REWIND_MMIO_SIZE, VIRTIO_BLK_MMIO_BASE, VIRTIO_BLK_MMIO_SIZE,
    VIRTIO_BLK_SPI, VIRTIO_CONSOLE_MMIO_BASE, VIRTIO_CONSOLE_MMIO_SIZE, VIRTIO_CONSOLE_SPI,
    VIRTIO_FS_MMIO_BASE, VIRTIO_FS_MMIO_SIZE, VIRTIO_FS_SPI, VIRTIO_GPU_MMIO_BASE,
    VIRTIO_GPU_MMIO_SIZE, VIRTIO_GPU_SPI, VIRTIO_INPUT_KBD_MMIO_BASE, VIRTIO_INPUT_KBD_MMIO_SIZE,
    VIRTIO_INPUT_KBD_SPI, VIRTIO_INPUT_PTR_MMIO_BASE, VIRTIO_INPUT_PTR_MMIO_SIZE,
    VIRTIO_INPUT_PTR_SPI, VIRTIO_NET_MMIO_BASE, VIRTIO_NET_MMIO_SIZE, VIRTIO_NET_SPI,
    VIRTIO_RNG_MMIO_BASE, VIRTIO_RNG_MMIO_SIZE, VIRTIO_RNG_SPI, VIRTIO_VSOCK_MMIO_BASE,
    VIRTIO_VSOCK_MMIO_SIZE, VIRTIO_VSOCK_SPI,
};

const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_VERSION: u32 = 17;
const FDT_LAST_COMP_VERSION: u32 = 16;

const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_END: u32 = 9;

/// Deterministic builder for a Device Tree Blob (`.dtb`).
#[derive(Debug, Default)]
pub struct FdtBuilder {
    struct_block: Vec<u8>,
    strings_block: Vec<u8>,
    string_offsets: HashMap<String, u32>,
}

impl FdtBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_node(&mut self, name: &str) {
        self.push_u32(FDT_BEGIN_NODE);
        self.struct_block.extend_from_slice(name.as_bytes());
        self.struct_block.push(0);
        self.align4();
    }

    pub fn end_node(&mut self) {
        self.push_u32(FDT_END_NODE);
    }

    pub fn prop_bytes(&mut self, name: &str, value: &[u8]) {
        let nameoff = self.intern_string(name);
        self.push_u32(FDT_PROP);
        self.push_u32(value.len() as u32);
        self.push_u32(nameoff);
        self.struct_block.extend_from_slice(value);
        self.align4();
    }

    pub fn prop_str(&mut self, name: &str, value: &str) {
        let mut bytes = value.as_bytes().to_vec();
        bytes.push(0);
        self.prop_bytes(name, &bytes);
    }

    pub fn prop_u32(&mut self, name: &str, value: u32) {
        self.prop_bytes(name, &value.to_be_bytes());
    }

    pub fn prop_u64(&mut self, name: &str, value: u64) {
        self.prop_bytes(name, &value.to_be_bytes());
    }

    pub fn prop_u32_slice(&mut self, name: &str, values: &[u32]) {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for &v in values {
            bytes.extend_from_slice(&v.to_be_bytes());
        }
        self.prop_bytes(name, &bytes);
    }

    pub fn prop_u64_quad(&mut self, name: &str, a: u64, b: u64, c: u64, d: u64) {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&a.to_be_bytes());
        bytes[8..16].copy_from_slice(&b.to_be_bytes());
        bytes[16..24].copy_from_slice(&c.to_be_bytes());
        bytes[24..32].copy_from_slice(&d.to_be_bytes());
        self.prop_bytes(name, &bytes);
    }

    pub fn prop_u64_pair(&mut self, name: &str, a: u64, b: u64) {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&a.to_be_bytes());
        bytes[8..].copy_from_slice(&b.to_be_bytes());
        self.prop_bytes(name, &bytes);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.push_u32(FDT_END);

        // Header (40 bytes) + 8-byte alignment -> mem_rsvmap at offset 40.
        // Empty mem_rsvmap terminator: 16 bytes of zero.
        let header_size = 40u32;
        let off_mem_rsvmap = header_size;
        let rsvmap_size = 16u32;
        let off_dt_struct = off_mem_rsvmap + rsvmap_size;
        let size_dt_struct = self.struct_block.len() as u32;
        let off_dt_strings = off_dt_struct + size_dt_struct;
        let size_dt_strings = self.strings_block.len() as u32;
        let totalsize = (off_dt_strings + size_dt_strings).next_multiple_of(8);

        let mut out = Vec::with_capacity(totalsize as usize);
        for word in [
            FDT_MAGIC,
            totalsize,
            off_dt_struct,
            off_dt_strings,
            off_mem_rsvmap,
            FDT_VERSION,
            FDT_LAST_COMP_VERSION,
            0, // boot_cpuid_phys
            size_dt_strings,
            size_dt_struct,
        ] {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&[0u8; 16]);
        out.extend_from_slice(&self.struct_block);
        out.extend_from_slice(&self.strings_block);
        out.resize(totalsize as usize, 0);
        out
    }

    fn push_u32(&mut self, value: u32) {
        self.struct_block.extend_from_slice(&value.to_be_bytes());
    }

    fn align4(&mut self) {
        while !self.struct_block.len().is_multiple_of(4) {
            self.struct_block.push(0);
        }
    }

    fn intern_string(&mut self, name: &str) -> u32 {
        if let Some(&off) = self.string_offsets.get(name) {
            return off;
        }
        let off = self.strings_block.len() as u32;
        self.strings_block.extend_from_slice(name.as_bytes());
        self.strings_block.push(0);
        self.string_offsets.insert(name.to_string(), off);
        off
    }
}

/// Parameters describing the ARM64 Rewind guest device tree.
#[derive(Debug)]
pub struct FdtConfig<'a> {
    pub ram_base: u64,
    pub ram_size: u64,
    pub cmdline: &'a str,
    pub initrd_start: u64,
    pub initrd_end: u64,
    pub seed: [u8; 32],
    pub pmem: &'a [(u64, u64)],
    pub extras: Option<(u64, u64)>,
    /// Optional `simple-framebuffer` node under `/chosen`:
    /// `(gpa, alloc_size, width, height, stride)`.
    pub framebuffer: Option<(u64, u64, u32, u32, u32)>,
    /// Optional ARM GICv3 regions `(dist_base, dist_size, redist_base, redist_size)`
    /// for EL2 nested virtualization or VirtIO SPI delivery.
    pub gic: Option<(u64, u64, u64, u64)>,
    /// Whether to expose the ARMv8 Generic Timer (`/timer`, `arm,armv8-timer`)
    /// node. Only enabled for `nested_kvm`; ordinary deterministic VMs use
    /// `/rewind` as their sole clocksource/clockevent so host wall-clock
    /// `CNTVCT_EL0` PPI 27 interrupts cannot perturb determinism.
    pub arch_timer: bool,
    /// Whether to expose the `virtio-mmio` `virtio-fs` coverage DAX device.
    pub virtio_fs: bool,
    /// Whether to expose the `virtio-mmio` `virtio-vsock` control channel.
    pub virtio_vsock: bool,
    /// Whether to expose the `virtio-mmio` `virtio-net` device.
    pub virtio_net: bool,
    /// Whether to expose `virtio-gpu` and `virtio-input` devices.
    pub virtio_fb: bool,
    /// Whether to expose the `virtio-mmio` `virtio-blk` disk device.
    pub virtio_blk: bool,
    /// Whether to expose the `virtio-mmio` `virtio-console` device.
    pub virtio_console: bool,
    /// Whether to expose the `virtio-mmio` `virtio-rng` entropy device.
    pub virtio_rng: bool,
}

/// GIC FDT interrupt specifier constants (from `arm,gic-v3.yaml`).
const GIC_FDT_IRQ_TYPE_SPI: u32 = 0;
const GIC_FDT_IRQ_TYPE_PPI: u32 = 1;
const GIC_FDT_IRQ_FLAGS_LEVEL_HI: u32 = 4;
const GIC_PHANDLE: u32 = 1;

/// Builds the complete DTB for an ARM64 Rewind guest.
pub fn build(cfg: &FdtConfig<'_>) -> Vec<u8> {
    let mut fdt = FdtBuilder::new();

    fdt.begin_node("");
    fdt.prop_str("compatible", "rewind,arm64-vm");
    fdt.prop_u32("#address-cells", 2);
    fdt.prop_u32("#size-cells", 2);
    if cfg.gic.is_some() {
        fdt.prop_u32("interrupt-parent", GIC_PHANDLE);
    }

    // /chosen
    fdt.begin_node("chosen");
    fdt.prop_str("bootargs", cfg.cmdline);
    if cfg.initrd_end > cfg.initrd_start {
        fdt.prop_u64("linux,initrd-start", cfg.initrd_start);
        fdt.prop_u64("linux,initrd-end", cfg.initrd_end);
    }
    fdt.prop_bytes("rng-seed", &cfg.seed);
    if !cfg.virtio_fb
        && let Some((fb_addr, fb_alloc_size, width, height, stride)) = cfg.framebuffer
    {
        fdt.prop_u32("#address-cells", 2);
        fdt.prop_u32("#size-cells", 2);
        fdt.prop_bytes("ranges", &[]);
        fdt.begin_node(&format!("framebuffer@{fb_addr:x}"));
        fdt.prop_str("compatible", "simple-framebuffer");
        fdt.prop_u64_pair("reg", fb_addr, fb_alloc_size);
        fdt.prop_u32("width", width);
        fdt.prop_u32("height", height);
        fdt.prop_u32("stride", stride);
        fdt.prop_str("format", "x8r8g8b8");
        fdt.prop_str("status", "okay");
        fdt.end_node();
    }
    fdt.end_node();

    // /memory
    fdt.begin_node(&format!("memory@{:x}", cfg.ram_base));
    fdt.prop_str("device_type", "memory");
    fdt.prop_u64_pair("reg", cfg.ram_base, cfg.ram_size);
    fdt.end_node();

    // /cpus
    fdt.begin_node("cpus");
    fdt.prop_u32("#address-cells", 1);
    fdt.prop_u32("#size-cells", 0);
    fdt.begin_node("cpu@0");
    fdt.prop_str("device_type", "cpu");
    fdt.prop_str("compatible", "arm,arm-v8");
    fdt.prop_u32("reg", 0);
    fdt.end_node();
    fdt.end_node();

    // /intc (GICv3) and /timer (ARMv8 Generic Timer) for EL2 / nested KVM.
    if let Some((dist_base, dist_size, redist_base, redist_size)) = cfg.gic {
        fdt.begin_node(&format!("intc@{dist_base:x}"));
        fdt.prop_str("compatible", "arm,gic-v3");
        fdt.prop_u32("#interrupt-cells", 3);
        fdt.prop_u32("#address-cells", 2);
        fdt.prop_u32("#size-cells", 2);
        fdt.prop_bytes("interrupt-controller", &[]);
        fdt.prop_u32("#redistributor-regions", 1);
        fdt.prop_u64_quad("reg", dist_base, dist_size, redist_base, redist_size);
        // vGIC maintenance interrupt: PPI 25 (25 - 16 = 9), level-high.
        fdt.prop_u32_slice(
            "interrupts",
            &[GIC_FDT_IRQ_TYPE_PPI, 25 - 16, GIC_FDT_IRQ_FLAGS_LEVEL_HI],
        );
        fdt.prop_u32("phandle", GIC_PHANDLE);
        fdt.end_node();

        // Architectural timer PPIs matching HVF `hv_gic_intid_t`:
        //   S-EL1  = 29 (PPI 13), NS-EL1 = 30 (PPI 14),
        //   Virt   = 27 (PPI 11), NS-EL2 = 26 (PPI 10).
        // Emitted only when `arch_timer` (`nested_kvm`) is requested; exposing
        // `arm,armv8-timer` on a deterministic VM lets KVM deliver wall-clock
        // PPI 27 interrupts into the in-kernel vGICv3.
        if cfg.arch_timer {
            fdt.begin_node("timer");
            fdt.prop_str("compatible", "arm,armv8-timer");
            fdt.prop_bytes("always-on", &[]);
            fdt.prop_u32_slice(
                "interrupts",
                &[
                    GIC_FDT_IRQ_TYPE_PPI,
                    29 - 16,
                    GIC_FDT_IRQ_FLAGS_LEVEL_HI,
                    GIC_FDT_IRQ_TYPE_PPI,
                    30 - 16,
                    GIC_FDT_IRQ_FLAGS_LEVEL_HI,
                    GIC_FDT_IRQ_TYPE_PPI,
                    27 - 16,
                    GIC_FDT_IRQ_FLAGS_LEVEL_HI,
                    GIC_FDT_IRQ_TYPE_PPI,
                    26 - 16,
                    GIC_FDT_IRQ_FLAGS_LEVEL_HI,
                ],
            );
            fdt.end_node();
        }
    }

    // /rewind: detected by the Rewind ARM64 Linux platform driver; exposes
    // the paravirtual MMIO register page used on both KVM and HVF.
    fdt.begin_node(&format!("rewind@{REWIND_MMIO_BASE:x}"));
    fdt.prop_str("compatible", "rewind,platform");
    fdt.prop_u64_pair("reg", REWIND_MMIO_BASE, REWIND_MMIO_SIZE);
    if cfg.gic.is_some() {
        fdt.prop_u32_slice(
            "interrupts",
            &[GIC_FDT_IRQ_TYPE_SPI, REWIND_GIC_SPI, GIC_FDT_IRQ_FLAGS_LEVEL_HI],
        );
    }
    fdt.end_node();

    // Persistent memory regions exposed as /dev/pmem0..N (image, store layers,
    // and optional extras slot).
    for &(base, len) in cfg.pmem {
        fdt.begin_node(&format!("pmem@{base:x}"));
        fdt.prop_str("compatible", "pmem-region");
        fdt.prop_u64_pair("reg", base, len);
        fdt.end_node();
    }
    if let Some((base, len)) = cfg.extras {
        fdt.begin_node(&format!("pmem@{base:x}"));
        fdt.prop_str("compatible", "pmem-region");
        fdt.prop_u64_pair("reg", base, len);
        fdt.end_node();
    }

    if cfg.virtio_fs && cfg.gic.is_some() {
        emit_virtio_mmio_node(
            &mut fdt,
            VIRTIO_FS_MMIO_BASE,
            VIRTIO_FS_MMIO_SIZE,
            VIRTIO_FS_SPI,
        );
    }
    if cfg.gic.is_some() {
        if cfg.virtio_vsock {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_VSOCK_MMIO_BASE,
                VIRTIO_VSOCK_MMIO_SIZE,
                VIRTIO_VSOCK_SPI,
            );
        }
        if cfg.virtio_net {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_NET_MMIO_BASE,
                VIRTIO_NET_MMIO_SIZE,
                VIRTIO_NET_SPI,
            );
        }
        if cfg.virtio_fb {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_GPU_MMIO_BASE,
                VIRTIO_GPU_MMIO_SIZE,
                VIRTIO_GPU_SPI,
            );
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_INPUT_PTR_MMIO_BASE,
                VIRTIO_INPUT_PTR_MMIO_SIZE,
                VIRTIO_INPUT_PTR_SPI,
            );
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_INPUT_KBD_MMIO_BASE,
                VIRTIO_INPUT_KBD_MMIO_SIZE,
                VIRTIO_INPUT_KBD_SPI,
            );
        }
        if cfg.virtio_blk {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_BLK_MMIO_BASE,
                VIRTIO_BLK_MMIO_SIZE,
                VIRTIO_BLK_SPI,
            );
        }
        if cfg.virtio_console {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_CONSOLE_MMIO_BASE,
                VIRTIO_CONSOLE_MMIO_SIZE,
                VIRTIO_CONSOLE_SPI,
            );
        }
        if cfg.virtio_rng {
            emit_virtio_mmio_node(
                &mut fdt,
                VIRTIO_RNG_MMIO_BASE,
                VIRTIO_RNG_MMIO_SIZE,
                VIRTIO_RNG_SPI,
            );
        }
    }

    fdt.end_node();
    fdt.finish()
}

fn emit_virtio_mmio_node(fdt: &mut FdtBuilder, base: u64, size: u64, spi: u32) {
    fdt.begin_node(&format!("virtio_mmio@{base:x}"));
    fdt.prop_str("compatible", "virtio,mmio");
    fdt.prop_u64_pair("reg", base, size);
    fdt.prop_u32("interrupt-parent", GIC_PHANDLE);
    fdt.prop_u32_slice(
        "interrupts",
        &[GIC_FDT_IRQ_TYPE_SPI, spi, GIC_FDT_IRQ_FLAGS_LEVEL_HI],
    );
    fdt.prop_bytes("dma-coherent", &[]);
    fdt.end_node();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fdt_header_is_valid_and_deterministic() {
        let cfg = FdtConfig {
            ram_base: 0x4000_0000,
            ram_size: 256 << 20,
            cmdline: "console=rewind",
            initrd_start: 0x4800_0000,
            initrd_end: 0x4810_0000,
            seed: [7; 32],
            pmem: &[(0x1_0000_0000, 4 << 20)],
            extras: None,
            framebuffer: Some((0x4fc0_0000, 4 << 20, 1280, 720, 1280 * 4)),
            gic: None,
            arch_timer: false,
            virtio_fs: false,
            virtio_vsock: false,
            virtio_net: false,
            virtio_fb: false,
            virtio_blk: false,
            virtio_console: false,
            virtio_rng: false,
        };
        let a = build(&cfg);
        let b = build(&cfg);
        assert_eq!(a, b);
        assert_eq!(u32::from_be_bytes(a[0..4].try_into().unwrap()), FDT_MAGIC);
        assert_eq!(
            u32::from_be_bytes(a[4..8].try_into().unwrap()) as usize,
            a.len()
        );
        assert!(a.windows(b"rewind,platform".len()).any(|w| w == b"rewind,platform"));
        assert!(a.windows(b"pmem-region".len()).any(|w| w == b"pmem-region"));
        assert!(
            a.windows(b"simple-framebuffer".len())
                .any(|w| w == b"simple-framebuffer")
        );

        let cfg_gic_only = FdtConfig {
            gic: Some((0x0800_0000, 0x1_0000, 0x0a00_0000, 0x2_0000)),
            arch_timer: false,
            ..cfg
        };
        let g_only = build(&cfg_gic_only);
        assert!(g_only.windows(b"arm,gic-v3".len()).any(|w| w == b"arm,gic-v3"));
        assert!(
            !g_only
                .windows(b"arm,armv8-timer".len())
                .any(|w| w == b"arm,armv8-timer"),
            "deterministic VirtIO GICv3 VMs must not expose arm,armv8-timer"
        );

        let cfg_gic_timer = FdtConfig {
            arch_timer: true,
            ..cfg_gic_only
        };
        let g = build(&cfg_gic_timer);
        assert!(g.windows(b"arm,gic-v3".len()).any(|w| w == b"arm,gic-v3"));
        assert!(g.windows(b"arm,armv8-timer".len()).any(|w| w == b"arm,armv8-timer"));
    }

    #[test]
    fn fdt_omits_simple_framebuffer_when_virtio_fb_is_enabled() {
        let cfg = FdtConfig {
            ram_base: 0x4000_0000,
            ram_size: 256 << 20,
            cmdline: "console=rewind",
            initrd_start: 0x4800_0000,
            initrd_end: 0x4810_0000,
            seed: [7; 32],
            pmem: &[],
            extras: None,
            framebuffer: Some((0x4fc0_0000, 4 << 20, 1280, 720, 1280 * 4)),
            gic: Some((0x0800_0000, 0x1_0000, 0x0a00_0000, 0x2_0000)),
            arch_timer: false,
            virtio_fs: false,
            virtio_vsock: true,
            virtio_net: false,
            virtio_fb: true,
            virtio_blk: true,
            virtio_console: true,
            virtio_rng: true,
        };
        let dtb = build(&cfg);
        assert!(
            dtb.windows(b"virtio,mmio".len()).any(|w| w == b"virtio,mmio"),
            "virtio-gpu/input FDT nodes must be present"
        );
        assert!(
            !dtb.windows(b"simple-framebuffer".len())
                .any(|w| w == b"simple-framebuffer"),
            "simple-framebuffer must be omitted when virtio-gpu is active so simpledrm does not claim /dev/fb0"
        );
    }
}
