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
                             const char *cmdline, size_t *out_len) {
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
    uint8_t *fdt = build_l2_fdt(ram_size, initrd_start, initrd_end, cmdline, &fdt_len);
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
