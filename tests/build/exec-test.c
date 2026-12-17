#include <stdio.h>
#include <string.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--child") == 0) {
        puts("exec-child-ok");
        return 0;
    }
    puts("exec-parent-start");
    char *args[] = { "/proc/self/exe", "--child", NULL };
    execvp(args[0], args);
    perror("execvp");
    return 3;
}
