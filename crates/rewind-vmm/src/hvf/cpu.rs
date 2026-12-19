//! ARM64 vCPU initial state and CPU model selection on Hypervisor.framework.

use anyhow::{Result, bail};

use crate::CpuModel;
use crate::hvf::kvm::Kvm;
use crate::hvf::sys;
use crate::hvf::{HvfVcpu, max_ipa_bits};

/// EL1h mode with D, A, I, F exceptions masked (`booting.rst` contract).
pub(crate) const CPSR_EL1H_DAIF_MASKED: u64 = 0x3c5;

/// EL2h mode with D, A, I, F exceptions masked (for nested virtualization / KVM in L1).
pub(crate) const CPSR_EL2H_DAIF_MASKED: u64 = 0x3c9;

/// Clean little-endian `SCTLR_EL1` with MMU and caches off and ARMv8 RES1 bits set.
pub(crate) const SCTLR_EL1_RESET: u64 = 0x30c5_0830;

/// Clean little-endian `SCTLR_EL2` with MMU and caches off and ARMv8 RES1 bits set.
pub(crate) const SCTLR_EL2_RESET: u64 = 0x30c5_0830;

/// `HCR_EL2.RW` (bit 31): EL1 execution state is AArch64.
pub(crate) const HCR_EL2_RW: u64 = 1 << 31;

/// `CNTHCTL_EL2` initial value (`EL1PCTEN | EL1PCEN` = bits 0 and 1) so EL1
/// accesses to the physical counter/timer work per Linux `booting.rst`.
const CNTHCTL_EL2_RESET: u64 = 0x3;

/// `MPIDR_EL1` for vCPU 0 (bit 31 RES1, Aff0=0) required by GICv3 affinity routing.
const MPIDR_VCPU0: u64 = 0x8000_0000;

/// Configures a freshly created ARM64 vCPU for the Linux boot protocol:
/// `X0 = dtb_gpa`, `PC = kernel_entry`, `CPSR = EL1h` (or `EL2h` when
/// `nested_kvm` is enabled) with DAIF masked, MMU off, and hides PMU / RNDR
/// ID register bits where HVF allows writing them.
pub fn setup_boot_vcpu(vcpu: &HvfVcpu, kernel_entry: u64, dtb_gpa: u64) -> Result<()> {
    setup_boot_vcpu_with_options(vcpu, kernel_entry, dtb_gpa, false, false)
}

pub fn setup_boot_vcpu_with_options(
    vcpu: &HvfVcpu,
    kernel_entry: u64,
    dtb_gpa: u64,
    nested_kvm: bool,
    gic_enabled: bool,
) -> Result<()> {
    for reg in sys::HV_REG_X0..=sys::HV_REG_X30 {
        vcpu.set_reg(reg, 0)?;
    }
    vcpu.set_reg(sys::HV_REG_X0, dtb_gpa)?;
    vcpu.set_reg(sys::HV_REG_PC, kernel_entry)?;
    vcpu.set_reg(
        sys::HV_REG_CPSR,
        if nested_kvm {
            CPSR_EL2H_DAIF_MASKED
        } else {
            CPSR_EL1H_DAIF_MASKED
        },
    )?;
    vcpu.set_reg(sys::HV_REG_FPCR, 0)?;
    vcpu.set_reg(sys::HV_REG_FPSR, 0)?;
    for q in 0..32 {
        vcpu.set_simd(q, [0u8; 16])?;
    }

    vcpu.set_sys_reg(sys::HV_SYS_REG_SCTLR_EL1, SCTLR_EL1_RESET)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_SP_EL0, 0)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_SP_EL1, 0)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_CNTKCTL_EL1, 0)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CTL_EL0, 0)?;
    vcpu.set_sys_reg(sys::HV_SYS_REG_CNTV_CVAL_EL0, 0)?;

    if nested_kvm {
        vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, MPIDR_VCPU0)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_SCTLR_EL2, SCTLR_EL2_RESET)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_HCR_EL2, HCR_EL2_RW)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_CPTR_EL2, 0)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_CNTHCTL_EL2, CNTHCTL_EL2_RESET)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_CNTVOFF_EL2, 0)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_SP_EL2, 0)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_VTTBR_EL2, 0)?;
        vcpu.set_sys_reg(sys::HV_SYS_REG_VTCR_EL2, 0)?;
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CTL_EL0, 0);
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTP_CVAL_EL0, 0);
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTHP_CTL_EL2, 0);
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_CNTHP_CVAL_EL2, 0);
    }

    configure_feature_id_regs(vcpu, nested_kvm, gic_enabled || nested_kvm)?;
    Ok(())
}

/// Configures deterministic ARM64 ID registers on a freshly created vCPU (used by
/// both cold boot and cold keyframe restore).
pub fn configure_feature_id_regs(
    vcpu: &HvfVcpu,
    nested_kvm: bool,
    gic_enabled: bool,
) -> Result<()> {
    if gic_enabled || nested_kvm {
        vcpu.set_sys_reg(sys::HV_SYS_REG_MPIDR_EL1, MPIDR_VCPU0)?;
        // Advertise GICv3 system register CPU interface (`ID_AA64PFR0_EL1.GIC` = 1, bits 27:24).
        if let Ok(pfr0) = vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64PFR0_EL1) {
            let _ = vcpu.set_sys_reg(
                sys::HV_SYS_REG_ID_AA64PFR0_EL1,
                (pfr0 & !(0xf << 24)) | (1 << 24),
            );
        }
    }
    if nested_kvm {
        // Apple HVF does not implement SME with EL2 nested virt; clear `ID_AA64PFR1_EL1.SME` (bits 27:24).
        if let Ok(pfr1) = vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64PFR1_EL1) {
            let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64PFR1_EL1, pfr1 & !(0xf << 24));
        }
    }

    // Hide guest PMU (`ID_AA64DFR0_EL1.PMUVer`, bits 11:8), hardware RNG
    // (`ID_AA64ISAR0_EL1.RNDR`, bits 63:60), and WFxT (`ID_AA64ISAR2_EL1.WFxT`,
    // bits 3:0, which compares against host CNTVCT_EL0) where HVF permits.
    if let Ok(dfr0) = vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64DFR0_EL1) {
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64DFR0_EL1, dfr0 & !(0xf << 8));
    }
    if let Ok(isar0) = vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR0_EL1) {
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR0_EL1, isar0 & !(0xf << 60));
    }
    if let Ok(isar2) = vcpu.get_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR2_EL1) {
        let _ = vcpu.set_sys_reg(sys::HV_SYS_REG_ID_AA64ISAR2_EL1, isar2 & !0xf);
    }

    Ok(())
}

/// The model a run that asks for none gets on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefaultModel {
    V3,
    V3Compat { lacking: String },
    HostOnly { lacking: String },
}

impl DefaultModel {
    pub fn model(&self) -> Result<CpuModel> {
        match self {
            DefaultModel::V3 => Ok(CpuModel::V3),
            DefaultModel::V3Compat { .. } => Ok(CpuModel::V3Compat),
            DefaultModel::HostOnly { .. } => Ok(CpuModel::Host),
        }
    }
}

/// On Apple Silicon HVF, runs always use the host ARM64 CPU model.
pub fn default_for(_kvm: &Kvm) -> Result<DefaultModel> {
    Ok(DefaultModel::HostOnly {
        lacking: "x86-64 (Apple Silicon ARM64 uses --cpu host)".into(),
    })
}

pub fn default_model(_kvm: &Kvm) -> Result<CpuModel> {
    Ok(CpuModel::Host)
}

pub fn check(_kvm: &Kvm, model: CpuModel) -> Result<()> {
    match model {
        CpuModel::Host => Ok(()),
        CpuModel::V3 | CpuModel::V3Compat => bail!(
            "Apple Silicon (ARM64) runs use `--cpu host`; `{}` is an x86-64 CPU model",
            model.cli_name()
        ),
    }
}

pub fn address_bits(_kvm: &Kvm) -> Result<u32> {
    max_ipa_bits()
}
