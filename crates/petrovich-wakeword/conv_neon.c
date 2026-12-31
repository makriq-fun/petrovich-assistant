// ARMv7: четыре соседние позиции используют одни и те же восемь весов.
// Порядок сложения по входным каналам совпадает с обычной свёрткой.
#include <arm_neon.h>
#include <stddef.h>

void petrovich_accumulate(float *restrict dst, const float *src, const float *weights,
                          size_t count, size_t in, size_t out) {
    for (; count >= 4; count -= 4, dst += 4 * out, src += 4 * in) {
        for (size_t j = 0; j < out; j += 8) {
            float32x4_t lo[4], hi[4];
            for (int k = 0; k < 4; k++) {
                lo[k] = vld1q_f32(dst + k * out + j);
                hi[k] = vld1q_f32(dst + k * out + j + 4);
            }
            for (size_t i = 0; i < in; i++) {
                const float32x4_t a = vld1q_f32(weights + i * out + j);
                const float32x4_t b = vld1q_f32(weights + i * out + j + 4);
                for (int k = 0; k < 4; k++) {
                    const float x = src[k * in + i];
                    lo[k] = vmlaq_n_f32(lo[k], a, x);
                    hi[k] = vmlaq_n_f32(hi[k], b, x);
                }
            }
            for (int k = 0; k < 4; k++) {
                vst1q_f32(dst + k * out + j, lo[k]);
                vst1q_f32(dst + k * out + j + 4, hi[k]);
            }
        }
    }
    for (; count > 0; count--, dst += out, src += in) {
        for (size_t j = 0; j < out; j += 8) {
            float32x4_t lo = vld1q_f32(dst + j);
            float32x4_t hi = vld1q_f32(dst + j + 4);
            for (size_t i = 0; i < in; i++) {
                lo = vmlaq_n_f32(lo, vld1q_f32(weights + i * out + j), src[i]);
                hi = vmlaq_n_f32(hi, vld1q_f32(weights + i * out + j + 4), src[i]);
            }
            vst1q_f32(dst + j, lo);
            vst1q_f32(dst + j + 4, hi);
        }
    }
}
