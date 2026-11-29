/* SPDX-License-Identifier: MIT */
/*
 * Sanitizer coverage into Rewind's coverage region: link this file into a
 * program built with clang's (or rustc's) inline 8-bit edge counters, and
 * every edge the program takes counts in the counter map the exploring host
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
 * section to __sanitizer_cov_8bit_counters_init, and this maps the region's
 * counter map over the section's pages, shared and fixed, so the increments
 * land in the region. Counter i counts in slot i modulo the map's length, as
 * AFL's map indexes edges, and every process of the program counts into the
 * same slots. Edges taken before the mapping (in constructors that run
 * first) are not counted.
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
#include <stddef.h>
#include <stdint.h>
#include <sys/mman.h>

#include "rewind.h"

#if defined(__clang__)
#define REWIND_NO_COVERAGE __attribute__((no_sanitize("coverage")))
#else
#define REWIND_NO_COVERAGE __attribute__((no_sanitize_coverage))
#endif

/* Maps the counter map over the bytes [start, stop) of a counter section. */
REWIND_NO_COVERAGE static void rewind_cov_map_section(uint8_t *start, uint8_t *stop)
{
	if (start >= stop)
		return;
	unsigned char *cov = rewind_cov();

	if (!cov)
		return;
	int fd = open(REWIND_COV_DEVICE, O_RDWR | O_CLOEXEC);

	if (fd < 0)
		return;
	uintptr_t page = (uintptr_t)sysconf(_SC_PAGESIZE);
	uintptr_t first = ((uintptr_t)start + page - 1) & ~(page - 1);
	uintptr_t last = (uintptr_t)stop & ~(page - 1);
	uint64_t lost = (uint64_t)(stop - start);
	uintptr_t chunks = REWIND_COV_MAP_LEN / page;

	if (first < last) {
		lost = (uint64_t)(first - (uintptr_t)start) + (uint64_t)((uintptr_t)stop - last);
		/* Map the map's pages over the counters' in runs, wrapping. */
		for (uintptr_t at = first; at < last;) {
			uintptr_t chunk = ((at - first) / page) % chunks;
			uintptr_t len = (chunks - chunk) * page;

			if (len > last - at)
				len = last - at;
			if (mmap((void *)at, len, PROT_READ | PROT_WRITE, MAP_SHARED | MAP_FIXED, fd,
				 REWIND_COV_MAP_OFFSET + chunk * page) == MAP_FAILED) {
				lost += last - at;
				break;
			}
			at += len;
		}
	}
	close(fd);
	__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_SANCOV_MODULES), 1, __ATOMIC_RELAXED);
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
