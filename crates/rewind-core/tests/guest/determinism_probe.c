/*
 * Guest determinism regression probe for x86_64 and aarch64 Rewind VMs.
 *
 * Verifies:
 *   1. prctl(PR_SET_TSC, PR_TSC_ENABLE) succeeds without disabling counter traps
 *      (CNTKCTL_EL1.EL0VCTEN stays 0 on ARM64; CR4.TSD stays 1 on x86_64).
 *   2. User-space counter reads (CNTVCT_EL0 / CNTVCTSS_EL0 on ARM64, RDTSC on
 *      x86_64) trap cleanly and return deterministic virtual clock values.
 *   3. /dev/sysgenid exists, reads 0 before reseed, maps read-only, and rejects
 *      writable mmap.
 *   4. ARM64 AT_HWCAP2 masks HWCAP2_RNG and HWCAP2_WFXT.
 *   5. getrandom(2) returns deterministic seed-derived bytes.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/auxv.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <unistd.h>

#ifndef PR_SET_TSC
#define PR_SET_TSC 26
#endif
#ifndef PR_TSC_ENABLE
#define PR_TSC_ENABLE 1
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
	/* CNTVCTSS_EL0 = S3_3_C14_C0_6 */
	__asm__ __volatile__("mrs %0, s3_3_c14_c0_6" : "=r"(v));
	return v;
}
#endif

int main(void)
{
	if (prctl(PR_SET_TSC, PR_TSC_ENABLE, 0, 0, 0) != 0) {
		perror("prctl(PR_SET_TSC, PR_TSC_ENABLE)");
		return 1;
	}

	uint64_t t1 = read_counter();
	uint64_t t2 = read_counter();
	if (t2 < t1) {
		fprintf(stderr, "non-monotonic counter: %llu > %llu\n",
			(unsigned long long)t1, (unsigned long long)t2);
		return 2;
	}

#if defined(__aarch64__)
	uint64_t t3 = read_counter_ss();
	if (t3 < t2) {
		fprintf(stderr, "non-monotonic cntvctss_el0: %llu > %llu\n",
			(unsigned long long)t2, (unsigned long long)t3);
		return 3;
	}
	unsigned long hwcap2 = getauxval(AT_HWCAP2);
	if (hwcap2 & (1UL << 16)) {
		fprintf(stderr, "HWCAP2_RNG leaked in AT_HWCAP2: 0x%lx\n", hwcap2);
		return 4;
	}
	if (hwcap2 & (1UL << 31)) {
		fprintf(stderr, "HWCAP2_WFXT leaked in AT_HWCAP2: 0x%lx\n", hwcap2);
		return 5;
	}
	printf("COUNTERS=%llu,%llu,%llu\n",
	       (unsigned long long)t1,
	       (unsigned long long)t2,
	       (unsigned long long)t3);
#else
	printf("COUNTERS=%llu,%llu\n",
	       (unsigned long long)t1,
	       (unsigned long long)t2);
#endif

	int fd = open("/dev/sysgenid", O_RDONLY);
	if (fd < 0) {
		perror("open(/dev/sysgenid)");
		return 6;
	}
	uint32_t gen_rd = 0xffffffffu;
	if (read(fd, &gen_rd, sizeof(gen_rd)) != (ssize_t)sizeof(gen_rd)) {
		perror("read(/dev/sysgenid)");
		return 7;
	}
	void *ro = mmap(NULL, sizeof(uint32_t), PROT_READ, MAP_SHARED, fd, 0);
	if (ro == MAP_FAILED) {
		perror("mmap(PROT_READ /dev/sysgenid)");
		return 8;
	}
	uint32_t gen_mm = *(const volatile uint32_t *)ro;
	void *rw = mmap(NULL, sizeof(uint32_t), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
	if (rw != MAP_FAILED) {
		fprintf(stderr, "expected writable mmap of /dev/sysgenid to fail\n");
		return 9;
	}
	munmap(ro, sizeof(uint32_t));
	close(fd);
	if (gen_rd != 0 || gen_mm != 0) {
		fprintf(stderr, "unexpected initial sysgenid: rd=%u mm=%u\n", gen_rd, gen_mm);
		return 10;
	}
	printf("SYSGENID=%u\n", gen_mm);

	uint8_t rnd[32];
	long n = syscall(SYS_getrandom, rnd, sizeof(rnd), 0);
	if (n != (long)sizeof(rnd)) {
		perror("getrandom");
		return 11;
	}
	printf("GETRANDOM=");
	for (size_t i = 0; i < sizeof(rnd); i++)
		printf("%02x", rnd[i]);
	printf("\nDETERMINISM_PROBE_OK\n");
	return 0;
}
