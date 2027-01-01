// Native Metal CRT benchmark. Build and run via measure-crt-memory.sh.
// Each process uses one chain with the preset's own defaults. Only the
// CRT runs. Take the baseline after allocating the source, target and
// readback buffer, and keep all three live through the final measurement.
#import "LibrashaderBridge.h"
#import <CommonCrypto/CommonDigest.h>
#import <MetalKit/MetalKit.h>

static int fail(NSString *operation, NSError *error) {
    fprintf(stderr, "%s: %s\n", operation.UTF8String,
            error ? error.localizedDescription.UTF8String : "unavailable");
    return 1;
}

static int measure(NSString *library, NSString *input, NSString *preset) {
    NSError *error = nil;
    if (![LRShaderChain loadLibrary:library error:&error]) return fail(@"Load library", error);
    id<MTLDevice> device = MTLCreateSystemDefaultDevice();
    if (!device) return fail(@"Metal device", nil);
    id<MTLCommandQueue> queue = [device newCommandQueue];
    if (!queue) return fail(@"Command queue", nil);

    MTKTextureLoader *loader = [[MTKTextureLoader alloc] initWithDevice:device];
    NSDictionary *options = @{
        MTKTextureLoaderOptionSRGB: @NO,
        MTKTextureLoaderOptionOrigin: MTKTextureLoaderOriginTopLeft,
        MTKTextureLoaderOptionTextureUsage: @(MTLTextureUsageShaderRead),
        MTKTextureLoaderOptionTextureStorageMode: @(MTLStorageModePrivate),
    };
    __attribute__((objc_precise_lifetime)) id<MTLTexture> source =
        [loader newTextureWithContentsOfURL:[NSURL fileURLWithPath:input] options:options error:&error];
    if (!source) return fail(@"Load test pattern", error);
    if (source.width != 640 || source.height != 480) return fail(@"640 × 480 test pattern", nil);

    const NSUInteger width = 3840, height = 2880, bytes = width * height * 4;
    MTLTextureDescriptor *desc =
        [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                          width:width height:height mipmapped:NO];
    desc.storageMode = MTLStorageModePrivate;
    desc.usage = MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead | MTLTextureUsageShaderWrite;
    __attribute__((objc_precise_lifetime)) id<MTLTexture> output = [device newTextureWithDescriptor:desc];
    __attribute__((objc_precise_lifetime)) id<MTLBuffer> readback =
        [device newBufferWithLength:bytes options:MTLResourceStorageModeShared];
    if (!output || !readback) return fail(@"Output and readback", nil);

    NSUInteger before = device.currentAllocatedSize;
    __attribute__((objc_precise_lifetime)) LRShaderChain *chain =
        [[LRShaderChain alloc] initWithPresetPath:preset commandQueue:queue error:&error];
    if (!chain) return fail(preset.lastPathComponent, error);

    CC_SHA256_CTX hash;
    CC_SHA256_Init(&hash);
    MTLViewport viewport = {0, 0, width, height, 0, 1};
    for (NSUInteger frame = 1; frame <= 12; ++frame) {
        @autoreleasepool {
            id<MTLCommandBuffer> cmd = [queue commandBuffer];
            if (!cmd) return fail(@"Command buffer", nil);
            if (![chain renderInputTexture:source outputTexture:output viewport:viewport
                                frameCount:frame commandBuffer:cmd error:&error]) {
                return fail(@"Render frame", error);
            }
            id<MTLBlitCommandEncoder> blit = [cmd blitCommandEncoder];
            if (!blit) return fail(@"Readback encoder", nil);
            [blit copyFromTexture:output sourceSlice:0 sourceLevel:0
                     sourceOrigin:MTLOriginMake(0, 0, 0) sourceSize:MTLSizeMake(width, height, 1)
                         toBuffer:readback destinationOffset:0
           destinationBytesPerRow:width * 4 destinationBytesPerImage:bytes];
            [blit endEncoding];
            [cmd commit];
            [cmd waitUntilCompleted];
            if (cmd.status != MTLCommandBufferStatusCompleted) return fail(@"GPU execution", cmd.error);
            CC_SHA256_Update(&hash, readback.contents, (CC_LONG)bytes);
        }
    }
    // Snapshot of live Metal allocations after all submitted work completes.
    // Driver residency, transient peaks and allocation traffic may differ.
    NSUInteger after = device.currentAllocatedSize;
    NSInteger delta = (NSInteger)after - (NSInteger)before;
    printf("%s\t%s\t%lu\t%lu\t%ld\t%.2f\t",
           preset.lastPathComponent.stringByDeletingPathExtension.UTF8String,
           device.name.UTF8String, before, after, delta, delta / 1048576.0);
    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
    CC_SHA256_Final(digest, &hash);
    for (NSUInteger i = 0; i < sizeof digest; ++i) printf("%02x", digest[i]);
    putchar('\n');
    return 0;
}

int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc != 4) return 2;
        return measure(@(argv[1]), @(argv[2]), @(argv[3]));
    }
}
