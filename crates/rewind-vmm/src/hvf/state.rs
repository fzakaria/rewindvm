//! Named ARM64 machine state for keyframe comparison on Hypervisor.framework.

use anyhow::Result;
use serde::Serialize;

use crate::hvf::snapshot::Keyframe;
use crate::hvf::sys;

type Field = (String, Vec<u8>);

/// A named piece of machine state that differs between two keyframes, in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StateDifference {
    pub name: String,
    pub left: String,
    pub right: String,
}

/// Host-dependent state left out of keyframe comparisons.
pub const IGNORED: &[(&str, &str)] = &[
    (
        "CNTV_CTL_EL0",
        "virtual timer control register; the Rewind ARM64 guest uses its paravirtual timer \
         and masks the architectural vtimer",
    ),
    (
        "CNTV_CVAL_EL0",
        "virtual timer compare value; unused by the Rewind ARM64 guest",
    ),
];

/// Every architectural EL0/EL1 system register captured in an ARM64 keyframe,
/// in deterministic order.
pub(crate) const SAVED_SYS_REGS: &[(u16, &str)] = &[
    (sys::HV_SYS_REG_SCTLR_EL1, "SCTLR_EL1"),
    (sys::HV_SYS_REG_CPACR_EL1, "CPACR_EL1"),
    (sys::HV_SYS_REG_TTBR0_EL1, "TTBR0_EL1"),
    (sys::HV_SYS_REG_TTBR1_EL1, "TTBR1_EL1"),
    (sys::HV_SYS_REG_TCR_EL1, "TCR_EL1"),
    (sys::HV_SYS_REG_MAIR_EL1, "MAIR_EL1"),
    (sys::HV_SYS_REG_AMAIR_EL1, "AMAIR_EL1"),
    (sys::HV_SYS_REG_VBAR_EL1, "VBAR_EL1"),
    (sys::HV_SYS_REG_SP_EL0, "SP_EL0"),
    (sys::HV_SYS_REG_SP_EL1, "SP_EL1"),
    (sys::HV_SYS_REG_SPSR_EL1, "SPSR_EL1"),
    (sys::HV_SYS_REG_ELR_EL1, "ELR_EL1"),
    (sys::HV_SYS_REG_ESR_EL1, "ESR_EL1"),
    (sys::HV_SYS_REG_FAR_EL1, "FAR_EL1"),
    (sys::HV_SYS_REG_PAR_EL1, "PAR_EL1"),
    (sys::HV_SYS_REG_AFSR0_EL1, "AFSR0_EL1"),
    (sys::HV_SYS_REG_AFSR1_EL1, "AFSR1_EL1"),
    (sys::HV_SYS_REG_CONTEXTIDR_EL1, "CONTEXTIDR_EL1"),
    (sys::HV_SYS_REG_TPIDR_EL1, "TPIDR_EL1"),
    (sys::HV_SYS_REG_TPIDR_EL0, "TPIDR_EL0"),
    (sys::HV_SYS_REG_TPIDRRO_EL0, "TPIDRRO_EL0"),
    (sys::HV_SYS_REG_CNTKCTL_EL1, "CNTKCTL_EL1"),
    (sys::HV_SYS_REG_CSSELR_EL1, "CSSELR_EL1"),
    (sys::HV_SYS_REG_MDSCR_EL1, "MDSCR_EL1"),
    (sys::HV_SYS_REG_MDCCINT_EL1, "MDCCINT_EL1"),
    (sys::HV_SYS_REG_APIAKEYLO_EL1, "APIAKEYLO_EL1"),
    (sys::HV_SYS_REG_APIAKEYHI_EL1, "APIAKEYHI_EL1"),
    (sys::HV_SYS_REG_APIBKEYLO_EL1, "APIBKEYLO_EL1"),
    (sys::HV_SYS_REG_APIBKEYHI_EL1, "APIBKEYHI_EL1"),
    (sys::HV_SYS_REG_APDAKEYLO_EL1, "APDAKEYLO_EL1"),
    (sys::HV_SYS_REG_APDAKEYHI_EL1, "APDAKEYHI_EL1"),
    (sys::HV_SYS_REG_APDBKEYLO_EL1, "APDBKEYLO_EL1"),
    (sys::HV_SYS_REG_APDBKEYHI_EL1, "APDBKEYHI_EL1"),
    (sys::HV_SYS_REG_APGAKEYLO_EL1, "APGAKEYLO_EL1"),
    (sys::HV_SYS_REG_APGAKEYHI_EL1, "APGAKEYHI_EL1"),
];

/// Architectural EL2 system registers captured when `nested_kvm` is enabled.
pub(crate) const SAVED_EL2_SYS_REGS: &[(u16, &str)] = &[
    (sys::HV_SYS_REG_SCTLR_EL2, "SCTLR_EL2"),
    (sys::HV_SYS_REG_HCR_EL2, "HCR_EL2"),
    (sys::HV_SYS_REG_CPTR_EL2, "CPTR_EL2"),
    (sys::HV_SYS_REG_MDCR_EL2, "MDCR_EL2"),
    (sys::HV_SYS_REG_TTBR0_EL2, "TTBR0_EL2"),
    (sys::HV_SYS_REG_TTBR1_EL2, "TTBR1_EL2"),
    (sys::HV_SYS_REG_TCR_EL2, "TCR_EL2"),
    (sys::HV_SYS_REG_MAIR_EL2, "MAIR_EL2"),
    (sys::HV_SYS_REG_VBAR_EL2, "VBAR_EL2"),
    (sys::HV_SYS_REG_SP_EL2, "SP_EL2"),
    (sys::HV_SYS_REG_SPSR_EL2, "SPSR_EL2"),
    (sys::HV_SYS_REG_ELR_EL2, "ELR_EL2"),
    (sys::HV_SYS_REG_ESR_EL2, "ESR_EL2"),
    (sys::HV_SYS_REG_FAR_EL2, "FAR_EL2"),
    (sys::HV_SYS_REG_HPFAR_EL2, "HPFAR_EL2"),
    (sys::HV_SYS_REG_TPIDR_EL2, "TPIDR_EL2"),
    (sys::HV_SYS_REG_VMPIDR_EL2, "VMPIDR_EL2"),
    (sys::HV_SYS_REG_VPIDR_EL2, "VPIDR_EL2"),
    (sys::HV_SYS_REG_VTCR_EL2, "VTCR_EL2"),
    (sys::HV_SYS_REG_VTTBR_EL2, "VTTBR_EL2"),
    (sys::HV_SYS_REG_CNTHCTL_EL2, "CNTHCTL_EL2"),
    (sys::HV_SYS_REG_CNTVOFF_EL2, "CNTVOFF_EL2"),
];

/// GICv3 ICC CPU interface registers captured when GICv3 is enabled.
pub(crate) const SAVED_GIC_ICC_REGS: &[(u16, &str)] = &[
    (sys::HV_GIC_ICC_REG_SRE_EL1, "ICC_SRE_EL1"),
    (sys::HV_GIC_ICC_REG_SRE_EL2, "ICC_SRE_EL2"),
    (sys::HV_GIC_ICC_REG_CTLR_EL1, "ICC_CTLR_EL1"),
    (sys::HV_GIC_ICC_REG_PMR_EL1, "ICC_PMR_EL1"),
    (sys::HV_GIC_ICC_REG_BPR0_EL1, "ICC_BPR0_EL1"),
    (sys::HV_GIC_ICC_REG_BPR1_EL1, "ICC_BPR1_EL1"),
    (sys::HV_GIC_ICC_REG_AP0R0_EL1, "ICC_AP0R0_EL1"),
    (sys::HV_GIC_ICC_REG_AP1R0_EL1, "ICC_AP1R0_EL1"),
    (sys::HV_GIC_ICC_REG_IGRPEN0_EL1, "ICC_IGRPEN0_EL1"),
    (sys::HV_GIC_ICC_REG_IGRPEN1_EL1, "ICC_IGRPEN1_EL1"),
];

/// GICv3 ICH virtualization control registers captured when EL2 + GICv3 is enabled.
pub(crate) const SAVED_GIC_ICH_REGS: &[(u16, &str)] = &[
    (sys::HV_GIC_ICH_REG_HCR_EL2, "ICH_HCR_EL2"),
    (sys::HV_GIC_ICH_REG_VMCR_EL2, "ICH_VMCR_EL2"),
    (sys::HV_GIC_ICH_REG_AP0R0_EL2, "ICH_AP0R0_EL2"),
    (sys::HV_GIC_ICH_REG_AP1R0_EL2, "ICH_AP1R0_EL2"),
    (sys::HV_GIC_ICH_REG_LR0_EL2, "ICH_LR0_EL2"),
    (sys::HV_GIC_ICH_REG_LR1_EL2, "ICH_LR1_EL2"),
    (sys::HV_GIC_ICH_REG_LR2_EL2, "ICH_LR2_EL2"),
    (sys::HV_GIC_ICH_REG_LR3_EL2, "ICH_LR3_EL2"),
    (sys::HV_GIC_ICH_REG_LR4_EL2, "ICH_LR4_EL2"),
    (sys::HV_GIC_ICH_REG_LR5_EL2, "ICH_LR5_EL2"),
    (sys::HV_GIC_ICH_REG_LR6_EL2, "ICH_LR6_EL2"),
    (sys::HV_GIC_ICH_REG_LR7_EL2, "ICH_LR7_EL2"),
    (sys::HV_GIC_ICH_REG_LR8_EL2, "ICH_LR8_EL2"),
    (sys::HV_GIC_ICH_REG_LR9_EL2, "ICH_LR9_EL2"),
    (sys::HV_GIC_ICH_REG_LR10_EL2, "ICH_LR10_EL2"),
    (sys::HV_GIC_ICH_REG_LR11_EL2, "ICH_LR11_EL2"),
    (sys::HV_GIC_ICH_REG_LR12_EL2, "ICH_LR12_EL2"),
    (sys::HV_GIC_ICH_REG_LR13_EL2, "ICH_LR13_EL2"),
    (sys::HV_GIC_ICH_REG_LR14_EL2, "ICH_LR14_EL2"),
    (sys::HV_GIC_ICH_REG_LR15_EL2, "ICH_LR15_EL2"),
];

/// GICv3 ICV virtual CPU interface registers captured when EL2 + GICv3 is enabled.
pub(crate) const SAVED_GIC_ICV_REGS: &[(u16, &str)] = &[
    (sys::HV_GIC_ICV_REG_CTLR_EL1, "ICV_CTLR_EL1"),
    (sys::HV_GIC_ICV_REG_PMR_EL1, "ICV_PMR_EL1"),
    (sys::HV_GIC_ICV_REG_BPR0_EL1, "ICV_BPR0_EL1"),
    (sys::HV_GIC_ICV_REG_BPR1_EL1, "ICV_BPR1_EL1"),
    (sys::HV_GIC_ICV_REG_AP0R0_EL1, "ICV_AP0R0_EL1"),
    (sys::HV_GIC_ICV_REG_AP1R0_EL1, "ICV_AP1R0_EL1"),
    (sys::HV_GIC_ICV_REG_IGRPEN0_EL1, "ICV_IGRPEN0_EL1"),
    (sys::HV_GIC_ICV_REG_IGRPEN1_EL1, "ICV_IGRPEN1_EL1"),
];

pub fn sys_reg_name(id: u16) -> String {
    SAVED_SYS_REGS
        .iter()
        .chain(SAVED_EL2_SYS_REGS.iter())
        .find(|&&(r, _)| r == id)
        .map_or_else(|| format!("sysreg {id:#06x}"), |&(_, name)| name.to_string())
}

pub fn gic_reg_name(table: &[(u16, &str)], id: u16) -> String {
    table
        .iter()
        .find(|&&(r, _)| r == id)
        .map_or_else(|| format!("gicreg {id:#06x}"), |&(_, name)| name.to_string())
}

fn core_reg_name(i: usize) -> String {
    match i {
        0..=30 => format!("X{i}"),
        31 => "PC".into(),
        32 => "FPCR".into(),
        33 => "FPSR".into(),
        34 => "CPSR".into(),
        _ => format!("REG{i}"),
    }
}

fn ignored(name: &str) -> bool {
    IGNORED.iter().any(|(prefix, _)| name.starts_with(prefix))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

impl Keyframe {
    /// Named state differences between this keyframe and `other`.
    pub fn state_differences(&self, other: &Keyframe) -> Result<Vec<StateDifference>> {
        let (left, right) = (self.fields(), other.fields());
        let lookup = |fields: &[Field]| -> std::collections::HashMap<String, Vec<u8>> {
            fields.iter().cloned().collect()
        };
        let (ours, theirs) = (lookup(&left), lookup(&right));

        let mut names: Vec<&str> = left.iter().map(|(n, _)| n.as_str()).collect();
        names.extend(
            right
                .iter()
                .map(|(n, _)| n.as_str())
                .filter(|n| !ours.contains_key(*n)),
        );
        let mut diffs = Vec::new();
        for name in names {
            let (a, b) = (
                ours.get(name).map_or(&[][..], Vec::as_slice),
                theirs.get(name).map_or(&[][..], Vec::as_slice),
            );
            if a == b || ignored(name) {
                continue;
            }
            diffs.push(StateDifference {
                name: name.to_string(),
                left: hex(a),
                right: hex(b),
            });
        }
        Ok(diffs)
    }

    fn fields(&self) -> Vec<Field> {
        let c = &self.cpu;
        let mut fields = Vec::new();
        for (i, &val) in c.regs.iter().enumerate() {
            fields.push((core_reg_name(i), val.to_le_bytes().to_vec()));
        }
        for (q, bytes) in c.simd.iter().enumerate() {
            fields.push((format!("Q{q}"), bytes.to_vec()));
        }
        for &(id, val) in &c.sys_regs {
            fields.push((sys_reg_name(id), val.to_le_bytes().to_vec()));
        }
        for &(id, val) in &c.gic_icc_regs {
            fields.push((gic_reg_name(SAVED_GIC_ICC_REGS, id), val.to_le_bytes().to_vec()));
        }
        for &(id, val) in &c.gic_ich_regs {
            fields.push((gic_reg_name(SAVED_GIC_ICH_REGS, id), val.to_le_bytes().to_vec()));
        }
        for &(id, val) in &c.gic_icv_regs {
            fields.push((gic_reg_name(SAVED_GIC_ICV_REGS, id), val.to_le_bytes().to_vec()));
        }
        for (i, blob) in self.irqchips.iter().enumerate() {
            fields.push((format!("irqchip[{i}]"), blob.clone()));
        }
        fields.push(("irq_pending".into(), vec![u8::from(c.irq_pending)]));

        let d = &self.devices;
        for (name, val) in [
            ("monitor clock", d.now),
            ("monitor timer", d.deadline.unwrap_or(u64::MAX)),
            ("monitor shared page", d.shared.unwrap_or(u64::MAX)),
            ("monitor step", d.step),
            ("monitor branch count", d.branches),
            ("monitor idle", u64::from(d.idle)),
        ] {
            fields.push((name.to_string(), val.to_le_bytes().to_vec()));
        }
        fields.extend(d.virtio.state_fields());
        fields
    }
}
