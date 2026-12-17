#include <dlfcn.h>
#include <stdio.h>
int main(void) {
    void *handle = dlopen("/opt/glibc-bundle-plugin/libdlplugin.so", RTLD_NOW);
    if (!handle) { puts(dlerror()); return 2; }
    const char *(*value)(void) = (const char *(*)(void))dlsym(handle, "dlplugin_value");
    if (!value) return 3;
    puts(value());
    return 0;
}
