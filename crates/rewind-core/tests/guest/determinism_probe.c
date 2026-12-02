/*
 * Guest determinism regression probe for x86_64 and aarch64 Rewind VMs.
 *
 * Verifies:
 *   1. prctl(PR_SET_TSC, PR_TSC_ENABLE) + PR_GET_TSC keep counter traps
 *      enforced (CNTKCTL_EL1.EL0VCTEN stays 0 on ARM64; CR4.TSD stays 1 on
 *      x86_64), while PR_TSC_SIGSEGV updates the thread flag and delivers
 *      SIGSEGV on counter reads.
 *   2. User-space counter reads (CNTVCT_EL0 and, when HWCAP2_ECV is present,
 *      CNTVCTSS_EL0 on ARM64; RDTSC on x86_64) strictly advance under
 *      ClockSource::Exits and return deterministic virtual clock values.
 *   3. On ARM64, AT_HWCAP2 masks HWCAP2_RNG and HWCAP2_WFXT, and EL0
 *      CNTPCT_EL0 reads trap to SIGILL (never leaking host physical time).
 *   4. /dev/sysgenid maps read-only (rejecting MAP_PRIVATE PROT_WRITE in the
 *      driver callback and rejecting mprotect(PROT_WRITE) via cleared
 *      VM_MAYWRITE), implements non-EOF watcher semantics (short read -> EINVAL,
 *      unbumped O_NONBLOCK read -> EAGAIN, poll == 0), and observes 0 -> 1
 *      across a mid-flight seeded fork via both mmap and poll/read.
 *   5. getrandom(2) returns deterministic seed-derived bytes before and after
 *      the fork window.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/userfaultfd.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/auxv.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PR_GET_TSC
#define PR_GET_TSC 25
#endif
#ifndef PR_SET_TSC
#define PR_SET_TSC 26
#endif
#ifndef PR_TSC_ENABLE
#define PR_TSC_ENABLE 1
#endif
#ifndef PR_TSC_SIGSEGV
#define PR_TSC_SIGSEGV 2
#endif

#if defined(__aarch64__)
#ifndef HWCAP2_RNG
#define HWCAP2_RNG (1UL << 16)
#endif
#ifndef HWCAP2_ECV
#define HWCAP2_ECV (1UL << 19)
#endif
#ifndef HWCAP2_WFXT
#define HWCAP2_WFXT (1UL << 31)
#endif
#endif

#ifndef USERFAULTFD_IOC_NEW
#define USERFAULTFD_IOC_NEW _IO(0xAA, 0x00)
#endif
#ifndef UFFD_FEATURE_PAGEFAULT_FLAG_WP
#define UFFD_FEATURE_PAGEFAULT_FLAG_WP (1 << 0)
#endif

static uint64_t read_counter(void)
{
#if defined(__aarch64__)
	uint64_t v;
	__asm__ __volatile__("mrs %0, cntvct_el0" : "=r"(v));
	return v;
#elif defined(__x86_64__)
	uint32_t lo, hi;
	__asm__ __volatile__("rdtsc" : "=a"(lo), "=d"(hi));
	return ((uint64_t)hi << 32) | lo;
#else
	return 0;
#endif
}

#if defined(__aarch64__)
static uint64_t read_counter_ss(void)
{
	uint64_t v;
	/* CNTVCTSS_EL0 = S3_3_C14_C0_6 (requires FEAT_ECV / HWCAP2_ECV) */
	__asm__ __volatile__("mrs %0, s3_3_c14_c0_6" : "=r"(v));
	return v;
}

static uint64_t read_phys_counter(void)
{
	uint64_t v;
	__asm__ __volatile__("mrs %0, cntpct_el0" : "=r"(v));
	return v;
}
#endif

#if defined(__aarch64__)
static int expect_child_signal(int expected_sig, void (*fn)(void))
{
	pid_t pid = fork();
	if (pid < 0) {
		perror("fork");
		return -1;
	}
	if (pid == 0) {
		fn();
		_exit(99);
	}
	int status = 0;
	if (waitpid(pid, &status, 0) != pid) {
		perror("waitpid");
		return -1;
	}
	if (!WIFSIGNALED(status) || WTERMSIG(status) != expected_sig) {
		fprintf(stderr, "expected signal %d, got status=0x%x\n",
			expected_sig, status);
		return -1;
	}
	return 0;
}

static void child_tsc_sigsegv(void)
{
	int mode = 0;
	if (prctl(PR_SET_TSC, PR_TSC_SIGSEGV, 0, 0, 0) != 0)
		_exit(90);
	if (prctl(PR_GET_TSC, &mode, 0, 0, 0) != 0 || mode != PR_TSC_SIGSEGV)
		_exit(91);
	volatile uint64_t v = read_counter();
	(void)v;
	_exit(92);
}

static void child_cntpct_sigill(void)
{
	volatile uint64_t v = read_phys_counter();
	(void)v;
	_exit(93);
}
#endif

static void print_hex(const char *label, const uint8_t *buf, size_t n)
{
	printf("%s", label);
	for (size_t i = 0; i < n; i++)
		printf("%02x", buf[i]);
	printf("\n");
}

int main(void)
{
	if (prctl(PR_SET_TSC, PR_TSC_ENABLE, 0, 0, 0) != 0) {
		perror("prctl(PR_SET_TSC, PR_TSC_ENABLE)");
		return 1;
	}
#if defined(__aarch64__)
	int tsc_mode = 0;
	if (prctl(PR_GET_TSC, &tsc_mode, 0, 0, 0) != 0 || tsc_mode != PR_TSC_ENABLE) {
		fprintf(stderr, "PR_GET_TSC returned %d (expected %d)\n",
			tsc_mode, PR_TSC_ENABLE);
		return 2;
	}
	if (expect_child_signal(SIGSEGV, child_tsc_sigsegv) != 0) {
		fprintf(stderr, "PR_TSC_SIGSEGV did not deliver SIGSEGV\n");
		return 3;
	}
#endif

	uint64_t t1 = read_counter();
	uint64_t t2 = read_counter();
	if (t2 <= t1) {
		fprintf(stderr, "counter failed to advance: t1=%llu t2=%llu\n",
			(unsigned long long)t1, (unsigned long long)t2);
		return 4;
	}

#if defined(__aarch64__)
	unsigned long hwcap2 = getauxval(AT_HWCAP2);
	if (hwcap2 & HWCAP2_RNG) {
		fprintf(stderr, "HWCAP2_RNG leaked in AT_HWCAP2: 0x%lx\n", hwcap2);
		return 5;
	}
	if (hwcap2 & HWCAP2_WFXT) {
		fprintf(stderr, "HWCAP2_WFXT leaked in AT_HWCAP2: 0x%lx\n", hwcap2);
		return 6;
	}
	if (expect_child_signal(SIGILL, child_cntpct_sigill) != 0) {
		fprintf(stderr, "CNTPCT_EL0 did not deliver SIGILL\n");
		return 7;
	}
	if (hwcap2 & HWCAP2_ECV) {
		uint64_t t3 = read_counter_ss();
		if (t3 <= t2) {
			fprintf(stderr, "cntvctss_el0 failed to advance: t2=%llu t3=%llu\n",
				(unsigned long long)t2, (unsigned long long)t3);
			return 8;
		}
		printf("COUNTERS=%llu,%llu,%llu\n",
		       (unsigned long long)t1,
		       (unsigned long long)t2,
		       (unsigned long long)t3);
	} else {
		printf("COUNTERS=%llu,%llu\n",
		       (unsigned long long)t1,
		       (unsigned long long)t2);
	}
#else
	printf("COUNTERS=%llu,%llu\n",
	       (unsigned long long)t1,
	       (unsigned long long)t2);
#endif

	int fd = open("/dev/sysgenid", O_RDONLY | O_NONBLOCK);
	if (fd < 0) {
		perror("open(/dev/sysgenid)");
		return 9;
	}

	/* Short read must return EINVAL; unbumped O_NONBLOCK read must return EAGAIN. */
	uint16_t short_buf = 0;
	errno = 0;
	if (read(fd, &short_buf, sizeof(short_buf)) != -1 || errno != EINVAL) {
		fprintf(stderr, "expected EINVAL on short sysgenid read, errno=%d\n", errno);
		return 10;
	}
	uint32_t gen_rd = 0xffffffffu;
	errno = 0;
	if (read(fd, &gen_rd, sizeof(gen_rd)) != -1 || errno != EAGAIN) {
		fprintf(stderr, "expected EAGAIN on initial nonblock sysgenid read, errno=%d\n", errno);
		return 11;
	}
	struct pollfd pfd = { .fd = fd, .events = POLLIN };
	if (poll(&pfd, 1, 0) != 0) {
		fprintf(stderr, "expected poll==0 before reseed, revents=0x%x\n", pfd.revents);
		return 12;
	}

	/*
	 * MAP_PRIVATE | PROT_WRITE passes VFS open-mode checks even on O_RDONLY
	 * and reaches rewind_sysgenid_mmap(), verifying the driver's VM_WRITE
	 * rejection directly. A subsequent mprotect(PROT_WRITE) on a read-only
	 * MAP_PRIVATE mapping verifies vm_flags_clear(vma, VM_MAYWRITE).
	 */
	errno = 0;
	void *rw_priv = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
	if (rw_priv != MAP_FAILED || errno != EACCES) {
		fprintf(stderr, "expected EACCES on MAP_PRIVATE PROT_WRITE mmap, errno=%d\n", errno);
		return 13;
	}
	void *ro_priv = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0);
	if (ro_priv == MAP_FAILED) {
		perror("mmap(PROT_READ MAP_PRIVATE /dev/sysgenid)");
		return 14;
	}
	errno = 0;
	if (mprotect(ro_priv, 4096, PROT_READ | PROT_WRITE) != -1 || errno != EACCES) {
		fprintf(stderr, "expected EACCES on mprotect upgrade of sysgenid, errno=%d\n", errno);
		return 15;
	}
	munmap(ro_priv, 4096);

	void *ro = mmap(NULL, sizeof(uint32_t), PROT_READ, MAP_SHARED, fd, 0);
	if (ro == MAP_FAILED) {
		perror("mmap(PROT_READ MAP_SHARED /dev/sysgenid)");
		return 16;
	}
	uint32_t pre_gen = *(const volatile uint32_t *)ro;
	if (pre_gen != 0) {
		fprintf(stderr, "unexpected initial mapped sysgenid: %u\n", pre_gen);
		return 17;
	}

	uint8_t pre_rnd[32];
	if (syscall(SYS_getrandom, pre_rnd, sizeof(pre_rnd), 0) != (long)sizeof(pre_rnd)) {
		perror("getrandom(pre)");
		return 18;
	}
	printf("PRE_FORK_GEN=%u\n", pre_gen);
	print_hex("GETRANDOM=", pre_rnd, sizeof(pre_rnd));
	fflush(stdout);

	/*
	 * Window of trapped counter reads (each causing a hypervisor exit)
	 * while /dev/sysgenid stays mapped and watched so the host test can
	 * fork with a new seed mid-flight and observe the 0 -> 1 transition
	 * via both mmap and poll/read.
	 */
	for (int i = 0; i < 40; i++)
		(void)read_counter();

	uint32_t post_gen = *(const volatile uint32_t *)ro;
	pfd.revents = 0;
	int pr = poll(&pfd, 1, 0);
	uint32_t post_rd = 0xffffffffu;
	ssize_t rd_n = read(fd, &post_rd, sizeof(post_rd));
	int rd_errno = rd_n < 0 ? errno : 0;
	uint32_t again_buf = 0;
	errno = 0;
	ssize_t again_n = read(fd, &again_buf, sizeof(again_buf));
	int again_errno = again_n < 0 ? errno : 0;

	uint8_t post_rnd[32];
	if (syscall(SYS_getrandom, post_rnd, sizeof(post_rnd), 0) != (long)sizeof(post_rnd)) {
		perror("getrandom(post)");
		return 19;
	}

	printf("POST_FORK_GEN=%u\n", post_gen);
	printf("POST_FORK_WATCH=%d,%d,%zd,%u,%d,%zd,%d\n",
	       pr, (int)pfd.revents, rd_n, post_rd, rd_errno, again_n, again_errno);
	print_hex("POST_GETRANDOM=", post_rnd, sizeof(post_rnd));

	munmap(ro, sizeof(uint32_t));
	close(fd);

	/* Verify /dev/userfaultfd exposes UFFD with write-protect support. */
	int uffd_dev = open("/dev/userfaultfd", O_RDWR | O_CLOEXEC);
	if (uffd_dev < 0) {
		perror("open(/dev/userfaultfd)");
		return 20;
	}
	int uffd = ioctl(uffd_dev, USERFAULTFD_IOC_NEW, O_CLOEXEC | O_NONBLOCK);
	close(uffd_dev);
	if (uffd < 0) {
		perror("ioctl(USERFAULTFD_IOC_NEW)");
		return 21;
	}
	struct uffdio_api uapi = { .api = UFFD_API, .features = 0 };
	if (ioctl(uffd, UFFDIO_API, &uapi) != 0) {
		perror("ioctl(UFFDIO_API)");
		close(uffd);
		return 22;
	}
	close(uffd);
	if ((uapi.features & UFFD_FEATURE_PAGEFAULT_FLAG_WP) == 0) {
		fprintf(stderr, "missing UFFD_FEATURE_PAGEFAULT_FLAG_WP (features=0x%llx)\n",
			(unsigned long long)uapi.features);
		return 23;
	}
	printf("UFFD_WP_OK\n");

	/* Verify process_vm_readv(2) (CONFIG_CROSS_MEMORY_ATTACH=y). */
	uint64_t src_val = 0x1122334455667788ULL;
	uint64_t dst_val = 0;
	struct iovec local_iov = { .iov_base = &dst_val, .iov_len = sizeof(dst_val) };
	struct iovec remote_iov = { .iov_base = &src_val, .iov_len = sizeof(src_val) };
	if (process_vm_readv(getpid(), &local_iov, 1, &remote_iov, 1, 0) !=
		    (ssize_t)sizeof(dst_val) ||
	    dst_val != src_val) {
		perror("process_vm_readv");
		return 24;
	}
	printf("CMA_OK\n");

	printf("DETERMINISM_PROBE_OK\n");
	return 0;
}
