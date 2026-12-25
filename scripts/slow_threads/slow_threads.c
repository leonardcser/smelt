/* Preloaded into a test, delays its threads each time they start or wake, so
 * that a race which a busy machine loses once in a thousand runs is lost in
 * nearly every run. See run.sh.
 *
 * SLOW_THREADS=workers delays all but the main thread and the first one it
 * starts, which runs the test: finds tests that do not wait for background work.
 * SLOW_THREADS=test delays only the thread of the test: finds tests that expect
 * to act before background work goes on.
 * SLOW_THREADS_US is the longest delay in microseconds.
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

enum role { MAIN, TEST, WORKER };

static __thread enum role role;
static __thread unsigned random_state;
static enum role delayed = WORKER;
static unsigned longest_us;
static atomic_bool started_test;

static long (*real_syscall)(long, ...);
static int (*real_epoll_wait)(int, struct epoll_event *, int, int);
static int (*real_pthread_create)(pthread_t *, const pthread_attr_t *, void *(*)(void *), void *);

__attribute__((constructor)) static void setup(void) {
    real_syscall = dlsym(RTLD_NEXT, "syscall");
    real_epoll_wait = dlsym(RTLD_NEXT, "epoll_wait");
    real_pthread_create = dlsym(RTLD_NEXT, "pthread_create");
    const char *mode = getenv("SLOW_THREADS");
    const char *us = getenv("SLOW_THREADS_US");
    delayed = mode && !strcmp(mode, "test") ? TEST : WORKER;
    longest_us = us ? (unsigned)strtoul(us, NULL, 10) : 15000;
}

static void delay(void) {
    if (role != delayed || !longest_us) return;
    int saved = errno;
    if (!random_state) random_state = (unsigned)gettid() * 2654435761u;
    random_state = random_state * 1103515245u + 12345u;
    long us = (random_state >> 8) % longest_us;
    struct timespec time = {us / 1000000, us % 1000000 * 1000};
    nanosleep(&time, NULL);
    errno = saved;
}

/* Rust's locks, channels and thread parking wait on futexes through this. */
long syscall(long number, ...) {
    if (!real_syscall) setup();
    va_list list;
    va_start(list, number);
    long a[6];
    for (int i = 0; i < 6; i++) a[i] = va_arg(list, long);
    va_end(list);
    long result = real_syscall(number, a[0], a[1], a[2], a[3], a[4], a[5]);
    if (number == SYS_futex && result == 0) {
        long op = a[1] & FUTEX_CMD_MASK;
        if (op == FUTEX_WAIT || op == FUTEX_WAIT_BITSET) delay();
    }
    return result;
}

int epoll_wait(int fd, struct epoll_event *events, int max, int timeout) {
    if (!real_epoll_wait) setup();
    int ready = real_epoll_wait(fd, events, max, timeout);
    if (ready > 0) delay();
    return ready;
}

struct start {
    void *(*run)(void *);
    void *argument;
    enum role role;
};

static void *start_thread(void *pointer) {
    struct start start = *(struct start *)pointer;
    free(pointer);
    role = start.role;
    delay();
    return start.run(start.argument);
}

int pthread_create(pthread_t *thread, const pthread_attr_t *attributes, void *(*run)(void *),
                   void *argument) {
    if (!real_pthread_create) setup();
    struct start *start = malloc(sizeof *start);
    if (!start) return EAGAIN;
    int first = role == MAIN && !atomic_exchange(&started_test, 1);
    *start = (struct start){run, argument, first ? TEST : WORKER};
    int error = real_pthread_create(thread, attributes, start_thread, start);
    if (error) free(start);
    return error;
}
