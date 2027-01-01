// LD_PRELOAD profiler: counts I/O syscalls + malloc activity per process.
//
//   PIERCE_PROF_OUT=/path/file LD_PRELOAD=./prof.so ./pierce-server ...
//
// The file is overwritten every 100 ms with one JSON object:
//   {"t_ms":..., "calls":{"read":..,"write":..,...},
//    "alloc":{"n":..,"bytes":..,"free":..,
//             "bucket_n":[5],"bucket_bytes":[5]}}
// Buckets: <=256, <=1024, <=8192, <=65536, >65536 bytes.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>
#include <fcntl.h>
#include <time.h>

// glibc internal allocator entry points (exported, bypass our wrappers).
extern void *__libc_malloc(size_t);
extern void *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t);
extern void __libc_free(void *);

enum {
  S_read, S_write, S_readv, S_writev, S_recv, S_send, S_recvfrom, S_sendto,
  S_recvmsg, S_sendmsg, S_splice, S_pipe, S_pipe2, S_dup, S_dup2, S_dup3,
  S_accept, S_accept4, S_connect, S_close, S_epoll_wait, S_epoll_pwait,
  S_epoll_ctl, S_fcntl, S_socket, S_shutdown, S_setsockopt, S_getsockopt,
  S_openat, S_unlink, S_COUNT
};
static const char *names[S_COUNT] = {
  "read","write","readv","writev","recv","send","recvfrom","sendto",
  "recvmsg","sendmsg","splice","pipe","pipe2","dup","dup2","dup3",
  "accept","accept4","connect","close","epoll_wait","epoll_pwait",
  "epoll_ctl","fcntl","socket","shutdown","setsockopt","getsockopt",
  "openat","unlink"
};
static _Atomic unsigned long long calls[S_COUNT];

#ifndef PIERCE_SYSCALLS_ONLY
static _Atomic unsigned long long alloc_n, alloc_bytes, free_n;
static _Atomic unsigned long long bkt_n[5], bkt_bytes[5];
static int bucket(size_t n) {
  if (n <= 256) return 0;
  if (n <= 1024) return 1;
  if (n <= 8192) return 2;
  if (n <= 65536) return 3;
  return 4;
}
static inline void count_alloc(size_t n) {
  int b = bucket(n);
  atomic_fetch_add_explicit(&alloc_n, 1, memory_order_relaxed);
  atomic_fetch_add_explicit(&alloc_bytes, n, memory_order_relaxed);
  atomic_fetch_add_explicit(&bkt_n[b], 1, memory_order_relaxed);
  atomic_fetch_add_explicit(&bkt_bytes[b], n, memory_order_relaxed);
}

void *malloc(size_t n) { count_alloc(n); return __libc_malloc(n); }
void *calloc(size_t a, size_t b) { count_alloc(a * b); return __libc_calloc(a, b); }
void *realloc(void *p, size_t n) { count_alloc(n); return __libc_realloc(p, n); }
void free(void *p) {
  if (p) atomic_fetch_add_explicit(&free_n, 1, memory_order_relaxed);
  __libc_free(p);
}
#endif  // PIERCE_SYSCALLS_ONLY

// --- syscall wrappers (resolved in constructor) ---------------------------
#define FN(ret, name, args, callargs) \
  static ret (*real_##name) args; \
  ret name args { \
    atomic_fetch_add_explicit(&calls[S_##name], 1, memory_order_relaxed); \
    return real_##name callargs; \
  }

FN(ssize_t, read, (int a, void *b, size_t c), (a, b, c))
FN(ssize_t, write, (int a, const void *b, size_t c), (a, b, c))
FN(ssize_t, readv, (int a, const struct iovec *b, int c), (a, b, c))
FN(ssize_t, writev, (int a, const struct iovec *b, int c), (a, b, c))
FN(ssize_t, recv, (int a, void *b, size_t c, int d), (a, b, c, d))
FN(ssize_t, send, (int a, const void *b, size_t c, int d), (a, b, c, d))
FN(ssize_t, recvfrom, (int a, void *b, size_t c, int d, void *e, void *f), (a, b, c, d, e, f))
FN(ssize_t, sendto, (int a, const void *b, size_t c, int d, const void *e, int f), (a, b, c, d, e, f))
FN(ssize_t, recvmsg, (int a, void *b, int c), (a, b, c))
FN(ssize_t, sendmsg, (int a, const void *b, int c), (a, b, c))
FN(long, splice, (int a, long *b, int c, long *d, size_t e, unsigned int f), (a, b, c, d, e, f))
FN(int, pipe, (int fds[2]), (fds))
FN(int, pipe2, (int fds[2], int flags), (fds, flags))
FN(int, dup, (int a), (a))
FN(int, dup2, (int a, int b), (a, b))
FN(int, dup3, (int a, int b, int c), (a, b, c))
FN(int, accept, (int a, void *b, void *c), (a, b, c))
FN(int, accept4, (int a, void *b, void *c, int d), (a, b, c, d))
FN(int, connect, (int a, const void *b, int c), (a, b, c))
FN(int, close, (int a), (a))
FN(int, epoll_wait, (int a, void *b, int c, int d), (a, b, c, d))
FN(int, epoll_pwait, (int a, void *b, int c, int d, const void *e), (a, b, c, d, e))
FN(int, epoll_ctl, (int a, int b, int c, void *d), (a, b, c, d))
FN(int, socket, (int a, int b, int c), (a, b, c))
FN(int, shutdown, (int a, int b), (a, b))
FN(int, setsockopt, (int a, int b, int c, const void *d, int e), (a, b, c, d, e))
FN(int, getsockopt, (int a, int b, int c, void *d, void *e), (a, b, c, d, e))
FN(int, openat, (int a, const char *b, int c, ...), (a, b, c))
FN(int, unlink, (const char *a), (a))

// fcntl needs varargs forwarding; replace the simple wrapper.
int fcntl(int fd, int cmd, ...) {
  atomic_fetch_add_explicit(&calls[S_fcntl], 1, memory_order_relaxed);
  va_list ap;
  va_start(ap, cmd);
  long arg = va_arg(ap, long);
  va_end(ap);
  int (*real_fcntl)(int, int, ...) = dlsym(RTLD_NEXT, "fcntl");
  return real_fcntl(fd, cmd, arg);
}

static void *dump_thread(void *unused) {
  (void)unused;
  const char *dir = getenv("PIERCE_PROF_DIR");
  const char *path = getenv("PIERCE_PROF_OUT");
  char pid_path[512];
  if (dir && *dir) {
    snprintf(pid_path, sizeof(pid_path), "%s/%d.json", dir, (int)getpid());
    path = pid_path;
  }
  if (!path || !*path) return NULL;
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  static char buf[8192];
  for (;;) {
    struct timespec now;
    clock_gettime(CLOCK_MONOTONIC, &now);
    long long ms = (long long)(now.tv_sec - ts.tv_sec) * 1000 + (now.tv_nsec - ts.tv_nsec) / 1000000;
    int off = 0;
    off += snprintf(buf + off, sizeof(buf) - off, "{\"t_ms\":%lld,\"calls\":{", ms);
    for (int i = 0; i < S_COUNT; i++) {
      off += snprintf(buf + off, sizeof(buf) - off, "%s\"%s\":%llu",
                      i ? "," : "", names[i],
                      atomic_load_explicit(&calls[i], memory_order_relaxed));
    }
#ifdef PIERCE_SYSCALLS_ONLY
    off += snprintf(buf + off, sizeof(buf) - off, "}}\n");
#else
    off += snprintf(buf + off, sizeof(buf) - off,
                    "},\"alloc\":{\"n\":%llu,\"bytes\":%llu,\"free\":%llu,\"bucket_n\":[",
                    atomic_load_explicit(&alloc_n, memory_order_relaxed),
                    atomic_load_explicit(&alloc_bytes, memory_order_relaxed),
                    atomic_load_explicit(&free_n, memory_order_relaxed));
    for (int i = 0; i < 5; i++)
      off += snprintf(buf + off, sizeof(buf) - off, "%s%llu", i ? "," : "",
                      atomic_load_explicit(&bkt_n[i], memory_order_relaxed));
    off += snprintf(buf + off, sizeof(buf) - off, "],\"bucket_bytes\":[");
    for (int i = 0; i < 5; i++)
      off += snprintf(buf + off, sizeof(buf) - off, "%s%llu", i ? "," : "",
                      atomic_load_explicit(&bkt_bytes[i], memory_order_relaxed));
    off += snprintf(buf + off, sizeof(buf) - off, "]}}\n");
#endif
    int fd = (int)syscall(SYS_openat, AT_FDCWD, path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
    if (fd >= 0) {
      (void)syscall(SYS_write, fd, buf, (size_t)off);
      (void)syscall(SYS_close, fd);
    }
    usleep(100000);
  }
  return NULL;
}

static void resolve_all(void) {
#define R(name) real_##name = dlsym(RTLD_NEXT, #name)
  R(read); R(write); R(readv); R(writev); R(recv); R(send);
  R(recvfrom); R(sendto); R(recvmsg); R(sendmsg);
  R(splice); R(pipe); R(pipe2); R(dup); R(dup2); R(dup3);
  R(accept); R(accept4); R(connect); R(close);
  R(epoll_wait); R(epoll_pwait); R(epoll_ctl);
  R(socket); R(shutdown); R(setsockopt); R(getsockopt);
  R(openat); R(unlink);
#undef R
}

__attribute__((constructor)) static void prof_init(void) {
  resolve_all();
  pthread_t th;
  if (pthread_create(&th, NULL, dump_thread, NULL) == 0) pthread_detach(th);
}
