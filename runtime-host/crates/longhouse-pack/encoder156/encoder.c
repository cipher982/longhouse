// The original pack encoder wrote recipes for frames that must hash exactly.
// Only compress the reconstructed payload. All decoding uses the current codec.
#include "zstd.h"
#if ZSTD_VERSION_NUMBER != 10506
#error wrong pack-v1 encoder
#endif

size_t lh_pack_compress_156(void *dst, size_t cap, const void *src, size_t len, int level) {
    ZSTD_CCtx *ctx = ZSTD_createCCtx();
    if (!ctx) return 0;
    size_t size = 0;
    if (!ZSTD_isError(ZSTD_CCtx_setParameter(ctx, ZSTD_c_compressionLevel, level < 0 ? -level : level)) &&
        !ZSTD_isError(ZSTD_CCtx_setParameter(ctx, ZSTD_c_checksumFlag, level > 0))) {
        size = ZSTD_compress2(ctx, dst, cap, src, len);
    }
    ZSTD_freeCCtx(ctx);
    return ZSTD_isError(size) ? 0 : size;
}
