/* SPDX-License-Identifier: MIT */
/*
 * Gives the sanitizer's 8-bit edge counters, or its bool flags, pages of
 * their own, so rewind-cov.c can map Rewind's coverage region over exactly
 * them. Add to the link of a program built with
 * -fsanitize-coverage=inline-8bit-counters (or inline-bool-flag):
 *
 *	-Wl,-T,rewind-cov.ld
 *
 * It only adds to the linker's default layout (INSERT), and works with GNU
 * ld and lld. The linker still defines the sections' __start_ and __stop_
 * symbols, which the compiler's start-up code passes on.
 */
SECTIONS
{
  __sancov_cntrs : ALIGN(CONSTANT(MAXPAGESIZE))
  {
    *(__sancov_cntrs)
    . = ALIGN(CONSTANT(MAXPAGESIZE));
  }
  __sancov_bools : ALIGN(CONSTANT(MAXPAGESIZE))
  {
    *(__sancov_bools)
    . = ALIGN(CONSTANT(MAXPAGESIZE));
  }
}
INSERT AFTER .data;
