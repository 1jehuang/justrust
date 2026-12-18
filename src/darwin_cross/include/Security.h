#pragma once

/* Random source and error ABI checked against security-framework-sys 2.17.0. */
#include <stddef.h>
#include <CoreFoundation/CoreFoundation.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef const struct __SecRandom *SecRandomRef;
enum { errSecSuccess = 0, errSecParam = -50 };

extern const SecRandomRef kSecRandomDefault;
extern int SecRandomCopyBytes(SecRandomRef source, size_t count, void *bytes);
extern CFStringRef SecCopyErrorMessageString(OSStatus status, void *reserved);

#ifdef __cplusplus
}
#endif
