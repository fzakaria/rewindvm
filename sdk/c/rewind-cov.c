/* SPDX-License-Identifier: MIT */
/*
 * Sanitizer coverage into Rewind's coverage region: link this file into a
 * program built with clang's (or rustc's) inline 8-bit edge counters, and
 * every edge the program takes counts in the region the exploring host
 * reads, with no change to the program's source and no exit per edge.
 *
 *	clang -fsanitize-coverage=inline-8bit-counters,pc-table \
 *	      -fno-sanitize-link-runtime -Wl,-T,rewind-cov.ld prog.c rewind-cov.c
 *
 * (-fno-sanitize-link-runtime keeps clang from linking its own sanitizer
 * runtime, whose callbacks this file replaces.)
 *
 * The compiler keeps one byte per edge in the binary's __sancov_cntrs
 * section and increments it inline. At start-up the program hands the
 * section to __sanitizer_cov_8bit_counters_init, and this claims the
 * section's module in the region's module table, under a key made of the
 * program's path, the section's length and which of the process's sections
 * it is, takes a run of the region's counter space as long as the section,
 * and maps that run over the section's pages, shared and fixed, so the
 * increments land in the region. Every edge has a counter of its own, at
 * its index in the section, and another process of the same program finds
 * the module and counts into the same run. Edges taken before the mapping
 * (in constructors that run first) are not counted. A module the table or
 * the counter space has no room for counts nothing, which the region's
 * header says.
 *
 * A mapping covers whole pages, so the counters must have their pages to
 * themselves: rewind-cov.ld page-aligns the section at both ends. Without it,
 * only the section's whole pages are mapped; the counters on its first and
 * last partial pages stay in the binary, and the region's header counts the
 * module as partial and the counters lost, which the host reports.
 *
 * The compiler's counters wrap from 255 to 0 rather than saturate, so a hot
 * edge's count, and the bucket the host files it in, is its hits modulo 256.
 * Built with -fsanitize-coverage=inline-bool-flag instead, each edge is a
 * flag set to 1, which never wraps but counts no hits; this file maps those
 * the same way (__sanitizer_cov_bool_flag_init).
 *
 * The pc-table (__sancov_pcs) stays in the binary: counter i's edge is at the
 * i-th address there, which is how a host names an edge offline.
 *
 * Outside Rewind there is no /dev/rewind-cov, and the counters stay the
 * binary's own.
 */
#include <sched.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/mman.h>
#include <unistd.h>

#include "rewind.h"

#if defined(__clang__)
#define REWIND_NO_COVERAGE __attribute__((no_sanitize("coverage")))
#else
#define REWIND_NO_COVERAGE __attribute__((no_sanitize_coverage))
#endif

/*
 * The key of the `n`th counter section of `len` bytes this process maps:
 * the program's path, the length and `n`, hashed.
 */
REWIND_NO_COVERAGE static uint64_t rewind_cov_module_key(uint64_t len, unsigned n)
{
	char path[4096];
	ssize_t got = readlink("/proc/self/exe", path, sizeof path - 1);

	path[got > 0 ? got : 0] = 0;
	uint64_t key = rewind_draw(rewind_hash(path), len, n);

	return key ? key : 1;
}

/*
 * The module entry of `key`, claimed, with a run of `len` counters taken,
 * if new; waits for another process that is claiming it. NULL when the
 * table is full.
 */
REWIND_NO_COVERAGE static unsigned char *rewind_cov_module(unsigned char *cov, uint64_t key,
							     uint32_t len)
{
	for (unsigned i = 0; i < REWIND_COV_MODULES; i++) {
		unsigned char *e = cov + REWIND_COV_MODULES_OFFSET + i * REWIND_COV_MODULE_SIZE;
		uint64_t *slot = rewind_cov_u64(e, REWIND_MOD_KEY);
		uint64_t have = __atomic_load_n(slot, __ATOMIC_ACQUIRE);

		if (have == 0 && __atomic_compare_exchange_n(slot, &have, key, 0, __ATOMIC_ACQ_REL,
							     __ATOMIC_ACQUIRE)) {
			uint32_t off = __atomic_fetch_add(
				rewind_cov_u32(cov, REWIND_COV_COUNTERS_USED), len, __ATOMIC_RELAXED);
			uint32_t state = REWIND_MODULE_READY;

			if (off > REWIND_COV_COUNTERS_LEN || len > REWIND_COV_COUNTERS_LEN - off) {
				state = REWIND_MODULE_NO_ROOM;
				__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_MODULES_FULL), 1,
						   __ATOMIC_RELAXED);
			}
			__atomic_store_n(rewind_cov_u32(e, REWIND_MOD_OFFSET), off, __ATOMIC_RELAXED);
			__atomic_store_n(rewind_cov_u32(e, REWIND_MOD_LEN), len, __ATOMIC_RELAXED);
			__atomic_store_n(rewind_cov_u32(e, REWIND_MOD_STATE), state, __ATOMIC_RELEASE);
			return e;
		}
		if (have == key) {
			while (__atomic_load_n(rewind_cov_u32(e, REWIND_MOD_STATE), __ATOMIC_ACQUIRE) ==
			       REWIND_MODULE_CLAIMING)
				sched_yield();
			return e;
		}
	}
	__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_MODULES_FULL), 1, __ATOMIC_RELAXED);
	return NULL;
}

/* Maps a run of the counter space over the bytes [start, stop) of a counter section. */
REWIND_NO_COVERAGE static void rewind_cov_map_section(uint8_t *start, uint8_t *stop)
{
	/* The sections mapped already: a section's constructor may run more than once. */
	static uint8_t *mapped[REWIND_COV_MODULES];
	static unsigned sections;

	if (start >= stop)
		return;
	for (unsigned i = 0; i < sections; i++)
		if (mapped[i] == start)
			return;
	unsigned char *cov = rewind_cov();

	if (!cov || sections == REWIND_COV_MODULES)
		return;
	mapped[sections++] = start;
	__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_SANCOV_MODULES), 1, __ATOMIC_RELAXED);
	uintptr_t page = (uintptr_t)sysconf(_SC_PAGESIZE);
	uintptr_t first = ((uintptr_t)start + page - 1) & ~(page - 1);
	uintptr_t last = (uintptr_t)stop & ~(page - 1);
	uint64_t lost = (uint64_t)(stop - start);

	if (first < last) {
		lost = (uint64_t)(first - (uintptr_t)start) + (uint64_t)((uintptr_t)stop - last);
		uint32_t len = (uint32_t)(last - first);
		unsigned char *e =
			rewind_cov_module(cov, rewind_cov_module_key(len, sections - 1), len);
		int fd = open(REWIND_COV_DEVICE, O_RDWR | O_CLOEXEC);
		uint32_t have = e ? __atomic_load_n(rewind_cov_u32(e, REWIND_MOD_LEN), __ATOMIC_RELAXED)
				  : 0;

		/* A module with no room, or another program's of the same key and a
		 * different length, counts nothing. */
		if (!e || fd < 0 ||
		    __atomic_load_n(rewind_cov_u32(e, REWIND_MOD_STATE), __ATOMIC_ACQUIRE) !=
			    REWIND_MODULE_READY ||
		    have != len ||
		    mmap((void *)first, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd,
			 REWIND_COV_COUNTERS_OFFSET +
				 __atomic_load_n(rewind_cov_u32(e, REWIND_MOD_OFFSET),
						 __ATOMIC_RELAXED)) == MAP_FAILED)
			lost = (uint64_t)(stop - start);
		if (fd >= 0)
			close(fd);
	}
	if (lost) {
		__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_SANCOV_PARTIAL), 1,
				   __ATOMIC_RELAXED);
		__atomic_fetch_add(rewind_cov_u64(cov, REWIND_COV_SANCOV_LOST), lost,
				   __ATOMIC_RELAXED);
	}
}

REWIND_NO_COVERAGE void __sanitizer_cov_8bit_counters_init(uint8_t *start, uint8_t *stop)
{
	rewind_cov_map_section(start, stop);
}

REWIND_NO_COVERAGE void __sanitizer_cov_bool_flag_init(_Bool *start, _Bool *stop)
{
	rewind_cov_map_section((uint8_t *)start, (uint8_t *)stop);
}

/* The pc-table stays in the binary, for naming edges offline. */
REWIND_NO_COVERAGE void __sanitizer_cov_pcs_init(const uintptr_t *beg, const uintptr_t *end)
{
	(void)beg;
	(void)end;
}
