/*
 * Copyright 2026 The closure-rs Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

/* memcpy, memmove, memset, memcmp and bcmp for x86-64 (see lib.rs). They use SSE2, which every
 * x86-64 processor has.
 *
 * Short blocks are read whole before anything is written: a first and a last part that overlap in
 * the middle cover every length of a size class without a loop. */

#include <stddef.h>
#include <stdint.h>

typedef uint8_t v16 __attribute__((vector_size(16)));
typedef uint8_t v16u __attribute__((vector_size(16), aligned(1), may_alias));
typedef uint8_t v16a __attribute__((vector_size(16), aligned(16), may_alias));
typedef uint64_t u64u __attribute__((aligned(1), may_alias));
typedef uint32_t u32u __attribute__((aligned(1), may_alias));
typedef uint16_t u16u __attribute__((aligned(1), may_alias));

#define LOAD(type, p) (*(const type *)(p))
#define STORE(type, p, value) (*(type *)(p) = (value))

/* From this length on, the processor's own copy and fill instructions are at least as fast. */
#define REP_MOVSB_MIN 4096
#define REP_STOSB_MIN 2048

void *closure_memmove(void *dst, const void *src, size_t n) {
  uint8_t *d = dst;
  const uint8_t *s = src;
  if (n <= 16) {
    if (n >= 8) {
      uint64_t first = LOAD(u64u, s), last = LOAD(u64u, s + n - 8);
      STORE(u64u, d, first);
      STORE(u64u, d + n - 8, last);
    } else if (n >= 4) {
      uint32_t first = LOAD(u32u, s), last = LOAD(u32u, s + n - 4);
      STORE(u32u, d, first);
      STORE(u32u, d + n - 4, last);
    } else if (n >= 2) {
      uint16_t first = LOAD(u16u, s), last = LOAD(u16u, s + n - 2);
      STORE(u16u, d, first);
      STORE(u16u, d + n - 2, last);
    } else if (n == 1) {
      *d = *s;
    }
    return dst;
  }
  if (n <= 32) {
    v16 first = LOAD(v16u, s), last = LOAD(v16u, s + n - 16);
    STORE(v16u, d, first);
    STORE(v16u, d + n - 16, last);
    return dst;
  }
  if (n <= 64) {
    v16 a = LOAD(v16u, s), b = LOAD(v16u, s + 16);
    v16 y = LOAD(v16u, s + n - 32), z = LOAD(v16u, s + n - 16);
    STORE(v16u, d, a);
    STORE(v16u, d + 16, b);
    STORE(v16u, d + n - 32, y);
    STORE(v16u, d + n - 16, z);
    return dst;
  }
  /* The first and the last 64 bytes. Of longer blocks, too, they are read before any write and
   * written last, so that the loops may stop within them. */
  v16 a = LOAD(v16u, s), b = LOAD(v16u, s + 16), c = LOAD(v16u, s + 32), e = LOAD(v16u, s + 48);
  v16 w = LOAD(v16u, s + n - 64), x = LOAD(v16u, s + n - 48);
  v16 y = LOAD(v16u, s + n - 32), z = LOAD(v16u, s + n - 16);
  if (n > 128) {
    size_t ahead = (uintptr_t)d - (uintptr_t)s, behind = (uintptr_t)s - (uintptr_t)d;
    if (ahead >= n) {
      /* No byte is written before it is read when going forward. */
      size_t skip = 64 - ((uintptr_t)d & 63);
      uint8_t *to = d + skip;
      const uint8_t *from = s + skip;
      if (n >= REP_MOVSB_MIN && behind >= n) {
        size_t count = n - skip;
        __asm__ volatile("rep movsb" : "+D"(to), "+S"(from), "+c"(count) : : "memory");
      } else {
        for (uint8_t *end = d + n - 64; to < end; to += 64, from += 64) {
          v16 f = LOAD(v16u, from), g = LOAD(v16u, from + 16);
          v16 h = LOAD(v16u, from + 32), i = LOAD(v16u, from + 48);
          STORE(v16a, to, f);
          STORE(v16a, to + 16, g);
          STORE(v16a, to + 32, h);
          STORE(v16a, to + 48, i);
        }
      }
    } else {
      /* The block moves up by less than its length: from its end. */
      uint8_t *to = (uint8_t *)((uintptr_t)(d + n) & ~(uintptr_t)15);
      const uint8_t *from = s + (to - d);
      for (uint8_t *end = d + 64; to > end; to -= 64, from -= 64) {
        v16 f = LOAD(v16u, from - 16), g = LOAD(v16u, from - 32);
        v16 h = LOAD(v16u, from - 48), i = LOAD(v16u, from - 64);
        STORE(v16a, to - 16, f);
        STORE(v16a, to - 32, g);
        STORE(v16a, to - 48, h);
        STORE(v16a, to - 64, i);
      }
    }
  }
  STORE(v16u, d, a);
  STORE(v16u, d + 16, b);
  STORE(v16u, d + 32, c);
  STORE(v16u, d + 48, e);
  STORE(v16u, d + n - 64, w);
  STORE(v16u, d + n - 48, x);
  STORE(v16u, d + n - 32, y);
  STORE(v16u, d + n - 16, z);
  return dst;
}

void *closure_memset(void *dst, int value, size_t n) {
  uint8_t *d = dst;
  uint64_t v = 0x0101010101010101u * (uint64_t)(uint8_t)value;
  if (n <= 16) {
    if (n >= 8) {
      STORE(u64u, d, v);
      STORE(u64u, d + n - 8, v);
    } else if (n >= 4) {
      STORE(u32u, d, (uint32_t)v);
      STORE(u32u, d + n - 4, (uint32_t)v);
    } else if (n >= 2) {
      STORE(u16u, d, (uint16_t)v);
      STORE(u16u, d + n - 2, (uint16_t)v);
    } else if (n == 1) {
      *d = (uint8_t)v;
    }
    return dst;
  }
  v16 fill = (v16)(uint64_t __attribute__((vector_size(16)))){v, v};
  STORE(v16u, d, fill);
  STORE(v16u, d + n - 16, fill);
  if (n <= 32) {
    return dst;
  }
  uint8_t *to = (uint8_t *)(((uintptr_t)d + 16) & ~(uintptr_t)15);
  if (n >= REP_STOSB_MIN) {
    size_t count = (size_t)(d + n - to);
    __asm__ volatile("rep stosb" : "+D"(to), "+c"(count) : "a"(value) : "memory");
    return dst;
  }
  for (uint8_t *end = d + n - 16; to < end; to += 16) {
    STORE(v16a, to, fill);
  }
  return dst;
}

/* The order of two different numbers by their bytes in memory. */
static int order(uint64_t a, uint64_t b) {
  return __builtin_bswap64(a) < __builtin_bswap64(b) ? -1 : 1;
}

int closure_memcmp(const void *left, const void *right, size_t n) {
  const uint8_t *l = left, *r = right;
  if (n >= 16) {
    size_t last = n - 16;
    for (size_t i = 0;; i = i + 16 < last ? i + 16 : last) {
      typedef char v16c __attribute__((vector_size(16)));
      v16c same = (v16c)(LOAD(v16u, l + i) == LOAD(v16u, r + i));
      unsigned different = (unsigned)__builtin_ia32_pmovmskb128(same) ^ 0xffff;
      if (different != 0) {
        i += (unsigned)__builtin_ctz(different);
        return l[i] - r[i];
      }
      if (i == last) {
        return 0;
      }
    }
  }
  if (n >= 8) {
    uint64_t a = LOAD(u64u, l), b = LOAD(u64u, r);
    if (a == b) {
      a = LOAD(u64u, l + n - 8);
      b = LOAD(u64u, r + n - 8);
    }
    return a == b ? 0 : order(a, b);
  }
  if (n >= 4) {
    uint64_t a = LOAD(u32u, l) | (uint64_t)LOAD(u32u, l + n - 4) << 32;
    uint64_t b = LOAD(u32u, r) | (uint64_t)LOAD(u32u, r + n - 4) << 32;
    return a == b ? 0 : order(a, b);
  }
  for (size_t i = 0; i < n; i++) {
    if (l[i] != r[i]) {
      return l[i] - r[i];
    }
  }
  return 0;
}

void *memcpy(void *restrict, const void *restrict, size_t) __attribute__((alias("closure_memmove")));
void *memmove(void *, const void *, size_t) __attribute__((alias("closure_memmove")));
void *memset(void *, int, size_t) __attribute__((alias("closure_memset")));
int memcmp(const void *, const void *, size_t) __attribute__((alias("closure_memcmp")));
int bcmp(const void *, const void *, size_t) __attribute__((alias("closure_memcmp")));
