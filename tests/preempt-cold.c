// Drop every target before the calls. Exercise instruction fetch
// and an indirect operand separately, including retries after iret.
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

enum { page_size = 4096, batches = 6144, spins = 12000 };
typedef void (*function)(void);
extern void leaf(void);
__asm__(".text\nleaf: ret\n");

int main(void)
{
    // Map a cold page containing either the function or its address.
    int fd = memfd_create("cold", 0);
    function address = leaf;
#ifdef COLD_TABLE
    const void *source = &address;
    const size_t length = sizeof(address);
#else
    const void *source = address;
    const size_t length = sizeof(unsigned char);
#endif
    if (fd < 0 || write(fd, source, length) != (ssize_t)length) {
        return 1;
    }
    // Prepare all the mappings first. Dropping a page inside the loop
    // can cause a guest exit before the timer is due.
    char *base = mmap(NULL, batches * page_size, PROT_NONE,
        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED) {
        return 1;
    }
    for (int i = 0; i < batches; ++i) {
        void *page = base + i * page_size;
        if (mmap(page, page_size, PROT_READ | PROT_EXEC,
                MAP_FIXED | MAP_PRIVATE, fd, 0) == MAP_FAILED) {
            return 1;
        }
    }
    if (madvise(base, batches * page_size, MADV_DONTNEED)) {
        return 1;
    }

    for (int i = 0; i < batches; ++i) {
        void *page = base + i * page_size;
#ifdef COLD_TABLE
        __asm__ volatile("call *(%0)" : : "r"(page) : "memory");
#else
        ((function)page)();
#endif
        for (int j = 0; j < spins; ++j) {
            __asm__ volatile("nop");
        }
    }
    puts("completed cold calls");
    return 0;
}
