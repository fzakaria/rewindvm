//! Safe wrappers around Apple's Hypervisor.framework (ARM64).

pub mod cpu;
pub mod debug;
pub mod dirty;
pub mod kvm;
pub mod machine;
pub mod pmu;
pub mod snapshot;
pub mod state;
pub mod sys;

pub use crate::arm64::{boot, fdt, layout};

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, bail};

/// Tracks whether a VM instance already exists in this process (HVF allows
/// only one per process).
static VM_LIVE: AtomicBool = AtomicBool::new(false);

/// Turns an `hv_return_t` into a descriptive error.
pub fn check_hv(ret: sys::hv_return_t, what: &str) -> Result<()> {
    if ret == sys::HV_SUCCESS {
        return Ok(());
    }
    let name = match ret {
        sys::HV_ERROR => "HV_ERROR",
        sys::HV_BUSY => "HV_BUSY (Hypervisor.framework allows only one VM per process)",
        sys::HV_BAD_ARGUMENT => "HV_BAD_ARGUMENT",
        sys::HV_ILLEGAL_GUEST_STATE => "HV_ILLEGAL_GUEST_STATE",
        sys::HV_NO_RESOURCES => "HV_NO_RESOURCES",
        sys::HV_NO_DEVICE => "HV_NO_DEVICE",
        sys::HV_DENIED => {
            "HV_DENIED (binary must be codesigned with com.apple.security.hypervisor entitlement)"
        }
        sys::HV_FAULT => "HV_FAULT",
        sys::HV_UNSUPPORTED => "HV_UNSUPPORTED",
        _ => "unknown hv_return_t",
    };
    bail!("{what}: {name} ({:#x})", ret as u32);
}

/// The maximum intermediate physical address width this Apple Silicon host
/// supports, in bits.
pub fn max_ipa_bits() -> Result<u32> {
    let mut bits = 0u32;
    // SAFETY: `bits` is a valid out pointer.
    let ret = unsafe { sys::hv_vm_config_get_max_ipa_size(&mut bits) };
    check_hv(ret, "hv_vm_config_get_max_ipa_size")?;
    Ok(bits)
}

/// Whether this Apple Silicon host and macOS release support EL2 nested
/// virtualization in Hypervisor.framework (Apple M3+ and macOS 15+).
pub fn el2_supported() -> Result<bool> {
    let mut supported = false;
    // SAFETY: `supported` is a valid out pointer.
    let ret = unsafe { sys::hv_vm_config_get_el2_supported(&mut supported) };
    check_hv(ret, "hv_vm_config_get_el2_supported")?;
    Ok(supported)
}

/// Owns the process-global HVF VM instance and destroys it on drop.
#[derive(Debug)]
pub struct HvfVm {
    ipa_bits: u32,
    el2_enabled: bool,
    gic_layout: Option<(u64, u64, u64, u64)>,
}

impl HvfVm {
    /// Creates the HVF VM with the widest supported IPA space (up to 40 bits),
    /// without EL2 or GICv3.
    pub fn create() -> Result<Self> {
        Self::create_with_options(false, false)
    }

    /// Creates the HVF VM, optionally enabling EL2 nested virtualization and
    /// Apple's platform GICv3 device (`hv_gic_create`).
    pub fn create_with_options(nested_kvm: bool, enable_gic: bool) -> Result<Self> {
        if VM_LIVE
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            bail!(
                "cannot create a second VM in the same process: macOS Hypervisor.framework \
                 allows only one VM per process"
            );
        }
        let result = (|| -> Result<Self> {
            // SAFETY: creates a retained config object released before returning.
            let cfg = unsafe { sys::hv_vm_config_create() };
            let mut max_bits = 36u32;
            // SAFETY: valid out pointer.
            let _ = unsafe { sys::hv_vm_config_get_max_ipa_size(&mut max_bits) };
            let mut ipa_bits = max_bits.min(40);
            // SAFETY: valid config pointer and supported IPA size.
            if unsafe { sys::hv_vm_config_set_ipa_size(cfg, ipa_bits) } != sys::HV_SUCCESS {
                let mut def = 36u32;
                // SAFETY: valid out pointer.
                let _ = unsafe { sys::hv_vm_config_get_default_ipa_size(&mut def) };
                ipa_bits = def;
            }

            if nested_kvm {
                if !el2_supported()? {
                    // SAFETY: releases the config object we created.
                    unsafe { sys::os_release(cfg) };
                    bail!(
                        "nested KVM on macOS requires Apple Silicon with EL2 support (M3+ on macOS 15+)"
                    );
                }
                // SAFETY: valid config pointer.
                let ret = unsafe { sys::hv_vm_config_set_el2_enabled(cfg, true) };
                if ret != sys::HV_SUCCESS {
                    // SAFETY: releases the config object we created.
                    unsafe { sys::os_release(cfg) };
                    check_hv(ret, "hv_vm_config_set_el2_enabled")?;
                }
            }

            // SAFETY: valid config pointer.
            let ret = unsafe { sys::hv_vm_create(cfg) };
            // SAFETY: releases the config object we created.
            unsafe { sys::os_release(cfg) };
            check_hv(ret, "hv_vm_create")?;

            let gic_layout = if nested_kvm || enable_gic {
                let mut dist_size = layout::GIC_DIST_SIZE as usize;
                let mut redist_region_size = 0x2_0000usize;
                // SAFETY: valid out pointers.
                let _ = unsafe { sys::hv_gic_get_distributor_size(&mut dist_size) };
                // SAFETY: valid out pointers.
                let _ = unsafe {
                    sys::hv_gic_get_redistributor_region_size(&mut redist_region_size)
                };
                // SAFETY: creates a retained GIC config object released before returning.
                let gic_cfg = unsafe { sys::hv_gic_config_create() };
                // SAFETY: valid config pointer and aligned distributor base address.
                let r1 = unsafe {
                    sys::hv_gic_config_set_distributor_base(gic_cfg, layout::GIC_DIST_BASE)
                };
                // SAFETY: valid config pointer and aligned redistributor base address.
                let r2 = unsafe {
                    sys::hv_gic_config_set_redistributor_base(gic_cfg, layout::GIC_REDIST_BASE)
                };
                if r1 != sys::HV_SUCCESS || r2 != sys::HV_SUCCESS {
                    // SAFETY: releases the GIC config object and tears down the live VM.
                    unsafe {
                        sys::os_release(gic_cfg);
                        let _ = sys::hv_vm_destroy();
                    }
                    check_hv(r1, "hv_gic_config_set_distributor_base")?;
                    check_hv(r2, "hv_gic_config_set_redistributor_base")?;
                }
                // SAFETY: valid GIC config pointer, called after hv_vm_create and before vCPU creation.
                let gic_ret = unsafe { sys::hv_gic_create(gic_cfg) };
                // SAFETY: releases the GIC config object.
                unsafe { sys::os_release(gic_cfg) };
                if gic_ret != sys::HV_SUCCESS {
                    // SAFETY: tear down VM on GIC creation error.
                    unsafe {
                        let _ = sys::hv_vm_destroy();
                    }
                    check_hv(gic_ret, "hv_gic_create")?;
                }
                // Expose 1 vCPU's redistributor (2 * 64 KiB = 128 KiB) or the
                // reported region size (clamped cleanly before RAM_BASE).
                let mut single_redist = 0x2_0000usize;
                // SAFETY: valid out pointer.
                let _ = unsafe { sys::hv_gic_get_redistributor_size(&mut single_redist) };
                let fdt_redist_size = single_redist.max(0x2_0000).min(redist_region_size);
                Some((
                    layout::GIC_DIST_BASE,
                    dist_size as u64,
                    layout::GIC_REDIST_BASE,
                    fdt_redist_size as u64,
                ))
            } else {
                None
            };

            Ok(HvfVm {
                ipa_bits,
                el2_enabled: nested_kvm,
                gic_layout,
            })
        })();

        if result.is_err() {
            VM_LIVE.store(false, Ordering::SeqCst);
        }
        result
    }

    pub fn ipa_bits(&self) -> u32 {
        self.ipa_bits
    }

    pub fn el2_enabled(&self) -> bool {
        self.el2_enabled
    }

    pub fn gic_enabled(&self) -> bool {
        self.gic_layout.is_some()
    }

    pub fn gic_layout(&self) -> Option<(u64, u64, u64, u64)> {
        self.gic_layout
    }

    /// Asserts or deasserts a GICv3 Shared Peripheral Interrupt (SPI).
    pub fn set_gic_spi(&self, intid: u32, level: bool) -> Result<()> {
        // SAFETY: called on a live VM created with `hv_gic_create`.
        let ret = unsafe { sys::hv_gic_set_spi(intid, level) };
        check_hv(ret, "hv_gic_set_spi")
    }

    /// Captures the opaque platform GICv3 device state blob for keyframes.
    pub fn capture_gic_state(&self) -> Result<Vec<u8>> {
        // SAFETY: returns a retained GIC state object released below.
        let state = unsafe { sys::hv_gic_state_create() };
        if state.is_null() {
            bail!("hv_gic_state_create returned null");
        }
        let res = (|| -> Result<Vec<u8>> {
            let mut size = 0usize;
            // SAFETY: valid state object and out pointer.
            let size_ret = unsafe { sys::hv_gic_state_get_size(state, &mut size) };
            check_hv(size_ret, "hv_gic_state_get_size")?;
            let mut buf = vec![0u8; size];
            // SAFETY: valid state object and `buf` has length `size`.
            let data_ret = unsafe { sys::hv_gic_state_get_data(state, buf.as_mut_ptr().cast()) };
            check_hv(data_ret, "hv_gic_state_get_data")?;
            Ok(buf)
        })();
        // SAFETY: releases the retained state object.
        unsafe { sys::os_release(state) };
        res
    }

    /// Restores a previously captured platform GICv3 state blob.
    pub fn restore_gic_state(&self, data: &[u8]) -> Result<()> {
        // SAFETY: `data` points to `data.len()` valid bytes.
        let ret = unsafe { sys::hv_gic_set_state(data.as_ptr().cast(), data.len()) };
        check_hv(ret, "hv_gic_set_state")
    }

    /// Maps host memory into guest IPA space.
    ///
    /// # Safety
    /// `host_addr..host_addr + size` must remain valid and mapped for as long
    /// as this IPA range stays mapped in the VM, and both addresses and `size`
    /// must be multiples of the host page size (16 KiB on Apple Silicon).
    pub unsafe fn map(
        &self,
        host_addr: u64,
        ipa: u64,
        size: usize,
        flags: sys::hv_memory_flags_t,
    ) -> Result<()> {
        // SAFETY: caller upholds alignment and lifetime invariants.
        let ret = unsafe { sys::hv_vm_map(host_addr as *mut c_void, ipa, size, flags) };
        check_hv(ret, "hv_vm_map")
    }

    /// Unmaps a guest IPA range.
    pub fn unmap(&self, ipa: u64, size: usize) -> Result<()> {
        // SAFETY: valid IPA range previously mapped into this VM.
        let ret = unsafe { sys::hv_vm_unmap(ipa, size) };
        check_hv(ret, "hv_vm_unmap")
    }

    /// Changes stage-2 permissions on a mapped guest IPA range.
    pub fn protect(&self, ipa: u64, size: usize, flags: sys::hv_memory_flags_t) -> Result<()> {
        // SAFETY: `ipa` and `size` are page-aligned within a mapped region.
        let ret = unsafe { sys::hv_vm_protect(ipa, size, flags) };
        check_hv(ret, "hv_vm_protect")
    }
}

impl Drop for HvfVm {
    fn drop(&mut self) {
        // SAFETY: all vCPUs are dropped before HvfVm (field order in Machine).
        let _ = unsafe { sys::hv_vm_destroy() };
        VM_LIVE.store(false, Ordering::SeqCst);
    }
}

/// Owns an HVF vCPU bound to the thread that created it.
pub struct HvfVcpu {
    id: sys::hv_vcpu_t,
    exit: *const sys::hv_vcpu_exit_t,
}

impl std::fmt::Debug for HvfVcpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HvfVcpu").field("id", &self.id).finish()
    }
}

// SAFETY: HVF vCPUs are accessed by one thread at a time (as Machine enforces).
unsafe impl Send for HvfVcpu {}

impl HvfVcpu {
    pub fn create() -> Result<Self> {
        let mut id: sys::hv_vcpu_t = 0;
        let mut exit: *const sys::hv_vcpu_exit_t = std::ptr::null();
        // SAFETY: valid out pointers; null uses default vCPU config.
        let ret = unsafe { sys::hv_vcpu_create(&mut id, &mut exit, std::ptr::null_mut()) };
        check_hv(ret, "hv_vcpu_create")?;
        let vcpu = HvfVcpu { id, exit };
        // Mask the host virtual timer so it never injects asynchronous exits.
        vcpu.set_vtimer_mask(true)?;
        vcpu.set_vtimer_offset(0)?;
        Ok(vcpu)
    }

    pub fn id(&self) -> sys::hv_vcpu_t {
        self.id
    }

    pub fn run(&self) -> Result<sys::hv_vcpu_exit_t> {
        // SAFETY: `self.id` is a live vCPU owned by this thread.
        let ret = unsafe { sys::hv_vcpu_run(self.id) };
        check_hv(ret, "hv_vcpu_run")?;
        // SAFETY: `self.exit` is populated by `hv_vcpu_create` and valid until `hv_vcpu_destroy`.
        Ok(unsafe { *self.exit })
    }

    pub fn get_reg(&self, reg: u32) -> Result<u64> {
        let mut val = 0u64;
        // SAFETY: valid vCPU and out pointer.
        let ret = unsafe { sys::hv_vcpu_get_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_vcpu_get_reg")?;
        Ok(val)
    }

    pub fn set_reg(&self, reg: u32, val: u64) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_reg(self.id, reg, val) };
        check_hv(ret, "hv_vcpu_set_reg")
    }

    pub fn get_simd(&self, reg: u32) -> Result<[u8; 16]> {
        let mut val = sys::hv_simd_fp_uchar16_t::default();
        // SAFETY: valid vCPU and aligned out pointer.
        let ret = unsafe { sys::hv_vcpu_get_simd_fp_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_vcpu_get_simd_fp_reg")?;
        Ok(val.0)
    }

    pub fn set_simd(&self, reg: u32, bytes: [u8; 16]) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret =
            unsafe { sys::hv_vcpu_set_simd_fp_reg(self.id, reg, sys::hv_simd_fp_uchar16_t(bytes)) };
        check_hv(ret, "hv_vcpu_set_simd_fp_reg")
    }

    pub fn get_sys_reg(&self, reg: u16) -> Result<u64> {
        let mut val = 0u64;
        // SAFETY: valid vCPU and out pointer.
        let ret = unsafe { sys::hv_vcpu_get_sys_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_vcpu_get_sys_reg")?;
        Ok(val)
    }

    pub fn set_sys_reg(&self, reg: u16, val: u64) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_sys_reg(self.id, reg, val) };
        check_hv(ret, "hv_vcpu_set_sys_reg")
    }

    pub fn set_pending_irq(&self, pending: bool) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe {
            sys::hv_vcpu_set_pending_interrupt(self.id, sys::HV_INTERRUPT_TYPE_IRQ, pending)
        };
        check_hv(ret, "hv_vcpu_set_pending_interrupt")
    }

    pub fn set_vtimer_mask(&self, masked: bool) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_vtimer_mask(self.id, masked) };
        check_hv(ret, "hv_vcpu_set_vtimer_mask")
    }

    pub fn set_vtimer_offset(&self, offset: u64) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_vtimer_offset(self.id, offset) };
        check_hv(ret, "hv_vcpu_set_vtimer_offset")
    }

    pub fn set_trap_debug_exceptions(&self, value: bool) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_trap_debug_exceptions(self.id, value) };
        check_hv(ret, "hv_vcpu_set_trap_debug_exceptions")
    }

    pub fn set_trap_debug_reg_accesses(&self, value: bool) -> Result<()> {
        // SAFETY: valid vCPU.
        let ret = unsafe { sys::hv_vcpu_set_trap_debug_reg_accesses(self.id, value) };
        check_hv(ret, "hv_vcpu_set_trap_debug_reg_accesses")
    }

    pub fn get_icc_reg(&self, reg: u16) -> Result<u64> {
        let mut val = 0u64;
        // SAFETY: valid vCPU and out pointer on a GIC-enabled VM.
        let ret = unsafe { sys::hv_gic_get_icc_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_gic_get_icc_reg")?;
        Ok(val)
    }

    pub fn set_icc_reg(&self, reg: u16, val: u64) -> Result<()> {
        // SAFETY: valid vCPU on a GIC-enabled VM.
        let ret = unsafe { sys::hv_gic_set_icc_reg(self.id, reg, val) };
        check_hv(ret, "hv_gic_set_icc_reg")
    }

    pub fn get_ich_reg(&self, reg: u16) -> Result<u64> {
        let mut val = 0u64;
        // SAFETY: valid vCPU and out pointer on an EL2+GIC VM.
        let ret = unsafe { sys::hv_gic_get_ich_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_gic_get_ich_reg")?;
        Ok(val)
    }

    pub fn set_ich_reg(&self, reg: u16, val: u64) -> Result<()> {
        // SAFETY: valid vCPU on an EL2+GIC VM.
        let ret = unsafe { sys::hv_gic_set_ich_reg(self.id, reg, val) };
        check_hv(ret, "hv_gic_set_ich_reg")
    }

    pub fn get_icv_reg(&self, reg: u16) -> Result<u64> {
        let mut val = 0u64;
        // SAFETY: valid vCPU and out pointer on an EL2+GIC VM.
        let ret = unsafe { sys::hv_gic_get_icv_reg(self.id, reg, &mut val) };
        check_hv(ret, "hv_gic_get_icv_reg")?;
        Ok(val)
    }

    pub fn set_icv_reg(&self, reg: u16, val: u64) -> Result<()> {
        // SAFETY: valid vCPU on an EL2+GIC VM.
        let ret = unsafe { sys::hv_gic_set_icv_reg(self.id, reg, val) };
        check_hv(ret, "hv_gic_set_icv_reg")
    }
}

impl Drop for HvfVcpu {
    fn drop(&mut self) {
        // SAFETY: `self.id` is valid and owned by this struct.
        let _ = unsafe { sys::hv_vcpu_destroy(self.id) };
    }
}

/// Checks whether Hypervisor.framework is usable and the process holds the
/// `com.apple.security.hypervisor` entitlement by querying HVF or briefly
/// creating and destroying a VM if none is live.
pub fn check_available() -> Result<()> {
    if VM_LIVE.load(Ordering::SeqCst) {
        return Ok(());
    }
    let _vm = HvfVm::create()?;
    Ok(())
}
