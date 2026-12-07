// SPDX-FileCopyrightText: 2026 Lucas van Schouwen
// SPDX-License-Identifier: Apache-2.0
// Tiny assertion helpers for the reference slave's host tests (ESP-free, run under ASan and UBSan).
#pragma once

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int g_fail;
static int g_checks;

#define CHECK(cond)                                                                                                    \
	do {                                                                                                           \
		g_checks++;                                                                                            \
		if (!(cond)) {                                                                                         \
			g_fail++;                                                                                      \
			fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__, #cond);                       \
		}                                                                                                      \
	} while (0)

#define CHECK_STR(got, want)                                                                                           \
	do {                                                                                                           \
		g_checks++;                                                                                            \
		if (strcmp((got), (want)) != 0) {                                                                      \
			g_fail++;                                                                                      \
			fprintf(stderr, "%s:%d: got  \"%s\"\n%s:%d: want \"%s\"\n", __FILE__, __LINE__, (got), __FILE__, \
				__LINE__, (want));                                                                     \
		}                                                                                                      \
	} while (0)

#define CHECK_INT(got, want)                                                                                           \
	do {                                                                                                           \
		long long g_ = (long long)(got), w_ = (long long)(want);                                               \
		g_checks++;                                                                                            \
		if (g_ != w_) {                                                                                        \
			g_fail++;                                                                                      \
			fprintf(stderr, "%s:%d: %s = %lld, want %lld\n", __FILE__, __LINE__, #got, g_, w_);            \
		}                                                                                                      \
	} while (0)

static inline int hex_nibble(char c)
{
	if (c >= '0' && c <= '9') {
		return c - '0';
	}
	if (c >= 'a' && c <= 'f') {
		return c - 'a' + 10;
	}
	return -1;
}

// Hex text to bytes; returns the byte count or -1 on a bad digit or an odd length. "-" and "" are zero bytes.
static inline int unhex(char const *s, unsigned char *out, size_t cap)
{
	size_t n = strlen(s);
	if (n == 1 && s[0] == '-') {
		return 0;
	}
	if (n % 2 || n / 2 > cap) {
		return -1;
	}
	for (size_t i = 0; i < n / 2; i++) {
		int const hi = hex_nibble(s[2 * i]), lo = hex_nibble(s[2 * i + 1]);
		if (hi < 0 || lo < 0) {
			return -1;
		}
		out[i] = (unsigned char)(hi << 4 | lo);
	}
	return (int)(n / 2);
}

static inline void tohex(unsigned char const *b, size_t n, char *out)
{
	for (size_t i = 0; i < n; i++) {
		sprintf(out + 2 * i, "%02x", b[i]);
	}
	out[2 * n] = '\0';
}

// Splits a vector line on the literal " | " into at most max fields (the last takes the rest); returns the count.
// Empty fields are kept (the field is a view into line, which is modified).
static inline int split_fields(char *line, char **f, int max)
{
	int n = 0;
	f[n++] = line;
	char *p;
	while (n < max && (p = strstr(f[n - 1], " | ")) != NULL) {
		*p = '\0';
		f[n++] = p + 3;
	}
	return n;
}

static inline void chomp(char *s)
{
	size_t n = strlen(s);
	while (n && (s[n - 1] == '\n' || s[n - 1] == '\r')) {
		s[--n] = '\0';
	}
}
