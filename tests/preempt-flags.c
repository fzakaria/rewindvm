// A second thread can run only if the monitor interrupts the polling loop.
// Check TF on every iteration, including the last ones before a handoff.
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <sys/syscall.h>

enum { trap_flag = 1 << 8, odd = 1 };
static atomic_int ready;
static atomic_int done;

static void *partner(void *arg)
{
    // The main thread may have lost the CPU before entering the loop.
    while (!atomic_load(&ready)) {
    }
    atomic_store(&done, 1);
    return arg;
}

int main(void)
{
    // Check that a monitor step never reaches the program's saved flags.
    pthread_t thread;
    if (pthread_create(&thread, NULL, partner, NULL)) {
        return 1;
    }

    unsigned long seen = 0;
    unsigned long spins = 0;
    atomic_store(&ready, 1);
    while (!atomic_load(&done)) {
        unsigned long flags;
        __asm__ volatile("pushfq; popq %0" : "=r"(flags) : : "memory");
        seen |= flags;
#ifdef PROBE_SYSCALL
        // A syscall also exposes RFLAGS through the saved copy in R11.
        unsigned long saved;
        unsigned long pid = SYS_getpid;
        __asm__ volatile("syscall; mov %%r11, %0"
                         : "=r"(saved), "+a"(pid)
                         :
                         : "rcx", "r11", "memory", "cc");
        seen |= saved;
#else
        // Alternate between the taken and fallthrough breakpoints.
        if (spins & odd) {
            __asm__ volatile("nop");
        }
#endif
        ++spins;
    }

    pthread_join(thread, NULL);
    if (seen & trap_flag) {
        puts("TF leaked");
        return 1;
    }
    printf("TF clear %lu\n", spins);
    return 0;
}
