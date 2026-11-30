/* SPDX-License-Identifier: MIT */
/*
 * Parity and dlopen verification harness for sdk/c/rewind-cov.c (#1428).
 * Compiled by `tests/coverage.rs` on Linux to check:
 *   1. Synthetic /proc/self/maps parsing (direct DSO, ASLR relocation, .bss tail,
 *      fallback, and >8 KiB read-buffer line straddling) matches sdk/rust/src/cov.rs.
 *   2. Real dlopen() of two distinct .so libraries with identical counter lengths
 *      produces distinct, ordinal-independent module keys.
 */
#include <dlfcn.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "rewind-cov.c"

static uint64_t key_from_maps_file(const char *maps_path, const char *exe, uint64_t addr,
				   uint64_t len, unsigned n)
{
	char dso[4096];
	uint64_t off = 0;
	int fd = open(maps_path, O_RDONLY | O_CLOEXEC);
	int ok = 0;

	if (fd >= 0) {
		ok = rewind_cov_resolve_dso_fd(fd, addr, dso, sizeof dso, &off);
		close(fd);
	}
	uint64_t key = ok ? rewind_draw(rewind_hash(dso), len, off) :
			    rewind_draw(rewind_hash(exe), len, n);

	return key ? key : 1;
}

static void write_all_fd(int fd, const char *s)
{
	size_t n = strlen(s);
	size_t pos = 0;

	while (pos < n) {
		ssize_t w = write(fd, s + pos, n - pos);

		if (w <= 0) {
			perror("write");
			exit(1);
		}
		pos += (size_t)w;
	}
}

int main(int argc, char **argv)
{
	if (argc != 4) {
		fprintf(stderr, "usage: %s <maps_dir> <liba.so> <libb.so>\n", argv[0]);
		return 2;
	}
	const char *dir = argv[1];
	const char *liba_path = argv[2];
	const char *libb_path = argv[3];

	const char *exe = "/usr/bin/host-app";
	const char *maps_a =
		"550000000000-550000004000 r--p 00000000 08:01 101                        /usr/bin/host-app\n"
		"7f1000000000-7f1000005000 rw-p 00002000 08:01 202                        /opt/plugins/libalpha.so\n"
		"7f1000005000-7f1000008000 rw-p 00000000 00:00 0 \n"
		"7f2000000000-7f2000004000 rw-p 00000000 00:00 0                          [stack]\n";
	const char *maps_b =
		"550000000000-550000004000 r--p 00000000 08:01 101                        /usr/bin/host-app\n"
		"7f1000000000-7f1000005000 rw-p 00002000 08:01 303                        /opt/plugins/libbeta.so\n"
		"7f1000005000-7f1000008000 rw-p 00000000 00:00 0 \n";
	const char *maps_a_reloc =
		"560000000000-560000004000 r--p 00000000 08:01 101                        /usr/bin/host-app\n"
		"7f9000100000-7f9000105000 rw-p 00002000 08:01 202                        /opt/plugins/libalpha.so\n"
		"7f9000105000-7f9000108000 rw-p 00000000 00:00 0\n";

	char path_a[4096], path_b[4096], path_r[4096], path_big[4096];

	snprintf(path_a, sizeof path_a, "%s/maps_a", dir);
	snprintf(path_b, sizeof path_b, "%s/maps_b", dir);
	snprintf(path_r, sizeof path_r, "%s/maps_r", dir);
	snprintf(path_big, sizeof path_big, "%s/maps_big", dir);

	int fd = open(path_a, O_WRONLY | O_CREAT | O_TRUNC, 0600);
	write_all_fd(fd, maps_a);
	close(fd);

	fd = open(path_b, O_WRONLY | O_CREAT | O_TRUNC, 0600);
	write_all_fd(fd, maps_b);
	close(fd);

	fd = open(path_r, O_WRONLY | O_CREAT | O_TRUNC, 0600);
	write_all_fd(fd, maps_a_reloc);
	close(fd);

	/* >10 KiB of prefix lines to force the target mapping and its .bss tail across the 8192-byte read boundary. */
	fd = open(path_big, O_WRONLY | O_CREAT | O_TRUNC, 0600);
	for (int i = 0; i < 130; i++) {
		char pad[128];

		snprintf(pad, sizeof pad,
			 "%012x-%012x r--p 00000000 08:01 1 /usr/lib/libpad_%03d.so\n",
			 0x10000000 + i * 0x2000, 0x10001000 + i * 0x2000, i);
		write_all_fd(fd, pad);
	}
	write_all_fd(fd, maps_a);
	close(fd);

	uint64_t k_alpha = key_from_maps_file(path_a, exe, 0x7f1000001000ULL, 4096, 1);
	uint64_t k_beta = key_from_maps_file(path_b, exe, 0x7f1000001000ULL, 4096, 1);
	uint64_t k_alpha_reloc = key_from_maps_file(path_r, exe, 0x7f9000101000ULL, 4096, 9);
	uint64_t k_bss = key_from_maps_file(path_a, exe, 0x7f1000006000ULL, 4096, 2);
	uint64_t k_bss_big = key_from_maps_file(path_big, exe, 0x7f1000006000ULL, 4096, 5);
	uint64_t k_fallback = key_from_maps_file(path_a, exe, 0x7f2000001000ULL, 4096, 3);

	if (k_alpha == k_beta || k_alpha != k_alpha_reloc || k_bss != k_bss_big || k_bss == k_alpha) {
		fprintf(stderr, "synthetic maps parity checks failed\n");
		return 1;
	}

	/* Real dlopen of two distinct .so files with identical counter section layout. */
	void *ha = dlopen(liba_path, RTLD_NOW | RTLD_LOCAL);
	void *hb = dlopen(libb_path, RTLD_NOW | RTLD_LOCAL);

	if (!ha || !hb) {
		fprintf(stderr, "dlopen failed: %s\n", dlerror());
		return 1;
	}
	typedef void *(*fn_t)(void);
	fn_t fa = (fn_t)dlsym(ha, "plugin_counter_start");
	fn_t fb = (fn_t)dlsym(hb, "plugin_counter_start");

	if (!fa || !fb) {
		fprintf(stderr, "dlsym failed: %s\n", dlerror());
		return 1;
	}
	uintptr_t addr_a = (uintptr_t)fa();
	uintptr_t addr_b = (uintptr_t)fb();
	uint64_t dl_a_ord1 = rewind_cov_module_key(addr_a, 4096, 1);
	uint64_t dl_a_ord9 = rewind_cov_module_key(addr_a, 4096, 9);
	uint64_t dl_b_ord1 = rewind_cov_module_key(addr_b, 4096, 1);

	if (dl_a_ord1 == dl_b_ord1 || dl_a_ord1 != dl_a_ord9) {
		fprintf(stderr, "dlopen module key mismatch: a1=%" PRIx64 " a9=%" PRIx64 " b1=%" PRIx64 "\n",
			dl_a_ord1, dl_a_ord9, dl_b_ord1);
		return 1;
	}
	dlclose(ha);
	dlclose(hb);

	printf("%" PRIx64 " %" PRIx64 " %" PRIx64 " %" PRIx64 "\n",
	       k_alpha, k_beta, k_bss, k_fallback);
	return 0;
}
