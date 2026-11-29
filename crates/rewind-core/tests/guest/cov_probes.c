/* SPDX-License-Identifier: MIT */
/*
 * A guest program for tests/coverage.rs, built static on the host and run as
 * a cluster node's root. Its modes:
 *
 *	cov_probes probe N	N hits of probe "loop", every 7th also "seven"
 *	cov_probes plain N	the same loop with plain stores instead of probes
 *	cov_probes phases	probe "phase-a", sleep, "phase-b", sleep, "phase-c"
 *	cov_probes buggify N	N calls of BUGGIFY "site-0" .. "site-15", round robin
 *
 * Every mode writes one line of the same length and exits 0, so two modes
 * that make the same exits make the same steps.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "rewind.h"

static volatile unsigned long sink;

static void say(const char *what, unsigned long n)
{
	char line[64];
	int len = snprintf(line, sizeof line, "%-8s %20lu\n", what, n);

	(void)!write(1, line, (size_t)len);
}

static void pause_ms(long ms)
{
	struct timespec ts = { .tv_sec = 0, .tv_nsec = ms * 1000000L };

	nanosleep(&ts, NULL);
}

static int check_site0(void)
{
	return REWIND_BUGGIFY("site-0");
}

int main(int argc, char **argv)
{
	const char *mode = argc > 1 ? argv[1] : "";
	unsigned long n = argc > 2 ? strtoul(argv[2], NULL, 10) : 0;

	if (strcmp(mode, "probe") == 0) {
		for (unsigned long i = 0; i < n; i++) {
			REWIND_PROBE("loop");
			if (i % 7 == 0)
				REWIND_PROBE("seven");
		}
		say("probe", n);
	} else if (strcmp(mode, "plain") == 0) {
		for (unsigned long i = 0; i < n; i++) {
			sink++;
			if (i % 7 == 0)
				sink++;
		}
		say("plain", n);
	} else if (strcmp(mode, "phases") == 0) {
		REWIND_PROBE("phase-a");
		pause_ms(100);
		REWIND_PROBE("phase-b");
		pause_ms(100);
		REWIND_PROBE("phase-c");
		say("phases", 3);
	} else if (strcmp(mode, "paced") == 0) {
		long gap_ms = argc > 3 ? strtol(argv[3], NULL, 10) : 40;

		for (unsigned long i = 0; i < n; i++) {
			REWIND_PROBE("loop");
			if (i + 1 < n)
				pause_ms(gap_ms);
		}
		say("paced", n);
	} else if (strcmp(mode, "warmup-fail") == 0) {
		REWIND_ALWAYS(0, "warmup-invariant", "before-root");
		pause_ms(120);
		say("warmup", 1);
	} else if (strcmp(mode, "post-warm-buggify") == 0) {
		pause_ms(60);
		for (int i = 0; i < 64; i++) {
			if (check_site0()) {
				REWIND_ALWAYS(0, "post-warm-buggify-fail", "fired");
				return 1;
			}
		}
		say("pwbug", 0);
	} else if (strcmp(mode, "sibling-branch") == 0) {
		pause_ms(20);
		unsigned char *cov = rewind_cov();
		int enabled = cov && __atomic_load_n(
					     rewind_cov_u32(cov, REWIND_COV_BUGGIFY_ENABLED),
					     __ATOMIC_ACQUIRE);

		if (enabled) {
			REWIND_ALWAYS(0, "branch-a-invariant", "from-a");
			say("branchA", 1);
			pause_ms(40);
			return 1;
		}
		REWIND_ALWAYS(0, "branch-b-invariant", "from-b");
		REWIND_ALWAYS(0, "branch-b-extra", "from-b-2");
		say("branchB", 2);
		pause_ms(40);
	} else if (strcmp(mode, "buggify") == 0) {
		unsigned long fired = 0;

		/* REWIND_BUGGIFY takes a literal: sixteen call sites. */
		for (unsigned long i = 0; i < n; i++) {
			int f = 0;

			switch (i % 16) {
			case 0: f = check_site0(); break;
			case 1: f = REWIND_BUGGIFY("site-1"); break;
			case 2: f = REWIND_BUGGIFY("site-2"); break;
			case 3: f = REWIND_BUGGIFY("site-3"); break;
			case 4: f = REWIND_BUGGIFY("site-4"); break;
			case 5: f = REWIND_BUGGIFY("site-5"); break;
			case 6: f = REWIND_BUGGIFY("site-6"); break;
			case 7: f = REWIND_BUGGIFY("site-7"); break;
			case 8: f = REWIND_BUGGIFY("site-8"); break;
			case 9: f = REWIND_BUGGIFY("site-9"); break;
			case 10: f = REWIND_BUGGIFY("site-10"); break;
			case 11: f = REWIND_BUGGIFY("site-11"); break;
			case 12: f = REWIND_BUGGIFY("site-12"); break;
			case 13: f = REWIND_BUGGIFY("site-13"); break;
			case 14: f = REWIND_BUGGIFY("site-14"); break;
			default: f = REWIND_BUGGIFY("site-15"); break;
			}
			fired += (unsigned long)f;
		}
		say("buggify", fired);
	} else if (strcmp(mode, "max") == 0) {
		for (unsigned long i = 0; i < n; i++) {
			REWIND_PROBE_MAX("loop", i);
		}
		REWIND_PROBE("loop");
		say("max", n);
	} else {
		say("usage", 0);
		return 2;
	}
	return 0;
}
