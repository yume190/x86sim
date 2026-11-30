// CoreAnimation queries BASIC_INFO_64 before sharing malloc-backed render data.
#include <mach/mach.h>
#include <mach/vm_statistics.h>
#include <pthread.h>
#include <sys/mman.h>
#include <fcntl.h>
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
extern kern_return_t mach_vm_region(vm_map_t, mach_vm_address_t *, mach_vm_size_t *, vm_region_flavor_t, vm_region_info_t, mach_msg_type_number_t *, mach_port_t *);
extern kern_return_t mach_vm_region_recurse(vm_map_t, mach_vm_address_t *, mach_vm_size_t *, natural_t *, vm_region_recurse_info_t, mach_msg_type_number_t *);
extern kern_return_t mach_vm_allocate(vm_map_t, mach_vm_address_t *, mach_vm_size_t, int);
extern kern_return_t mach_vm_deallocate(vm_map_t, mach_vm_address_t, mach_vm_size_t);
extern kern_return_t mach_vm_protect(vm_map_t, mach_vm_address_t, mach_vm_size_t, boolean_t, vm_prot_t);
#define CHECK(c) do { if (!(c)) { fprintf(stderr, "line %d: %s\n", __LINE__, #c); exit(1); } } while (0)
static const size_t page = 16384;
static void query(const char *name, void *p, size_t bytes, int exact) {
    mach_vm_address_t a = (uintptr_t)p;
    mach_vm_size_t size = 0;
    vm_region_basic_info_data_64_t basic;
    mach_msg_type_number_t n = VM_REGION_BASIC_INFO_COUNT_64;
    mach_port_t object = MACH_PORT_NULL;
    CHECK(mach_vm_region(mach_task_self(), &a, &size, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&basic, &n, &object) == KERN_SUCCESS);
    CHECK(n == VM_REGION_BASIC_INFO_COUNT_64 && a <= (uintptr_t)p && a + size >= (uintptr_t)p + bytes);
    if (object) CHECK(mach_port_deallocate(mach_task_self(), object) == KERN_SUCCESS);
    mach_vm_address_t ra = (uintptr_t)p;
    mach_vm_size_t rs = 0;
    natural_t depth = UINT32_MAX;
    vm_region_submap_info_data_64_t sub;
    n = VM_REGION_SUBMAP_INFO_COUNT_64;
    CHECK(mach_vm_region_recurse(mach_task_self(), &ra, &rs, &depth, (vm_region_recurse_info_t)&sub, &n) == KERN_SUCCESS);
    CHECK(ra == a && rs == size && !sub.is_submap && sub.protection == basic.protection && sub.max_protection == basic.max_protection);
    printf("%s covers=1 prot=%d max=%d inherit=%d", name, basic.protection, basic.max_protection, basic.inheritance);
    // malloc chooses its own zone/tag; explicit mappings below have a tag contract we can compare.
    if (exact) printf(" tag=%u", sub.user_tag);
    printf(" share=%u depth=%u", sub.share_mode, depth);
    if (exact) printf(" start=%d end=%d offset=%llu", a == (uintptr_t)p, a + size == (uintptr_t)p + bytes, (unsigned long long)basic.offset);
    putchar('\n');
}
static void *stack_query(void *unused) {
    (void)unused;
    pthread_t self = pthread_self();
    uintptr_t top = (uintptr_t)pthread_get_stackaddr_np(self);
    size_t size = pthread_get_stacksize_np(self);
    query("stack", (void *)(top - size), size, 1);
    query("guard", (void *)(top - size - page), page, 1);
    return NULL;
}
int main(void) {
    CHECK(vm_page_size == page);
    const size_t sizes[] = {32, 4096, 147456, 16 * 1024 * 1024};
    const char *names[] = {"malloc_tiny", "malloc_small", "malloc_large", "malloc_huge"};
    for (unsigned i = 0; i < 4; ++i) {
        void *p = malloc(sizes[i]); CHECK(p); memset(p, 0x5a, sizes[i]);
        query(names[i], p, sizes[i], 0); free(p);
    }
    void *raw = malloc(147456 + page + 32); CHECK(raw);
    void *p = (void *)((((uintptr_t)raw + page - 1) & ~(uintptr_t)(page - 1)) + 32);
    memset(p, 0x33, 147456); CHECK(((uintptr_t)p & (page - 1)) == 32);
    query("ca_147456_offset32", p, 147456, 0); free(raw);
    mach_vm_address_t base = 0;
    CHECK(mach_vm_allocate(mach_task_self(), &base, 3 * page, VM_FLAGS_ANYWHERE | VM_MAKE_TAG(241)) == KERN_SUCCESS);
    memset((void *)(uintptr_t)base, 1, 3 * page);
    query("allocate_tag", (void *)(uintptr_t)base, 3 * page, 1);
    CHECK(mprotect((void *)(uintptr_t)(base + page), page, PROT_READ) == 0);
    query("protect_left", (void *)(uintptr_t)base, page, 1);
    query("protect_middle", (void *)(uintptr_t)(base + page), page, 1);
    CHECK(vm_inherit(mach_task_self(), base + page, page, VM_INHERIT_NONE) == KERN_SUCCESS);
    query("inherit_none", (void *)(uintptr_t)(base + page), page, 1);
    CHECK(vm_inherit(mach_task_self(), base + page, page, VM_INHERIT_COPY) == KERN_SUCCESS);
    CHECK(mach_vm_protect(mach_task_self(), base, 3 * page, FALSE, VM_PROT_READ | VM_PROT_WRITE) == KERN_SUCCESS);
    query("coalesced", (void *)(uintptr_t)base, 3 * page, 1);
    CHECK(munmap((void *)(uintptr_t)(base + page), page) == 0);
    mach_vm_address_t hole = base + page;
    mach_vm_size_t length = 0;
    vm_region_basic_info_data_64_t info;
    mach_msg_type_number_t count = VM_REGION_BASIC_INFO_COUNT_64;
    mach_port_t object = 0;
    CHECK(mach_vm_region(mach_task_self(), &hole, &length, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&info, &count, &object) == KERN_SUCCESS);
    printf("hole next=%d size=%d\n", hole == base + 2 * page, length == page);
    errno = 0;
    int rc = mprotect((void *)(uintptr_t)base, 3 * page, PROT_READ);
    printf("protect_hole rc=%d errno=%d\n", rc, errno);
    CHECK(mach_vm_deallocate(mach_task_self(), base, 3 * page) == KERN_SUCCESS);
    p = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, VM_MAKE_TAG(242), 0);
    CHECK(p != MAP_FAILED); memset(p, 2, 2 * page); query("mmap_tag", p, 2 * page, 1); CHECK(munmap(p, 2 * page) == 0);
    char path[] = "/tmp/a64sim-vmregions-XXXXXX";
    int fd = mkstemp(path); CHECK(fd >= 0); CHECK(unlink(path) == 0); CHECK(ftruncate(fd, 4 * page) == 0);
    p = mmap(NULL, 2 * page, PROT_READ, MAP_PRIVATE, fd, page); CHECK(p != MAP_FAILED);
    volatile unsigned char byte = *(unsigned char *)p; (void)byte;
    query("file_private", p, 2 * page, 1); CHECK(munmap(p, 2 * page) == 0); CHECK(close(fd) == 0);
    pthread_t thread; CHECK(pthread_create(&thread, NULL, stack_query, NULL) == 0); CHECK(pthread_join(thread, NULL) == 0);
    mach_vm_address_t end = UINT64_MAX & ~(page - 1);
    count = VM_REGION_BASIC_INFO_COUNT_64;
    printf("past_end kr=%d\n", mach_vm_region(mach_task_self(), &end, &length, VM_REGION_BASIC_INFO_64, (vm_region_info_t)&info, &count, &object));
    return 0;
}
