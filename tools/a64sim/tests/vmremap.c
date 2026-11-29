// vm_remap / mach_vm_remap within a task: a copy keeps its own bytes, a shared remap is the same memory as its source
// both ways; libobjc's imp_implementationWithBlock (its trampoline pages are remapped code) called directly and as a
// method through objc_msgSend.
#include <mach/mach.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <stdio.h>
#include <string.h>

static void remap(boolean_t copy)
{
    vm_size_t page = vm_page_size;
    vm_address_t src = 0, dst = 0;
    vm_prot_t cur = 0, max = 0;
    kern_return_t kr = vm_allocate(mach_task_self(), &src, page, VM_FLAGS_ANYWHERE);
    strcpy((char *)src + 100, "before");
    kr |= vm_remap(mach_task_self(), &dst, 64, 0, VM_FLAGS_ANYWHERE, mach_task_self(), src + 100, copy, &cur, &max,
                   VM_INHERIT_NONE);
    // the remap starts at the source's page: the data is at the same offset in it
    char *data = (char *)dst + ((src + 100) & (page - 1));
    printf("remap copy=%d: kr %d, page aligned %d, prot cur %d max %d, contents \"%s\"\n", copy, kr,
           (dst & (page - 1)) == 0, cur & VM_PROT_READ, max & VM_PROT_READ, data);
    strcpy((char *)src + 100, "source");
    printf("  after a write to the source: \"%s\"\n", data);
    strcpy(data, "alias");
    printf("  after a write to the remap: source \"%s\"\n", (char *)src + 100);
    vm_address_t fixed = 0;
    kr = vm_allocate(mach_task_self(), &fixed, page, VM_FLAGS_ANYWHERE);
    kr |= vm_remap(mach_task_self(), &fixed, page, 0, VM_FLAGS_FIXED | VM_FLAGS_OVERWRITE, mach_task_self(), src, copy,
                   &cur, &max, VM_INHERIT_NONE);
    printf("  vm_remap fixed: kr %d, contents \"%s\"\n", kr, (char *)fixed + 100);
}

int main(void)
{
    remap(TRUE);
    remap(FALSE);
    int base = 40;
    IMP imp = imp_implementationWithBlock((id)(void *)^int(id self, int n) { return base + n; });
    printf("block IMP called directly: %d\n", ((int (*)(id, SEL, int))imp)(nil, NULL, 2));
    Class cls = objc_allocateClassPair(objc_getClass("NSObject"), "VMRemapProbe", 0);
    class_addMethod(cls, sel_registerName("add:"), imp, "i@:i");
    objc_registerClassPair(cls);
    id obj = ((id (*)(id, SEL))objc_msgSend)((id)cls, sel_registerName("new"));
    printf("block IMP as a method: %d\n", ((int (*)(id, SEL, int))objc_msgSend)(obj, sel_registerName("add:"), 5));
    for (int i = 0; i < 300; i++)  // more than one trampoline page
        imp = imp_implementationWithBlock((id)(void *)^int(id self, int n) { return i + n; });
    printf("300th block IMP: %d\n", ((int (*)(id, SEL, int))imp)(nil, NULL, 1));
    return 0;
}
