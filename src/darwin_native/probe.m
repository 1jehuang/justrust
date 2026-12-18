// Built only by probe.sh, in a disposable directory. Never print system paths,
// device identifiers, key attributes, signatures or framework error strings.
#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>
#import <Metal/Metal.h>
#import <Security/Security.h>
#import <TargetConditionals.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

#if !TARGET_OS_OSX || !defined(__arm64__)
#error Native Apple Silicon macOS only
#endif

static int fail(const char *reason) {
    puts(reason);
    return 1;
}

static int native(void) {
    char model[64] = {0};
    size_t size = sizeof(model);
    if (sysctlbyname("hw.model", model, &size, NULL, 0) ||
        (strncmp(model, "Mac", 3) && strncmp(model, "iMac", 4)))
        return fail("not-mac-hardware");
    int vmm = -1;
    size = sizeof(vmm);
    if (sysctlbyname("kern.hv_vmm_present", &vmm, &size, NULL, 0) || size != sizeof(vmm))
        return fail("vmm-unknown");
    if (vmm != 0) return fail("virtual-machine");
    NSOperatingSystemVersion v = NSProcessInfo.processInfo.operatingSystemVersion;
    if (v.majorVersion < 13) return fail("unsupported-macos");
    printf("macos=%ld.%ld.%ld arch=arm64 vmm=0\n", (long)v.majorVersion,
           (long)v.minorVersion, (long)v.patchVersion);
    return 0;
}

static int metal(void) {
    // Enumerate even headless devices. Compile MSL at runtime, not with Xcode's
    // optional offline Metal toolchain.
    id<MTLDevice> gpu = nil;
    for (id<MTLDevice> device in MTLCopyAllDevices()) {
        if ([device supportsFamily:MTLGPUFamilyApple7] && [device.name hasPrefix:@"Apple "]) {
            gpu = device;
            break;
        }
    }
    if (!gpu) return fail("no-apple-gpu");
    NSString *source = @"#include <metal_stdlib>\nusing namespace metal;\n"
        "kernel void compute(device uint *v [[buffer(0)]], uint i [[thread_position_in_grid]])"
        "{ v[i] = 7 * v[i] + i; }";
    id<MTLLibrary> lib = [gpu newLibraryWithSource:source options:nil error:NULL];
    id<MTLFunction> fn = [lib newFunctionWithName:@"compute"];
    if (!fn) return fail("metal-compiler");
    id<MTLComputePipelineState> pipeline = [gpu newComputePipelineStateWithFunction:fn error:NULL];
    const uint32_t input[] = {1, 4, 6, 20};
    // The CPU result is a borrowed pointer into the shared GPU buffer.
    __attribute__((objc_precise_lifetime)) id<MTLBuffer> data =
        [gpu newBufferWithBytes:input length:sizeof(input) options:MTLResourceStorageModeShared];
    id<MTLCommandQueue> queue = [gpu newCommandQueue];
    id<MTLCommandBuffer> command = [queue commandBuffer];
    id<MTLComputeCommandEncoder> encoder = [command computeCommandEncoder];
    if (!pipeline || !data || !encoder) return fail("compute-setup");
    [encoder setComputePipelineState:pipeline];
    [encoder setBuffer:data offset:0 atIndex:0];
    [encoder dispatchThreadgroups:MTLSizeMake(1, 1, 1) threadsPerThreadgroup:MTLSizeMake(4, 1, 1)];
    [encoder endEncoding];
    [command commit];
    [command waitUntilCompleted];
    if (command.status != MTLCommandBufferStatusCompleted || command.error)
        return fail("command-buffer");
    const uint32_t *result = data.contents;
    for (unsigned i = 0; i < 4; ++i)
        if (!result || result[i] != 7 * input[i] + i) return fail("wrong-result");
    puts("apple-gpu compute=verified");
    return 0;
}

static int enclave(void) {
    LAContext *context = [LAContext new];
    context.interactionNotAllowed = YES;
    id access = CFBridgingRelease(SecAccessControlCreateWithFlags(NULL,
        kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly, kSecAccessControlPrivateKeyUsage, NULL));
    if (!access || !context.interactionNotAllowed) return fail("access-control");
    // Neither half is a keychain item. No user-presence policy, lookup or export.
    NSDictionary *attrs = @{
        (__bridge id)kSecAttrTokenID: (__bridge id)kSecAttrTokenIDSecureEnclave,
        (__bridge id)kSecAttrKeyType: (__bridge id)kSecAttrKeyTypeECSECPrimeRandom,
        (__bridge id)kSecAttrKeySizeInBits: @256,
        (__bridge id)kSecUseAuthenticationContext: context,
        (__bridge id)kSecPublicKeyAttrs: @{(__bridge id)kSecAttrIsPermanent: @NO},
        (__bridge id)kSecPrivateKeyAttrs: @{
            (__bridge id)kSecAttrIsPermanent: @NO, (__bridge id)kSecAttrAccessControl: access
        }
    };
    SecKeyRef key = SecKeyCreateRandomKey((__bridge CFDictionaryRef)attrs, NULL);
    if (!key) return fail("generate-key");
    NSDictionary *info = CFBridgingRelease(SecKeyCopyAttributes(key));
    if (![info[(__bridge id)kSecAttrTokenID] isEqual:(__bridge id)kSecAttrTokenIDSecureEnclave]) {
        CFRelease(key);
        return fail("wrong-token");
    }
    SecKeyRef pub = SecKeyCopyPublicKey(key);
    SecKeyAlgorithm alg = kSecKeyAlgorithmECDSASignatureMessageX962SHA256;
    NSData *message = [@"probe" dataUsingEncoding:NSUTF8StringEncoding];
    NSData *altered = [@"other" dataUsingEncoding:NSUTF8StringEncoding];
    NSData *sig = CFBridgingRelease(SecKeyCreateSignature(key, alg, (__bridge CFDataRef)message, NULL));
    CFRelease(key);
    if (!pub) return fail("public-key");
    BOOL valid = sig && SecKeyVerifySignature(pub, alg, (__bridge CFDataRef)message,
                                               (__bridge CFDataRef)sig, NULL) &&
                       !SecKeyVerifySignature(pub, alg, (__bridge CFDataRef)altered,
                                              (__bridge CFDataRef)sig, NULL);
    CFRelease(pub);
    if (!sig) return fail("sign");
    if (!valid) return fail("verify");
    puts("secure-enclave p256=verified");
    return 0;
}

static BOOL roundtrip(const char *name) {
    int fd = open(name, O_RDWR | O_NOFOLLOW);
    if (fd < 0) return NO;
    char byte;
    BOOL ok = write(fd, "x", 1) == 1 && pread(fd, &byte, 1, 0) == 1 && byte == 'x';
    return close(fd) == 0 && ok;
}

static BOOL denied(int flags) {
    int fd = open("control", flags | O_NOFOLLOW);
    if (fd < 0) return errno == EPERM || errno == EACCES;
    close(fd);
    return NO;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc != 2) return fail("usage");
        if (!strcmp(argv[1], "native")) return native();
        if (!strcmp(argv[1], "metal")) return metal();
        if (!strcmp(argv[1], "enclave")) return enclave();
        if (!strcmp(argv[1], "baseline"))
            return roundtrip("control") && roundtrip("sibling") ? 0 : fail("baseline");
        if (strcmp(argv[1], "restricted")) return fail("usage");
        if (!roundtrip("sibling")) return fail("sibling");
        if (!denied(O_RDONLY)) return fail("read-not-denied");
        if (!denied(O_WRONLY)) return fail("write-not-denied");
        puts("seatbelt read=denied write=denied control=ok");
        return 0;
    }
}
