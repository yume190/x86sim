#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <mach/mach.h>
#include <stdio.h>
#include <string.h>
#include <dlfcn.h>
// The simulator exports this deprecated API even though its SDK marks it unavailable.
extern kern_return_t raw_property(io_registry_entry_t, const io_name_t, io_struct_inband_t, uint32_t *) __asm__("_IORegistryEntryGetProperty");
static void inspect(const char *cls) {
    io_service_t entry = IOServiceGetMatchingService(0, IOServiceMatching(cls));
    printf("match %s: %d\n", cls, entry != 0);
    if (!entry) return;
    char name[128] = {0};
    kern_return_t kr = IOObjectGetClass(entry, name);
    printf("class: kr=%u matches=%d\n", kr, !strcmp(name, cls));
    const char *keys[] = {"IOPlatformUUID", "IOPlatformSerialNumber", "model", "manufacturer", "region-info", "ane-type", "boot-args", "a64sim-no-property"};
    for (unsigned i = 0; i < sizeof keys / sizeof keys[0]; i++) {
        CFStringRef key = CFStringCreateWithCString(0, keys[i], kCFStringEncodingUTF8);
        CFTypeRef value = IORegistryEntryCreateCFProperty(entry, key, 0, 0);
        printf("property %s: present=%d string=%d data=%d", keys[i], value != 0, value && CFGetTypeID(value) == CFStringGetTypeID(), value && CFGetTypeID(value) == CFDataGetTypeID());
        if (value && !strcmp(keys[i], "region-info") && CFGetTypeID(value) == CFDataGetTypeID()) {
            printf(" hex=");
            for (CFIndex j = 0; j < CFDataGetLength(value); j++) printf("%02x", CFDataGetBytePtr(value)[j]);
        }
        puts("");
        if (value) CFRelease(value);
        CFRelease(key);
    }
    CFMutableDictionaryRef props = 0;
    kr = IORegistryEntryCreateCFProperties(entry, &props, 0, 0);
    printf("properties: kr=%u dictionary=%d uuid=%d ane=%d\n", kr, props && CFGetTypeID(props) == CFDictionaryGetTypeID(), props && CFDictionaryContainsKey(props, CFSTR("IOPlatformUUID")), props && CFDictionaryContainsKey(props, CFSTR("ane-type")));
    if (props) CFRelease(props);
    printf("release: %u\n", IOObjectRelease(entry));
}
static void notification(void *ref, io_iterator_t iterator) { (void)ref; (void)iterator; }
static void interest(void *ref, io_service_t service, uint32_t message, void *argument) {
    (void)ref; (void)service; (void)message; (void)argument;
}
static void registry_properties(void) {
    io_service_t platform = IOServiceGetMatchingService(0, IOServiceMatching("IOPlatformExpertDevice"));
    for (unsigned options = 0; options < 4; options++) {
        CFTypeRef value = IORegistryEntrySearchCFProperty(platform, "IODeviceTree", CFSTR("ane-type"), 0, options);
        printf("search ane-type options=%u: present=%d data=%d", options, value != 0, value && CFGetTypeID(value) == CFDataGetTypeID());
        if (value && CFGetTypeID(value) == CFDataGetTypeID()) {
            printf(" size=%ld hex=", (long)CFDataGetLength(value));
            for (CFIndex i = 0; i < CFDataGetLength(value); i++) printf("%02x", CFDataGetBytePtr(value)[i]);
        }
        puts("");
        if (value) CFRelease(value);
    }
    char buffer[4096];
    const uint32_t capacities[] = {32, 4};
    for (unsigned i = 0; i < 2; i++) {
        memset(buffer, 0xa5, sizeof buffer);
        uint32_t size = capacities[i];
        kern_return_t kr = raw_property(platform, "region-info", buffer, &size);
        printf("raw region-info cap=%u: kr=%u size=%u hex=", capacities[i], kr, size);
        for (uint32_t j = 0; j < capacities[i]; j++) printf("%02x", (unsigned char)buffer[j]);
        puts("");
    }
    const char *text_keys[] = {"IOPlatformUUID", "IOPlatformSerialNumber"};
    for (unsigned i = 0; i < 2; i++) {
        memset(buffer, 0xa5, sizeof buffer);
        uint32_t size = sizeof buffer;
        kern_return_t kr = raw_property(platform, text_keys[i], buffer, &size);
        CFStringRef key = CFStringCreateWithCString(0, text_keys[i], kCFStringEncodingUTF8);
        CFStringRef value = IORegistryEntryCreateCFProperty(platform, key, 0, 0);
        char expected[128] = {0};
        int matches = value && CFGetTypeID(value) == CFStringGetTypeID() && CFStringGetCString(value, expected, sizeof expected, kCFStringEncodingUTF8)
            && size == strlen(expected) + 1 && !memcmp(buffer, expected, size);
        printf("raw %s: kr=%u matches=%d\n", text_keys[i], kr, matches);
        if (value) CFRelease(value);
        CFRelease(key);
    }
    io_registry_entry_t product = IORegistryEntryFromPath(0, "IODeviceTree:/product");
    memset(buffer, 0xa5, sizeof buffer);
    uint32_t size = 4;
    kern_return_t kr = raw_property(product, "hid-workgroup-interval", buffer, &size);
    printf("raw hid-workgroup-interval cap=4: kr=%u size=%u hex=", kr, size);
    for (unsigned i = 0; i < 4; i++) printf("%02x", (unsigned char)buffer[i]);
    puts("");
    if (product) IOObjectRelease(product);
    if (platform) IOObjectRelease(platform);
}
static void power_connection(void) {
    io_registry_entry_t power = IORegistryEntryFromPath(0, "IOPower:/IOPowerConnection/IOPMrootDomain");
    io_connect_t connection = 0;
    kern_return_t kr = IOServiceOpen(power, mach_task_self(), 0, &connection);
    printf("power open: kr=%u connection=%d\n", kr, connection != 0);
    if (connection) {
        io_service_t service = 0;
        kr = IOConnectGetService(connection, &service);
        char cls[128] = {0};
        if (service) IOObjectGetClass(service, cls);
        printf("power service: kr=%u found=%d class=%d\n", kr, service != 0, !strcmp(cls, "IOPMrootDomain"));
        if (service) IOObjectRelease(service);
        printf("power close: kr=%u\n", IOServiceClose(connection));
    }
    IONotificationPortRef port = IONotificationPortCreate(0);
    io_object_t notification = 0;
    kr = IOServiceAddInterestNotification(port, power, kIOGeneralInterest, interest, NULL, &notification);
    printf("power interest: kr=%u notification=%d\n", kr, notification != 0);
    if (notification) IOObjectRelease(notification);
    IONotificationPortDestroy(port);
    if (power) IOObjectRelease(power);
    io_service_t platform = IOServiceGetMatchingService(0, IOServiceMatching("IOPlatformExpertDevice"));
    connection = 0;
    kr = IOServiceOpen(platform, mach_task_self(), 0, &connection);
    printf("platform open: kr=%u connection=%d\n", kr, connection != 0);
    if (connection) IOServiceClose(connection);
    if (platform) IOObjectRelease(platform);
}
static void registry_paths(void) {
    const char *paths[] = {"IOPower:/IOPowerConnection/IOPMrootDomain", "IODeviceTree:/product", "IODeviceTree:/filesystems"};
    const char *classes[] = {"IOPMrootDomain", "IOPlatformDevice", ""};
    for (unsigned i = 0; i < 3; i++) {
        io_registry_entry_t entry = IORegistryEntryFromPath(0, paths[i]);
        printf("path %s: found=%d", paths[i], entry != 0);
        if (entry) {
            char cls[128] = {0};
            kern_return_t kr = IOObjectGetClass(entry, cls);
            printf(" kr=%u class=%d", kr, !strcmp(cls, classes[i]));
            IOObjectRelease(entry);
        }
        puts("");
    }
    io_iterator_t iterator = 0;
    kern_return_t kr = IOServiceGetMatchingServices(0, IOServiceMatching("IOPlatformExpertDevice"), &iterator);
    printf("iterator: kr=%u valid=%d\n", kr, IOIteratorIsValid(iterator));
    io_object_t first = IOIteratorNext(iterator), end = IOIteratorNext(iterator);
    printf("iterator next: first=%d end=%d\n", first != 0, end != 0);
    IOIteratorReset(iterator);
    io_object_t again = IOIteratorNext(iterator);
    printf("iterator reset: next=%d same=%d\n", again != 0, first == again);
    if (first) IOObjectRelease(first);
    if (again) IOObjectRelease(again);
    if (iterator) IOObjectRelease(iterator);
    IONotificationPortRef port = IONotificationPortCreate(0);
    iterator = 0;
    kr = IOServiceAddMatchingNotification(port, kIOFirstMatchNotification, IOServiceMatching("a64sim-nonexistent-service"), notification, NULL, &iterator);
    printf("notification: kr=%u iterator=%d next=%d\n", kr, iterator != 0, IOIteratorNext(iterator) != 0);
    if (iterator) IOObjectRelease(iterator);
    iterator = 0;
    kr = IOServiceAddMatchingNotification(port, kIOFirstMatchNotification, IOServiceMatching("IOPlatformExpertDevice"), notification, NULL, &iterator);
    first = IOIteratorNext(iterator);
    end = IOIteratorNext(iterator);
    char cls[128] = {0};
    if (first) IOObjectGetClass(first, cls);
    printf("notification existing: kr=%u iterator=%d first=%d class=%d end=%d\n", kr, iterator != 0, first != 0, !strcmp(cls, "IOPlatformExpertDevice"), end != 0);
    IOIteratorReset(iterator);
    again = IOIteratorNext(iterator);
    printf("notification reset: next=%d\n", again != 0);
    if (first) IOObjectRelease(first);
    if (again) IOObjectRelease(again);
    if (iterator) IOObjectRelease(iterator);
    IONotificationPortDestroy(port);
}
int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    mach_port_t main = 0;
    kern_return_t kr = IOMainPort(0, &main);
    printf("main: kr=%u port=%d\n", kr, main != 0);
    uint64_t version = 0;
    kern_return_t (*io_server_version)(mach_port_t, uint64_t *) = dlsym(RTLD_DEFAULT, "io_server_version");
    if (io_server_version) {
        kr = io_server_version(main, &version);
        printf("version: kr=%u value=%llu\n", kr, version);
    } else puts("version: private symbol unavailable");
    inspect("IOPlatformExpertDevice");
    inspect("IODTNVRAM");
    inspect("a64sim-nonexistent-service");
    registry_paths();
    registry_properties();
    power_connection();
    return 0;
}
