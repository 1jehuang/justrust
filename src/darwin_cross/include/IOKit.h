#pragma once

/* Registry and matching ABI checked against sysinfo 0.31.4 and public
 * docs.rs/objc2-io-kit/0.3.2 declarations. Mach supplies the port ABI. */
#include <stdint.h>
#include <mach/mach.h>
#include <CoreFoundation/CoreFoundation.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef mach_port_t io_object_t;
typedef io_object_t io_iterator_t;
typedef io_object_t io_service_t;
typedef io_object_t io_registry_entry_t;
typedef kern_return_t IOReturn;
typedef uint32_t IOOptionBits;
typedef char io_name_t[128];
typedef char io_string_t[512];

#define IO_OBJECT_NULL ((io_object_t)0)
#define kIOReturnSuccess ((IOReturn)0)
#define kIOServicePlane "IOService"
#define kIODeviceTreePlane "IODeviceTree"
#define kIOProviderClassKey "IOProviderClass"
#define kIONameMatchKey "IONameMatch"
#define kIOPropertyMatchKey "IOPropertyMatch"
#define kIOPlatformSerialNumberKey "IOPlatformSerialNumber"
#define kIOPlatformUUIDKey "IOPlatformUUID"
enum { kIORegistryIterateRecursively = 1, kIORegistryIterateParents = 2 };

extern const mach_port_t kIOMasterPortDefault;
extern kern_return_t IOObjectRetain(io_object_t object);
extern kern_return_t IOObjectRelease(io_object_t object);
extern kern_return_t IOObjectGetClass(io_object_t object, io_name_t className);
extern boolean_t IOObjectConformsTo(io_object_t object, const io_name_t className);
extern io_object_t IOIteratorNext(io_iterator_t iterator);
extern void IOIteratorReset(io_iterator_t iterator);
extern boolean_t IOIteratorIsValid(io_iterator_t iterator);

/* Both lookup calls consume a reference to the matching dictionary. */
extern CFMutableDictionaryRef IOServiceMatching(const char *className);
extern CFMutableDictionaryRef IOServiceNameMatching(const char *name);
extern CFMutableDictionaryRef IOBSDNameMatching(mach_port_t port, uint32_t options, const char *name);
extern CFMutableDictionaryRef IORegistryEntryIDMatching(uint64_t entryID);
extern io_service_t IOServiceGetMatchingService(mach_port_t port, CFDictionaryRef matching);
extern kern_return_t IOServiceGetMatchingServices(mach_port_t port, CFDictionaryRef matching, io_iterator_t *iterator);

extern io_registry_entry_t IORegistryGetRootEntry(mach_port_t port);
extern io_registry_entry_t IORegistryEntryFromPath(mach_port_t port, const io_string_t path);
extern kern_return_t IORegistryEntryGetName(io_registry_entry_t entry, io_name_t name);
extern kern_return_t IORegistryEntryGetPath(io_registry_entry_t entry, const io_name_t plane, io_string_t path);
extern kern_return_t IORegistryEntryGetRegistryEntryID(io_registry_entry_t entry, uint64_t *entryID);
extern kern_return_t IORegistryEntryGetParentEntry(io_registry_entry_t entry, const io_name_t plane, io_registry_entry_t *parent);
extern kern_return_t IORegistryEntryGetChildEntry(io_registry_entry_t entry, const io_name_t plane, io_registry_entry_t *child);
extern kern_return_t IORegistryEntryGetParentIterator(io_registry_entry_t entry, const io_name_t plane, io_iterator_t *parents);
extern kern_return_t IORegistryEntryGetChildIterator(io_registry_entry_t entry, const io_name_t plane, io_iterator_t *children);
extern CFTypeRef IORegistryEntryCreateCFProperty(io_registry_entry_t entry, CFStringRef key, CFAllocatorRef allocator, IOOptionBits options);
extern kern_return_t IORegistryEntryCreateCFProperties(io_registry_entry_t entry, CFMutableDictionaryRef *properties, CFAllocatorRef allocator, IOOptionBits options);
extern CFTypeRef IORegistryEntrySearchCFProperty(io_registry_entry_t entry, const io_name_t plane, CFStringRef key, CFAllocatorRef allocator, IOOptionBits options);

#ifdef __cplusplus
}
#endif
