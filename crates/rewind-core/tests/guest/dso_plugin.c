/* SPDX-License-Identifier: MIT */
/* Minimal shared library compiled twice under different paths to test DSO key isolation (#1428). */
#include <stdint.h>

static uint8_t plugin_counters[4096];

void *plugin_counter_start(void)
{
	return plugin_counters;
}
