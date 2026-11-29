/* SPDX-License-Identifier: MIT */
/*
 * Gives the sanitizer's 8-bit edge counters pages of their own, so
 * rewind-cov.c can map Rewind's coverage region over exactly them. Add to
 * the link of a program built with -fsanitize-coverage=inline-8bit-counters:
 *
 *	-Wl,-T,rewind-cov.ld
 *
 * It only adds to the linker's default layout (INSERT), and works with GNU
 * ld and lld. The linker still defines __start___sancov_cntrs and
 * __stop___sancov_cntrs, which the compiler's start-up code passes on.
 */
SECTIONS
{
  __sancov_cntrs : ALIGN(CONSTANT(MAXPAGESIZE))
  {
    *(__sancov_cntrs)
    . = ALIGN(CONSTANT(MAXPAGESIZE));
  }
}
INSERT AFTER .data;
