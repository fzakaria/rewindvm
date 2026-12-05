// Recover from deliberate invalid instructions by skipping the ud2.
#define _GNU_SOURCE
#include <signal.h>
#include <stdio.h>
#include <ucontext.h>

enum { signals = 2, iterations = 50000000, ud2_size = 2 };
static volatile sig_atomic_t seen;

static void skip(int sig, siginfo_t *info, void *context)
{
    ucontext_t *uc = context;
    uc->uc_mcontext.gregs[REG_RIP] += ud2_size;
    ++seen;
}

int main(void)
{
    // Force the monitor to follow a signal frame, then a sigreturn.
    struct sigaction action = { .sa_sigaction = skip, .sa_flags = SA_SIGINFO };
    if (sigaction(SIGILL, &action, NULL)) {
        return 1;
    }
    for (int i = 0; i < signals; ++i) {
        __asm__ volatile("ud2");
        for (int j = 0; j < iterations; ++j) {
            __asm__ volatile("nop");
        }
    }

    printf("handled %d signals\n", seen);
    return seen != signals;
}
