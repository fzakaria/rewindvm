// SPDX-License-Identifier: GPL-2.0
/*
 * Architecture-independent Rewind VM guest kernel support.
 *
 * Shared by both x86_64 (arch/x86/kernel/cpu/rewind.c) and ARM64
 * (arch/arm64/kernel/rewind.c): trace record emission, lockless I/O and
 * wakeup ring, kernel console, inspection worker, deterministic stalls,
 * virtual CPU count (rewind.cpus=), process/file/signal/syscall tracepoints,
 * and the lightweight recording char/TTY devices (/dev/rewind-stdout,
 * /dev/rewind-stderr, /dev/rewind, /dev/rewind-tty0..1).
 *
 * Interactive console I/O uses standard virtio-console (/dev/hvc0).
 */

#include <linux/binfmts.h>
#include <linux/clockchips.h>
#include <linux/console.h>
#include <linux/cpumask.h>
#include <linux/delay.h>
#include <linux/fcntl.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/hardirq.h>
#include <linux/init.h>
#include <linux/kstrtox.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/mutex.h>
#include <linux/namei.h>
#include <linux/poll.h>
#include <linux/random.h>
#include <linux/reboot.h>
#include <linux/sched.h>
#include <linux/sched/mm.h>
#include <linux/sched/signal.h>
#include <linux/sched/task_stack.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/task_work.h>
#include <linux/tty.h>
#include <linux/tty_driver.h>
#include <linux/uaccess.h>
#include <linux/umh.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

#include <trace/events/sched.h>
#include <trace/events/signal.h>
#include <trace/events/syscalls.h>

#ifdef CONFIG_X86
#include <asm/cpufeatures.h>
#include <asm/msr.h>
#endif
#include <asm/hypervisor.h>
#include <asm/io.h>
#include <asm/syscall.h>
#include <asm/unistd.h>

#include "rewind_common.h"

struct rewind_shared rewind_shared __aligned(PAGE_SIZE);
static u8 rewind_buf[REWIND_RECORD_MAX] __aligned(PAGE_SIZE);
u8 rewind_io_buf[REWIND_IO_BUF_SIZE] __aligned(PAGE_SIZE);

/* Set once the platform is initialized, and read where tracing is off. */
bool rewind_running __ro_after_init;

enum rewind_io_kind {
	REWIND_IO_WRITE = 1,		/* data: u64 pos, u32 count */
	REWIND_IO_READ_OPEN = 2,	/* data: path */
	REWIND_IO_WRITE_OPEN = 3,	/* data: path */
	/*
	 * A thread made runnable. tid is the woken thread; ino and dev are
	 * 0; data: u32 the waking thread, 0 in an interrupt, and u8 how,
	 * one of enum rewind_wake_how. 4 is the monitor's, for records lost.
	 */
	REWIND_IO_WAKE = 5,
};

/* What woke a thread, in a wake record. */
enum rewind_wake_how {
	REWIND_WAKE_TASK = 0,		/* a thread, by a system call */
	REWIND_WAKE_HARDIRQ = 1,	/* an interrupt: a timer firing */
	REWIND_WAKE_SOFTIRQ = 2,	/* a timer list entry or other softirq */
	/*
	 * A thread waiting for one of this file's own locks, handed it by
	 * the thread that let it go: a wait the workload did not make.
	 */
	REWIND_WAKE_PLATFORM = 3,
};

struct rewind_io_record {
	u16 len;		/* the whole record, header included */
	u8 kind;
	u8 pad;
	u32 tid;
	u64 ino;		/* with dev, the file */
	u32 dev;
	u8 data[];
} __packed;

/*
 * Appends one record. Interrupts are off, and io_head moves only once the
 * record is whole, so the monitor never sees a record half written.
 */
static void rewind_io_append_raw(u8 kind, u32 tid, u64 ino, u32 dev,
				 const void *data, size_t len)
{
	struct rewind_io_record *rec;
	unsigned long irqflags;
	u32 head, size;

	len = min_t(size_t, len, PATH_MAX);
	size = sizeof(*rec) + len;
	local_irq_save(irqflags);
	head = READ_ONCE(rewind_shared.io_head);
	if (head + size > REWIND_IO_BUF_SIZE) {
		WRITE_ONCE(rewind_shared.io_lost,
			   READ_ONCE(rewind_shared.io_lost) + 1);
		local_irq_restore(irqflags);
		return;
	}
	rec = (struct rewind_io_record *)(rewind_io_buf + head);
	rec->len = size;
	rec->kind = kind;
	rec->pad = 0;
	rec->tid = tid;
	rec->ino = ino;
	rec->dev = dev;
	memcpy(rec->data, data, len);
	WRITE_ONCE(rewind_shared.io_head, head + size);
	local_irq_restore(irqflags);
}

/* Appends one record about `file`, made by the current thread. */
static void rewind_io_append(u8 kind, struct file *file, const void *data,
			     size_t len)
{
	struct inode *inode = file_inode(file);

	rewind_io_append_raw(kind, current->pid, inode->i_ino,
			     inode->i_sb->s_dev, data, len);
}

/*
 * Write one record to the monitor. The record is assembled in a single
 * static buffer with interrupts off: the vCPU is the only CPU, and nothing
 * in this kernel raises an NMI, so nothing else can touch the buffer
 * between the copy and the emit exit.
 */
void rewind_emit(u16 kind, u16 flags, u32 pid, u32 tid, u32 aux,
		 const void *a, size_t alen, const void *b, size_t blen)
{
	struct rewind_record *rec = (struct rewind_record *)rewind_buf;
	unsigned long irqflags;

	alen = min(alen, REWIND_PAYLOAD_MAX);
	blen = min(blen, REWIND_PAYLOAD_MAX - alen);

	local_irq_save(irqflags);
	rec->len = sizeof(*rec) + alen + blen;
	rec->kind = kind;
	rec->flags = flags;
	rec->pid = pid;
	rec->tid = tid;
	rec->aux = aux;
	if (alen)
		memcpy(rec->data, a, alen);
	if (blen)
		memcpy(rec->data + alen, b, blen);
	rewind_arch_emit(__pa_symbol(rewind_buf));
	local_irq_restore(irqflags);
	rewind_arch_after_emit();
}

/*
 * The kernel's "cycle counter" for entropy collection. Reading the virtual
 * clock would cost an exit per sample, which the jitter entropy collector
 * takes by the million at boot. A splitmix64 sequence varies like a cycle
 * counter as far as health tests can tell, costs nothing, and is identical
 * on every run. Actual entropy comes from the monitor's boot seed.
 */
noinstr unsigned long rewind_get_entropy(void)
{
	static u64 state;
	u64 z;

#ifdef CONFIG_X86
	if (!rewind_running)
		return cpu_feature_enabled(X86_FEATURE_TSC) ? rdtsc() : 0;
#endif

	z = (state += 0x9e3779b97f4a7c15ULL);
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ULL;
	z = (z ^ (z >> 27)) * 0x94d049bb133111ebULL;
	return z ^ (z >> 31);
}

/*
 * The scheduler's clock: the virtual time the monitor wrote at the last
 * exit. Reading it costs no exit, so the scheduler can call it as often
 * as it likes, and it moves exactly as the rest of the guest's time does.
 */
noinstr u64 rewind_sched_clock(void)
{
	return READ_ONCE(rewind_shared.now);
}

/*
 * A yield costs one exit, as a system call and a context switch cost time
 * on real hardware. Without one, a thread that yields in a loop until
 * another thread acts makes no exit at all: the scheduler's clock stands
 * still, so the loop uses up none of its slice, and no timer or interrupt
 * comes due for the thread it waits on.
 */
void rewind_yield(void)
{
	if (rewind_running)
		rewind_arch_yield();
}

/*
 * Inspection: in a run forked from a recording, the monitor asks what the
 * machine looks like inside at that step, such as a file's contents. The
 * request is a list of NUL-terminated arguments in rewind_shared.request,
 * and the answer comes from /init started with --inspect and those
 * arguments, which reports through the Rewind devices like any process.
 * A recording never carries a request, so this changes no recorded run.
 */
#define REWIND_INSPECT_ARGS	8

static bool rewind_inspecting;
static DECLARE_WAIT_QUEUE_HEAD(rewind_inspect_done);
static pid_t rewind_inspect_running;

/*
 * Stops every user process but init where it stands. Called from the
 * interrupt so the machine stops at the exact step the monitor asked about
 * rather than whenever the worker gets to run. Linux never stops init with
 * a signal, so init is held at its next system call in rewind_probe_sys_enter.
 */
static void rewind_stop_user_tasks(void)
{
	struct task_struct *p, *t;

	rcu_read_lock();
	for_each_process_thread(p, t) {
		if ((t->flags & PF_KTHREAD) || is_global_init(p))
			continue;
		send_sig(SIGSTOP, t, 1);
	}
	rcu_read_unlock();
}

static void rewind_inspect(struct work_struct *work)
{
	static char request[REWIND_REQUEST_MAX + 1];
	static char *argv[REWIND_INSPECT_ARGS + 3];
	static char running[sizeof("REWIND_RUNNING=-2147483648")];
	static char *envp[] = { "PATH=/bin", running, NULL };
	u32 len = min_t(u32, READ_ONCE(rewind_shared.request_len),
			REWIND_REQUEST_MAX);
	int argc = 0;
	char *arg;

	memcpy(request, rewind_shared.request, len);
	request[len] = '\0';

	argv[argc++] = "/init";
	argv[argc++] = "--inspect";
	for (arg = request; arg < request + len && argc < ARRAY_SIZE(argv) - 1;
	     arg += strlen(arg) + 1)
		argv[argc++] = arg;
	argv[argc] = NULL;
	snprintf(running, sizeof(running), "REWIND_RUNNING=%d",
		 READ_ONCE(rewind_inspect_running));

	call_usermodehelper(argv[0], argv, envp, UMH_WAIT_PROC);

	WRITE_ONCE(rewind_inspecting, false);
	wake_up_all(&rewind_inspect_done);
}

/* Power off, restart and halt wait for a running inspection. */
static int rewind_reboot_notify(struct notifier_block *nb,
				unsigned long action, void *data)
{
	wait_event(rewind_inspect_done, !READ_ONCE(rewind_inspecting));
	return NOTIFY_DONE;
}

static struct notifier_block rewind_reboot_nb = {
	.notifier_call = rewind_reboot_notify,
};

static DECLARE_WORK(rewind_inspect_work, rewind_inspect);

/*
 * Stalls: under a schedule seed, the monitor asks for the task running at
 * a step to sleep for a while when it next returns to user space. The
 * sleep is on a high resolution timer, so it ends at a deterministic
 * point of virtual time.
 */
struct rewind_stall {
	struct callback_head work;
	u32 ns;
};

static void rewind_stall_now(struct callback_head *head)
{
	struct rewind_stall *stall = container_of(head, struct rewind_stall, work);
	unsigned long us = max(stall->ns / NSEC_PER_USEC, 1U);

	kfree(stall);
	usleep_range(us, us);
}

static void rewind_stall_current(void)
{
	struct rewind_stall *stall;

	if (!current->mm || (current->flags & PF_KTHREAD))
		return;
	stall = kmalloc(sizeof(*stall), GFP_ATOMIC);
	if (!stall)
		return;
	stall->ns = READ_ONCE(rewind_shared.stall_ns);
	init_task_work(&stall->work, rewind_stall_now);
	if (task_work_add(current, &stall->work, TWA_RESUME))
		kfree(stall);
}

/*
 * Shared pending-interrupt dispatcher called by both the x86 IDT callback
 * and the ARM64 IRQ / GICv3 SPI handler after acknowledging the arch IRQ.
 */
static void rewind_sysgenid_bump(void);

void rewind_common_dispatch_pending(u32 pending)
{
	struct clock_event_device *evt = rewind_arch_clockevent();

	if ((pending & REWIND_PENDING_TIMER) && evt && evt->event_handler)
		evt->event_handler(evt);

	if (pending & REWIND_PENDING_PREEMPT) {
		set_tsk_need_resched(current);
		set_preempt_need_resched();
	}

	if (pending & REWIND_PENDING_STALL)
		rewind_stall_current();

	if (pending & REWIND_PENDING_RESEED) {
		rewind_rng_reseed(rewind_shared.reseed,
				  sizeof(rewind_shared.reseed));
		rewind_sysgenid_bump();
	}

	if (pending & REWIND_PENDING_INSPECT) {
		WRITE_ONCE(rewind_inspecting, true);
		WRITE_ONCE(rewind_inspect_running,
			   (current->flags & PF_KTHREAD) || !current->mm ?
			   0 : task_tgid_nr(current));
		rewind_stop_user_tasks();
		/*
		 * An inspection can be a shell that runs for as long as
		 * someone types into it, so it goes on the queue for long work.
		 */
		queue_work(system_long_wq, &rewind_inspect_work);
		set_tsk_need_resched(current);
		set_preempt_need_resched();
	}
}

static void rewind_console_write(struct console *con, const char *s,
				 unsigned int n)
{
	rewind_emit(REWIND_EV_CONSOLE, 0, 0, 0, 0, s, n, NULL, 0);
}

struct console rewind_console = {
	.name	= "rewind",
	.write	= rewind_console_write,
	.flags	= CON_PRINTBUFFER | CON_ANYTIME,
	.index	= -1,
};

/*
 * The CPUs user space is told it has, from rewind.cpus= on the command
 * line. The machine has one vCPU, so a count above one lets programs size
 * their thread pools while interleaving on the one vCPU. The affinity
 * system calls, /proc/cpuinfo and sysfs online/possible/present/enabled
 * lists answer with the count.
 */
static unsigned int rewind_cpus __ro_after_init = 1;

static int __init rewind_parse_cpus(char *arg)
{
	unsigned int cpus;

	if (kstrtouint(arg, 10, &cpus) || cpus < 1 || cpus > BITS_PER_LONG) {
		pr_warn("rewind: ignoring rewind.cpus=%s\n", arg);
		return 1;
	}
	rewind_cpus = cpus;
	return 1;
}
__setup("rewind.cpus=", rewind_parse_cpus);

unsigned int rewind_user_cpus(void)
{
	return rewind_cpus;
}

void rewind_remember_cpus(struct task_struct *p, const struct cpumask *mask)
{
	if (rewind_cpus == 1)
		return;
	WRITE_ONCE(p->rewind_pinned,
		   cpumask_bits(mask)[0] & GENMASK(rewind_cpus - 1, 0));
}

void rewind_report_cpus(const struct task_struct *p, struct cpumask *mask)
{
	unsigned long pinned;

	if (rewind_cpus == 1)
		return;
	pinned = READ_ONCE(p->rewind_pinned);
	cpumask_bits(mask)[0] = pinned ? pinned : GENMASK(rewind_cpus - 1, 0);
}

const struct cpumask *rewind_fold_cpus(const struct cpumask *mask)
{
	if (rewind_cpus == 1)
		return mask;
	if (!(cpumask_bits(mask)[0] & GENMASK(rewind_cpus - 1, 0)))
		return mask;
	return cpumask_of(0);
}

/*
 * Events. Everything below reports what the guest does; none of it changes
 * what the guest does, beyond the exit each record costs.
 */

static void rewind_probe_exec(void *data, struct task_struct *p,
			      pid_t old_pid, struct linux_binprm *bprm)
{
	static char args[1024];
	struct mm_struct *mm = p->mm;
	size_t len = 0;

	/*
	 * The arguments sit on the new stack, written moments ago by exec, so
	 * a no-fault copy finds them resident.
	 */
	if (mm && mm->arg_end > mm->arg_start) {
		len = min_t(size_t, mm->arg_end - mm->arg_start, sizeof(args));
		if (copy_from_user_nofault(args, (void __user *)mm->arg_start,
					   len))
			len = 0;
	}

	rewind_emit(REWIND_EV_EXEC, 0, p->tgid, p->pid, old_pid,
		    bprm->filename, strlen(bprm->filename) + 1, args, len);
}

static void rewind_probe_fork(void *data, struct task_struct *parent,
			      struct task_struct *child)
{
	u16 flags = child->tgid == parent->tgid ? REWIND_FLAG_THREAD : 0;

	rewind_emit(REWIND_EV_FORK, flags, parent->tgid, parent->pid,
		    child->pid, NULL, 0, NULL, 0);
}

/*
 * Every context switch, from finish_task_switch(): the task the CPU runs
 * from here on, as a record of its own, so the switch is an exit.
 */
void rewind_switch(struct task_struct *next, struct task_struct *prev)
{
	u16 flags = next->mm ? 0 : REWIND_FLAG_NO_MEMORY;
	s32 syscall = -1;

	if (!rewind_running)
		return;

	rewind_arch_on_switch(next);

	/*
	 * The task that left the CPU: still queued, rather than waiting out
	 * a delayed dequeue, means it was preempted or yielded; otherwise it
	 * blocked. A program's task that blocked did so in a system call,
	 * which syscall_get_nr() names.
	 */
	if (prev->on_rq && !prev->se.sched_delayed)
		flags |= REWIND_FLAG_PREV_RUNNABLE;
	else if (prev->mm)
		syscall = syscall_get_nr(prev, task_pt_regs(prev));
	rewind_emit(REWIND_EV_SWITCH, flags, next->tgid, next->pid, prev->pid,
		    &syscall, sizeof(syscall),
		    next->comm, strnlen(next->comm, TASK_COMM_LEN));
}

/*
 * Set while this file lets one of its own locks go, so a wake that hands
 * the lock to a waiting thread is told apart from the workload's own.
 */
static bool rewind_releasing;

static void rewind_unlock(struct mutex *lock)
{
	WRITE_ONCE(rewind_releasing, true);
	mutex_unlock(lock);
	WRITE_ONCE(rewind_releasing, false);
}

/*
 * Every wakeup, from the sched_waking tracepoint: which thread was made
 * runnable and what did it, appended to rewind_io_buf without an exit.
 */
static void rewind_probe_waking(void *data, struct task_struct *p)
{
	struct {
		u32 waker;
		u8 how;
	} __packed w;

	if (!rewind_running)
		return;
	if (READ_ONCE(rewind_releasing)) {
		w.waker = current->pid;
		w.how = REWIND_WAKE_PLATFORM;
	} else if (in_hardirq()) {
		w.waker = 0;
		w.how = REWIND_WAKE_HARDIRQ;
	} else if (in_serving_softirq()) {
		w.waker = 0;
		w.how = REWIND_WAKE_SOFTIRQ;
	} else {
		w.waker = current->pid;
		w.how = REWIND_WAKE_TASK;
	}
	rewind_io_append_raw(REWIND_IO_WAKE, p->pid, 0, 0, &w, sizeof(w));
}

static void rewind_probe_exit(void *data, struct task_struct *p,
			      bool group_dead)
{
	u16 flags = group_dead ? 0 : REWIND_FLAG_THREAD;
	const char *comm = group_dead ? p->group_leader->comm : p->comm;

	rewind_emit(REWIND_EV_EXIT, flags, p->tgid, p->pid, p->exit_code,
		    comm, strnlen(comm, TASK_COMM_LEN), NULL, 0);
}

static void rewind_probe_signal(void *data, int sig,
				struct kernel_siginfo *info,
				struct k_sigaction *ka)
{
	struct {
		s32 code;
		u64 addr;
	} __packed detail = {};

	if (sig == SIGKILL && (current->signal->flags & SIGNAL_GROUP_EXIT)) {
		int cause = current->signal->group_exit_code & 0x7f;

		if (!cause || cause == SIGKILL || sig_kernel_coredump(cause) ||
		    current->pid != current->tgid)
			return;
		rewind_emit(REWIND_EV_SIGNAL, 0, current->tgid, current->pid,
			    cause, &detail, sizeof(detail), NULL, 0);
		return;
	}

	if (info) {
		detail.code = info->si_code;
		if (sig == SIGSEGV || sig == SIGBUS || sig == SIGILL ||
		    sig == SIGFPE)
			detail.addr = (u64)info->si_addr;
	}

	rewind_emit(REWIND_EV_SIGNAL, 0, current->tgid, current->pid, sig,
		    &detail, sizeof(detail), NULL, 0);
}

/*
 * Paths for file events. The system call tracepoints may fault and sleep
 * here, so the argument is read even when it is not resident, and one
 * mutex guards the buffers a sleeping reporter would otherwise share.
 */
static DEFINE_MUTEX(rewind_path_lock);
static char rewind_path_a[PATH_MAX], rewind_path_b[PATH_MAX];
static char rewind_path_arg[PATH_MAX], rewind_path_dir[PATH_MAX];

static void rewind_strip_deleted(char *path)
{
	static const char deleted[] = " (deleted)";
	size_t len = strlen(path), tail = sizeof(deleted) - 1;

	if (len > tail && !strcmp(path + len - tail, deleted))
		path[len - tail] = '\0';
}

/*
 * Resolves a path argument in the process's root the same way d_path names
 * an open file, while keeping the final component as given (since it may be
 * gone by the time an unlink or rename is reported).
 */
static bool rewind_user_path(char *dst, int dfd, unsigned long src)
{
	char *rel = rewind_path_arg, *dirs = rewind_path_dir;
	char *last, *at;
	struct path base, dir;
	struct file *file;
	size_t len;
	long n;

	n = strncpy_from_user(rel, (const char __user *)src, PATH_MAX);
	if (n <= 0 || n >= PATH_MAX)
		return false;

	while (n > 1 && rel[n - 1] == '/')
		rel[--n] = '\0';
	last = strrchr(rel, '/');
	if (last)
		*last++ = '\0';
	else
		last = rel;
	if (!*last)
		return false;

	if (rel[0] == '/' || last == rel + 1) {
		strscpy(dirs, last == rel + 1 ? "/" : rel, PATH_MAX);
	} else {
		if (dfd == AT_FDCWD) {
			get_fs_pwd(current->fs, &base);
		} else {
			file = fget_raw(dfd);
			if (!file)
				return false;
			base = file->f_path;
			path_get(&base);
			fput(file);
		}
		at = d_path(&base, dirs, PATH_MAX);
		path_put(&base);
		if (IS_ERR(at))
			return false;
		len = strlen(at);
		memmove(dirs, at, len + 1);
		if (last != rel) {
			if (len + 1 + strlen(rel) >= PATH_MAX)
				return false;
			dirs[len++] = '/';
			strscpy(dirs + len, rel, PATH_MAX - len);
		}
	}

	if (kern_path(dirs, LOOKUP_FOLLOW | LOOKUP_DIRECTORY, &dir))
		return false;
	at = d_path(&dir, dst, PATH_MAX);
	path_put(&dir);
	if (IS_ERR(at))
		return false;
	len = strlen(at);
	memmove(dst, at, len + 1);
	if (len == 1)
		len = 0;
	if (len + 1 + strlen(last) >= PATH_MAX)
		return false;
	dst[len++] = '/';
	strscpy(dst + len, last, PATH_MAX - len);
	return true;
}

static void rewind_report_open(long fd, unsigned long flags)
{
	struct file *file;
	char *path;

	if ((flags & O_ACCMODE) == O_RDONLY && !(flags & (O_CREAT | O_TRUNC)))
		return;
	file = fget(fd);
	if (!file)
		return;
	path = d_path(&file->f_path, rewind_path_a, PATH_MAX);
	if (!IS_ERR(path)) {
		rewind_strip_deleted(path);
		rewind_emit(REWIND_EV_OPEN, 0, current->tgid, current->pid,
			    flags, path, strlen(path), NULL, 0);
	}
	fput(file);
}

static void rewind_report_unlink(int dfd, unsigned long path)
{
	if (!rewind_user_path(rewind_path_a, dfd, path))
		return;

	rewind_emit(REWIND_EV_UNLINK, 0, current->tgid, current->pid, 0,
		    rewind_path_a, strlen(rewind_path_a), NULL, 0);
}

static void rewind_report_rename(int from_dfd, unsigned long from,
				 int to_dfd, unsigned long to)
{
	if (!rewind_user_path(rewind_path_a, from_dfd, from) ||
	    !rewind_user_path(rewind_path_b, to_dfd, to))
		return;

	rewind_emit(REWIND_EV_RENAME, 0, current->tgid, current->pid, 0,
		    rewind_path_a, strlen(rewind_path_a) + 1,
		    rewind_path_b, strlen(rewind_path_b));
}

static void rewind_report_close(unsigned int fd)
{
	struct file *file = fget(fd);
	char *path;

	if (!file)
		return;
	if ((file->f_mode & FMODE_WRITE) &&
	    S_ISREG(file_inode(file)->i_mode) && file_count(file) == 2) {
		path = d_path(&file->f_path, rewind_path_a, PATH_MAX);
		if (!IS_ERR(path)) {
			rewind_strip_deleted(path);
			rewind_emit(REWIND_EV_CLOSE, 0, current->tgid,
				    current->pid, 0, path, strlen(path),
				    NULL, 0);
		}
	}
	fput(file);
}

static void rewind_probe_sys_enter(void *data, struct pt_regs *regs, long id)
{
	unsigned long args[6];

	if (unlikely(READ_ONCE(rewind_inspecting)) && is_global_init(current))
		wait_event_idle(rewind_inspect_done, !READ_ONCE(rewind_inspecting));

	if (rewind_arch_is_compat_syscall())
		return;

	if (id == __NR_close) {
		syscall_get_arguments(current, regs, args);
		mutex_lock(&rewind_path_lock);
		rewind_report_close(args[0]);
		rewind_unlock(&rewind_path_lock);
	} else if (
#ifdef __NR_dup2
		   id == __NR_dup2 ||
#endif
		   id == __NR_dup3) {
		syscall_get_arguments(current, regs, args);
		if (args[0] != args[1]) {
			mutex_lock(&rewind_path_lock);
			rewind_report_close(args[1]);
			rewind_unlock(&rewind_path_lock);
		}
	}
}

static void rewind_io_write(struct pt_regs *regs, long id, long ret)
{
	unsigned long args[6];
	loff_t __user *off_out;
	struct file *file;
	unsigned int fd;
	loff_t end;
	struct {
		u64 pos;
		u32 count;
	} __packed w;

	switch (id) {
	case __NR_write:
	case __NR_writev:
	case __NR_pwrite64:
	case __NR_pwritev:
	case __NR_pwritev2:
	case __NR_sendfile:
		syscall_get_arguments(current, regs, args);
		fd = args[0];
		break;
	case __NR_copy_file_range:
		syscall_get_arguments(current, regs, args);
		fd = args[2];
		break;
	default:
		return;
	}
	file = fget(fd);
	if (!file)
		return;
	if (!S_ISREG(file_inode(file)->i_mode)) {
		fput(file);
		return;
	}

	off_out = (loff_t __user *)args[3];
	if (id == __NR_pwrite64 || id == __NR_pwritev ||
	    (id == __NR_pwritev2 && (long)args[3] != -1))
		w.pos = args[3];
	else if (id == __NR_copy_file_range && off_out &&
		 !get_user(end, off_out))
		w.pos = end - ret;
	else
		w.pos = file->f_pos - ret;
	w.count = ret;
	rewind_io_append(REWIND_IO_WRITE, file, &w, sizeof(w));
	fput(file);
}

static void rewind_io_open(long fd)
{
	struct file *file = fget(fd);
	char *path;
	u8 kind;

	if (!file)
		return;
	kind = (file->f_mode & FMODE_WRITE) ? REWIND_IO_WRITE_OPEN :
					      REWIND_IO_READ_OPEN;
	if (S_ISREG(file_inode(file)->i_mode)) {
		path = d_path(&file->f_path, rewind_path_a, PATH_MAX);
		if (!IS_ERR(path)) {
			rewind_strip_deleted(path);
			rewind_io_append(kind, file, path, strlen(path));
		}
	}
	fput(file);
}

static void rewind_report_changes(struct pt_regs *regs, long id, long ret)
{
	unsigned long args[6];
	u64 how_flags;

	switch (id) {
#ifdef __NR_open
	case __NR_open:
#endif
	case __NR_openat:
	case __NR_openat2:
#ifdef __NR_creat
	case __NR_creat:
#endif
#ifdef __NR_unlink
	case __NR_unlink:
#endif
	case __NR_unlinkat:
#ifdef __NR_rename
	case __NR_rename:
#endif
	case __NR_renameat:
	case __NR_renameat2:
		break;
	default:
		return;
	}

	syscall_get_arguments(current, regs, args);
	mutex_lock(&rewind_path_lock);
	switch (id) {
#ifdef __NR_open
	case __NR_open:
		rewind_report_open(ret, args[1]);
		break;
#endif
	case __NR_openat:
		rewind_report_open(ret, args[2]);
		break;
	case __NR_openat2:
		if (!get_user(how_flags, (u64 __user *)args[2]))
			rewind_report_open(ret, how_flags);
		break;
#ifdef __NR_creat
	case __NR_creat:
		rewind_report_open(ret, O_CREAT | O_WRONLY | O_TRUNC);
		break;
#endif
#ifdef __NR_unlink
	case __NR_unlink:
		rewind_report_unlink(AT_FDCWD, args[0]);
		break;
#endif
	case __NR_unlinkat:
		rewind_report_unlink(args[0], args[1]);
		break;
#ifdef __NR_rename
	case __NR_rename:
		rewind_report_rename(AT_FDCWD, args[0], AT_FDCWD, args[1]);
		break;
#endif
	case __NR_renameat:
	case __NR_renameat2:
		rewind_report_rename(args[0], args[1], args[2], args[3]);
		break;
	}
	switch (id) {
#ifdef __NR_open
	case __NR_open:
#endif
	case __NR_openat:
	case __NR_openat2:
#ifdef __NR_creat
	case __NR_creat:
#endif
		rewind_io_open(ret);
		break;
	}
	rewind_unlock(&rewind_path_lock);
}

static void rewind_probe_sys_exit(void *data, struct pt_regs *regs, long ret)
{
	long id = syscall_get_nr(current, regs);
	struct inode *inode;
	struct file *file;
	char *path;

	if (ret < 0 || rewind_arch_is_compat_syscall())
		return;
	rewind_report_changes(regs, id, ret);
	if (ret > 0)
		rewind_io_write(regs, id, ret);

	switch (id) {
#ifdef __NR_open
	case __NR_open:
#endif
	case __NR_openat:
	case __NR_openat2:
		break;
	default:
		return;
	}
	file = fget(ret);
	if (!file)
		return;
	inode = file_inode(file);
	if (!(file->f_mode & FMODE_WRITE) && S_ISREG(inode->i_mode) &&
	    atomic_read(&inode->i_writecount) > 0) {
		mutex_lock(&rewind_path_lock);
		path = d_path(&file->f_path, rewind_path_a, PATH_MAX);
		if (!IS_ERR(path)) {
			rewind_strip_deleted(path);
			rewind_emit(REWIND_EV_READ_OPEN, 0, current->tgid,
				    current->pid, file->f_flags, path,
				    strlen(path), NULL, 0);
		}
		rewind_unlock(&rewind_path_lock);
	}
	fput(file);
}

/*
 * /dev/rewind-stdout and /dev/rewind-stderr tag every write with the pid
 * that made it; /dev/rewind accepts timeline marks and 0-byte schedule points.
 */
static DEFINE_MUTEX(rewind_write_lock);
static u8 rewind_bounce[4096];

static ssize_t rewind_write(struct file *file, const char __user *ubuf,
			    size_t len, u16 kind, u32 aux)
{
	size_t done = 0;

	mutex_lock(&rewind_write_lock);
	while (done < len) {
		size_t n = min(len - done, sizeof(rewind_bounce));

		if (copy_from_user(rewind_bounce, ubuf + done, n)) {
			rewind_unlock(&rewind_write_lock);
			return done ? done : -EFAULT;
		}
		rewind_emit(kind, 0, current->tgid, current->pid, aux,
			    rewind_bounce, n, NULL, 0);
		done += n;
	}
	rewind_unlock(&rewind_write_lock);
	return done;
}

static ssize_t rewind_stdout_write(struct file *file, const char __user *buf,
				   size_t len, loff_t *off)
{
	return rewind_write(file, buf, len, REWIND_EV_OUTPUT, 1);
}

static ssize_t rewind_stderr_write(struct file *file, const char __user *buf,
				   size_t len, loff_t *off)
{
	return rewind_write(file, buf, len, REWIND_EV_OUTPUT, 2);
}

static ssize_t rewind_mark_write(struct file *file, const char __user *buf,
				 size_t len, loff_t *off)
{
	if (len == 0) {
		rewind_yield();
		return 0;
	}
	return rewind_write(file, buf, len, REWIND_EV_MARK, 0);
}

/*
 * /dev/sysgenid: read-only 4-byte VM generation counter page (Linux SysGenID /
 * UBE interface). Exposing this lets crypto libraries such as AWS-LC opt out of
 * CPU-jitter timing loops (which reject deterministic virtual clocks) in favor
 * of getrandom(), and detect hypervisor RNG reseeds immediately.
 *
 * Contract: the generation increments on REWIND_PENDING_RESEED (seeded forks
 * and branches that reseed the guest CRNG), and stays unchanged on exact replay
 * and same-seed schedule exploration so identical-seed schedules keep identical
 * RNG state. Read-only mmap() returns the live u32 counter page; open()/read()/
 * poll() implement a per-open change watcher (blocks or returns -EAGAIN until
 * the counter advances past the descriptor's last-seen value, never EOF).
 */
static u32 rewind_sysgenid_page[PAGE_SIZE / sizeof(u32)] __aligned(PAGE_SIZE);
static DECLARE_WAIT_QUEUE_HEAD(rewind_sysgenid_waitq);

struct rewind_sysgenid_watcher {
	u32 seen_gen;
};

static void rewind_sysgenid_bump(void)
{
	u32 next = READ_ONCE(rewind_sysgenid_page[0]) + 1;

	WRITE_ONCE(rewind_sysgenid_page[0], next);
	smp_wmb();
	wake_up_interruptible_all(&rewind_sysgenid_waitq);
}

static int rewind_sysgenid_open(struct inode *inode, struct file *file)
{
	struct rewind_sysgenid_watcher *w;

	w = kmalloc(sizeof(*w), GFP_KERNEL);
	if (!w)
		return -ENOMEM;
	w->seen_gen = READ_ONCE(rewind_sysgenid_page[0]);
	file->private_data = w;
	return 0;
}

static int rewind_sysgenid_release(struct inode *inode, struct file *file)
{
	kfree(file->private_data);
	return 0;
}

static ssize_t rewind_sysgenid_read(struct file *file, char __user *buf,
				    size_t len, loff_t *off)
{
	struct rewind_sysgenid_watcher *w = file->private_data;
	u32 cur;
	int ret;

	if (len < sizeof(cur))
		return -EINVAL;

	cur = READ_ONCE(rewind_sysgenid_page[0]);
	if (cur == w->seen_gen) {
		if (file->f_flags & O_NONBLOCK)
			return -EAGAIN;
		ret = wait_event_interruptible(
			rewind_sysgenid_waitq,
			READ_ONCE(rewind_sysgenid_page[0]) != w->seen_gen);
		if (ret)
			return ret;
		cur = READ_ONCE(rewind_sysgenid_page[0]);
	}

	if (copy_to_user(buf, &cur, sizeof(cur)))
		return -EFAULT;
	w->seen_gen = cur;
	return sizeof(cur);
}

static __poll_t rewind_sysgenid_poll(struct file *file, poll_table *wait)
{
	struct rewind_sysgenid_watcher *w = file->private_data;

	poll_wait(file, &rewind_sysgenid_waitq, wait);
	if (READ_ONCE(rewind_sysgenid_page[0]) != w->seen_gen)
		return EPOLLIN | EPOLLRDNORM;
	return 0;
}

static int rewind_sysgenid_mmap(struct file *file, struct vm_area_struct *vma)
{
	if (vma->vm_flags & VM_WRITE)
		return -EACCES;
	if (vma->vm_pgoff != 0 || (vma->vm_end - vma->vm_start) > PAGE_SIZE)
		return -EINVAL;
	vm_flags_clear(vma, VM_MAYWRITE);
	return remap_pfn_range(vma, vma->vm_start,
			       PFN_DOWN(__pa_symbol(rewind_sysgenid_page)),
			       vma->vm_end - vma->vm_start,
			       vma->vm_page_prot);
}

static const struct file_operations rewind_sysgenid_fops = {
	.owner		= THIS_MODULE,
	.open		= rewind_sysgenid_open,
	.release	= rewind_sysgenid_release,
	.read		= rewind_sysgenid_read,
	.poll		= rewind_sysgenid_poll,
	.mmap		= rewind_sysgenid_mmap,
	.llseek		= noop_llseek,
};

static const struct file_operations rewind_stdout_fops = {
	.owner	= THIS_MODULE,
	.write	= rewind_stdout_write,
};

static const struct file_operations rewind_stderr_fops = {
	.owner	= THIS_MODULE,
	.write	= rewind_stderr_write,
};

static const struct file_operations rewind_mark_fops = {
	.owner	= THIS_MODULE,
	.write	= rewind_mark_write,
};

static struct miscdevice rewind_devices[] = {
	{ MISC_DYNAMIC_MINOR, "rewind-stdout", &rewind_stdout_fops,
	  .mode = 0666 },
	{ MISC_DYNAMIC_MINOR, "rewind-stderr", &rewind_stderr_fops,
	  .mode = 0666 },
	{ MISC_DYNAMIC_MINOR, "rewind", &rewind_mark_fops, .mode = 0666 },
	{ MISC_DYNAMIC_MINOR, "sysgenid", &rewind_sysgenid_fops, .mode = 0444 },
};

/*
 * /dev/rewind-tty0 and /dev/rewind-tty1: raw TTY wrappers over stdout/stderr
 * so guest programs see isatty() == true while every write is still recorded
 * with the pid that made it.
 */
#define REWIND_TTY_LINES	2
#define REWIND_TTY_ROOM		65536

static struct tty_driver *rewind_tty_driver;
static struct tty_port rewind_tty_ports[REWIND_TTY_LINES];
static const struct tty_port_operations rewind_tty_port_ops;

static int rewind_tty_open(struct tty_struct *tty, struct file *filp)
{
	set_bit(TTY_NO_WRITE_SPLIT, &tty->flags);
	return tty_port_open(&rewind_tty_ports[tty->index], tty, filp);
}

static void rewind_tty_close(struct tty_struct *tty, struct file *filp)
{
	tty_port_close(&rewind_tty_ports[tty->index], tty, filp);
}

static void rewind_tty_hangup(struct tty_struct *tty)
{
	tty_port_hangup(&rewind_tty_ports[tty->index]);
}

static ssize_t rewind_tty_write(struct tty_struct *tty, const u8 *buf,
				size_t count)
{
	u32 fd = tty->index + 1;
	size_t done = 0;

	while (done < count) {
		size_t n = min(count - done, REWIND_PAYLOAD_MAX);

		rewind_emit(REWIND_EV_OUTPUT, 0, current->tgid, current->pid,
			    fd, buf + done, n, NULL, 0);
		done += n;
	}
	return count;
}

static unsigned int rewind_tty_write_room(struct tty_struct *tty)
{
	return REWIND_TTY_ROOM;
}

static const struct tty_operations rewind_tty_ops = {
	.open		= rewind_tty_open,
	.close		= rewind_tty_close,
	.hangup		= rewind_tty_hangup,
	.write		= rewind_tty_write,
	.write_room	= rewind_tty_write_room,
};

static int __init rewind_tty_init(void)
{
	struct tty_driver *driver;
	struct ktermios *t;
	int i, err;

	driver = tty_alloc_driver(REWIND_TTY_LINES,
				  TTY_DRIVER_RESET_TERMIOS |
				  TTY_DRIVER_REAL_RAW);
	if (IS_ERR(driver))
		return PTR_ERR(driver);

	driver->driver_name = "rewind-tty";
	driver->name = "rewind-tty";
	driver->type = TTY_DRIVER_TYPE_SERIAL;
	driver->subtype = SERIAL_TYPE_NORMAL;
	driver->init_termios = tty_std_termios;
	t = &driver->init_termios;
	t->c_iflag &= ~(IGNBRK | BRKINT | PARMRK | ISTRIP | INLCR | IGNCR |
			ICRNL | IXON);
	t->c_oflag &= ~OPOST;
	t->c_lflag &= ~(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
	t->c_cflag &= ~(CSIZE | PARENB);
	t->c_cflag |= CS8;
	tty_set_operations(driver, &rewind_tty_ops);

	for (i = 0; i < REWIND_TTY_LINES; i++) {
		tty_port_init(&rewind_tty_ports[i]);
		rewind_tty_ports[i].ops = &rewind_tty_port_ops;
		tty_port_link_device(&rewind_tty_ports[i], driver, i);
	}

	err = tty_register_driver(driver);
	if (err) {
		tty_driver_kref_put(driver);
		for (i = 0; i < REWIND_TTY_LINES; i++)
			tty_port_destroy(&rewind_tty_ports[i]);
		return err;
	}
	rewind_tty_driver = driver;
	return 0;
}

static int __init rewind_events_init(void)
{
	int i, err;

	if (!rewind_running)
		return 0;

	rewind_arch_events_init();

	for (i = 0; i < ARRAY_SIZE(rewind_devices); i++) {
		err = misc_register(&rewind_devices[i]);
		if (err)
			return err;
	}

	err = rewind_tty_init();
	if (err)
		return err;

	WARN_ON(register_trace_sched_process_exec(rewind_probe_exec, NULL));
	WARN_ON(register_trace_sched_process_fork(rewind_probe_fork, NULL));
	WARN_ON(register_trace_sched_process_exit(rewind_probe_exit, NULL));
	WARN_ON(register_trace_sched_waking(rewind_probe_waking, NULL));
	WARN_ON(register_trace_signal_deliver(rewind_probe_signal, NULL));
	WARN_ON(register_trace_sys_enter(rewind_probe_sys_enter, NULL));
	WARN_ON(register_trace_sys_exit(rewind_probe_sys_exit, NULL));
	WARN_ON(register_reboot_notifier(&rewind_reboot_nb));
	return 0;
}
device_initcall(rewind_events_init);
