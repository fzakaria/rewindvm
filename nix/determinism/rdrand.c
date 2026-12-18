/* Draws a hardware random number with rdrand, without asking CPUID
 * first, sleeps 200 times, then prints the number. Nothing in the run's
 * inputs decides the number where the CPU runs the instruction, as AMD's
 * do; where the CPU faults it, as KVM on Intel makes it when CPUID hides
 * rdrand, the program dies of SIGILL. The program prints all 64 bits, so
 * that two runs print the same line about once in 2^64 draws: a number
 * cut down to 0 to 999 came out equal in a recording and its replay, and
 * checks.determinism-sources failed for it. */
#include <immintrin.h>
#include <stdio.h>
#include <unistd.h>

int main(void)
{
  unsigned long long v = 0;
  _rdrand64_step(&v);
  for (int i = 0; i < 200; i++) {
    usleep(1000);
  }
  printf("number %llu\n", v);
  return 0;
}
