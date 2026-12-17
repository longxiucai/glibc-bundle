#include <stdio.h>
#include <pthread.h>
extern const char *private_value(void);
static void *worker(void *arg) { (void)arg; return NULL; }
int main(void) {
    pthread_t thread;
    if (pthread_create(&thread, NULL, worker, NULL) != 0) return 2;
    pthread_join(thread, NULL);
    puts(private_value());
    return 0;
}
