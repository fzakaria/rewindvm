/* SPDX-License-Identifier: MIT */
/*
 * The Rewind SDK for C and C++: assertions and test marks a program writes
 * to /dev/rewind, which `rewind check` judges on every run it tries.
 * Outside Rewind there is no /dev/rewind and every call does nothing, so
 * the calls can stay in production code. sdk/README.md says what each
 * one means.
 *
 *	#include "rewind.h"
 *
 *	REWIND_ALWAYS(balance == expected, "balance-conserved",
 *		      "balance=%ld expected=%ld", balance, expected);
 *	REWIND_SOMETIMES(others > 0, "deposits-concurrent");
 *	REWIND_UNREACHABLE("pay-after-close", "account %d", id);
 *	rewind_point();
 *
 * An id is a string literal without spaces. The message, a printf format
 * and its arguments, is optional and formatted only when written. Each
 * call site writes a pass or a hit once, and a failure or a miss once,
 * per process, since every write costs the VM an exit.
 *
 * Probes and BUGGIFY are plain stores into the coverage region,
 * /dev/rewind-cov, which costs no exit at all, so they can go in hot loops:
 *
 *	REWIND_PROBE("recovery-complete");
 *	if (REWIND_BUGGIFY("slow-commit"))
 *		usleep(100000);
 *	if (REWIND_BUGGIFY_WITH_PROB("drop-reply", 0.01))
 *		return;
 *
 * A probe counts how often the program got there, which `rewind cluster
 * explore` reads to tell a run that reached new code from one that did
 * not. BUGGIFY is true only where the exploring host turned it on: each
 * site is active in a branch or not, as a function of the branch's seed,
 * and an active site fires on a share of its calls.
 */
#ifndef REWIND_SDK_H
#define REWIND_SDK_H

#include <fcntl.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define REWIND_DEVICE "/dev/rewind"
/* The device keeps a write of up to 4096 bytes as one mark. */
#define REWIND_LINE_MAX 4000
/* What every line starts with: the SDK's word and the protocol version. */
#define REWIND_PREFIX "rewind-sdk 1 "
/* An fd not opened yet, as opposed to -1, not there. */
#define REWIND_UNOPENED (-2)

/* /dev/rewind, opened once per program; -1 outside Rewind. */
static inline int rewind_fd(void)
{
	static int fd = REWIND_UNOPENED;
	int seen = __atomic_load_n(&fd, __ATOMIC_ACQUIRE);

	if (seen != REWIND_UNOPENED)
		return seen;
	int opened = open(REWIND_DEVICE, O_WRONLY | O_CLOEXEC);
	int expected = REWIND_UNOPENED;

	if (!__atomic_compare_exchange_n(&fd, &expected, opened, 0, __ATOMIC_ACQ_REL,
					 __ATOMIC_ACQUIRE)) {
		/* Another thread opened it first. */
		if (opened >= 0)
			close(opened);
		return expected;
	}
	return opened;
}

/*
 * Writes one line in a single write: the prefix, `words`, and the message
 * `fmt` formats, if it is not empty, with its newlines made spaces.
 */
static inline void rewind_say(const char *words, const char *fmt, ...)
{
	int fd = rewind_fd();

	if (fd < 0)
		return;
	char line[REWIND_LINE_MAX];
	int n = snprintf(line, sizeof line - 1, REWIND_PREFIX "%s", words);

	if (n < 0)
		return;
	if (n > (int)sizeof line - 2)
		n = sizeof line - 2;

	/* The message, after a space. */
	if (fmt[0] != '\0' && n < (int)sizeof line - 3) {
		va_list ap;
		int start = n + 1;

		line[n] = ' ';
		va_start(ap, fmt);
		int m = vsnprintf(line + start, sizeof line - 1 - start, fmt, ap);
		va_end(ap);
		if (m > 0) {
			n = start + m;
			if (n > (int)sizeof line - 2)
				n = sizeof line - 2;
			for (char *c = line + start; c < line + n; c++) {
				if (*c == '\n')
					*c = ' ';
			}
		}
	}
	line[n++] = '\n';
	(void)!write(fd, line, n);
}

/* Whether this is the first time `bit` is set in `sent`. */
static inline int rewind_first(int *sent, int bit)
{
	return !(__atomic_fetch_or(sent, bit, __ATOMIC_RELAXED) & bit);
}

#define REWIND_SENT_PASS 1
#define REWIND_SENT_FAIL 2

/* `cond` holds every time the program gets here. */
#define REWIND_ALWAYS(cond, id, ...)                                                   \
	do {                                                                           \
		static int rewind_sent_;                                               \
		if (cond) {                                                            \
			if (rewind_first(&rewind_sent_, REWIND_SENT_PASS))             \
				rewind_say("always pass " id, "");                     \
		} else if (rewind_first(&rewind_sent_, REWIND_SENT_FAIL)) {            \
			rewind_say("always fail " id, "" __VA_ARGS__);                 \
		}                                                                      \
	} while (0)

/* Some run should make `cond` true here. */
#define REWIND_SOMETIMES(cond, id)                                                     \
	do {                                                                           \
		static int rewind_sent_;                                               \
		if (cond) {                                                            \
			if (rewind_first(&rewind_sent_, REWIND_SENT_PASS))             \
				rewind_say("sometimes hit " id, "");                   \
		} else if (rewind_first(&rewind_sent_, REWIND_SENT_FAIL)) {            \
			rewind_say("sometimes miss " id, "");                          \
		}                                                                      \
	} while (0)

/* No run should get here. */
#define REWIND_UNREACHABLE(id, ...)                                                    \
	do {                                                                           \
		static int rewind_sent_;                                               \
		if (rewind_first(&rewind_sent_, REWIND_SENT_FAIL))                     \
			rewind_say("unreachable " id, "" __VA_ARGS__);                 \
	} while (0)

/*
 * A schedule point: an exit where `rewind check` can switch to another
 * thread or hold this one up, with nothing written to the run's trace. Put
 * one where a switch matters but the code makes no system call, such as
 * between an atomic load and the store computed from it.
 */
static inline void rewind_point(void)
{
	int fd = rewind_fd();

	if (fd >= 0)
		(void)!write(fd, "", 0);
}

/* How a test ended. */
enum rewind_result { REWIND_PASS, REWIND_FAIL, REWIND_SKIP };

/* A test named `name`, which may have spaces, starts. */
static inline void rewind_test_begin(const char *name)
{
	rewind_say("test-begin", "%s", name);
}

/* The test named `name` ended as `result` says. */
static inline void rewind_test_end(const char *name, enum rewind_result result)
{
	const char *words = "test-end fail";

	switch (result) {
	case REWIND_PASS:
		words = "test-end pass";
		break;
	case REWIND_SKIP:
		words = "test-end skip";
		break;
	case REWIND_FAIL:
		break;
	}
	rewind_say(words, "%s", name);
}

/*
 * The coverage region. Its layout is in crates/rewind-vmm/src/coverage.rs,
 * which the monitor reads it with; these numbers must agree with it.
 */
#define REWIND_COV_DEVICE "/dev/rewind-cov"
#define REWIND_COV_SIZE (4u << 20)
/* The header, the tables, the heap and the event log; the counter space follows. */
#define REWIND_COV_CONTROL_LEN 0x28000u
#define REWIND_COV_MAGIC 0x564f4352u /* "RCOV" */
#define REWIND_COV_VERSION 3u
#define REWIND_COV_BUGGIFY_ENABLED 8
#define REWIND_COV_BUGGIFY_ACTIVATE_PPM 12
#define REWIND_COV_BUGGIFY_FIRE_PPM 16
#define REWIND_COV_BUGGIFY_SEED 24
#define REWIND_COV_NAMES_USED 32
#define REWIND_COV_SITES_FULL 36
#define REWIND_COV_NAMES_FULL 40
#define REWIND_COV_SANCOV_MODULES 44
#define REWIND_COV_SANCOV_PARTIAL 48
#define REWIND_COV_SANCOV_LOST 56
#define REWIND_COV_COUNTERS_USED 64
#define REWIND_COV_MODULES_FULL 68
#define REWIND_COV_NOW_NS 72
#define REWIND_COV_EVENTS_USED 80
#define REWIND_COV_EVENTS_OFFSET 0x10000u
#define REWIND_COV_EVENT_SIZE 24u
#define REWIND_COV_EVENTS 4096u
#define REWIND_EV_HASH 0
#define REWIND_EV_TIME 8
#define REWIND_EV_BUCKET 16
#define REWIND_COV_MODULES_OFFSET 0x800u
#define REWIND_COV_MODULE_SIZE 32u
#define REWIND_COV_MODULES 64u
#define REWIND_MOD_KEY 0
#define REWIND_MOD_OFFSET 8
#define REWIND_MOD_LEN 12
#define REWIND_MOD_STATE 16
#define REWIND_MODULE_CLAIMING 0u
#define REWIND_MODULE_READY 1u
#define REWIND_MODULE_NO_ROOM 2u
#define REWIND_COV_SITES_OFFSET 0x1000u
#define REWIND_COV_SITE_SIZE 32u
#define REWIND_COV_SITES 1024u
#define REWIND_COV_NAMES_OFFSET 0x9000u
#define REWIND_COV_NAMES_LEN 0x7000u
#define REWIND_COV_COUNTERS_OFFSET REWIND_COV_CONTROL_LEN
#define REWIND_COV_COUNTERS_LEN (REWIND_COV_SIZE - REWIND_COV_CONTROL_LEN)
#define REWIND_SITE_NAME_OFF 8
#define REWIND_SITE_NAME_LEN 12
#define REWIND_SITE_KIND 14
#define REWIND_SITE_STATE 15
#define REWIND_SITE_CALLS 16
#define REWIND_SITE_HITS 24
#define REWIND_KIND_PROBE 1u
#define REWIND_KIND_BUGGIFY 2u
#define REWIND_KIND_MAX 4u
#define REWIND_MAX_HASH_SALT 0x4d41585f50524f42ull
#define REWIND_STATE_UNDRAWN 0u
#define REWIND_STATE_INACTIVE 1u
#define REWIND_STATE_ACTIVE 2u
#define REWIND_NO_NAME 0xffffffffu

/* The region's control, mapped once per program; NULL outside Rewind. */
static inline unsigned char *rewind_cov(void)
{
	static unsigned char *region;
	static int state; /* 0 not tried, 1 trying, 2 done */
	int seen = __atomic_load_n(&state, __ATOMIC_ACQUIRE);

	if (seen == 2)
		return region;
	int expected = 0;

	if (!__atomic_compare_exchange_n(&state, &expected, 1, 0, __ATOMIC_ACQ_REL,
					 __ATOMIC_ACQUIRE)) {
		/* Another thread maps it; until then, count nothing. */
		return expected == 2 ? region : NULL;
	}
	unsigned char *mapped = NULL;
	int fd = open(REWIND_COV_DEVICE, O_RDWR | O_CLOEXEC);

	if (fd >= 0) {
		void *p = mmap(NULL, REWIND_COV_CONTROL_LEN, PROT_READ | PROT_WRITE, MAP_SHARED, fd,
			       0);

		close(fd);
		if (p != MAP_FAILED) {
			uint32_t magic, version;

			memcpy(&magic, p, 4);
			memcpy(&version, (unsigned char *)p + 4, 4);
			if (magic == REWIND_COV_MAGIC && version == REWIND_COV_VERSION)
				mapped = p;
			else
				munmap(p, REWIND_COV_CONTROL_LEN);
		}
	}
	region = mapped;
	__atomic_store_n(&state, 2, __ATOMIC_RELEASE);
	return mapped;
}

/* A site's name hash: 64-bit FNV-1a, with 0 moved to 1. */
static inline uint64_t rewind_hash(const char *name)
{
	uint64_t h = 0xcbf29ce484222325ull;

	for (; *name; name++) {
		h ^= (unsigned char)*name;
		h *= 0x100000001b3ull;
	}
	return h ? h : 1;
}

/* Domain-separated hash for a REWIND_KIND_MAX site, matching the monitor. */
static inline uint64_t rewind_max_hash(const char *name)
{
	uint64_t h = rewind_hash(name) ^ REWIND_MAX_HASH_SALT;

	return h ? h : 1;
}

/*
 * AFL's bucket of a hit count, one bit each: 1, 2, 3, 4-7, 8-15, 16-31,
 * 32-127 and 128 or more; 0 for none.
 */
static inline unsigned char rewind_bucket(uint64_t count)
{
	if (count == 0)
		return 0;
	if (count <= 3)
		return (unsigned char)(1u << (count - 1));
	if (count <= 7)
		return 1u << 3;
	if (count <= 15)
		return 1u << 4;
	if (count <= 31)
		return 1u << 5;
	if (count <= 127)
		return 1u << 6;
	return 1u << 7;
}

/* A BUGGIFY draw: splitmix64 of the seed, the site and the call. */
static inline uint64_t rewind_draw(uint64_t seed, uint64_t hash, uint64_t call)
{
	uint64_t z = seed ^ hash ^ (call * 0x9e3779b97f4a7c15ull);

	z += 0x9e3779b97f4a7c15ull;
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9ull;
	z = (z ^ (z >> 27)) * 0x94d049bb133111ebull;
	return z ^ (z >> 31);
}

static inline uint32_t *rewind_cov_u32(unsigned char *cov, unsigned off)
{
	return (uint32_t *)(void *)(cov + off);
}

static inline uint64_t *rewind_cov_u64(unsigned char *cov, unsigned off)
{
	return (uint64_t *)(void *)(cov + off);
}

/*
 * Appends `name` to the region's heap and points `entry` at it, or marks
 * it nameless when the heap is full.
 */
static inline void rewind_site_name(unsigned char *cov, unsigned char *entry, const char *name)
{
	size_t len = strlen(name);
	uint32_t off = REWIND_NO_NAME;

	if (len > 0xffff)
		len = 0xffff;
	uint32_t at = __atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_NAMES_USED), (uint32_t)len,
					 __ATOMIC_RELAXED);

	if (at <= REWIND_COV_NAMES_LEN && len <= REWIND_COV_NAMES_LEN - at) {
		memcpy(cov + REWIND_COV_NAMES_OFFSET + at, name, len);
		off = at;
	} else {
		__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_NAMES_FULL), 1, __ATOMIC_RELAXED);
	}
	uint16_t len16 = (uint16_t)len;

	memcpy(entry + REWIND_SITE_NAME_LEN, &len16, 2);
	__atomic_store_n(rewind_cov_u32(entry, REWIND_SITE_NAME_OFF), off, __ATOMIC_RELEASE);
}

/*
 * The table entry of the site named `name` of hash `hash`, made if it is
 * new and marked as of `kind`; NULL when the table is full.
 */
static inline unsigned char *rewind_site(unsigned char *cov, uint64_t hash, const char *name,
					 unsigned kind)
{
	unsigned start = (unsigned)(hash % REWIND_COV_SITES);

	for (unsigned i = 0; i < REWIND_COV_SITES; i++) {
		unsigned char *e = cov + REWIND_COV_SITES_OFFSET +
				   ((start + i) % REWIND_COV_SITES) * REWIND_COV_SITE_SIZE;
		uint64_t *slot = rewind_cov_u64(e, 0);
		uint64_t h = __atomic_load_n(slot, __ATOMIC_ACQUIRE);

		if (h == 0) {
			if (__atomic_compare_exchange_n(slot, &h, hash, 0, __ATOMIC_ACQ_REL,
							__ATOMIC_ACQUIRE))
				rewind_site_name(cov, e, name);
		}
		if (h == 0 || h == hash) {
			__atomic_fetch_or(e + REWIND_SITE_KIND, (unsigned char)kind, __ATOMIC_RELAXED);
			return e;
		}
	}
	__atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_SITES_FULL), 1, __ATOMIC_RELAXED);
	return NULL;
}

/*
 * The entry a call site caches in `*cached`, looked up on its first call.
 * The region itself stands for "no entry", so a full table is asked once.
 */
static inline unsigned char *rewind_site_cached(unsigned char *cov, unsigned char **cached,
						uint64_t hash, const char *name, unsigned kind)
{
	unsigned char *e = __atomic_load_n(cached, __ATOMIC_ACQUIRE);

	if (!e) {
		e = rewind_site(cov, hash, name, kind);
		if (!e)
			e = cov;
		__atomic_store_n(cached, e, __ATOMIC_RELEASE);
	}
	return e == cov ? NULL : e;
}

/*
 * Logs probe `hash` entering `bucket` at the time the monitor last wrote:
 * claims a slot, writes the time and the bucket, and the hash last, which
 * marks the slot filled. A full log takes nothing; its count says so.
 */
static inline void rewind_cov_event(unsigned char *cov, uint64_t hash, unsigned char bucket)
{
	uint32_t i = __atomic_fetch_add(rewind_cov_u32(cov, REWIND_COV_EVENTS_USED), 1,
					__ATOMIC_RELAXED);

	if (i >= REWIND_COV_EVENTS)
		return;
	unsigned char *e = cov + REWIND_COV_EVENTS_OFFSET + i * REWIND_COV_EVENT_SIZE;

	__atomic_store_n(rewind_cov_u64(e, REWIND_EV_TIME),
			 __atomic_load_n(rewind_cov_u64(cov, REWIND_COV_NOW_NS), __ATOMIC_RELAXED),
			 __ATOMIC_RELAXED);
	__atomic_store_n(e + REWIND_EV_BUCKET, bucket, __ATOMIC_RELAXED);
	__atomic_store_n(rewind_cov_u64(e, REWIND_EV_HASH), hash, __ATOMIC_RELEASE);
}

/*
 * A probe hit: one more on its site's exact count, and an event when the
 * count enters a new bucket.
 */
static inline void rewind_probe_at(unsigned char **cached, const char *name, uint64_t hash)
{
	unsigned char *cov = rewind_cov();

	if (!cov)
		return;
	unsigned char *e = rewind_site_cached(cov, cached, hash, name, REWIND_KIND_PROBE);

	if (!e)
		return;
	uint64_t was = __atomic_fetch_add(rewind_cov_u64(e, REWIND_SITE_HITS), 1, __ATOMIC_RELAXED);
	unsigned char bucket = rewind_bucket(was + 1);

	if (bucket != rewind_bucket(was))
		rewind_cov_event(cov, hash, bucket);
}

/*
 * Records the maximum u64 value observed at a continuous progress probe,
 * stamping the virtual time when a new peak is reached. No exit.
 */
static inline void rewind_probe_max_at(unsigned char **cached, const char *name, uint64_t hash,
				       uint64_t value)
{
	unsigned char *cov = rewind_cov();

	if (!cov)
		return;
	unsigned char *e = rewind_site_cached(cov, cached, hash, name, REWIND_KIND_MAX);

	if (!e)
		return;
	uint64_t *hits = rewind_cov_u64(e, REWIND_SITE_HITS);
	uint64_t cur = __atomic_load_n(hits, __ATOMIC_RELAXED);

	while (value > cur) {
		if (__atomic_compare_exchange_n(hits, &cur, value, 0, __ATOMIC_RELAXED,
						__ATOMIC_RELAXED)) {
			uint64_t now = __atomic_load_n(rewind_cov_u64(cov, REWIND_COV_NOW_NS),
						       __ATOMIC_RELAXED);
			__atomic_store_n(rewind_cov_u64(e, REWIND_SITE_CALLS), now,
					 __ATOMIC_RELAXED);
			__atomic_store_n(e + REWIND_SITE_STATE, 1u, __ATOMIC_RELEASE);
			return;
		}
	}
	if (cur == 0 && __atomic_load_n(e + REWIND_SITE_STATE, __ATOMIC_ACQUIRE) == 0) {
		unsigned char zero = 0;

		if (__atomic_compare_exchange_n(e + REWIND_SITE_STATE, &zero, 1u, 0,
						__ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
			uint64_t now = __atomic_load_n(rewind_cov_u64(cov, REWIND_COV_NOW_NS),
						       __ATOMIC_RELAXED);
			__atomic_store_n(rewind_cov_u64(e, REWIND_SITE_CALLS), now,
					 __ATOMIC_RELAXED);
		}
	}
}

/*
 * Whether the BUGGIFY site named `name` fires on this call: never unless
 * the host turned BUGGIFY on, and then only at a site active in this
 * branch, on `ppm` parts per million of its calls (the host's default
 * chance when `ppm` is negative).
 */
static inline int rewind_buggify_at(unsigned char **cached, const char *name, uint64_t hash,
				    long ppm)
{
	unsigned char *cov = rewind_cov();

	if (!cov || !__atomic_load_n(rewind_cov_u32(cov, REWIND_COV_BUGGIFY_ENABLED),
				     __ATOMIC_ACQUIRE))
		return 0;
	unsigned char *e = rewind_site_cached(cov, cached, hash, name, REWIND_KIND_BUGGIFY);

	if (!e)
		return 0;
	uint64_t seed = __atomic_load_n(rewind_cov_u64(cov, REWIND_COV_BUGGIFY_SEED),
					__ATOMIC_RELAXED);
	unsigned char state = __atomic_load_n(e + REWIND_SITE_STATE, __ATOMIC_ACQUIRE);

	if (state == REWIND_STATE_UNDRAWN) {
		uint32_t activate = __atomic_load_n(
			rewind_cov_u32(cov, REWIND_COV_BUGGIFY_ACTIVATE_PPM), __ATOMIC_RELAXED);
		unsigned char drawn = rewind_draw(seed, hash, 0) % 1000000 < activate ?
					      REWIND_STATE_ACTIVE :
					      REWIND_STATE_INACTIVE;

		if (__atomic_compare_exchange_n(e + REWIND_SITE_STATE, &state, drawn, 0,
						__ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE))
			state = drawn;
	}
	if (state != REWIND_STATE_ACTIVE)
		return 0;
	uint64_t call =
		__atomic_add_fetch(rewind_cov_u64(e, REWIND_SITE_CALLS), 1, __ATOMIC_RELAXED);

	if (ppm < 0)
		ppm = (long)__atomic_load_n(rewind_cov_u32(cov, REWIND_COV_BUGGIFY_FIRE_PPM),
					    __ATOMIC_RELAXED);
	return rewind_draw(seed, hash, call) % 1000000 < (uint64_t)ppm;
}

/*
 * Each site's kind and name, also kept in the binary's rewind_sites section
 * (NUL-terminated, after a byte of the kind), so a host can list every site
 * a program has, the ones no run reached included, from the binary alone.
 */
#if defined(__APPLE__)
/* Mach-O names a section by its segment as well. */
#define REWIND_SITES_SECTION "__DATA,rewind_sites"
#else
#define REWIND_SITES_SECTION "rewind_sites"
#endif
#define REWIND_SITE_RECORD(kind, id)                                                   \
	__attribute__((section(REWIND_SITES_SECTION), used, aligned(1))) static const char \
		rewind_site_record_[] = kind id

/* Counts a hit of the probe named `id`, a string literal. No exit. */
#define REWIND_PROBE(id)                                                               \
	do {                                                                           \
		REWIND_SITE_RECORD("\x01", id);                                        \
		static unsigned char *rewind_site_;                                    \
		rewind_probe_at(&rewind_site_, id, rewind_hash(id));                   \
	} while (0)

/* Tracks the maximum u64 value reached at probe `id`, a string literal. No exit. */
#define REWIND_PROBE_MAX(id, val)                                                      \
	do {                                                                           \
		REWIND_SITE_RECORD("\x04", id);                                        \
		static unsigned char *rewind_site_;                                    \
		rewind_probe_max_at(&rewind_site_, id, rewind_max_hash(id),            \
				    (uint64_t)(val));                                  \
	} while (0)

/* Tracks the minimum u64 value reached at probe `id`, a string literal. No exit. */
#define REWIND_PROBE_MIN(id, val) REWIND_PROBE_MAX(id, UINT64_MAX - (uint64_t)(val))

/*
 * Whether the BUGGIFY site named `id`, a string literal, fires here, with
 * the host's default chance, or `p` of the calls (0 to 1). No exit.
 */
#define REWIND_BUGGIFY_WITH_PROB(id, p)                                                \
	__extension__({                                                                \
		REWIND_SITE_RECORD("\x02", id);                                        \
		static unsigned char *rewind_site_;                                    \
		rewind_buggify_at(&rewind_site_, id, rewind_hash(id),                  \
				  (long)((p) * 1000000.0 + 0.5));                      \
	})
#define REWIND_BUGGIFY(id)                                                             \
	__extension__({                                                                \
		REWIND_SITE_RECORD("\x02", id);                                        \
		static unsigned char *rewind_site_;                                    \
		rewind_buggify_at(&rewind_site_, id, rewind_hash(id), -1);             \
	})

#endif
