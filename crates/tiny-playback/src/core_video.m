// CoreVideo owns all pixel storage. This bridge is used on one render thread.
#import <Foundation/Foundation.h>
#include <libavutil/frame.h>
#include <libswscale/swscale.h>
#import <CoreVideo/CoreVideo.h>
#import <VideoToolbox/VideoToolbox.h>

typedef struct {
    VTPixelTransferSessionRef session;
    CVPixelBufferPoolRef pool;
    struct SwsContext *upload;
    OSType format;
    uint32_t width;
    uint32_t height;
} TinyTransfer;

bool tiny_has_surface(CVPixelBufferRef buffer) {
    return CVPixelBufferGetIOSurface(buffer) != NULL;
}

void tiny_transfer_destroy(TinyTransfer *transfer) {
    if (!transfer) return;
    if (transfer->session) {
        VTPixelTransferSessionInvalidate(transfer->session);
        CFRelease(transfer->session);
    }
    if (transfer->pool) CVPixelBufferPoolRelease(transfer->pool);
    sws_freeContext(transfer->upload);
    free(transfer);
}

static OSStatus prepare(TinyTransfer **state, uint32_t width, uint32_t height, OSType format) {
    if (!*state) {
        TinyTransfer *next = calloc(1, sizeof(TinyTransfer));
        if (!next) return kCVReturnAllocationFailed;
        OSStatus result = VTPixelTransferSessionCreate(NULL, &next->session);
        if (!result) {
            // Only the SDR compatibility path uses this transfer session.
            result = VTSessionSetProperty(next->session,
                kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_601_4);
        }
        if (result) {
            tiny_transfer_destroy(next);
            return result;
        }
        *state = next;
    }
    TinyTransfer *transfer = *state;
    if (transfer->pool && transfer->width == width && transfer->height == height && transfer->format == format) return 0;
    NSDictionary *attrs = @{
        (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey:
            @(format),
        (__bridge NSString *)kCVPixelBufferWidthKey: @(width),
        (__bridge NSString *)kCVPixelBufferHeightKey: @(height),
        (__bridge NSString *)kCVPixelBufferMetalCompatibilityKey: @YES,
        (__bridge NSString *)kCVPixelBufferIOSurfacePropertiesKey: @{},
    };
    CVPixelBufferPoolRef pool = NULL;
    CVReturn result = CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attrs, &pool);
    if (result) return result;
    if (transfer->pool) CVPixelBufferPoolRelease(transfer->pool);
    transfer->pool = pool;
    transfer->format = format;
    transfer->width = width;
    transfer->height = height;
    return 0;
}

// The decoder can still own the source as a reference picture. Supply a missing
// matrix on a separate view of its IOSurface without changing its attachments.
static OSStatus transfer_image(VTPixelTransferSessionRef session, CVPixelBufferRef source,
                               int matrix, CVPixelBufferRef destination) {
    CFStringRef key = kCVImageBufferYCbCrMatrixKey;
    if (@available(macOS 12.0, *)) {
        if (CVBufferHasAttachment(source, key)) {
            return VTPixelTransferSessionTransferImage(session, source, destination);
        }
    }
    IOSurfaceRef surface = CVPixelBufferGetIOSurface(source);
    if (!surface) return kCVReturnInvalidPixelBufferAttributes;
    CVPixelBufferRef view = NULL;
    CVReturn status = CVPixelBufferCreateWithIOSurface(NULL, surface, NULL, &view);
    if (status) return status;
    CVBufferPropagateAttachments(source, view);
    CFStringRef value = CVYCbCrMatrixGetStringForIntegerCodePoint(matrix);
    CVBufferSetAttachment(view, key, value ?: kCVImageBufferYCbCrMatrix_ITU_R_601_4,
                          kCVAttachmentMode_ShouldPropagate);
    OSStatus result = VTPixelTransferSessionTransferImage(session, view, destination);
    CVPixelBufferRelease(view);
    return result;
}

// On success ownership of one pool reference passes to the caller.
OSStatus tiny_transfer_image(TinyTransfer **state, CVPixelBufferRef source, int matrix,
                              uint32_t width, uint32_t height, CVPixelBufferRef *output) {
    @autoreleasepool {
        OSStatus status = prepare(state, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        if (status) return status;
        CVPixelBufferRef dst = NULL;
        status = CVPixelBufferPoolCreatePixelBuffer(NULL, (*state)->pool, &dst);
        if (status) return status;
        status = transfer_image((*state)->session, source, matrix, dst);
        if (!status && (CVPixelBufferGetPixelFormatType(dst) != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            || CVPixelBufferGetPlaneCount(dst) != 2 || !CVPixelBufferGetIOSurface(dst)
            || CVPixelBufferGetWidth(dst) != width || CVPixelBufferGetHeight(dst) != height)) {
            status = kCVReturnInvalidPixelBufferAttributes;
        }
        if (status) {
            CVPixelBufferRelease(dst);
            return status;
        }
        *output = dst;
        return 0;
    }
}

// Software HDR fallback. Only this path writes through a CPU mapping. Preserve
// the input matrix and range, interleave the planes and left-align 10-bit codes.
OSStatus tiny_upload_hdr(TinyTransfer **state, const AVFrame *source,
                         CVPixelBufferRef *output) {
    @autoreleasepool {
        int width = source->width, height = source->height;
        if (width <= 0 || height <= 0) return kCVReturnInvalidSize;
        OSType format = source->color_range == AVCOL_RANGE_JPEG
            ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
            : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        OSStatus result = prepare(state, width, height, format);
        if (result) return result;
        TinyTransfer *transfer = *state;
        transfer->upload = sws_getCachedContext(transfer->upload, width, height, source->format,
            width, height, AV_PIX_FMT_P010LE, SWS_BILINEAR, NULL, NULL, NULL);
        if (!transfer->upload) return kCVReturnInvalidPixelFormat;
        CVPixelBufferRef dst = NULL;
        result = CVPixelBufferPoolCreatePixelBuffer(NULL, transfer->pool, &dst);
        if (result) return result;
        result = CVPixelBufferLockBaseAddress(dst, 0);
        if (!result) {
            uint8_t *data[4] = {CVPixelBufferGetBaseAddressOfPlane(dst,0),
                                CVPixelBufferGetBaseAddressOfPlane(dst,1)};
            int lines[4] = {(int)CVPixelBufferGetBytesPerRowOfPlane(dst,0),
                            (int)CVPixelBufferGetBytesPerRowOfPlane(dst,1)};
            if (!data[0] || !data[1] || sws_scale(transfer->upload,
                (const uint8_t *const *)source->data, source->linesize,
                0, height, data, lines) != height) result = kCVReturnError;
            CVReturn unlocked = CVPixelBufferUnlockBaseAddress(dst, 0);
            if (!result) result = unlocked;
        }
        if (result) CVPixelBufferRelease(dst);
        else *output = dst;
        return result;
    }
}
