// a64sim test: an ordinary iOS-simulator program linked against libSystem (printf, varargs, exit status).
#include <stdio.h>

int main(int argc, char **argv) {
    printf("hello from libSystem, argc=%d\n", argc);
    return 3;
}
