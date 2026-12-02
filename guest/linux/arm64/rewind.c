// SPDX-License-Identifier: GPL-2.0
/*
 * Rewind VM ARM64 guest platform shim (Linux ARM64 KVM and macOS HVF).
 *
 * Supplies the ARM64-specific transport and hardware hooks for rewind_common.c:
 * Device Tree detection ("rewind,arm64-vm"), fixmap MMIO exits, GICv3 / raw
 * virtual IRQ handling, virtual clocksource/clockevent, idle/exit MMIO,
 * earlycon, and CNTKCTL_EL1 trapping of user-space CNTVCT_EL0.
 */

#include <linux/clockchips.h>
#include <linux/clocksource.h>
#include <linux/compat.h>
#include <linux/console.h>
#include <linux/delay.h>
#include <linux/hardirq.h>
#include <linux/init.h>
#include <linux/interrupt.h>
#include <linux/irq.h>
#include <linux/math64.h>
#include <linux/of.h>
#include <linux/of_fdt.h>
#include <linux/of_irq.h>
#include <linux/pm.h>
#include <linux/sched/clock.h>
#include <linux/sched/task_stack.h>
#include <linux/sched_clock.h>
#include <linux/serial_core.h>
#include <linux/timekeeping.h>

#include <asm/arch_timer.h>
#include <asm/barrier.h>
#include <asm/fixmap.h>
#include <asm/hypervisor.h>
#include <asm/io.h>
#include <asm/irq.h>
#include <asm/memory.h>
#include <asm/processor.h>
#include <asm/sysreg.h>

#include "rewind_common.h"

/*
 * Paravirtual MMIO register page at 0x0900_0000 (shared by macOS HVF and
 * Linux ARM64 KVM). Mapped once into permanent fixmap slot FIX_REWIND_IO.
 */
#define REWIND_MMIO_PHYS	0x09000000ULL

static void __iomem *rewind_mmio;

static inline void __iomem *rewind_io_base(void)
{
	if (unlikely(!rewind_mmio)) {
		set_fixmap_io(FIX_REWIND_IO, REWIND_MMIO_PHYS);
		rewind_mmio = (void __iomem *)__fix_to_virt(FIX_REWIND_IO);
	}
	return rewind_mmio;
}

/* 8-byte aligned paravirtual MMIO register offsets matching arm64/layout.rs. */
#define REWIND_MMIO_EMIT	0x00
#define REWIND_MMIO_CLOCK	0x08
#define REWIND_MMIO_TIMER	0x10
#define REWIND_MMIO_IDLE	0x18
#define REWIND_MMIO_EXIT	0x20
#define REWIND_MMIO_SETUP	0x28
#define REWIND_MMIO_IRQ_ACK	0x30
#define REWIND_MMIO_SERIAL	0x38

bool rewind_has_gic __ro_after_init;
static bool rewind_gic_irq_ready;
static struct task_struct *rewind_current_task = &init_task;

/*
 * Wait for a pending Rewind GICv3 SPI to be delivered before returning when
 * IRQs are unmasked. On Apple Silicon HVF's GICv3, hv_gic_set_spi() is
 * delivered asynchronously to the CPU core; spinning on rewind_shared.pending
 * (cleared atomically via xchg in the SPI handler) pins IRQ entry to this
 * exact instruction boundary across record, replay, and snapshot/restore.
 */
void rewind_sync_irq(void)
{
	if (rewind_gic_irq_ready && !irqs_disabled()) {
		while (READ_ONCE(rewind_shared.pending))
			cpu_relax();
	}
}

static inline void rewind_hvc_emit(u64 pa)
{
	writeq_relaxed(pa, rewind_io_base() + REWIND_MMIO_EMIT);
	isb();
}

static inline u64 rewind_hvc_clock(void)
{
	u64 now = readq_relaxed(rewind_io_base() + REWIND_MMIO_CLOCK);

	isb();
	rewind_sync_irq();
	return now;
}

static inline void rewind_hvc_timer(u64 delta_ns)
{
	writeq_relaxed(delta_ns, rewind_io_base() + REWIND_MMIO_TIMER);
	isb();
	rewind_sync_irq();
}

static inline void rewind_hvc_idle(void)
{
	writeq_relaxed(0, rewind_io_base() + REWIND_MMIO_IDLE);
	isb();
	rewind_sync_irq();
}

static inline void rewind_hvc_exit(u64 code)
{
	writeq_relaxed(code, rewind_io_base() + REWIND_MMIO_EXIT);
}

static inline void rewind_hvc_setup(u64 pa)
{
	writeq_relaxed(pa, rewind_io_base() + REWIND_MMIO_SETUP);
}

static inline void rewind_hvc_irq_ack(void)
{
	writeq_relaxed(0, rewind_io_base() + REWIND_MMIO_IRQ_ACK);
}

static inline void rewind_hvc_serial(u8 ch)
{
	writeq_relaxed(ch, rewind_io_base() + REWIND_MMIO_SERIAL);
}

void rewind_arch_emit(u64 pa)
{
	rewind_hvc_emit(pa);
}

void rewind_arch_after_emit(void)
{
	/*
	 * On ARM64, MSR DAIF is not context-synchronizing; force any pending
	 * virtual IRQ asserted during this exit to be taken at this exact
	 * instruction so kernel stack frames stay deterministic across runs.
	 */
	isb();
	rewind_sync_irq();
}

void rewind_arch_yield(void)
{
	rewind_hvc_clock();
}

void rewind_arch_on_switch(struct task_struct *next)
{
	WRITE_ONCE(rewind_current_task, next);
}

bool rewind_arch_is_compat_syscall(void)
{
	return is_compat_task();
}

u64 rewind_clock_now(void)
{
	rewind_hvc_clock();
	barrier();
	return READ_ONCE(rewind_shared.now);
}

u64 rewind_kvm_counter_read(void)
{
	u32 rate = arch_timer_get_rate();

	if (!rate)
		rate = 24000000;
	return mul_u64_u32_div(rewind_clock_now(), rate, NSEC_PER_SEC);
}

static u64 rewind_clock_read(struct clocksource *cs)
{
	return rewind_clock_now();
}

static struct clocksource rewind_clocksource = {
	.name	= "rewind",
	.rating	= 500,
	.read	= rewind_clock_read,
	.mask	= CLOCKSOURCE_MASK(64),
	.mult	= 1,
	.shift	= 0,
	.flags	= CLOCK_SOURCE_IS_CONTINUOUS,
};

static int rewind_set_next_event(unsigned long delta,
				 struct clock_event_device *evt)
{
	rewind_hvc_timer(delta);
	return 0;
}

static int rewind_timer_shutdown(struct clock_event_device *evt)
{
	rewind_hvc_timer(0);
	return 0;
}

static struct clock_event_device rewind_clockevent = {
	.name			= "rewind",
	.features		= CLOCK_EVT_FEAT_ONESHOT,
	.rating			= 500,
	.set_next_event		= rewind_set_next_event,
	.set_state_shutdown	= rewind_timer_shutdown,
	.set_state_oneshot_stopped = rewind_timer_shutdown,
};

struct clock_event_device *rewind_arch_clockevent(void)
{
	return &rewind_clockevent;
}

static void rewind_dispatch_pending(void)
{
	u32 pending;

	rewind_hvc_irq_ack();
	pending = xchg(&rewind_shared.pending, 0);
	rewind_common_dispatch_pending(pending);
}

static void rewind_handle_irq(struct pt_regs *regs)
{
	irq_enter();
	rewind_dispatch_pending();
	irq_exit();
}

static irqreturn_t rewind_gic_irq_handler(int irq, void *dev_id)
{
	rewind_dispatch_pending();
	return IRQ_HANDLED;
}

void __init rewind_irq_init(void)
{
	struct device_node *gic;

	if (!rewind_running)
		return;

	gic = of_find_compatible_node(NULL, NULL, "arm,gic-v3");
	if (gic) {
		of_node_put(gic);
		rewind_has_gic = true;
		return;
	}
	set_handle_irq(rewind_handle_irq);
}

void __init rewind_timer_init(void)
{
	if (rewind_has_gic) {
		struct device_node *np =
			of_find_compatible_node(NULL, NULL, "rewind,platform");
		if (np) {
			int irq = of_irq_get(np, 0);

			of_node_put(np);
			if (irq > 0) {
				int err = request_irq(irq, rewind_gic_irq_handler,
						      IRQF_NO_THREAD | IRQF_NOBALANCING,
						      "rewind", NULL);
				if (err)
					pr_err("rewind: request_irq(%d) failed: %d\n", irq, err);
				else
					rewind_gic_irq_ready = true;
			} else {
				pr_err("rewind: failed to map GIC SPI irq (%d)\n", irq);
			}
		}
	}

	__clocksource_register(&rewind_clocksource);
	sched_clock_register(rewind_sched_clock, 64, NSEC_PER_SEC);

	rewind_clockevent.cpumask = cpumask_of(0);
	clockevents_config_and_register(&rewind_clockevent, NSEC_PER_SEC,
					NSEC_PER_USEC, 0x7fffffff);
	lpj_fine = NSEC_PER_SEC / HZ;
}

void read_persistent_clock64(struct timespec64 *ts)
{
	if (rewind_running) {
		ts->tv_sec = READ_ONCE(rewind_shared.epoch);
		ts->tv_nsec = 0;
	} else {
		ts->tv_sec = 0;
		ts->tv_nsec = 0;
	}
}

void __cpuidle rewind_idle(void)
{
	raw_local_irq_enable();
	isb();
	rewind_sync_irq();
	if (!need_resched())
		rewind_hvc_idle();
	raw_local_irq_disable();
}

void rewind_power_off(void)
{
	rewind_hvc_exit(REWIND_EXIT_POWER_OFF);
	for (;;)
		cpu_relax();
}

void rewind_restart(void)
{
	rewind_hvc_exit(REWIND_EXIT_RESTART);
	for (;;)
		cpu_relax();
}

void rewind_halt(void)
{
	rewind_hvc_exit(REWIND_EXIT_HALT);
	for (;;)
		cpu_relax();
}

static void rewind_earlycon_write(struct console *con, const char *s,
				  unsigned int n)
{
	unsigned int i;

	for (i = 0; i < n; i++)
		rewind_hvc_serial(s[i]);
}

static int __init rewind_earlycon_setup(struct earlycon_device *dev,
					const char *opt)
{
	dev->con->write = rewind_earlycon_write;
	return 0;
}
EARLYCON_DECLARE(rewind, rewind_earlycon_setup);

static void __init rewind_publish_tasks(void)
{
	struct rewind_tasks *t = &rewind_shared.tasks;

	t->init_task = (u64)&init_task;
	t->current_task = (u64)&rewind_current_task;
	t->page_offset = (u64)phys_to_virt(PHYS_OFFSET) - PHYS_OFFSET;
	t->tasks = offsetof(struct task_struct, tasks);
	t->thread_node = offsetof(struct task_struct, thread_node);
	t->signal = offsetof(struct task_struct, signal);
	t->pid = offsetof(struct task_struct, pid);
	t->tgid = offsetof(struct task_struct, tgid);
	t->stack = offsetof(struct task_struct, stack);
	t->mm = offsetof(struct task_struct, mm);
	t->comm = offsetof(struct task_struct, comm);
	t->thread_head = offsetof(struct signal_struct, thread_head);
	t->pgd = offsetof(struct mm_struct, pgd);
	t->pt_regs = (u64)task_pt_regs(&init_task) - (u64)task_stack_page(&init_task);
	rewind_shared.fsbase = offsetof(struct task_struct, thread.uw.tp_value);
	rewind_shared.gsbase = 0;
}

void __init rewind_init_platform(void)
{
	if (!of_machine_is_compatible("rewind,arm64-vm"))
		return;

	rewind_running = true;
	rewind_publish_tasks();
	rewind_shared.interface = REWIND_INTERFACE;
	rewind_shared.io_buf = __pa_symbol(rewind_io_buf);
	rewind_shared.io_size = REWIND_IO_BUF_SIZE;
	rewind_hvc_setup(__pa_symbol(&rewind_shared));

	pm_power_off = rewind_power_off;
	register_console(&rewind_console);
}

void __init rewind_arch_events_init(void)
{
	/*
	 * Trap user-space counter reads into EL1: arch/arm64/kernel/traps.c
	 * emulates CNTVCT_EL0, CNTVCTSS_EL0, and CNTFRQ_EL0 with Rewind's
	 * virtual clock, while CNTPCT_EL0/CNTPCTSS_EL0 deliver SIGILL
	 * (standard Linux ABI when EL0PCTEN is clear).
	 */
	write_sysreg(0, cntkctl_el1);
	isb();
}
