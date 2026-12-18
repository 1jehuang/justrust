#if !defined(__APPLE__) || !defined(__MACH__) || !EXPECTED_CPU
#error Expected the requested Darwin CPU, not the build host
#endif

#include <Foundation/Foundation.h>

int foundation_strings(void) {
    @autoreleasepool {
        NSString *string = [NSString stringWithUTF8String:"hello"];
        return [@"text" length] == 4 && [string length] == 5;
    }
}
