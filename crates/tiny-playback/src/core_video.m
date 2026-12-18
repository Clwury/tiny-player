// CoreVideo owns all pixel storage. This bridge is used on one render thread.
#import <Foundation/Foundation.h>
#import <CoreVideo/CoreVideo.h>
#import <VideoToolbox/VideoToolbox.h>

typedef struct {
    VTPixelTransferSessionRef session;
    CVPixelBufferPoolRef pool;
    uint32_t width;
    uint32_t height;
} TinyTransfer;

void tiny_transfer_destroy(TinyTransfer *transfer) {
    if (!transfer) return;
    if (transfer->session) {
        VTPixelTransferSessionInvalidate(transfer->session);
        CFRelease(transfer->session);
    }
    if (transfer->pool) CVPixelBufferPoolRelease(transfer->pool);
    free(transfer);
}

static OSStatus prepare(TinyTransfer **state, uint32_t width, uint32_t height) {
    if (!*state) {
        TinyTransfer *next = calloc(1, sizeof(TinyTransfer));
        if (!next) return kCVReturnAllocationFailed;
        OSStatus result = VTPixelTransferSessionCreate(NULL, &next->session);
        if (!result) {
            // GPUI 0.3's surface shader assumes full range and a BT.601 matrix.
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
    if (transfer->pool && transfer->width == width && transfer->height == height) return 0;
    NSDictionary *attrs = @{
        (__bridge NSString *)kCVPixelBufferPixelFormatTypeKey:
            @(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange),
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
        OSStatus status = prepare(state, width, height);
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
