#pragma once

#include <immintrin.h>

/* Each horizontal add works on two independent 128-bit halves. Put the
   middle groups back in pixel order before packing the result. */
#define EVDI_AVX2 __attribute__((target("avx2")))
static inline EVDI_AVX2 __m256i pixel_order(__m256i v) {
    return _mm256_permute4x64_epi64(v, _MM_SHUFFLE(3, 1, 2, 0));
}

static inline EVDI_AVX2 __m128i luma16(__m256i left, __m256i right) {
    /* B,G,R,G splits the green weight of 157 into 78 + 79. Both pair
       sums fit in signed 16 bits, so maddubs never saturates. */
    const __m256i weights = _mm256_set1_epi32(16 | (78 << 8) | (47 << 16) | (79 << 24));
    __m256i y = _mm256_hadd_epi16(_mm256_maddubs_epi16(left, weights),
                                  _mm256_maddubs_epi16(right, weights));
    y = _mm256_add_epi16(y, _mm256_set1_epi16(128 + 16 * 256));
    y = pixel_order(_mm256_srli_epi16(y, 8));
    return _mm_packus_epi16(_mm256_castsi256_si128(y), _mm256_extracti128_si256(y, 1));
}

/* Average two channels per pixel over each 2x2 block. The largest sum
   is 1020, so the low channel cannot carry into the high one. */
static inline EVDI_AVX2 __m256i block_means(__m256i a, __m256i b, __m256i c, __m256i d) {
    const __m256i mask = _mm256_set1_epi16(255);
    __m256i left = _mm256_add_epi16(_mm256_and_si256(a, mask), _mm256_and_si256(c, mask));
    __m256i right = _mm256_add_epi16(_mm256_and_si256(b, mask), _mm256_and_si256(d, mask));
    return _mm256_srli_epi16(_mm256_hadd_epi32(left, right), 2);
}

static inline EVDI_AVX2 __m256i chroma8(__m256i br, __m256i gg, int b, int g, int r) {
    __m256i weights = _mm256_set1_epi32((uint16_t)b | ((uint32_t)r << 16));
    __m256i sum = _mm256_add_epi32(_mm256_madd_epi16(br, weights),
                                   _mm256_madd_epi16(gg, _mm256_set1_epi32((uint16_t)g)));
    /* Both components are in [16, 240] after rounding and adding 128. */
    return _mm256_srli_epi32(_mm256_add_epi32(sum, _mm256_set1_epi32(128 + 128 * 256)), 8);
}

static EVDI_AVX2 void convert_rows_avx2(const unsigned char *row0, const unsigned char *row1,
                                        unsigned char *yo0, unsigned char *yo1, unsigned char *uv,
                                        int w, int or_, int og, int ob,
                                        unsigned char *ref0, unsigned char *ref1) {
    __m256i channels = _mm256_set1_epi32(ob | (og << 8) | (or_ << 16) | (og << 24));
    __m256i offsets = _mm256_setr_epi32(0, 0x04040404, 0x08080808, 0x0c0c0c0c,
                                        0, 0x04040404, 0x08080808, 0x0c0c0c0c);
    __m256i bgrg = _mm256_add_epi8(channels, offsets);
    for (int x = 0; x < w; x += 16) {
        size_t i = (size_t)x * 4;
        __m256i a = _mm256_loadu_si256((const __m256i *)(row0 + i));
        __m256i b = _mm256_loadu_si256((const __m256i *)(row0 + i + 32));
        __m256i c = _mm256_loadu_si256((const __m256i *)(row1 + i));
        __m256i d = _mm256_loadu_si256((const __m256i *)(row1 + i + 32));

        /* Save the original bytes without fetching the old reference into cache. */
        _mm256_stream_si256((__m256i *)(ref0 + i), a);
        _mm256_stream_si256((__m256i *)(ref0 + i + 32), b);
        _mm256_stream_si256((__m256i *)(ref1 + i), c);
        _mm256_stream_si256((__m256i *)(ref1 + i + 32), d);

        a = _mm256_shuffle_epi8(a, bgrg);
        b = _mm256_shuffle_epi8(b, bgrg);
        c = _mm256_shuffle_epi8(c, bgrg);
        d = _mm256_shuffle_epi8(d, bgrg);
        _mm_storeu_si128((__m128i *)(yo0 + x), luma16(a, b));
        _mm_storeu_si128((__m128i *)(yo1 + x), luma16(c, d));

        __m256i br = block_means(a, b, c, d);
        __m256i gg = block_means(_mm256_srli_epi16(a, 8), _mm256_srli_epi16(b, 8),
                                 _mm256_srli_epi16(c, 8), _mm256_srli_epi16(d, 8));
        __m256i cb = chroma8(br, gg, 112, -87, -25);
        __m256i cr = chroma8(br, gg, -10, -102, 112);
        __m256i pairs = pixel_order(_mm256_or_si256(cb, _mm256_slli_epi32(cr, 8)));
        __m128i packed = _mm_packus_epi32(_mm256_castsi256_si128(pairs),
                                          _mm256_extracti128_si256(pairs, 1));
        _mm_storeu_si128((__m128i *)(uv + x), packed);
    }
}
#undef EVDI_AVX2
