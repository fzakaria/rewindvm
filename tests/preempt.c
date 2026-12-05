// Two runnable threads on one vCPU can pass the turn only if the monitor
// interrupts the one spinning in user space. Print each spin count so a
// replay that interrupts at another iteration changes the trace.
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>

#ifndef PREEMPT_ROUNDS
#define PREEMPT_ROUNDS 3
#endif
enum { rounds = PREEMPT_ROUNDS };
static atomic_int turn;
static unsigned long spins[rounds];

static void *partner(void *arg)
{
    // Wait for the main thread before handing each turn back.
    for (int i = 0; i < rounds; ++i) {
        while (!atomic_load(&turn)) {
        }
        atomic_store(&turn, 0);
    }
    return arg;
}

int main(void)
{
    // Count loop iterations between handoffs without exiting to the kernel.
    pthread_t thread;
    if (pthread_create(&thread, NULL, partner, NULL)) {
        return 1;
    }

    for (int i = 0; i < rounds; ++i) {
        atomic_store(&turn, 1);
        while (atomic_load(&turn)) {
            ++spins[i];
        }
    }

    pthread_join(thread, NULL);
    for (int i = 0; i < rounds; ++i) {
        printf("%lu\n", spins[i]);
    }
    return 0;
}
