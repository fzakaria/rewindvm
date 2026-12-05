// First writes to fresh pages fault while the monitor approaches a timer.
// A spin after each write lets the test place the fault inside the walk.
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>

enum { page_size = 4096, pages = 16384, iterations = 4096 };

int main(void)
{
    // Touch each page once, then verify that every store survived.
    volatile uint8_t *memory = mmap(NULL, pages * page_size,
        PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (memory == MAP_FAILED) {
        return 1;
    }

    for (int i = 0; i < pages; ++i) {
        memory[i * page_size] = (uint8_t)(i + 1);
        for (int j = 0; j < iterations; ++j) {
            __asm__ volatile("nop");
        }
    }
    for (int i = 0; i < pages; ++i) {
        if (memory[i * page_size] != (uint8_t)(i + 1)) {
            return 1;
        }
    }
    printf("checked %d pages\n", pages);
    return 0;
}
