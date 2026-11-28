//! Raw FFI bindings to Apple's Hypervisor.framework on ARM64 macOS.
//!
//! Signatures and enum discriminants match the macOS SDK headers
//! (`Hypervisor/hv_vm.h`, `hv_vm_config.h`, `hv_vcpu.h`, `hv_vcpu_types.h`,
//! `hv_vcpu_config.h`).

#![allow(non_camel_case_types, dead_code, reason = "C FFI matching Apple Hypervisor.framework headers")]

use std::ffi::c_void;

pub type hv_return_t = i32;
pub type hv_ipa_t = u64;
pub type hv_memory_flags_t = u64;
pub type hv_vcpu_t = u64;
pub type hv_vm_config_t = *mut c_void;
pub type hv_vcpu_config_t = *mut c_void;
pub type hv_gic_config_t = *mut c_void;
pub type hv_gic_state_t = *mut c_void;

pub const HV_SUCCESS: hv_return_t = 0;
pub const HV_ERROR: hv_return_t = 0xfae9_4001u32 as i32;
pub const HV_BUSY: hv_return_t = 0xfae9_4002u32 as i32;
pub const HV_BAD_ARGUMENT: hv_return_t = 0xfae9_4003u32 as i32;
pub const HV_ILLEGAL_GUEST_STATE: hv_return_t = 0xfae9_4004u32 as i32;
pub const HV_NO_RESOURCES: hv_return_t = 0xfae9_4005u32 as i32;
pub const HV_NO_DEVICE: hv_return_t = 0xfae9_4006u32 as i32;
pub const HV_DENIED: hv_return_t = 0xfae9_4007u32 as i32;
pub const HV_FAULT: hv_return_t = 0xfae9_4008u32 as i32;
pub const HV_UNSUPPORTED: hv_return_t = 0xfae9_400fu32 as i32;

pub const HV_MEMORY_READ: hv_memory_flags_t = 1 << 0;
pub const HV_MEMORY_WRITE: hv_memory_flags_t = 1 << 1;
pub const HV_MEMORY_EXEC: hv_memory_flags_t = 1 << 2;

pub const HV_EXIT_REASON_CANCELED: u32 = 0;
pub const HV_EXIT_REASON_EXCEPTION: u32 = 1;
pub const HV_EXIT_REASON_VTIMER_ACTIVATED: u32 = 2;
pub const HV_EXIT_REASON_UNKNOWN: u32 = 3;

pub const HV_INTERRUPT_TYPE_IRQ: u32 = 0;
pub const HV_INTERRUPT_TYPE_FIQ: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_exception_t {
    pub syndrome: u64,
    pub virtual_address: u64,
    pub physical_address: hv_ipa_t,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct hv_vcpu_exit_t {
    pub reason: u32,
    pub exception: hv_vcpu_exit_exception_t,
}

/// 128-bit SIMD/FP register value (`hv_simd_fp_uchar16_t`).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct hv_simd_fp_uchar16_t(pub [u8; 16]);

/// General-purpose and special registers (`hv_reg_t`).
pub const HV_REG_X0: u32 = 0;
pub const HV_REG_X30: u32 = 30;
pub const HV_REG_PC: u32 = 31;
pub const HV_REG_FPCR: u32 = 32;
pub const HV_REG_FPSR: u32 = 33;
pub const HV_REG_CPSR: u32 = 34;

/// System registers (`hv_sys_reg_t`).
pub const HV_SYS_REG_DBGBVR0_EL1: u16 = 0x8004;
pub const HV_SYS_REG_DBGBCR0_EL1: u16 = 0x8005;
pub const HV_SYS_REG_DBGWVR0_EL1: u16 = 0x8006;
pub const HV_SYS_REG_DBGWCR0_EL1: u16 = 0x8007;
pub const HV_SYS_REG_DBGBVR1_EL1: u16 = 0x800c;
pub const HV_SYS_REG_DBGBCR1_EL1: u16 = 0x800d;
pub const HV_SYS_REG_DBGWVR1_EL1: u16 = 0x800e;
pub const HV_SYS_REG_DBGWCR1_EL1: u16 = 0x800f;
pub const HV_SYS_REG_MDCCINT_EL1: u16 = 0x8010;
pub const HV_SYS_REG_MDSCR_EL1: u16 = 0x8012;
pub const HV_SYS_REG_DBGBVR2_EL1: u16 = 0x8014;
pub const HV_SYS_REG_DBGBCR2_EL1: u16 = 0x8015;
pub const HV_SYS_REG_DBGWVR2_EL1: u16 = 0x8016;
pub const HV_SYS_REG_DBGWCR2_EL1: u16 = 0x8017;
pub const HV_SYS_REG_DBGBVR3_EL1: u16 = 0x801c;
pub const HV_SYS_REG_DBGBCR3_EL1: u16 = 0x801d;
pub const HV_SYS_REG_DBGWVR3_EL1: u16 = 0x801e;
pub const HV_SYS_REG_DBGWCR3_EL1: u16 = 0x801f;

pub const HV_SYS_REG_DBGBVR: [u16; 4] = [
    HV_SYS_REG_DBGBVR0_EL1,
    HV_SYS_REG_DBGBVR1_EL1,
    HV_SYS_REG_DBGBVR2_EL1,
    HV_SYS_REG_DBGBVR3_EL1,
];
pub const HV_SYS_REG_DBGBCR: [u16; 4] = [
    HV_SYS_REG_DBGBCR0_EL1,
    HV_SYS_REG_DBGBCR1_EL1,
    HV_SYS_REG_DBGBCR2_EL1,
    HV_SYS_REG_DBGBCR3_EL1,
];
pub const HV_SYS_REG_DBGWVR: [u16; 4] = [
    HV_SYS_REG_DBGWVR0_EL1,
    HV_SYS_REG_DBGWVR1_EL1,
    HV_SYS_REG_DBGWVR2_EL1,
    HV_SYS_REG_DBGWVR3_EL1,
];
pub const HV_SYS_REG_DBGWCR: [u16; 4] = [
    HV_SYS_REG_DBGWCR0_EL1,
    HV_SYS_REG_DBGWCR1_EL1,
    HV_SYS_REG_DBGWCR2_EL1,
    HV_SYS_REG_DBGWCR3_EL1,
];
pub const HV_SYS_REG_MIDR_EL1: u16 = 0xc000;
pub const HV_SYS_REG_MPIDR_EL1: u16 = 0xc005;
pub const HV_SYS_REG_ID_AA64PFR0_EL1: u16 = 0xc020;
pub const HV_SYS_REG_ID_AA64PFR1_EL1: u16 = 0xc021;
pub const HV_SYS_REG_ID_AA64DFR0_EL1: u16 = 0xc028;
pub const HV_SYS_REG_ID_AA64DFR1_EL1: u16 = 0xc029;
pub const HV_SYS_REG_ID_AA64ISAR0_EL1: u16 = 0xc030;
pub const HV_SYS_REG_ID_AA64ISAR1_EL1: u16 = 0xc031;
pub const HV_SYS_REG_ID_AA64ISAR2_EL1: u16 = 0xc032;
pub const HV_SYS_REG_ID_AA64MMFR0_EL1: u16 = 0xc038;
pub const HV_SYS_REG_ID_AA64MMFR1_EL1: u16 = 0xc039;
pub const HV_SYS_REG_ID_AA64MMFR2_EL1: u16 = 0xc03a;
pub const HV_SYS_REG_SCTLR_EL1: u16 = 0xc080;
pub const HV_SYS_REG_CPACR_EL1: u16 = 0xc082;
pub const HV_SYS_REG_TTBR0_EL1: u16 = 0xc100;
pub const HV_SYS_REG_TTBR1_EL1: u16 = 0xc101;
pub const HV_SYS_REG_TCR_EL1: u16 = 0xc102;
pub const HV_SYS_REG_APIAKEYLO_EL1: u16 = 0xc108;
pub const HV_SYS_REG_APIAKEYHI_EL1: u16 = 0xc109;
pub const HV_SYS_REG_APIBKEYLO_EL1: u16 = 0xc10a;
pub const HV_SYS_REG_APIBKEYHI_EL1: u16 = 0xc10b;
pub const HV_SYS_REG_APDAKEYLO_EL1: u16 = 0xc110;
pub const HV_SYS_REG_APDAKEYHI_EL1: u16 = 0xc111;
pub const HV_SYS_REG_APDBKEYLO_EL1: u16 = 0xc112;
pub const HV_SYS_REG_APDBKEYHI_EL1: u16 = 0xc113;
pub const HV_SYS_REG_APGAKEYLO_EL1: u16 = 0xc118;
pub const HV_SYS_REG_APGAKEYHI_EL1: u16 = 0xc119;
pub const HV_SYS_REG_SPSR_EL1: u16 = 0xc200;
pub const HV_SYS_REG_ELR_EL1: u16 = 0xc201;
pub const HV_SYS_REG_SP_EL0: u16 = 0xc208;
pub const HV_SYS_REG_AFSR0_EL1: u16 = 0xc288;
pub const HV_SYS_REG_AFSR1_EL1: u16 = 0xc289;
pub const HV_SYS_REG_ESR_EL1: u16 = 0xc290;
pub const HV_SYS_REG_FAR_EL1: u16 = 0xc300;
pub const HV_SYS_REG_PAR_EL1: u16 = 0xc3a0;
pub const HV_SYS_REG_MAIR_EL1: u16 = 0xc510;
pub const HV_SYS_REG_AMAIR_EL1: u16 = 0xc518;
pub const HV_SYS_REG_VBAR_EL1: u16 = 0xc600;
pub const HV_SYS_REG_CONTEXTIDR_EL1: u16 = 0xc681;
pub const HV_SYS_REG_TPIDR_EL1: u16 = 0xc684;
pub const HV_SYS_REG_CNTKCTL_EL1: u16 = 0xc708;
pub const HV_SYS_REG_CSSELR_EL1: u16 = 0xd000;
pub const HV_SYS_REG_TPIDR_EL0: u16 = 0xde82;
pub const HV_SYS_REG_TPIDRRO_EL0: u16 = 0xde83;
pub const HV_SYS_REG_CNTV_CTL_EL0: u16 = 0xdf19;
pub const HV_SYS_REG_CNTV_CVAL_EL0: u16 = 0xdf1a;
pub const HV_SYS_REG_SP_EL1: u16 = 0xe208;

/// Physical timer registers (available when a GIC device is created via `hv_gic_create`).
pub const HV_SYS_REG_CNTP_TVAL_EL0: u16 = 0xdf10;
pub const HV_SYS_REG_CNTP_CTL_EL0: u16 = 0xdf11;
pub const HV_SYS_REG_CNTP_CVAL_EL0: u16 = 0xdf12;

/// Exception Level 2 (EL2) system registers (available when EL2 is enabled).
pub const HV_SYS_REG_CNTHCTL_EL2: u16 = 0xe708;
pub const HV_SYS_REG_CNTHP_CTL_EL2: u16 = 0xe711;
pub const HV_SYS_REG_CNTHP_CVAL_EL2: u16 = 0xe712;
pub const HV_SYS_REG_CNTHP_TVAL_EL2: u16 = 0xe710;
pub const HV_SYS_REG_CNTVOFF_EL2: u16 = 0xe703;
pub const HV_SYS_REG_CPTR_EL2: u16 = 0xe08a;
pub const HV_SYS_REG_ELR_EL2: u16 = 0xe201;
pub const HV_SYS_REG_ESR_EL2: u16 = 0xe290;
pub const HV_SYS_REG_FAR_EL2: u16 = 0xe300;
pub const HV_SYS_REG_HCR_EL2: u16 = 0xe088;
pub const HV_SYS_REG_HPFAR_EL2: u16 = 0xe304;
pub const HV_SYS_REG_MAIR_EL2: u16 = 0xe510;
pub const HV_SYS_REG_MDCR_EL2: u16 = 0xe089;
pub const HV_SYS_REG_SCTLR_EL2: u16 = 0xe080;
pub const HV_SYS_REG_SPSR_EL2: u16 = 0xe200;
pub const HV_SYS_REG_SP_EL2: u16 = 0xf208;
pub const HV_SYS_REG_TCR_EL2: u16 = 0xe102;
pub const HV_SYS_REG_TPIDR_EL2: u16 = 0xe682;
pub const HV_SYS_REG_TTBR0_EL2: u16 = 0xe100;
pub const HV_SYS_REG_TTBR1_EL2: u16 = 0xe101;
pub const HV_SYS_REG_VBAR_EL2: u16 = 0xe600;
pub const HV_SYS_REG_VMPIDR_EL2: u16 = 0xe005;
pub const HV_SYS_REG_VPIDR_EL2: u16 = 0xe000;
pub const HV_SYS_REG_VTCR_EL2: u16 = 0xe10a;
pub const HV_SYS_REG_VTTBR_EL2: u16 = 0xe108;

/// Reserved GICv3 PPI INTIDs (`hv_gic_intid_t`).
pub const HV_GIC_INT_PERFORMANCE_MONITOR: u16 = 23;
pub const HV_GIC_INT_MAINTENANCE: u16 = 25;
pub const HV_GIC_INT_EL2_PHYSICAL_TIMER: u16 = 26;
pub const HV_GIC_INT_EL1_VIRTUAL_TIMER: u16 = 27;
pub const HV_GIC_INT_EL1_PHYSICAL_TIMER: u16 = 30;

/// GICv3 ICC CPU interface system registers (`hv_gic_icc_reg_t`).
pub const HV_GIC_ICC_REG_PMR_EL1: u16 = 0xc230;
pub const HV_GIC_ICC_REG_BPR0_EL1: u16 = 0xc643;
pub const HV_GIC_ICC_REG_AP0R0_EL1: u16 = 0xc644;
pub const HV_GIC_ICC_REG_AP1R0_EL1: u16 = 0xc648;
pub const HV_GIC_ICC_REG_RPR_EL1: u16 = 0xc65b;
pub const HV_GIC_ICC_REG_BPR1_EL1: u16 = 0xc663;
pub const HV_GIC_ICC_REG_CTLR_EL1: u16 = 0xc664;
pub const HV_GIC_ICC_REG_SRE_EL1: u16 = 0xc665;
pub const HV_GIC_ICC_REG_IGRPEN0_EL1: u16 = 0xc666;
pub const HV_GIC_ICC_REG_IGRPEN1_EL1: u16 = 0xc667;
pub const HV_GIC_ICC_REG_SRE_EL2: u16 = 0xe64d;

/// GICv3 ICH virtualization control system registers (`hv_gic_ich_reg_t`, EL2 only).
pub const HV_GIC_ICH_REG_AP0R0_EL2: u16 = 0xe640;
pub const HV_GIC_ICH_REG_AP1R0_EL2: u16 = 0xe648;
pub const HV_GIC_ICH_REG_HCR_EL2: u16 = 0xe658;
pub const HV_GIC_ICH_REG_VTR_EL2: u16 = 0xe659;
pub const HV_GIC_ICH_REG_MISR_EL2: u16 = 0xe65a;
pub const HV_GIC_ICH_REG_EISR_EL2: u16 = 0xe65b;
pub const HV_GIC_ICH_REG_ELRSR_EL2: u16 = 0xe65d;
pub const HV_GIC_ICH_REG_VMCR_EL2: u16 = 0xe65f;
pub const HV_GIC_ICH_REG_LR0_EL2: u16 = 0xe660;
pub const HV_GIC_ICH_REG_LR1_EL2: u16 = 0xe661;
pub const HV_GIC_ICH_REG_LR2_EL2: u16 = 0xe662;
pub const HV_GIC_ICH_REG_LR3_EL2: u16 = 0xe663;
pub const HV_GIC_ICH_REG_LR4_EL2: u16 = 0xe664;
pub const HV_GIC_ICH_REG_LR5_EL2: u16 = 0xe665;
pub const HV_GIC_ICH_REG_LR6_EL2: u16 = 0xe666;
pub const HV_GIC_ICH_REG_LR7_EL2: u16 = 0xe667;
pub const HV_GIC_ICH_REG_LR8_EL2: u16 = 0xe668;
pub const HV_GIC_ICH_REG_LR9_EL2: u16 = 0xe669;
pub const HV_GIC_ICH_REG_LR10_EL2: u16 = 0xe66a;
pub const HV_GIC_ICH_REG_LR11_EL2: u16 = 0xe66b;
pub const HV_GIC_ICH_REG_LR12_EL2: u16 = 0xe66c;
pub const HV_GIC_ICH_REG_LR13_EL2: u16 = 0xe66d;
pub const HV_GIC_ICH_REG_LR14_EL2: u16 = 0xe66e;
pub const HV_GIC_ICH_REG_LR15_EL2: u16 = 0xe66f;

/// GICv3 ICV virtual CPU interface system registers (`hv_gic_icv_reg_t`, EL2 only).
pub const HV_GIC_ICV_REG_PMR_EL1: u16 = 0xc230;
pub const HV_GIC_ICV_REG_BPR0_EL1: u16 = 0xc643;
pub const HV_GIC_ICV_REG_AP0R0_EL1: u16 = 0xc644;
pub const HV_GIC_ICV_REG_AP1R0_EL1: u16 = 0xc648;
pub const HV_GIC_ICV_REG_RPR_EL1: u16 = 0xc65b;
pub const HV_GIC_ICV_REG_BPR1_EL1: u16 = 0xc663;
pub const HV_GIC_ICV_REG_CTLR_EL1: u16 = 0xc664;
pub const HV_GIC_ICV_REG_SRE_EL1: u16 = 0xc665;
pub const HV_GIC_ICV_REG_IGRPEN0_EL1: u16 = 0xc666;
pub const HV_GIC_ICV_REG_IGRPEN1_EL1: u16 = 0xc667;

/// Feature registers (`hv_feature_reg_t`).
pub const HV_FEATURE_REG_ID_AA64DFR0_EL1: u32 = 0;
pub const HV_FEATURE_REG_ID_AA64ISAR0_EL1: u32 = 2;

unsafe extern "C" {
    pub fn os_release(object: *mut c_void);

    pub fn hv_vm_config_create() -> hv_vm_config_t;
    pub fn hv_vm_config_get_max_ipa_size(ipa_bit_length: *mut u32) -> hv_return_t;
    pub fn hv_vm_config_get_default_ipa_size(ipa_bit_length: *mut u32) -> hv_return_t;
    pub fn hv_vm_config_set_ipa_size(config: hv_vm_config_t, ipa_bit_length: u32) -> hv_return_t;
    pub fn hv_vm_config_get_el2_supported(el2_supported: *mut bool) -> hv_return_t;
    pub fn hv_vm_config_set_el2_enabled(config: hv_vm_config_t, el2_enabled: bool) -> hv_return_t;

    pub fn hv_gic_config_create() -> hv_gic_config_t;
    pub fn hv_gic_config_set_distributor_base(
        config: hv_gic_config_t,
        distributor_base_address: hv_ipa_t,
    ) -> hv_return_t;
    pub fn hv_gic_config_set_redistributor_base(
        config: hv_gic_config_t,
        redistributor_base_address: hv_ipa_t,
    ) -> hv_return_t;
    pub fn hv_gic_get_distributor_size(distributor_size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_redistributor_region_size(
        redistributor_region_size: *mut usize,
    ) -> hv_return_t;
    pub fn hv_gic_get_redistributor_size(redistributor_size: *mut usize) -> hv_return_t;
    pub fn hv_gic_get_spi_interrupt_range(
        spi_intid_base: *mut u32,
        spi_intid_count: *mut u32,
    ) -> hv_return_t;
    pub fn hv_gic_get_intid(interrupt: u16, intid: *mut u32) -> hv_return_t;
    pub fn hv_gic_create(gic_config: hv_gic_config_t) -> hv_return_t;
    pub fn hv_gic_set_spi(intid: u32, level: bool) -> hv_return_t;
    pub fn hv_gic_reset() -> hv_return_t;

    pub fn hv_gic_state_create() -> hv_gic_state_t;
    pub fn hv_gic_state_get_size(state: hv_gic_state_t, gic_state_size: *mut usize) -> hv_return_t;
    pub fn hv_gic_state_get_data(
        state: hv_gic_state_t,
        gic_state_data: *mut c_void,
    ) -> hv_return_t;
    pub fn hv_gic_set_state(gic_state_data: *const c_void, gic_state_size: usize) -> hv_return_t;

    pub fn hv_gic_get_icc_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_gic_set_icc_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;
    pub fn hv_gic_get_ich_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_gic_set_ich_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;
    pub fn hv_gic_get_icv_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_gic_set_icv_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;

    pub fn hv_vm_create(config: hv_vm_config_t) -> hv_return_t;
    pub fn hv_vm_destroy() -> hv_return_t;
    pub fn hv_vm_map(
        addr: *mut c_void,
        ipa: hv_ipa_t,
        size: usize,
        flags: hv_memory_flags_t,
    ) -> hv_return_t;
    pub fn hv_vm_unmap(ipa: hv_ipa_t, size: usize) -> hv_return_t;
    pub fn hv_vm_protect(ipa: hv_ipa_t, size: usize, flags: hv_memory_flags_t) -> hv_return_t;

    pub fn hv_vcpu_config_create() -> hv_vcpu_config_t;
    pub fn hv_vcpu_config_get_feature_reg(
        config: hv_vcpu_config_t,
        feature_reg: u32,
        value: *mut u64,
    ) -> hv_return_t;

    pub fn hv_vcpu_create(
        vcpu: *mut hv_vcpu_t,
        exit: *mut *const hv_vcpu_exit_t,
        config: hv_vcpu_config_t,
    ) -> hv_return_t;
    pub fn hv_vcpu_destroy(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpu_run(vcpu: hv_vcpu_t) -> hv_return_t;
    pub fn hv_vcpus_exit(vcpus: *mut hv_vcpu_t, vcpu_count: u32) -> hv_return_t;

    pub fn hv_vcpu_get_reg(vcpu: hv_vcpu_t, reg: u32, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_reg(vcpu: hv_vcpu_t, reg: u32, value: u64) -> hv_return_t;

    pub fn hv_vcpu_get_simd_fp_reg(
        vcpu: hv_vcpu_t,
        reg: u32,
        value: *mut hv_simd_fp_uchar16_t,
    ) -> hv_return_t;
    pub fn hv_vcpu_set_simd_fp_reg(
        vcpu: hv_vcpu_t,
        reg: u32,
        value: hv_simd_fp_uchar16_t,
    ) -> hv_return_t;

    pub fn hv_vcpu_get_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: *mut u64) -> hv_return_t;
    pub fn hv_vcpu_set_sys_reg(vcpu: hv_vcpu_t, reg: u16, value: u64) -> hv_return_t;

    pub fn hv_vcpu_set_pending_interrupt(
        vcpu: hv_vcpu_t,
        intr_type: u32,
        pending: bool,
    ) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_mask(vcpu: hv_vcpu_t, vtimer_is_masked: bool) -> hv_return_t;
    pub fn hv_vcpu_set_vtimer_offset(vcpu: hv_vcpu_t, vtimer_offset: u64) -> hv_return_t;

    pub fn hv_vcpu_set_trap_debug_exceptions(vcpu: hv_vcpu_t, value: bool) -> hv_return_t;
    pub fn hv_vcpu_set_trap_debug_reg_accesses(vcpu: hv_vcpu_t, value: bool) -> hv_return_t;
}
