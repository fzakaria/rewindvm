#!/usr/bin/env python3
"""Apply Rewind VM ARM64 guest kernel patches and hooks to a Linux 7.2 source tree.

Used both by `guest/linux/arm64/build-guest.sh` and `nix/kernel.nix` so local
and Nix builds produce the exact same patched kernel tree.
"""

import pathlib
import subprocess
import sys


def already_patched(path: pathlib.Path, marker: str) -> bool:
    return path.exists() and marker in path.read_text()


def extract_non_x86_patch(patch_path: pathlib.Path) -> str:
    lines = patch_path.read_text().splitlines(keepends=True)
    out = []
    keep = False
    i = 0
    while i < len(lines):
        line = lines[i]
        if line.startswith("diff ") or (
            line.startswith("--- ") and not (i > 0 and lines[i - 1].startswith("diff "))
        ):
            target = ""
            for j in range(i, min(i + 5, len(lines))):
                if lines[j].startswith("+++ b/"):
                    target = lines[j][6:].split("\t")[0].strip()
                    break
            keep = bool(target) and not target.startswith("arch/x86/")
        if keep:
            out.append(line)
        i += 1
    return "".join(out)


def insert_once(src: pathlib.Path, rel: str, needle: str, replacement: str, marker: str) -> None:
    p = src / rel
    text = p.read_text()
    if marker in text:
        return
    if needle not in text:
        raise RuntimeError(f"needle not found in {rel}: {needle!r}")
    p.write_text(text.replace(needle, replacement, 1))


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(f"usage: {sys.argv[0]} <repo-root> <linux-src>")
    repo = pathlib.Path(sys.argv[1])
    src = pathlib.Path(sys.argv[2])

    # Apply generic arch-independent patches directly if not yet applied.
    for patch_name, check_file, marker in [
        ("rewind-dirents.patch", "fs/readdir.c", "rewind_dirents"),
        ("rewind-trace.patch", "kernel/trace/trace.c", "CONFIG_REWIND_GUEST"),
    ]:
        if not already_patched(src / check_file, marker):
            subprocess.run(
                ["patch", "-p1", "-d", str(src), "-i", str(repo / "guest/linux" / patch_name)],
                check=True,
            )

    # Apply only the non-arch/x86 hunks from the shared kernel patches.
    for patch_name, check_file, marker in [
        ("rewind-guest.patch", "drivers/char/random.c", "rewind_rng_reseed"),
        ("rewind-switch.patch", "kernel/sched/core.c", "rewind_switch"),
        ("rewind-time.patch", "kernel/sched/core.c", "rewind_switch(current, prev)"),
        ("rewind-cpus.patch", "drivers/base/cpu.c", "rewind_user_cpus"),
    ]:
        if not already_patched(src / check_file, marker):
            filtered = extract_non_x86_patch(repo / "guest/linux" / patch_name)
            if filtered.strip():
                subprocess.run(
                    ["patch", "-p1", "-d", str(src)],
                    input=filtered,
                    text=True,
                    check=True,
                )

    # Copy ARM64 Rewind platform source & header without clobbering Linux's own hypervisor.h.
    (src / "arch/arm64/include/asm/rewind.h").write_text(
        (repo / "guest/linux/arm64/hypervisor.h").read_text()
    )
    hyp_h = src / "arch/arm64/include/asm/hypervisor.h"
    tarball = src.parent / f"{src.name}.tar.xz"
    if tarball.exists() and "__ASM_ARM64_HYPERVISOR_H" in hyp_h.read_text():
        orig = subprocess.check_output(
            ["tar", "-xOf", str(tarball), f"{src.name}/arch/arm64/include/asm/hypervisor.h"],
            text=True,
        )
        hyp_h.write_text(orig)
    hyp_text = hyp_h.read_text()
    if "#include <asm/rewind.h>" not in hyp_text:
        idx = hyp_text.rfind("#endif")
        if idx == -1:
            hyp_h.write_text(hyp_text + "\n#include <asm/rewind.h>\n")
        else:
            hyp_h.write_text(hyp_text[:idx] + "#include <asm/rewind.h>\n\n" + hyp_text[idx:])
    (src / "arch/arm64/kernel/rewind_common.h").write_text(
        (repo / "guest/linux/rewind_common.h").read_text()
    )
    (src / "arch/arm64/kernel/rewind_common.c").write_text(
        (repo / "guest/linux/rewind_common.c").read_text()
    )
    (src / "arch/arm64/kernel/rewind.c").write_text(
        (repo / "guest/linux/arm64/rewind.c").read_text()
    )

    # 1. arch/arm64/Kconfig
    insert_once(
        src,
        "arch/arm64/Kconfig",
        'source "arch/arm64/kvm/Kconfig"',
        '''config REWIND_GUEST
\tbool "Rewind VM guest support"
\tdepends on ARM64
\tselect TRACEPOINTS
\tselect EVENT_TRACING
\thelp
\t  Rewind VM deterministic ARM64 guest platform.

source "arch/arm64/kvm/Kconfig"''',
        "config REWIND_GUEST",
    )

    # 1b. arch/arm64/include/asm/fixmap.h: permanent fixmap slot for Rewind MMIO page.
    insert_once(
        src,
        "arch/arm64/include/asm/fixmap.h",
        "\tFIX_EARLYCON_MEM_BASE,\n",
        "\tFIX_EARLYCON_MEM_BASE,\n\tFIX_REWIND_IO,\n",
        "FIX_REWIND_IO",
    )

    # 2. arch/arm64/kernel/Makefile
    insert_once(
        src,
        "arch/arm64/kernel/Makefile",
        "obj-$(CONFIG_COMPAT)",
        "obj-$(CONFIG_REWIND_GUEST)\t\t+= rewind.o rewind_common.o\n\nobj-$(CONFIG_COMPAT)",
        "CONFIG_REWIND_GUEST",
    )

    # 3. arch/arm64/include/asm/timex.h
    insert_once(
        src,
        "arch/arm64/include/asm/timex.h",
        "#define get_cycles()\tarch_timer_read_counter()",
        """#ifdef CONFIG_REWIND_GUEST
unsigned long rewind_get_entropy(void);
#define get_cycles()\t\trewind_get_entropy()
#define random_get_entropy()\trewind_get_entropy()
#else
#define get_cycles()\tarch_timer_read_counter()
#endif""",
        "CONFIG_REWIND_GUEST",
    )

    # 3b. arch/arm64/include/asm/archrandom.h: disable hardware RNDR/RNDRRS and
    # SMCCC TRNG entropy sources on RNDR-capable ARM64 hosts so the guest RNG
    # is driven solely by the deterministic monitor seed and rewind_rng_reseed().
    insert_once(
        src,
        "arch/arm64/include/asm/archrandom.h",
        "static inline size_t __must_check arch_get_random_longs(unsigned long *v, size_t max_longs)\n{",
        "static inline size_t __must_check arch_get_random_longs(unsigned long *v, size_t max_longs)\n{\n#ifdef CONFIG_REWIND_GUEST\n\t/* arch_get_random_longs_rewind */\n\treturn 0;\n#endif",
        "arch_get_random_longs_rewind",
    )
    insert_once(
        src,
        "arch/arm64/include/asm/archrandom.h",
        "static inline size_t __must_check arch_get_random_seed_longs(unsigned long *v, size_t max_longs)\n{",
        "static inline size_t __must_check arch_get_random_seed_longs(unsigned long *v, size_t max_longs)\n{\n#ifdef CONFIG_REWIND_GUEST\n\t/* arch_get_random_seed_longs_rewind */\n\treturn 0;\n#endif",
        "arch_get_random_seed_longs_rewind",
    )
    insert_once(
        src,
        "arch/arm64/include/asm/archrandom.h",
        "static inline bool __init __early_cpu_has_rndr(void)\n{",
        "static inline bool __init __early_cpu_has_rndr(void)\n{\n#ifdef CONFIG_REWIND_GUEST\n\t/* __early_cpu_has_rndr_rewind */\n\treturn false;\n#endif",
        "__early_cpu_has_rndr_rewind",
    )

    # 4. arch/arm64/kernel/setup.c
    insert_once(
        src,
        "arch/arm64/kernel/setup.c",
        "#include <asm/xen/hypervisor.h>",
        "#include <asm/xen/hypervisor.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/setup.c",
        "\tif (acpi_disabled)\n\t\tunflatten_device_tree();",
        "\tif (acpi_disabled)\n\t\tunflatten_device_tree();\n\n#ifdef CONFIG_REWIND_GUEST\n\trewind_init_platform();\n#endif",
        "rewind_init_platform",
    )

    # 5. arch/arm64/kernel/irq.c
    insert_once(
        src,
        "arch/arm64/kernel/irq.c",
        "#include <asm/exception.h>",
        "#include <asm/exception.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/irq.c",
        "\tirqchip_init();",
        "#ifdef CONFIG_REWIND_GUEST\n\trewind_irq_init();\n#endif\n\tirqchip_init();",
        "rewind_irq_init",
    )

    # 6. arch/arm64/kernel/time.c
    insert_once(
        src,
        "arch/arm64/kernel/time.c",
        "#include <asm/paravirt.h>",
        "#include <asm/paravirt.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    time_c = src / "arch/arm64/kernel/time.c"
    old_time_hook = "#ifdef CONFIG_REWIND_GUEST\n\tif (rewind_running) {\n\t\trewind_timer_init();\n\t\treturn;\n\t}\n#endif"
    new_time_hook = (
        "#ifdef CONFIG_REWIND_GUEST\n"
        "\tif (rewind_running) {\n"
        "\t\tif (rewind_has_gic) {\n"
        "\t\t\tof_clk_init(NULL);\n"
        "\t\t\ttimer_probe();\n"
        "\t\t}\n"
        "\t\trewind_timer_init();\n"
        "\t\treturn;\n"
        "\t}\n"
        "#endif"
    )
    if old_time_hook in time_c.read_text():
        time_c.write_text(time_c.read_text().replace(old_time_hook, new_time_hook, 1))
    else:
        insert_once(
            src,
            "arch/arm64/kernel/time.c",
            "\tof_clk_init(NULL);",
            f"{new_time_hook}\n\tof_clk_init(NULL);",
            "rewind_has_gic",
        )

    # 7. arch/arm64/kernel/idle.c
    insert_once(
        src,
        "arch/arm64/kernel/idle.c",
        "#include <asm/sysreg.h>",
        "#include <asm/sysreg.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/idle.c",
        "void __cpuidle arch_cpu_idle(void)\n{",
        "void __cpuidle arch_cpu_idle(void)\n{\n#ifdef CONFIG_REWIND_GUEST\n\tif (rewind_running) {\n\t\trewind_idle();\n\t\treturn;\n\t}\n#endif",
        "rewind_idle",
    )

    # 8. arch/arm64/kernel/traps.c
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "#include <asm/system_misc.h>",
        "#include <asm/system_misc.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "\t\tpt_regs_write_reg(regs, rt, arch_timer_read_counter());",
        """#ifdef CONFIG_REWIND_GUEST
\t\tif (rewind_running)
\t\t\tpt_regs_write_reg(regs, rt, rewind_clock_now());
\t\telse
#endif
\t\tpt_regs_write_reg(regs, rt, arch_timer_read_counter());""",
        "rewind_clock_now",
    )
    insert_once(
        src,
        "arch/arm64/kernel/traps.c",
        "\t\tpt_regs_write_reg(regs, rt, arch_timer_get_rate());",
        """#ifdef CONFIG_REWIND_GUEST
\t\tif (rewind_running)
\t\t\tpt_regs_write_reg(regs, rt, NSEC_PER_SEC);
\t\telse
#endif
\t\tpt_regs_write_reg(regs, rt, arch_timer_get_rate());""",
        "NSEC_PER_SEC",
    )

    # 9. arch/arm64/kernel/process.c
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "#include <asm/system_misc.h>",
        "#include <asm/system_misc.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_halt(void)\n{\n\tlocal_irq_disable();\n\tsmp_send_stop();\n\twhile (1);\n}",
        """void machine_halt(void)
{
\tlocal_irq_disable();
\tsmp_send_stop();
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_halt();
#endif
\twhile (1);
}""",
        "rewind_halt",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_power_off(void)\n{\n\tlocal_irq_disable();\n\tsmp_send_stop();\n\tdo_kernel_power_off();\n}",
        """void machine_power_off(void)
{
\tlocal_irq_disable();
\tsmp_send_stop();
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_power_off();
#endif
\tdo_kernel_power_off();
}""",
        "rewind_power_off",
    )
    insert_once(
        src,
        "arch/arm64/kernel/process.c",
        "void machine_restart(char *cmd)\n{",
        """void machine_restart(char *cmd)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\trewind_restart();
#endif""",
        "rewind_restart",
    )

    # 10. arch/arm64/kernel/cpuinfo.c
    insert_once(
        src,
        "arch/arm64/kernel/cpuinfo.c",
        "#include <asm/cpu.h>",
        "#include <asm/cpu.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kernel/cpuinfo.c",
        "static void *c_start(struct seq_file *m, loff_t *pos)\n{\n\t*pos = cpumask_next(*pos - 1, cpu_online_mask);",
        """static void *c_start(struct seq_file *m, loff_t *pos)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_user_cpus() > 1)
\t\treturn *pos < rewind_user_cpus() ? &per_cpu(cpu_data, 0) : NULL;
#endif
\t*pos = cpumask_next(*pos - 1, cpu_online_mask);""",
        "rewind_user_cpus",
    )

    # 11. arch/arm64/include/asm/irq_work.h & arch/arm64/kernel/smp.c:
    # Rewind has 1 vCPU and no GIC/IPI controller, so irq_work runs via timer ticks
    # (just like x86_64 CONFIG_SMP=n) instead of calling smp_cross_call().
    insert_once(
        src,
        "arch/arm64/include/asm/irq_work.h",
        "static inline bool arch_irq_work_has_interrupt(void)\n{\n\treturn true;\n}",
        """static inline bool arch_irq_work_has_interrupt(void)
{
#ifdef CONFIG_REWIND_GUEST
\textern bool rewind_running;
\tif (rewind_running)
\t\treturn false;
#endif
\treturn true;
}""",
        "CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kernel/smp.c",
        "void arch_irq_work_raise(void)\n{\n\tsmp_cross_call(cpumask_of(smp_processor_id()), IPI_IRQ_WORK);\n}",
        """void arch_irq_work_raise(void)
{
#ifdef CONFIG_REWIND_GUEST
\textern bool rewind_running;
\tif (rewind_running)
\t\treturn;
#endif
\tsmp_cross_call(cpumask_of(smp_processor_id()), IPI_IRQ_WORK);
}""",
        "CONFIG_REWIND_GUEST",
    )

    # 12. Deterministic ARM64 KVM L1 timer & counter virtualization:
    # Drive L2 physical counter (`CNTPCT_EL0`) and software-emulated L2 timers
    # strictly from Rewind's deterministic virtual clock (`rewind_clock_now`),
    # and never arm L1's host hardware vtimer when running under Rewind.
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "#include <asm/kvm_hyp.h>",
        "#include <asm/kvm_hyp.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "u64 kvm_phys_timer_read(void)\n{\n\treturn timecounter->cc->read(timecounter->cc);\n}",
        """u64 kvm_phys_timer_read(void)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\treturn rewind_kvm_counter_read();
#endif
\treturn timecounter->cc->read(timecounter->cc);
}""",
        "rewind_kvm_counter_read",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTV_CTL);",
        """#ifdef CONFIG_REWIND_GUEST
\t\t/* rewind: never arm host hardware vtimer */
\t\tif (rewind_running)
\t\t\twrite_sysreg_el0(0, SYS_CNTV_CTL);
\t\telse
#endif
\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTV_CTL);""",
        "rewind: never arm host hardware vtimer",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTP_CTL);",
        """#ifdef CONFIG_REWIND_GUEST
\t\t/* rewind: never arm host hardware ptimer */
\t\tif (rewind_running)
\t\t\twrite_sysreg_el0(0, SYS_CNTP_CTL);
\t\telse
#endif
\t\twrite_sysreg_el0(timer_get_ctl(ctx), SYS_CNTP_CTL);""",
        "rewind: never arm host hardware ptimer",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "void kvm_timer_cpu_up(void)\n{\n\tenable_percpu_irq(host_vtimer_irq, host_vtimer_irq_flags);",
        """void kvm_timer_cpu_up(void)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running)
\t\treturn;
#endif
\tenable_percpu_irq(host_vtimer_irq, host_vtimer_irq_flags);""",
        "kvm_timer_cpu_up(void)\n{\n#ifdef CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "#include <asm/arch_timer.h>",
        "#include <asm/arch_timer.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "\tarch_timer_read_counter = rd;",
        """#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running) {
\t\trd = rewind_kvm_counter_read;
\t\tscr = rewind_kvm_counter_read;
\t}
#endif
\tarch_timer_read_counter = rd;""",
        "rewind_kvm_counter_read",
    )
    insert_once(
        src,
        "drivers/clocksource/arm_arch_timer.c",
        "\tflags = check_ppi_trigger(arch_timer_ppi[arch_timer_uses_ppi]);\n\tenable_percpu_irq(arch_timer_ppi[arch_timer_uses_ppi], flags);",
        """#ifdef CONFIG_REWIND_GUEST
\t/* arch_timer_starting_cpu_rewind_skip */
\tif (rewind_running)
\t\treturn 0;
#endif
\tflags = check_ppi_trigger(arch_timer_ppi[arch_timer_uses_ppi]);
\tenable_percpu_irq(arch_timer_ppi[arch_timer_uses_ppi], flags);""",
        "arch_timer_starting_cpu_rewind_skip",
    )
    insert_once(
        src,
        "arch/arm64/lib/delay.c",
        "#include <clocksource/arm_arch_timer.h>",
        "#include <clocksource/arm_arch_timer.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/lib/delay.c",
        "void __delay(unsigned long cycles)\n{",
        """void __delay(unsigned long cycles)
{
#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running) {
\t\twhile (cycles--)
\t\t\tbarrier();
\t\treturn;
\t}
#endif""",
        "CONFIG_REWIND_GUEST",
    )
    # 13. Synchronize pending GICv3 SPIs deterministically around KVM_RUN IRQ
    # mask/unmask boundaries so asynchronous GIC delivery cannot slip by one L2 exit.
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "#include <asm/kvm_emulate.h>",
        "#include <asm/kvm_emulate.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "\t\tlocal_irq_disable();\n\n\t\tkvm_vgic_flush_hwstate(vcpu);",
        """#ifdef CONFIG_REWIND_GUEST
\t\trewind_sync_irq();
#endif
\t\tlocal_irq_disable();

\t\tkvm_vgic_flush_hwstate(vcpu);""",
        "rewind_sync_irq();\n#endif\n\t\tlocal_irq_disable();",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arm.c",
        "\t\tguest_timing_exit_irqoff();\n\n\t\tlocal_irq_enable();",
        """\t\tguest_timing_exit_irqoff();

\t\tlocal_irq_enable();
#ifdef CONFIG_REWIND_GUEST
\t\trewind_sync_irq();
#endif""",
        "local_irq_enable();\n#ifdef CONFIG_REWIND_GUEST\n\t\trewind_sync_irq();",
    )
    # 14. Fast-path EL2 emulation of rewritten L2 `msr daif` / `msr daifclr`
    # (`hvc #0x5200..0x522f`): updates L2 SPSR_EL2.DAIF in EL2 and immediately
    # ERETs back to L2 (context-synchronizing!), pinning virtual IRQ delivery
    # to the exact instruction after IRQ unmasking with zero pipeline jitter.
    insert_once(
        src,
        "arch/arm64/kvm/hyp/include/hyp/switch.h",
        "\t/* Check if there's an exit handler and allow it to handle the exit. */\n\tif (kvm_hyp_handle_exit(vcpu, exit_code, handlers))",
        """#ifdef CONFIG_REWIND_GUEST
\tif (kvm_vcpu_trap_get_class(vcpu) == ESR_ELx_EC_HVC64) {
\t\tu32 imm = kvm_vcpu_get_esr(vcpu) & 0xffff;
\t\tif ((imm & 0xffe0) == 0x5200) {
\t\t\tu32 rt = imm & 0x1f;
\t\t\tu64 val = (rt < 31) ? vcpu_get_reg(vcpu, rt) : 0;
\t\t\tu64 spsr = read_sysreg_el2(SYS_SPSR);
\t\t\tspsr = (spsr & ~0x3c0ULL) | (val & 0x3c0ULL);
\t\t\twrite_sysreg_el2(spsr, SYS_SPSR);
\t\t\tgoto guest;
\t\t} else if ((imm & 0xfff0) == 0x5220) {
\t\t\tu64 clr = (u64)(imm & 0xf) << 6;
\t\t\twrite_sysreg_el2(read_sysreg_el2(SYS_SPSR) & ~clr, SYS_SPSR);
\t\t\tgoto guest;
\t\t}
\t}
#endif
\t/* Check if there's an exit handler and allow it to handle the exit. */
\tif (kvm_hyp_handle_exit(vcpu, exit_code, handlers))""",
        "(imm & 0xffe0) == 0x5200",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/nvhe/timer-sr.c",
        "\tif (is_protected_kvm_enabled() ||\n\t    !kern_hyp_va(vcpu->kvm)->arch.timer_data.poffset)\n\t\tset |= CNTHCTL_EL1PCTEN;\n\telse\n\t\tclr |= CNTHCTL_EL1PCTEN;",
        """#ifdef CONFIG_REWIND_GUEST
\tclr |= CNTHCTL_EL1PCTEN;
#else
\tif (is_protected_kvm_enabled() ||
\t    !kern_hyp_va(vcpu->kvm)->arch.timer_data.poffset)
\t\tset |= CNTHCTL_EL1PCTEN;
\telse
\t\tclr |= CNTHCTL_EL1PCTEN;
#endif""",
        "CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/include/hyp/switch.h",
        "\tcase SYS_CNTPCT_EL0:\n\tcase SYS_CNTPCTSS_EL0:\n\t\tif (vcpu_has_nv(vcpu)) {",
        """\tcase SYS_CNTPCT_EL0:
\tcase SYS_CNTPCTSS_EL0:
#ifdef CONFIG_REWIND_GUEST
\t\treturn false;
#endif
\t\tif (vcpu_has_nv(vcpu)) {""",
        "CONFIG_REWIND_GUEST",
    )

    # 15. Stage-2 executable-page binary rewriter + W^X gating in L1 KVM,
    # plus transparent TIMER_VTIMER <-> TIMER_PTIMER PPI routing so ANY
    # unmodified L2 kernel, .ko module, userspace binary, or VMM (QEMU,
    # Firecracker, crosvm, l2_vmm, nested Rewind) runs deterministically.
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        "\tfor (int i = 0; i < NR_KVM_TIMERS; i++)\n\t\tkvm->arch.timer_data.ppi[i] = get_vgic_ppi(kvm, default_ppi[i]);",
        """\tfor (int i = 0; i < NR_KVM_TIMERS; i++)
\t\tkvm->arch.timer_data.ppi[i] = get_vgic_ppi(kvm, default_ppi[i]);
#ifdef CONFIG_REWIND_GUEST
\t/* rewind: route rewritten CNTV*->CNTP* timer IRQs to the standard vtimer PPI */
\tif (rewind_running) {
\t\tkvm->arch.timer_data.ppi[TIMER_PTIMER] =
\t\t\tget_vgic_ppi(kvm, default_ppi[TIMER_VTIMER]);
\t\tkvm->arch.timer_data.ppi[TIMER_VTIMER] =
\t\t\tget_vgic_ppi(kvm, default_ppi[TIMER_PTIMER]);
\t}
#endif""",
        "rewind: route rewritten CNTV*->CNTP* timer IRQs",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        """\tcase KVM_ARM_VCPU_TIMER_IRQ_VTIMER:
\t\tidx = TIMER_VTIMER;
\t\tbreak;
\tcase KVM_ARM_VCPU_TIMER_IRQ_PTIMER:
\t\tidx = TIMER_PTIMER;
\t\tbreak;""",
        """\tcase KVM_ARM_VCPU_TIMER_IRQ_VTIMER:
#ifdef CONFIG_REWIND_GUEST
\t\tidx = rewind_running ? TIMER_PTIMER : TIMER_VTIMER;
#else
\t\tidx = TIMER_VTIMER;
#endif
\t\tbreak;
\tcase KVM_ARM_VCPU_TIMER_IRQ_PTIMER:
#ifdef CONFIG_REWIND_GUEST
\t\tidx = rewind_running ? TIMER_VTIMER : TIMER_PTIMER;
#else
\t\tidx = TIMER_PTIMER;
#endif
\t\tbreak;""",
        "idx = rewind_running ? TIMER_PTIMER : TIMER_VTIMER",
    )
    insert_once(
        src,
        "arch/arm64/kvm/arch_timer.c",
        """\tcase KVM_ARM_VCPU_TIMER_IRQ_VTIMER:
\t\ttimer = vcpu_vtimer(vcpu);
\t\tbreak;
\tcase KVM_ARM_VCPU_TIMER_IRQ_PTIMER:
\t\ttimer = vcpu_ptimer(vcpu);
\t\tbreak;""",
        """\tcase KVM_ARM_VCPU_TIMER_IRQ_VTIMER:
#ifdef CONFIG_REWIND_GUEST
\t\ttimer = rewind_running ? vcpu_ptimer(vcpu) : vcpu_vtimer(vcpu);
#else
\t\ttimer = vcpu_vtimer(vcpu);
#endif
\t\tbreak;
\tcase KVM_ARM_VCPU_TIMER_IRQ_PTIMER:
#ifdef CONFIG_REWIND_GUEST
\t\ttimer = rewind_running ? vcpu_vtimer(vcpu) : vcpu_ptimer(vcpu);
#else
\t\ttimer = vcpu_ptimer(vcpu);
#endif
\t\tbreak;""",
        "timer = rewind_running ? vcpu_ptimer(vcpu) : vcpu_vtimer(vcpu)",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        "#include <asm/virt.h>",
        "#include <linux/highmem.h>\n#include <asm/virt.h>\n#include <asm/hypervisor.h>",
        "<asm/hypervisor.h>",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        "static short kvm_s2_resolve_vma_size(",
        """#ifdef CONFIG_REWIND_GUEST
/*
 * Rewrite executable guest pages on stage-2 exec fault so unmodified stock
 * ARM64 kernels, .ko modules, userspace binaries, and VMMs get:
 *   1. Deterministic trapped counters/timers (CNTV* -> CNTP*), and
 *   2. Context-synchronized IRQ unmasking (msr daif / daifclr -> hvc #0x52xx).
 * Combined with strict stage-2 W^X, only actually-executed code pages are
 * scanned (zero data false positives) and any self-modifying code / JIT /
 * alternatives patch re-triggers an exec fault after being written.
 */
static bool rewind_kvm_rewrite_exec_page(struct page *page)
{
\tu32 *insns = kmap_local_page(page);
\tbool changed = false;

\tfor (size_t i = 0; i < PAGE_SIZE / sizeof(u32); i++) {
\t\tu32 w = insns[i];
\t\tu32 op = w & 0xffffffe0U;
\t\tu32 rt = w & 0x1fU;
\t\tu32 nw = w;

\t\tif (op == 0xd51b4220U) {
\t\t\t/* msr daif, Xt -> hvc #(0x5200 | rt) */
\t\t\tnw = 0xd4000002U | ((0x5200U | rt) << 5);
\t\t} else if ((w & 0xfffff0ffU) == 0xd50340ffU) {
\t\t\t/* msr daifclr, #imm4 (clearing I bit) -> hvc #(0x5220 | imm4) */
\t\t\tu32 imm = (w >> 8) & 0xfU;
\t\t\tif (imm & 2U)
\t\t\t\tnw = 0xd4000002U | ((0x5220U | imm) << 5);
\t\t} else {
\t\t\tswitch (op) {
\t\t\tcase 0xd53be040U: /* mrs Xt, cntvct_el0 -> cntpct_el0 */
\t\t\tcase 0xd53be0c0U: /* mrs Xt, cntvctss_el0 -> cntpct_el0 */
\t\t\t\tnw = 0xd53be020U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd53be300U: /* mrs Xt, cntv_tval_el0 -> cntp_tval_el0 */
\t\t\t\tnw = 0xd53be200U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd51be300U: /* msr cntv_tval_el0, Xt -> cntp_tval_el0 */
\t\t\t\tnw = 0xd51be200U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd53be320U: /* mrs Xt, cntv_ctl_el0 -> cntp_ctl_el0 */
\t\t\t\tnw = 0xd53be220U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd51be320U: /* msr cntv_ctl_el0, Xt -> cntp_ctl_el0 */
\t\t\t\tnw = 0xd51be220U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd53be340U: /* mrs Xt, cntv_cval_el0 -> cntp_cval_el0 */
\t\t\t\tnw = 0xd53be240U | rt;
\t\t\t\tbreak;
\t\t\tcase 0xd51be340U: /* msr cntv_cval_el0, Xt -> cntp_cval_el0 */
\t\t\t\tnw = 0xd51be240U | rt;
\t\t\t\tbreak;
\t\t\tdefault:
\t\t\t\tbreak;
\t\t\t}
\t\t}

\t\tif (nw != w) {
\t\t\tinsns[i] = nw;
\t\t\tchanged = true;
\t\t}
\t}

\tif (changed) {
\t\tcaches_clean_inval_pou((unsigned long)insns,
\t\t\t\t       (unsigned long)insns + PAGE_SIZE);
\t\tset_page_dirty_lock(page);
\t}
\tkunmap_local(insns);
\treturn changed;
}
#endif

static short kvm_s2_resolve_vma_size(""",
        "rewind_kvm_rewrite_exec_page",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        "\tif (memslot_is_logging(s2fd->memslot)) {",
        """\tif (memslot_is_logging(s2fd->memslot)
#ifdef CONFIG_REWIND_GUEST
\t    || rewind_running
#endif
\t   ) {""",
        "memslot_is_logging(s2fd->memslot)\n#ifdef CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        """\ts2vi->pfn = __kvm_faultin_pfn(s2fd->memslot, get_canonical_gfn(s2fd, s2vi),
\t\t\t\t      kvm_is_write_fault(s2fd->vcpu) ? FOLL_WRITE : 0,
\t\t\t\t      &s2vi->map_writable, &s2vi->page);""",
        """\t{
\t\tunsigned int foll = kvm_is_write_fault(s2fd->vcpu) ? FOLL_WRITE : 0;
#ifdef CONFIG_REWIND_GUEST
\t\tif (rewind_running && kvm_vcpu_trap_is_exec_fault(s2fd->vcpu) &&
\t\t    !(s2fd->memslot->flags & KVM_MEM_READONLY))
\t\t\tfoll = FOLL_WRITE;
#endif
\t\ts2vi->pfn = __kvm_faultin_pfn(s2fd->memslot, get_canonical_gfn(s2fd, s2vi),
\t\t\t\t\t      foll, &s2vi->map_writable, &s2vi->page);
\t}""",
        "rewind_running && kvm_vcpu_trap_is_exec_fault",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        """\tif (s2vi->map_non_cacheable)
\t\t*prot |= (s2vi->vm_flags & VM_ALLOW_ANY_UNCACHED) ?
\t\t\tKVM_PGTABLE_PROT_NORMAL_NC : KVM_PGTABLE_PROT_DEVICE;
\telse if (cpus_have_final_cap(ARM64_HAS_CACHE_DIC))
\t\t*prot |= KVM_PGTABLE_PROT_X;""",
        """\tif (s2vi->map_non_cacheable)
\t\t*prot |= (s2vi->vm_flags & VM_ALLOW_ANY_UNCACHED) ?
\t\t\tKVM_PGTABLE_PROT_NORMAL_NC : KVM_PGTABLE_PROT_DEVICE;
\telse if (cpus_have_final_cap(ARM64_HAS_CACHE_DIC)
#ifdef CONFIG_REWIND_GUEST
\t\t && !rewind_running
#endif
\t\t)
\t\t*prot |= KVM_PGTABLE_PROT_X;""",
        "ARM64_HAS_CACHE_DIC)\n#ifdef CONFIG_REWIND_GUEST",
    )
    insert_once(
        src,
        "arch/arm64/kvm/mmu.c",
        "\treturn kvm_s2_fault_map(s2fd, &s2vi, prot, memcache);",
        """#ifdef CONFIG_REWIND_GUEST
\tif (rewind_running && (prot & KVM_PGTABLE_PROT_X) &&
\t    !s2vi.device && s2vi.page && s2vi.map_writable) {
\t\tif (rewind_kvm_rewrite_exec_page(s2vi.page))
\t\t\tmark_page_dirty_in_slot(s2fd->vcpu->kvm, s2fd->memslot, s2vi.gfn);
\t}
#endif
\treturn kvm_s2_fault_map(s2fd, &s2vi, prot, memcache);""",
        "rewind_kvm_rewrite_exec_page(s2vi.page)",
    )
    # 16. Deliver HCR_EL2.VI (KVM_ARM_IRQ_TYPE_CPU) via a synthetic ICH_LR0_EL2
    # pending Group-1 virtual IRQ for no-vGIC guests (e.g. nested Rewind using
    # kvm_arm64): on Apple Silicon HVF with platform GICv3, HCR_EL2.VI alone
    # does not trigger a virtual IRQ unless signaled through ICH_LRn_EL2.
    insert_once(
        src,
        "arch/arm64/kvm/hyp/vgic-v3-sr.c",
        "\twrite_gicreg(compute_ich_hcr(cpu_if), ICH_HCR_EL2);",
        """#ifdef CONFIG_REWIND_GUEST
\tif (!(cpu_if->vgic_hcr & ICH_HCR_EL2_En)) {
\t\tstruct kvm_vcpu *vcpu = container_of(cpu_if, struct kvm_vcpu,
\t\t\t\t\t\t     arch.vgic_cpu.vgic_v3);
\t\tif (vcpu->arch.hcr_el2 & HCR_VI) {
\t\t\twrite_gicreg((0xf0ULL << 24) | ICH_VMCR_EL2_VENG1_MASK, ICH_VMCR_EL2);
\t\t\t__gic_v3_set_lr(ICH_LR_PENDING_BIT | ICH_LR_GROUP | 33ULL, 0);
\t\t\twrite_gicreg(ICH_HCR_EL2_En, ICH_HCR_EL2);
\t\t\tisb();
\t\t\treturn;
\t\t}
\t}
#endif
\twrite_gicreg(compute_ich_hcr(cpu_if), ICH_HCR_EL2);""",
        "vcpu->arch.hcr_el2 & HCR_VI",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/vgic-v3-sr.c",
        "\tif (used_lrs || !has_vhe()) {",
        """#ifdef CONFIG_REWIND_GUEST
\tif (!(cpu_if->vgic_hcr & ICH_HCR_EL2_En)) {
\t\t__gic_v3_set_lr(0, 0);
\t\twrite_gicreg(0, ICH_HCR_EL2);
\t\treturn;
\t}
#endif
\tif (used_lrs || !has_vhe()) {""",
        "__gic_v3_set_lr(0, 0);\n\t\twrite_gicreg(0, ICH_HCR_EL2);",
    )
    insert_once(
        src,
        "arch/arm64/kvm/hyp/vgic-v3-sr.c",
        """\tif (static_branch_unlikely(&vgic_v3_cpuif_trap) ||
\t    cpu_if->its_vpe.its_vm || !cpu_if->vgic_sre)
\t\twrite_gicreg(vgic_ich_hcr_trap_bits() | ICH_HCR_EL2_En, ICH_HCR_EL2);""",
        """#ifdef CONFIG_REWIND_GUEST
\tif ((cpu_if->vgic_hcr & ICH_HCR_EL2_En) &&
\t    (static_branch_unlikely(&vgic_v3_cpuif_trap) ||
\t     cpu_if->its_vpe.its_vm || !cpu_if->vgic_sre))
\t\twrite_gicreg(vgic_ich_hcr_trap_bits() | ICH_HCR_EL2_En, ICH_HCR_EL2);
#else
\tif (static_branch_unlikely(&vgic_v3_cpuif_trap) ||
\t    cpu_if->its_vpe.its_vm || !cpu_if->vgic_sre)
\t\twrite_gicreg(vgic_ich_hcr_trap_bits() | ICH_HCR_EL2_En, ICH_HCR_EL2);
#endif""",
        "(cpu_if->vgic_hcr & ICH_HCR_EL2_En) &&",
    )

    print("All ARM64 Rewind kernel patches applied cleanly.")


if __name__ == "__main__":
    main()
