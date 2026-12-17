#include <stdio.h>
#include <pthread.h>
static void *worker(void *arg) { (void)arg; return NULL; }
int main(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, worker, NULL) != 0) return 2;
    pthread_join(thread, NULL);
    puts("glibc 2.34+ test: OK");
    return 0;
}
