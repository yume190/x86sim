// Imports a libSystem function (linked with -undefined dynamic_lookup: no SDK needed). The translator has no dyld,
// so it must refuse this binary instead of running it with a null import.
#include "rt.h"

extern long write(int, const void *, unsigned long);

int main(void) {
    write(1, "imported write\n", 15);
    return 0;
}
