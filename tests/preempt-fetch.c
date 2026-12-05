// Execute the same loop at fresh addresses. The final two-byte nop
// straddles a page boundary and faults in the next copy of the loop.
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/mman.h>
#include <unistd.h>

// A 16,384-branch walk must cross at least one page.
#define PAGE_BYTES 4096
#define ITERATIONS 12000
#define OPERAND_SIZE_PREFIX 0x66
#define STRINGIFY_VALUE(x) #x
#define STRINGIFY(x) STRINGIFY_VALUE(x)
enum { pages = 6144 };
extern const char loop_page[];

__asm__(
    ".pushsection .rodata\n"
    ".balign " STRINGIFY(PAGE_BYTES) "\n"
    "loop_page:\n"
    "nop\n"
    "mov $" STRINGIFY(ITERATIONS) ", %ecx\n"
    "1: dec %ecx\n"
    "jnz 1b\n"
    "dec %edi\n"
    "jnz 2f\n"
    "ret\n"
    "2: jmp 3f\n"
    ".org loop_page + " STRINGIFY(PAGE_BYTES) " - 1\n"
    "3: .byte " STRINGIFY(OPERAND_SIZE_PREFIX) "\n"
    ".popsection\n");

int main(void)
{
    // Each mapping starts at offset zero so Linux cannot fault in the
    // next page while servicing the previous instruction fetch.
    int fd = memfd_create("loop", 0);
    if (fd < 0 || write(fd, loop_page, PAGE_BYTES) != PAGE_BYTES) {
        return 1;
    }

    char *base = mmap(NULL, pages * PAGE_BYTES, PROT_NONE,
        MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (base == MAP_FAILED) {
        return 1;
    }
    for (int i = 0; i < pages; ++i) {
        if (mmap(base + i * PAGE_BYTES, PAGE_BYTES, PROT_READ | PROT_EXEC,
                MAP_PRIVATE | MAP_FIXED, fd, 0) == MAP_FAILED) {
            return 1;
        }
    }

    ((void (*)(int))base)(pages);
    puts("crossed all instruction pages");
    return 0;
}
