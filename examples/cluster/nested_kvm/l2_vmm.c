// Minimal deterministic ARM64 KVM micro-VMM for running an UNMODIFIED stock
// ARM64 Linux kernel (`Image` + `initrd`) as an L2 VM inside a Rewind VM L1 guest.
//
// Builds statically with: gcc -O2 -static -Wall -Wextra -o l2_vmm l2_vmm.c

#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/kvm.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define RAM_BASE        0x40000000ULL
#define GIC_DIST_BASE   0x08000000ULL
#define GIC_DIST_SIZE   0x00010000ULL
#define GIC_REDIST_BASE 0x080a0000ULL
#define GIC_REDIST_SIZE 0x00020000ULL
#define PL011_BASE      0x09000000ULL
#define PL011_SIZE      0x00001000ULL
#define VIRTIO_FS_BASE  0x09010000ULL
#define VIRTIO_FS_SIZE  0x00001000ULL
#define VIRTIO_FS_SPI   2U
#define L2_COV_SIZE     (4ULL << 20)

#define FDT_MAGIC       0xd00dfeedU
#define FDT_BEGIN_NODE  1U
#define FDT_END_NODE    2U
#define FDT_PROP        3U
#define FDT_END         9U

struct fdt_buf {
    uint8_t *sbuf;
    size_t slen, scap;
    uint8_t *str;
    size_t strlen_b, strcap;
};

static void buf_push(uint8_t **b, size_t *len, size_t *cap, const void *data, size_t n) {
    if (*len + n > *cap) {
        *cap = (*cap ? *cap * 2 : 4096);
        while (*len + n > *cap) *cap *= 2;
        *b = realloc(*b, *cap);
        if (!*b) { perror("realloc"); exit(1); }
    }
    memcpy(*b + *len, data, n);
    *len += n;
}

static void fdt_u32(struct fdt_buf *f, uint32_t v) {
    uint8_t be[4] = { v >> 24, v >> 16, v >> 8, v };
    buf_push(&f->sbuf, &f->slen, &f->scap, be, 4);
}

static void fdt_align4(struct fdt_buf *f) {
    uint8_t z = 0;
    while (f->slen & 3) buf_push(&f->sbuf, &f->slen, &f->scap, &z, 1);
}

static uint32_t fdt_intern(struct fdt_buf *f, const char *name) {
    size_t nlen = strlen(name) + 1;
    for (size_t off = 0; off < f->strlen_b; ) {
        size_t l = strlen((const char *)(f->str + off)) + 1;
        if (l == nlen && memcmp(f->str + off, name, nlen) == 0)
            return (uint32_t)off;
        off += l;
    }
    uint32_t off = (uint32_t)f->strlen_b;
    buf_push(&f->str, &f->strlen_b, &f->strcap, name, nlen);
    return off;
}

static void fdt_begin(struct fdt_buf *f, const char *name) {
    fdt_u32(f, FDT_BEGIN_NODE);
    buf_push(&f->sbuf, &f->slen, &f->scap, name, strlen(name) + 1);
    fdt_align4(f);
}

static void fdt_end(struct fdt_buf *f) {
    fdt_u32(f, FDT_END_NODE);
}

static void fdt_prop(struct fdt_buf *f, const char *name, const void *val, size_t len) {
    uint32_t noff = fdt_intern(f, name);
    fdt_u32(f, FDT_PROP);
    fdt_u32(f, (uint32_t)len);
    fdt_u32(f, noff);
    if (len) buf_push(&f->sbuf, &f->slen, &f->scap, val, len);
    fdt_align4(f);
}

static void fdt_prop_str(struct fdt_buf *f, const char *name, const char *s) {
    fdt_prop(f, name, s, strlen(s) + 1);
}

static void fdt_prop_u32(struct fdt_buf *f, const char *name, uint32_t v) {
    uint8_t be[4] = { v >> 24, v >> 16, v >> 8, v };
    fdt_prop(f, name, be, 4);
}

static void fdt_prop_u64(struct fdt_buf *f, const char *name, uint64_t v) {
    uint8_t be[8] = { v >> 56, v >> 48, v >> 40, v >> 32, v >> 24, v >> 16, v >> 8, v };
    fdt_prop(f, name, be, 8);
}

static void fdt_prop_u32s(struct fdt_buf *f, const char *name, const uint32_t *vals, size_t n) {
    uint8_t *tmp = malloc(n * 4);
    for (size_t i = 0; i < n; i++) {
        tmp[i*4+0] = vals[i] >> 24;
        tmp[i*4+1] = vals[i] >> 16;
        tmp[i*4+2] = vals[i] >> 8;
        tmp[i*4+3] = vals[i];
    }
    fdt_prop(f, name, tmp, n * 4);
    free(tmp);
}

static void fdt_prop_u64s(struct fdt_buf *f, const char *name, const uint64_t *vals, size_t n) {
    uint8_t *tmp = malloc(n * 8);
    for (size_t i = 0; i < n; i++) {
        for (int b = 0; b < 8; b++)
            tmp[i*8+b] = (uint8_t)(vals[i] >> (56 - b * 8));
    }
    fdt_prop(f, name, tmp, n * 8);
    free(tmp);
}

static uint8_t *build_l2_fdt(uint64_t ram_size, uint64_t initrd_start, uint64_t initrd_end,
                             const char *cmdline, bool has_cov, size_t *out_len) {
    struct fdt_buf f = {0};
    fdt_begin(&f, "");
    fdt_prop_str(&f, "compatible", "linux,dummy-virt");
    fdt_prop_u32(&f, "#address-cells", 2);
    fdt_prop_u32(&f, "#size-cells", 2);
    fdt_prop_u32(&f, "interrupt-parent", 1);

    fdt_begin(&f, "chosen");
    fdt_prop_str(&f, "bootargs", cmdline);
    fdt_prop_str(&f, "stdout-path", "/serial@9000000");
    if (initrd_end > initrd_start) {
        fdt_prop_u64(&f, "linux,initrd-start", initrd_start);
        fdt_prop_u64(&f, "linux,initrd-end", initrd_end);
    }
    uint8_t seed[32];
    for (int i = 0; i < 32; i++) seed[i] = (uint8_t)(0x42 + i);
    fdt_prop(&f, "rng-seed", seed, sizeof(seed));
    fdt_end(&f);

    fdt_begin(&f, "memory@40000000");
    fdt_prop_str(&f, "device_type", "memory");
    uint64_t mem_reg[2] = { RAM_BASE, ram_size };
    fdt_prop_u64s(&f, "reg", mem_reg, 2);
    fdt_end(&f);

    fdt_begin(&f, "cpus");
    fdt_prop_u32(&f, "#address-cells", 1);
    fdt_prop_u32(&f, "#size-cells", 0);
    fdt_begin(&f, "cpu@0");
    fdt_prop_str(&f, "device_type", "cpu");
    fdt_prop_str(&f, "compatible", "arm,arm-v8");
    fdt_prop_str(&f, "enable-method", "psci");
    fdt_prop_u32(&f, "reg", 0);
    fdt_end(&f);
    fdt_end(&f);

    fdt_begin(&f, "psci");
    fdt_prop_str(&f, "compatible", "arm,psci-0.2");
    fdt_prop_str(&f, "method", "hvc");
    fdt_end(&f);

    fdt_begin(&f, "intc@8000000");
    fdt_prop_str(&f, "compatible", "arm,gic-v3");
    fdt_prop_u32(&f, "#interrupt-cells", 3);
    fdt_prop_u32(&f, "#address-cells", 2);
    fdt_prop_u32(&f, "#size-cells", 2);
    fdt_prop(&f, "interrupt-controller", NULL, 0);
    fdt_prop_u32(&f, "#redistributor-regions", 1);
    uint64_t gic_reg[4] = { GIC_DIST_BASE, GIC_DIST_SIZE, GIC_REDIST_BASE, GIC_REDIST_SIZE };
    fdt_prop_u64s(&f, "reg", gic_reg, 4);
    fdt_prop_u32(&f, "phandle", 1);
    fdt_end(&f);

    // Standard ARM64 generic timer PPIs (S-EL1=29, NS-EL1=30, Virt=27, NS-EL2=26).
    fdt_begin(&f, "timer");
    fdt_prop_str(&f, "compatible", "arm,armv8-timer");
    fdt_prop(&f, "always-on", NULL, 0);
    uint32_t timer_irqs[12] = {
        1, 13, 4,   // S-EL1  (INTID 29)
        1, 14, 4,   // NS-EL1 (INTID 30)
        1, 11, 4,   // Virt   (INTID 27)
        1, 10, 4,   // NS-EL2 (INTID 26)
    };
    fdt_prop_u32s(&f, "interrupts", timer_irqs, 12);
    fdt_end(&f);

    fdt_begin(&f, "serial@9000000");
    fdt_prop_str(&f, "compatible", "ns16550a");
    uint64_t uart_reg[2] = { PL011_BASE, 0x100 };
    fdt_prop_u64s(&f, "reg", uart_reg, 2);
    fdt_prop_u32(&f, "reg-shift", 0);
    fdt_prop_u32(&f, "reg-io-width", 1);
    fdt_prop_u32(&f, "clock-frequency", 1843200);
    uint32_t uart_irq[3] = { 0, 1, 4 };
    fdt_prop_u32s(&f, "interrupts", uart_irq, 3);
    fdt_end(&f);

    if (has_cov) {
        fdt_begin(&f, "virtio_mmio@9010000");
        fdt_prop_str(&f, "compatible", "virtio,mmio");
        uint64_t vfs_reg[2] = { VIRTIO_FS_BASE, VIRTIO_FS_SIZE };
        fdt_prop_u64s(&f, "reg", vfs_reg, 2);
        fdt_prop_u32(&f, "interrupt-parent", 1);
        uint32_t vfs_irq[3] = { 0, VIRTIO_FS_SPI, 4 };
        fdt_prop_u32s(&f, "interrupts", vfs_irq, 3);
        fdt_prop(&f, "dma-coherent", NULL, 0);
        fdt_end(&f);
    }

    fdt_end(&f);
    fdt_u32(&f, FDT_END);

    uint32_t header_sz = 40, rsv_sz = 16;
    uint32_t off_struct = header_sz + rsv_sz;
    uint32_t off_strings = off_struct + (uint32_t)f.slen;
    uint32_t total = (off_strings + (uint32_t)f.strlen_b + 7) & ~7U;

    uint8_t *out = calloc(1, total);
    uint32_t hdr[10] = {
        FDT_MAGIC, total, off_struct, off_strings, header_sz,
        17, 16, 0, (uint32_t)f.strlen_b, (uint32_t)f.slen
    };
    for (int i = 0; i < 10; i++) {
        out[i*4+0] = hdr[i] >> 24;
        out[i*4+1] = hdr[i] >> 16;
        out[i*4+2] = hdr[i] >> 8;
        out[i*4+3] = hdr[i];
    }
    memcpy(out + off_struct, f.sbuf, f.slen);
    memcpy(out + off_strings, f.str, f.strlen_b);
    free(f.sbuf);
    free(f.str);
    *out_len = total;
    return out;
}

static uint8_t *read_file_all(const char *path, size_t *out_len) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) { perror(path); exit(1); }
    struct stat st;
    if (fstat(fd, &st) < 0) { perror("fstat"); exit(1); }
    size_t sz = (size_t)st.st_size;
    uint8_t *buf = malloc(sz ? sz : 1);
    size_t got = 0;
    while (got < sz) {
        ssize_t r = read(fd, buf + got, sz - got);
        if (r <= 0) { perror("read"); exit(1); }
        got += (size_t)r;
    }
    close(fd);
    *out_len = sz;
    return buf;
}

struct l2_vq {
    uint32_t num;
    bool ready;
    uint64_t desc, avail, used;
    uint16_t last_avail;
};

struct l2_virtio_fs {
    bool enabled;
    bool direct_cov;
    uint64_t cov_base;
    uint64_t cov_size;
    uint8_t *l1_cov;
    uint8_t *l2_cov;
    uint64_t merged_calls[1024];
    uint64_t merged_hits[1024];
    uint32_t merged_events;
    uint32_t dev_feat_sel;
    uint32_t drv_feat_sel;
    uint64_t drv_feat;
    uint32_t qsel;
    struct l2_vq q[2];
    uint32_t isr;
    uint32_t status;
    uint32_t shm_sel;
    bool irq_asserted;
    uint64_t next_fh;
};

static inline uint16_t rd16(const uint8_t *p) { uint16_t v; memcpy(&v, p, 2); return v; }
static inline uint32_t rd32(const uint8_t *p) { uint32_t v; memcpy(&v, p, 4); return v; }
static inline uint64_t rd64(const uint8_t *p) { uint64_t v; memcpy(&v, p, 8); return v; }
static inline void wr16(uint8_t *p, uint16_t v) { memcpy(p, &v, 2); }
static inline void wr32(uint8_t *p, uint32_t v) { memcpy(p, &v, 4); }
static inline void wr64(uint8_t *p, uint64_t v) { memcpy(p, &v, 8); }

static uint8_t *l2_gpa_ptr(uint8_t *ram, uint64_t ram_size, uint64_t gpa, size_t len) {
    if (gpa < RAM_BASE) return NULL;
    uint64_t off = gpa - RAM_BASE;
    if (off > ram_size || (uint64_t)len > ram_size - off) return NULL;
    return ram + off;
}

/*
 * Merges new L2 probe sites, events, and sanitizer counter increments into L1's
 * `/dev/rewind-cov` without overwriting L1's header, virtual clock, or earlier
 * L1 observations.
 */
static void l2_sync_cov(struct l2_virtio_fs *vfs) {
    enum {
        RCOV_MAGIC = 0x564f4352U, /* "RCOV" little-endian */
        HDR_NAMES_USED = 32,
        HDR_COUNTERS_USED = 64,
        HDR_EVENTS_USED = 80,
        SITES_OFFSET = 0x1000,
        SITE_SIZE = 32,
        SITES = 1024,
        NAMES_OFFSET = 0x9000,
        NAMES_LEN = 0x7000,
        EVENTS_OFFSET = 0x10000,
        EVENT_SIZE = 24,
        EVENTS = 4096,
        COUNTERS_OFFSET = 0x28000,
    };
    if (vfs->direct_cov || !vfs->l1_cov || !vfs->l2_cov || vfs->cov_size < COUNTERS_OFFSET) {
        return;
    }
    uint8_t *l1 = vfs->l1_cov;
    const uint8_t *l2 = vfs->l2_cov;
    if (rd32(l1) != RCOV_MAGIC || rd32(l2) != RCOV_MAGIC) {
        return;
    }

    /* Merge site table increments without clobbering existing L1 sites. */
    for (size_t i = 0; i < SITES; i++) {
        const uint8_t *s2 = l2 + SITES_OFFSET + i * SITE_SIZE;
        uint64_t hash = rd64(s2 + 0);
        if (hash == 0) continue;
        uint64_t calls = rd64(s2 + 16);
        uint64_t hits = rd64(s2 + 24);
        if (calls <= vfs->merged_calls[i] && hits <= vfs->merged_hits[i]) continue;

        uint64_t delta_calls = calls > vfs->merged_calls[i] ? calls - vfs->merged_calls[i] : 0;
        uint64_t delta_hits = hits > vfs->merged_hits[i] ? hits - vfs->merged_hits[i] : 0;

        size_t start = (size_t)(hash & (SITES - 1));
        for (size_t probe = 0; probe < SITES; probe++) {
            size_t slot = (start + probe) & (SITES - 1);
            uint8_t *s1 = l1 + SITES_OFFSET + slot * SITE_SIZE;
            uint64_t h1 = rd64(s1 + 0);
            if (h1 == 0) {
                uint32_t n_off2 = rd32(s2 + 8);
                uint16_t n_len = rd16(s2 + 12);
                uint32_t n_off1 = 0;
                uint32_t used = rd32(l1 + HDR_NAMES_USED);
                if (n_len > 0 && n_off2 <= NAMES_LEN && n_len <= NAMES_LEN - n_off2 &&
                    used <= NAMES_LEN && n_len <= NAMES_LEN - used) {
                    n_off1 = used;
                    memcpy(l1 + NAMES_OFFSET + n_off1, l2 + NAMES_OFFSET + n_off2, n_len);
                    wr32(l1 + HDR_NAMES_USED, used + n_len);
                } else {
                    n_len = 0;
                }
                wr32(s1 + 8, n_off1);
                wr16(s1 + 12, n_len);
                s1[14] = s2[14];
                s1[15] = s2[15];
                wr64(s1 + 16, delta_calls);
                wr64(s1 + 24, delta_hits);
                __atomic_store_n((uint64_t *)(s1 + 0), hash, __ATOMIC_RELEASE);
                break;
            }
            if (h1 == hash) {
                s1[14] |= s2[14];
                wr64(s1 + 16, rd64(s1 + 16) + delta_calls);
                wr64(s1 + 24, rd64(s1 + 24) + delta_hits);
                break;
            }
        }
        vfs->merged_calls[i] = calls;
        vfs->merged_hits[i] = hits;
    }

    /* Append new L2 bucket-crossing events into L1's event log. */
    uint32_t ev2 = rd32(l2 + HDR_EVENTS_USED);
    if (ev2 > EVENTS) ev2 = EVENTS;
    for (uint32_t idx = vfs->merged_events; idx < ev2; idx++) {
        const uint8_t *e2 = l2 + EVENTS_OFFSET + (size_t)idx * EVENT_SIZE;
        uint64_t ehash = rd64(e2 + 0);
        if (ehash == 0) continue;
        uint32_t ev1 = rd32(l1 + HDR_EVENTS_USED);
        if (ev1 < EVENTS) {
            uint8_t *e1 = l1 + EVENTS_OFFSET + (size_t)ev1 * EVENT_SIZE;
            memcpy(e1 + 8, e2 + 8, EVENT_SIZE - 8);
            __atomic_store_n((uint64_t *)(e1 + 0), ehash, __ATOMIC_RELEASE);
            wr32(l1 + HDR_EVENTS_USED, ev1 + 1);
        }
    }
    if (ev2 > vfs->merged_events) vfs->merged_events = ev2;

    /* Merge sanitizer edge counters by module identity (MOD_KEY) and translate
     * counter ranges so L2-only modules are allocated into L1 and independently
     * ordered modules never collide. */
    enum {
        MODULES_OFFSET = 0x800,
        MODULE_SIZE = 32,
        MODULES = 64,
        MOD_KEY = 0,
        MOD_OFFSET = 8,
        MOD_LEN = 12,
        MOD_STATE = 16,
        MODULE_READY = 1,
    };
    size_t max_counters = (size_t)(vfs->cov_size - COUNTERS_OFFSET);
    for (size_t mi = 0; mi < MODULES; mi++) {
        const uint8_t *m2 = l2 + MODULES_OFFSET + mi * MODULE_SIZE;
        uint64_t key = rd64(m2 + MOD_KEY);
        uint32_t off2 = rd32(m2 + MOD_OFFSET);
        uint32_t len2 = rd32(m2 + MOD_LEN);
        uint32_t st2 = rd32(m2 + MOD_STATE);
        if (key == 0 || st2 != MODULE_READY || len2 == 0) continue;
        if ((size_t)off2 > max_counters || (size_t)len2 > max_counters - (size_t)off2) continue;

        /* Find matching module in L1 or claim an empty slot. */
        uint32_t off1 = 0, len1 = 0;
        bool have_dst = false;
        size_t empty_slot = MODULES;
        for (size_t mj = 0; mj < MODULES; mj++) {
            uint8_t *m1 = l1 + MODULES_OFFSET + mj * MODULE_SIZE;
            uint64_t k1 = rd64(m1 + MOD_KEY);
            if (k1 == 0) {
                if (empty_slot == MODULES) empty_slot = mj;
                continue;
            }
            if (k1 == key) {
                if (rd32(m1 + MOD_STATE) == MODULE_READY) {
                    off1 = rd32(m1 + MOD_OFFSET);
                    len1 = rd32(m1 + MOD_LEN);
                    have_dst = true;
                }
                empty_slot = MODULES;
                break;
            }
        }
        if (!have_dst && empty_slot < MODULES) {
            uint32_t used = rd32(l1 + HDR_COUNTERS_USED);
            uint32_t aligned_used = (used + 4095U) & ~4095U;
            uint32_t alloc = (len2 + 4095U) & ~4095U;
            if (aligned_used >= used && alloc >= len2
                && (size_t)aligned_used <= max_counters
                && (size_t)alloc <= max_counters - (size_t)aligned_used) {
                uint8_t *m1 = l1 + MODULES_OFFSET + empty_slot * MODULE_SIZE;
                wr32(l1 + HDR_COUNTERS_USED, aligned_used + alloc);
                wr32(m1 + MOD_OFFSET, aligned_used);
                wr32(m1 + MOD_LEN, len2);
                wr32(m1 + MOD_STATE, MODULE_READY);
                __atomic_store_n((uint64_t *)(m1 + MOD_KEY), key, __ATOMIC_RELEASE);
                off1 = aligned_used;
                len1 = len2;
                have_dst = true;
            }
        }
        if (!have_dst) continue;
        if ((size_t)off1 > max_counters || (size_t)len1 > max_counters - (size_t)off1) continue;
        size_t n = len1 < len2 ? (size_t)len1 : (size_t)len2;
        for (size_t j = 0; j < n; j++) {
            uint8_t v = l2[COUNTERS_OFFSET + off2 + j];
            if (v > l1[COUNTERS_OFFSET + off1 + j]) {
                l1[COUNTERS_OFFSET + off1 + j] = v;
            }
        }
    }
}

static void l2_fuse_attr(uint8_t *attr, uint64_t nodeid, uint64_t cov_size) {
    memset(attr, 0, 88);
    wr64(attr + 0, nodeid);
    if (nodeid == 1) {
        wr32(attr + 60, 0040755);
        wr32(attr + 64, 2);
        wr32(attr + 80, 4096);
    } else {
        wr64(attr + 8, cov_size);
        wr64(attr + 16, cov_size / 512);
        wr32(attr + 60, 0100666);
        wr32(attr + 64, 1);
        wr32(attr + 80, 4096);
    }
}

static size_t l2_handle_fuse(struct l2_virtio_fs *vfs, const uint8_t *req, size_t req_len,
                             uint8_t *out, size_t out_cap) {
    if (req_len < 40 || out_cap < 16) return 0;
    uint32_t op = rd32(req + 4);
    uint64_t uniq = rd64(req + 8);
    uint64_t node = rd64(req + 16);
    const uint8_t *body = req + 40;
    size_t blen = req_len - 40;

    if (op == 2) return 0; // FUSE_FORGET
    uint8_t *pl = out + 16;
    size_t plen = 0;
    int32_t err = 0;

    if (op == 26 && blen >= 16) { // FUSE_INIT
        uint32_t minor = rd32(body + 4);
        if (minor > 41) minor = 41;
        memset(pl, 0, 64);
        wr32(pl + 0, 7);
        wr32(pl + 4, minor);
        wr32(pl + 20, 65536);
        wr32(pl + 24, 1);
        plen = 64;
    } else if (op == 3) { // FUSE_GETATTR
        if (node != 1 && node != 2) { err = -2; }
        else {
            memset(pl, 0, 16 + 88);
            wr64(pl + 0, UINT64_MAX);
            l2_fuse_attr(pl + 16, node, vfs->cov_size);
            plen = 16 + 88;
        }
    } else if (op == 1) { // FUSE_LOOKUP
        bool is_cov = (blen == 3 && memcmp(body, "cov", 3) == 0) ||
                      (blen >= 4 && memcmp(body, "cov\0", 4) == 0);
        if (node != 1 || !is_cov) { err = -2; }
        else {
            memset(pl, 0, 40 + 88);
            wr64(pl + 0, 2);
            wr64(pl + 8, 1);
            wr64(pl + 16, UINT64_MAX);
            wr64(pl + 24, UINT64_MAX);
            l2_fuse_attr(pl + 40, 2, vfs->cov_size);
            plen = 40 + 88;
        }
    } else if (op == 14) { // FUSE_OPEN
        if (node != 2) { err = -2; }
        else {
            memset(pl, 0, 16);
            wr64(pl + 0, ++vfs->next_fh);
            plen = 16;
        }
    } else if (op == 17) { // FUSE_STATFS
        memset(pl, 0, 80);
        wr64(pl + 0, vfs->cov_size / 4096);
        wr64(pl + 24, 2);
        wr32(pl + 40, 4096);
        wr32(pl + 44, 255);
        wr32(pl + 48, 4096);
        plen = 80;
    } else if (op == 25 || op == 18) { // FLUSH, RELEASE
        l2_sync_cov(vfs);
        err = 0;
    } else if (op == 48) { // FUSE_SETUPMAPPING
        if (node != 2 || blen < 40) {
            err = -22;
        } else {
            uint64_t foff = rd64(body + 8);
            uint64_t mlen = rd64(body + 16);
            uint64_t moff = rd64(body + 32);
            if (mlen == 0 || (foff & 4095) || (moff & 4095) || (mlen & 4095) ||
                foff > vfs->cov_size || mlen > vfs->cov_size - foff ||
                moff > vfs->cov_size || mlen > vfs->cov_size - moff) {
                err = -22;
            } else if (foff != moff) {
                err = -95; // EOPNOTSUPP
            } else {
                err = 0;
            }
        }
    } else if (op == 49) { // FUSE_REMOVEMAPPING
        err = 0;
    } else {
        err = -38; // ENOSYS
    }

    uint32_t total = (uint32_t)(16 + plen);
    wr32(out + 0, total);
    wr32(out + 4, (uint32_t)err);
    wr64(out + 8, uniq);
    return total;
}

static uint64_t l2_vfs_read(struct l2_virtio_fs *vfs, uint16_t off, uint32_t len) {
    if (off >= 0x100 && off < 0x100 + 44) {
        uint8_t cfg[44] = {0};
        memcpy(cfg, "rewind", 6);
        wr32(cfg + 36, 1);
        uint64_t v = 0;
        size_t start = off - 0x100;
        size_t n = len;
        if (start + n > sizeof(cfg)) n = sizeof(cfg) - start;
        if (n > 8) n = 8;
        memcpy(&v, cfg + start, n);
        return v;
    }
    switch (off) {
    case 0x000: return 0x74726976U;
    case 0x004: return 2;
    case 0x008: return 26;
    case 0x00c: return 0x52574e44U;
    case 0x010: return vfs->dev_feat_sel == 1 ? 1U : 0U;
    case 0x034: return vfs->qsel < 2 ? 64U : 0U;
    case 0x044: return vfs->qsel < 2 ? (uint64_t)vfs->q[vfs->qsel].ready : 0U;
    case 0x060: return vfs->isr;
    case 0x070: return vfs->status;
    case 0x0b0: return vfs->shm_sel == 0 ? (uint32_t)vfs->cov_size : UINT32_MAX;
    case 0x0b4: return vfs->shm_sel == 0 ? (uint32_t)(vfs->cov_size >> 32) : UINT32_MAX;
    case 0x0b8: return vfs->shm_sel == 0 ? (uint32_t)vfs->cov_base : UINT32_MAX;
    case 0x0bc: return vfs->shm_sel == 0 ? (uint32_t)(vfs->cov_base >> 32) : UINT32_MAX;
    default: return 0;
    }
}

static void l2_vfs_write(struct l2_virtio_fs *vfs, uint16_t off, uint32_t val,
                         int vm, uint8_t *ram, uint64_t ram_size) {
    switch (off) {
    case 0x014: vfs->dev_feat_sel = val; break;
    case 0x020:
        if (vfs->drv_feat_sel == 0) vfs->drv_feat = (vfs->drv_feat & ~0xffffffffULL) | val;
        else if (vfs->drv_feat_sel == 1) vfs->drv_feat = (vfs->drv_feat & 0xffffffffULL) | ((uint64_t)val << 32);
        break;
    case 0x024: vfs->drv_feat_sel = val; break;
    case 0x030: vfs->qsel = val; break;
    case 0x038: if (vfs->qsel < 2) vfs->q[vfs->qsel].num = val > 64 ? 64 : val; break;
    case 0x044: if (vfs->qsel < 2) vfs->q[vfs->qsel].ready = (val != 0); break;
    case 0x080: if (vfs->qsel < 2) vfs->q[vfs->qsel].desc = (vfs->q[vfs->qsel].desc & ~0xffffffffULL) | val; break;
    case 0x084: if (vfs->qsel < 2) vfs->q[vfs->qsel].desc = (vfs->q[vfs->qsel].desc & 0xffffffffULL) | ((uint64_t)val << 32); break;
    case 0x090: if (vfs->qsel < 2) vfs->q[vfs->qsel].avail = (vfs->q[vfs->qsel].avail & ~0xffffffffULL) | val; break;
    case 0x094: if (vfs->qsel < 2) vfs->q[vfs->qsel].avail = (vfs->q[vfs->qsel].avail & 0xffffffffULL) | ((uint64_t)val << 32); break;
    case 0x0a0: if (vfs->qsel < 2) vfs->q[vfs->qsel].used = (vfs->q[vfs->qsel].used & ~0xffffffffULL) | val; break;
    case 0x0a4: if (vfs->qsel < 2) vfs->q[vfs->qsel].used = (vfs->q[vfs->qsel].used & 0xffffffffULL) | ((uint64_t)val << 32); break;
    case 0x0ac: vfs->shm_sel = val; break;
    case 0x064: vfs->isr &= ~val; break;
    case 0x070:
        if (val == 0) {
            bool prev_irq = vfs->irq_asserted;
            bool direct = vfs->direct_cov;
            uint64_t cb = vfs->cov_base, cs = vfs->cov_size;
            uint8_t *l1 = vfs->l1_cov, *l2 = vfs->l2_cov;
            uint64_t mc[1024], mh[1024];
            uint32_t me = vfs->merged_events;
            memcpy(mc, vfs->merged_calls, sizeof(mc));
            memcpy(mh, vfs->merged_hits, sizeof(mh));
            memset(vfs, 0, sizeof(*vfs));
            vfs->enabled = true; vfs->direct_cov = direct;
            vfs->cov_base = cb; vfs->cov_size = cs;
            vfs->l1_cov = l1; vfs->l2_cov = l2;
            memcpy(vfs->merged_calls, mc, sizeof(mc));
            memcpy(vfs->merged_hits, mh, sizeof(mh));
            vfs->merged_events = me;
            vfs->irq_asserted = prev_irq;
        } else {
            vfs->status = val;
        }
        break;
    case 0x050:
        if (val < 2 && vfs->q[val].ready && vfs->q[val].num > 0) {
            struct l2_vq *q = &vfs->q[val];
            uint8_t *avail = l2_gpa_ptr(ram, ram_size, q->avail, 4 + q->num * 2);
            uint8_t *used = l2_gpa_ptr(ram, ram_size, q->used, 4 + q->num * 8);
            if (!avail || !used) break;
            uint16_t aidx = rd16(avail + 2);
            bool produced = false;
            while (q->last_avail != aidx) {
                uint16_t head = rd16(avail + 4 + (q->last_avail % q->num) * 2);
                q->last_avail++;
                uint8_t req[512] = {0}, resp[512] = {0};
                size_t rlen = 0;
                uint64_t out_gpas[8];
                uint32_t out_lens[8];
                size_t n_out = 0;
                uint16_t idx = head;
                for (uint32_t steps = 0; steps < q->num; steps++) {
                    uint8_t *d = l2_gpa_ptr(ram, ram_size, q->desc + (uint64_t)idx * 16, 16);
                    if (!d) break;
                    uint64_t addr = rd64(d + 0);
                    uint32_t dlen = rd32(d + 8);
                    uint16_t flags = rd16(d + 12);
                    uint16_t next = rd16(d + 14);
                    if (flags & 2) {
                        if (n_out < 8) { out_gpas[n_out] = addr; out_lens[n_out] = dlen; n_out++; }
                    } else if (rlen + dlen <= sizeof(req)) {
                        uint8_t *src = l2_gpa_ptr(ram, ram_size, addr, dlen);
                        if (src) { memcpy(req + rlen, src, dlen); rlen += dlen; }
                    }
                    if (!(flags & 1)) break;
                    idx = next;
                }
                size_t wlen = l2_handle_fuse(vfs, req, rlen, resp, sizeof(resp));
                size_t woff = 0;
                for (size_t i = 0; i < n_out && woff < wlen; i++) {
                    size_t rem = wlen - woff;
                    size_t cpy = rem < out_lens[i] ? rem : out_lens[i];
                    uint8_t *dst = l2_gpa_ptr(ram, ram_size, out_gpas[i], cpy);
                    if (dst) memcpy(dst, resp + woff, cpy);
                    woff += cpy;
                }
                uint16_t uidx = rd16(used + 2);
                uint8_t *uel = used + 4 + (uidx % q->num) * 8;
                wr32(uel + 0, head);
                wr32(uel + 4, (uint32_t)wlen);
                __atomic_store_n((uint16_t *)(used + 2), (uint16_t)(uidx + 1), __ATOMIC_RELEASE);
                produced = true;
            }
            if (produced) vfs->isr |= 1U;
        }
        break;
    }
    bool want = (vfs->isr != 0);
    if (want != vfs->irq_asserted) {
        vfs->irq_asserted = want;
        struct kvm_irq_level lvl = {
            .irq = (1U << 24) | (32U + VIRTIO_FS_SPI),
            .level = want ? 1 : 0,
        };
        ioctl(vm, KVM_IRQ_LINE, &lvl);
    }
}

static void set_one_reg(int vcpu_fd, uint64_t id, uint64_t val) {
    struct kvm_one_reg r = { .id = id, .addr = (uint64_t)&val };
    if (ioctl(vcpu_fd, KVM_SET_ONE_REG, &r) < 0) {
        fprintf(stderr, "KVM_SET_ONE_REG(0x%llx) failed: %s\n",
                (unsigned long long)id, strerror(errno));
        exit(1);
    }
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s <Image> <initrd> [mem_mib] [cmdline]\n", argv[0]);
        return 1;
    }
    const char *kernel_path = argv[1];
    const char *initrd_path = argv[2];
    uint64_t mem_mib = argc > 3 ? strtoull(argv[3], NULL, 0) : 128;
    const char *cmdline = argc > 4 ? argv[4]
        : "earlycon=uart8250,mmio,0x09000000 console=ttyS0 nokaslr panic=-1 lpj=1000000 rdinit=/init";

    size_t klen = 0, ilen = 0;
    uint8_t *kbuf = read_file_all(kernel_path, &klen);
    uint8_t *ibuf = read_file_all(initrd_path, &ilen);

    int kvm = open("/dev/kvm", O_RDWR | O_CLOEXEC);
    if (kvm < 0) { perror("open /dev/kvm"); return 1; }
    int api = ioctl(kvm, KVM_GET_API_VERSION, 0);
    printf("[l2_vmm] /dev/kvm opened (API v%d)\n", api);
    fflush(stdout);

    int vm = ioctl(kvm, KVM_CREATE_VM, 0);
    if (vm < 0) { perror("KVM_CREATE_VM"); return 1; }

    uint64_t ram_size = mem_mib << 20;
    uint8_t *ram = mmap(NULL, ram_size, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (ram == MAP_FAILED) { perror("mmap ram"); return 1; }

    struct kvm_userspace_memory_region mem = {
        .slot = 0,
        .flags = 0,
        .guest_phys_addr = RAM_BASE,
        .memory_size = ram_size,
        .userspace_addr = (uint64_t)ram,
    };
    if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &mem) < 0) {
        perror("KVM_SET_USER_MEMORY_REGION");
        return 1;
    }

    struct l2_virtio_fs vfs = {0};
    int cov_fd = open("/dev/rewind-cov", O_RDWR);
    if (cov_fd >= 0) {
        void *cov_map = mmap(NULL, L2_COV_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, cov_fd, 0);
        if (cov_map != MAP_FAILED) {
            uint64_t cov_gpa = (RAM_BASE + ram_size + 0x1fffffULL) & ~0x1fffffULL;
            struct kvm_userspace_memory_region cov_mem = {
                .slot = 1,
                .flags = 0,
                .guest_phys_addr = cov_gpa,
                .memory_size = L2_COV_SIZE,
                .userspace_addr = (uint64_t)cov_map,
            };
            if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &cov_mem) == 0) {
                vfs.enabled = true;
                vfs.direct_cov = true;
                vfs.cov_base = cov_gpa;
                vfs.cov_size = L2_COV_SIZE;
                vfs.l1_cov = (uint8_t *)cov_map;
                vfs.l2_cov = (uint8_t *)cov_map;
                printf("[l2_vmm] mapped L1 /dev/rewind-cov directly -> L2 DAX @ 0x%llx\n",
                       (unsigned long long)cov_gpa);
            } else {
                void *cov_ram = mmap(NULL, L2_COV_SIZE, PROT_READ | PROT_WRITE,
                                     MAP_ANONYMOUS | MAP_SHARED, -1, 0);
                if (cov_ram != MAP_FAILED) {
                    memcpy(cov_ram, cov_map, L2_COV_SIZE);
                    cov_mem.userspace_addr = (uint64_t)cov_ram;
                    if (ioctl(vm, KVM_SET_USER_MEMORY_REGION, &cov_mem) == 0) {
                        vfs.enabled = true;
                        vfs.direct_cov = false;
                        vfs.cov_base = cov_gpa;
                        vfs.cov_size = L2_COV_SIZE;
                        vfs.l1_cov = (uint8_t *)cov_map;
                        vfs.l2_cov = (uint8_t *)cov_ram;
                        /* Snapshot initial L1 site counts and events so l2_sync_cov only merges L2 deltas. */
                        for (size_t i = 0; i < 1024; i++) {
                            const uint8_t *s = vfs.l2_cov + 0x1000 + i * 32;
                            vfs.merged_calls[i] = rd64(s + 16);
                            vfs.merged_hits[i] = rd64(s + 24);
                        }
                        vfs.merged_events = rd32(vfs.l2_cov + 80);
                        printf("[l2_vmm] mirrored L1 /dev/rewind-cov -> L2 DAX @ 0x%llx\n",
                               (unsigned long long)cov_gpa);
                    }
                }
            }
        }
    }

    // Create vCPU before finalizing vGICv3.
    int vcpu = ioctl(vm, KVM_CREATE_VCPU, 0);
    if (vcpu < 0) { perror("KVM_CREATE_VCPU"); return 1; }

    struct kvm_vcpu_init init;
    memset(&init, 0, sizeof(init));
    if (ioctl(vm, KVM_ARM_PREFERRED_TARGET, &init) < 0) {
        perror("KVM_ARM_PREFERRED_TARGET");
        return 1;
    }
    init.features[0] |= (1U << KVM_ARM_VCPU_PSCI_0_2);
    if (ioctl(vcpu, KVM_ARM_VCPU_INIT, &init) < 0) {
        perror("KVM_ARM_VCPU_INIT");
        return 1;
    }

    // Create in-kernel vGICv3.
    struct kvm_create_device gic_dev = {
        .type = KVM_DEV_TYPE_ARM_VGIC_V3,
        .flags = 0,
    };
    if (ioctl(vm, KVM_CREATE_DEVICE, &gic_dev) < 0) {
        perror("KVM_CREATE_DEVICE(VGIC_V3)");
        return 1;
    }
    uint64_t dist_addr = GIC_DIST_BASE;
    uint64_t redist_addr = GIC_REDIST_BASE;
    uint32_t nr_irqs = 64;
    struct kvm_device_attr attr_dist = {
        .group = KVM_DEV_ARM_VGIC_GRP_ADDR,
        .attr = KVM_VGIC_V3_ADDR_TYPE_DIST,
        .addr = (uint64_t)&dist_addr,
    };
    struct kvm_device_attr attr_redist = {
        .group = KVM_DEV_ARM_VGIC_GRP_ADDR,
        .attr = KVM_VGIC_V3_ADDR_TYPE_REDIST,
        .addr = (uint64_t)&redist_addr,
    };
    struct kvm_device_attr attr_nr = {
        .group = KVM_DEV_ARM_VGIC_GRP_NR_IRQS,
        .attr = 0,
        .addr = (uint64_t)&nr_irqs,
    };
    struct kvm_device_attr attr_init = {
        .group = KVM_DEV_ARM_VGIC_GRP_CTRL,
        .attr = KVM_DEV_ARM_VGIC_CTRL_INIT,
        .addr = 0,
    };
    if (ioctl(gic_dev.fd, KVM_SET_DEVICE_ATTR, &attr_dist) < 0 ||
        ioctl(gic_dev.fd, KVM_SET_DEVICE_ATTR, &attr_redist) < 0 ||
        ioctl(gic_dev.fd, KVM_SET_DEVICE_ATTR, &attr_nr) < 0 ||
        ioctl(gic_dev.fd, KVM_SET_DEVICE_ATTR, &attr_init) < 0) {
        perror("VGIC_V3 setup");
        return 1;
    }

    // Load ARM64 kernel Image at RAM_BASE + text_offset.
    uint64_t text_offset = 0;
    memcpy(&text_offset, kbuf + 8, 8);
    uint64_t image_size = 0;
    memcpy(&image_size, kbuf + 16, 8);
    uint64_t k_off = image_size ? text_offset : 0x80000ULL;
    if (k_off > 0x200000ULL) k_off = 0x200000ULL;
    memcpy(ram + k_off, kbuf, klen);
    printf("[l2_vmm] loaded stock L2 Image (%zu bytes at 0x%llx)\n",
           klen, (unsigned long long)(RAM_BASE + k_off));
    fflush(stdout);
    free(kbuf);

    // Place initrd near top of L2 RAM (16 KiB aligned).
    uint64_t initrd_off = (ram_size - ilen) & ~0x3fffULL;
    memcpy(ram + initrd_off, ibuf, ilen);
    free(ibuf);
    uint64_t initrd_start = RAM_BASE + initrd_off;
    uint64_t initrd_end = initrd_start + ilen;

    // Build and place DTB directly below initrd (64 KiB aligned).
    size_t fdt_len = 0;
    uint8_t *fdt = build_l2_fdt(ram_size, initrd_start, initrd_end, cmdline, vfs.enabled, &fdt_len);
    uint64_t dtb_off = (initrd_off - fdt_len) & ~0xffffULL;
    memcpy(ram + dtb_off, fdt, fdt_len);
    free(fdt);
    uint64_t dtb_gpa = RAM_BASE + dtb_off;

    // Configure boot registers (X0 = dtb_gpa, PC = kernel_entry, PSTATE = EL1h DAIF masked).
    // KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE | offset_in_u32
    const uint64_t CORE = 0x6030000000100000ULL;
    set_one_reg(vcpu, CORE + 0, dtb_gpa);          // X0
    set_one_reg(vcpu, CORE + 64, RAM_BASE + k_off); // PC
    set_one_reg(vcpu, CORE + 66, 0x3c5ULL);        // PSTATE = EL1h

    long run_sz = ioctl(kvm, KVM_GET_VCPU_MMAP_SIZE, 0);
    struct kvm_run *run = mmap(NULL, (size_t)run_sz, PROT_READ | PROT_WRITE, MAP_SHARED, vcpu, 0);
    if (run == MAP_FAILED) { perror("mmap kvm_run"); return 1; }

    printf("[l2_vmm] entering KVM_RUN (L2 kernel)...\n");
    fflush(stdout);

    uint8_t uart_regs[8] = {0};
    bool uart_thr_irq = false;
    char line_buf[512];
    size_t line_len = 0;
    uint64_t exits = 0;

    for (;;) {
        int r = ioctl(vcpu, KVM_RUN, 0);
        if (r < 0) {
            if (errno == EINTR || errno == EAGAIN) continue;
            perror("KVM_RUN");
            return 1;
        }
        exits++;
        switch (run->exit_reason) {
        case KVM_EXIT_MMIO: {
            uint64_t addr = run->mmio.phys_addr;
            if (addr >= PL011_BASE && addr < PL011_BASE + PL011_SIZE) {
                uint64_t off = addr - PL011_BASE;
                if (run->mmio.is_write) {
                    uint8_t b = run->mmio.data[0];
                    if (off == 0 && !(uart_regs[3] & 0x80)) {
                        if (b != '\r') {
                            line_buf[line_len++] = (char)b;
                            if (b == '\n' || line_len == sizeof(line_buf)) {
                                fwrite(line_buf, 1, line_len, stdout);
                                fflush(stdout);
                                line_len = 0;
                            }
                        }
                        if (uart_regs[1] & 0x02) {
                            uart_thr_irq = true;
                            struct kvm_irq_level lvl = {
                                .irq = (1U << 24) | (32U + 1U),
                                .level = 1,
                            };
                            ioctl(vm, KVM_IRQ_LINE, &lvl);
                        }
                    } else if (off < 8) {
                        uart_regs[off] = b;
                        if (off == 1) {
                            bool want = (b & 0x02) != 0;
                            uart_thr_irq = want;
                            struct kvm_irq_level lvl = {
                                .irq = (1U << 24) | (32U + 1U),
                                .level = want ? 1 : 0,
                            };
                            ioctl(vm, KVM_IRQ_LINE, &lvl);
                        }
                    }
                } else {
                    uint8_t val = 0;
                    if (off == 5) {
                        val = 0x60; // LSR: THRE | TEMT
                    } else if (off == 2) {
                        if (uart_thr_irq) {
                            val = 0x02; // IIR: THRI pending
                            uart_thr_irq = false;
                            struct kvm_irq_level lvl = {
                                .irq = (1U << 24) | (32U + 1U),
                                .level = 0,
                            };
                            ioctl(vm, KVM_IRQ_LINE, &lvl);
                        } else {
                            val = 0x01; // IIR: no interrupt pending
                        }
                    } else if (off < 8) {
                        val = uart_regs[off];
                    }
                    memset(run->mmio.data, 0, sizeof(run->mmio.data));
                    run->mmio.data[0] = val;
                }
            } else if (vfs.enabled && addr >= VIRTIO_FS_BASE && addr < VIRTIO_FS_BASE + VIRTIO_FS_SIZE) {
                uint16_t off = (uint16_t)(addr - VIRTIO_FS_BASE);
                if (run->mmio.is_write) {
                    uint32_t val = 0;
                    memcpy(&val, run->mmio.data, run->mmio.len < 4 ? run->mmio.len : 4);
                    l2_vfs_write(&vfs, off, val, vm, ram, ram_size);
                } else {
                    uint64_t val = l2_vfs_read(&vfs, off, run->mmio.len);
                    memset(run->mmio.data, 0, sizeof(run->mmio.data));
                    memcpy(run->mmio.data, &val, run->mmio.len < 8 ? run->mmio.len : 8);
                }
            } else {
                if (exits <= 25) {
                    fprintf(stderr, "[l2_vmm] mmio %s addr=0x%llx len=%u\n",
                            run->mmio.is_write ? "W" : "R",
                            (unsigned long long)addr, run->mmio.len);
                }
                if (!run->mmio.is_write) {
                    memset(run->mmio.data, 0, sizeof(run->mmio.data));
                }
            }
            break;
        }
        case KVM_EXIT_SYSTEM_EVENT:
            l2_sync_cov(&vfs);
            if (line_len) {
                fwrite(line_buf, 1, line_len, stdout);
                line_len = 0;
            }
            fflush(stdout);
            printf("\n[l2_vmm] L2 system event %u after %llu exits -> clean shutdown!\n",
                   run->system_event.type, (unsigned long long)exits);
            fflush(stdout);
            return 0;
        case KVM_EXIT_INTR:
            break;
        default:
            fflush(stdout);
            fprintf(stderr, "\n[l2_vmm] unexpected KVM exit reason %u after %llu exits\n",
                    run->exit_reason, (unsigned long long)exits);
            return 1;
        }
    }
}
