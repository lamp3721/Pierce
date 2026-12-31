// Microbenchmarks for C1/C3 decisions (gcc, Linux):
//   - pipe capacity and whether F_SETPIPE_SZ is allowed here
//   - 1:1 relay throughput: 64 KiB read/write copy loop vs splice(th) on this pipe size
//   - cost of creating a pipe (+fcntl+close) and dup+close per connection
//   - cost of a 64 KiB malloc/free (per-connection buffer churn)
//
// Output: key=value lines.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static double now_s(void) {
  struct timespec ts;
  clock_gettime(CLOCK_MONOTONIC, &ts);
  return ts.tv_sec + ts.tv_nsec / 1e9;
}

static int tcp_pair(int fds[2]) {
  int ls = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  struct sockaddr_in a;
  memset(&a, 0, sizeof(a));
  a.sin_family = AF_INET;
  a.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  a.sin_port = 0;
  if (bind(ls, (struct sockaddr *)&a, sizeof(a)) != 0) return -1;
  if (listen(ls, 1) != 0) return -1;
  socklen_t alen = sizeof(a);
  if (getsockname(ls, (struct sockaddr *)&a, &alen) != 0) return -1;
  int c = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  if (connect(c, (struct sockaddr *)&a, sizeof(a)) != 0) return -1;
  int s = accept4(ls, NULL, NULL, SOCK_CLOEXEC);
  close(ls);
  if (s < 0) return -1;
  int one = 1;
  setsockopt(c, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
  setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, sizeof(one));
  fds[0] = c;
  fds[1] = s;
  return 0;
}

struct xfer {
  int src;   // forwarder reads from this end
  int dst;   // forwarder writes to this end
  int wfd;   // writer writes to this end
  size_t total;
  int use_splice;
  size_t pipe_cap;
  volatile size_t done;
};

static void *writer_thread(void *arg) {
  struct xfer *x = arg;
  char *buf = malloc(65536);
  memset(buf, 'x', 65536);
  size_t left = x->total;
  while (left > 0) {
    size_t n = left > 65536 ? 65536 : left;
    ssize_t w = write(x->wfd, buf, n);
    if (w <= 0) break;
    left -= (size_t)w;
  }
  close(x->wfd);
  free(buf);
  return NULL;
}

static void *forwarder_thread(void *arg) {
  struct xfer *x = arg;
  if (!x->use_splice) {
    char *buf = malloc(65536);
    while (x->done < x->total) {
      ssize_t n = read(x->src, buf, 65536);
      if (n <= 0) break;
      size_t left = (size_t)n;
      char *p = buf;
      while (left > 0) {
        ssize_t w = write(x->dst, p, left);
        if (w <= 0) { left = 0; break; }
        p += w;
        left -= (size_t)w;
      }
      x->done += (size_t)n;
    }
    free(buf);
  } else {
    int pfd[2];
    if (pipe2(pfd, O_NONBLOCK | O_CLOEXEC) != 0) return NULL;
    size_t chunk = x->pipe_cap > 0 ? x->pipe_cap : 8192;
    while (x->done < x->total) {
      ssize_t n = splice(x->src, NULL, pfd[1], NULL, chunk, SPLICE_F_MOVE);
      if (n <= 0) break;
      size_t left = (size_t)n;
      while (left > 0) {
        ssize_t w = splice(pfd[0], NULL, x->dst, NULL, left, SPLICE_F_MOVE);
        if (w <= 0) break;
        left -= (size_t)w;
      }
      x->done += (size_t)n;
    }
    close(pfd[0]);
    close(pfd[1]);
  }
  shutdown(x->dst, SHUT_WR);
  return NULL;
}

static void *reader_thread(void *arg) {
  int fd = *(int *)arg;
  char buf[65536];
  while (read(fd, buf, sizeof(buf)) > 0) {
  }
  return NULL;
}

static double bench_xfer(size_t total, int use_splice, size_t pipe_cap) {
  int a[2], b[2];
  if (tcp_pair(a) != 0 || tcp_pair(b) != 0) return -1;
  struct xfer x;
  memset(&x, 0, sizeof(x));
  x.wfd = a[0];
  x.src = a[1];
  x.dst = b[0];
  x.total = total;
  x.use_splice = use_splice;
  x.pipe_cap = pipe_cap;
  int rfd = b[1];
  pthread_t tw, tf, tr;
  double t0 = now_s();
  pthread_create(&tr, NULL, reader_thread, &rfd);
  pthread_create(&tf, NULL, forwarder_thread, &x);
  pthread_create(&tw, NULL, writer_thread, &x);
  pthread_join(tw, NULL);
  pthread_join(tf, NULL);
  shutdown(rfd, SHUT_RDWR);
  pthread_join(tr, NULL);
  double dt = now_s() - t0;
  close(a[0]); close(a[1]); close(b[0]); close(b[1]);
  return dt;
}

int main(void) {
  setvbuf(stdout, NULL, _IONBF, 0);

  // 1. pipe capacity / F_SETPIPE_SZ
  int pfd[2];
  if (pipe2(pfd, O_CLOEXEC) != 0) { perror("pipe2"); return 1; }
  int cap = fcntl(pfd[0], F_GETPIPE_SZ);
  int rc = fcntl(pfd[1], F_SETPIPE_SZ, 65536);
  printf("pipe_default_bytes=%d\n", cap);
  if (rc < 0)
    printf("setpipe_65536=errno:%d(%s)\n", errno, strerror(errno));
  else
    printf("setpipe_65536=ok:%d\n", fcntl(pfd[0], F_GETPIPE_SZ));
  close(pfd[0]); close(pfd[1]);

  // 2. relay throughput: 1:1 copy vs splice (256 MiB each)
  size_t total = 256u * 1024u * 1024u;
  bench_xfer(8u << 20, 0, 0); // warmup
  double t_copy = bench_xfer(total, 0, 0);
  printf("copy_64k_mb_s=%.1f\n", total / t_copy / 1e6);
  double t_spl = bench_xfer(total, 1, (size_t)(cap > 0 ? cap : 8192));
  printf("splice_pipe_%d_mb_s=%.1f\n", cap, total / t_spl / 1e6);

  // 3. per-connection pipe cost: pipe2 + fcntl + 2*close
  int iters = 100000;
  double t0 = now_s();
  for (int i = 0; i < iters; i++) {
    int f[2];
    pipe2(f, O_NONBLOCK | O_CLOEXEC);
    fcntl(f[1], F_SETPIPE_SZ, 65536);
    close(f[0]); close(f[1]);
  }
  double dt = now_s() - t0;
  printf("pipe_create_close_ns=%.0f\n", dt / iters * 1e9);

  // 3b. dup x2 + close cost (the splice path dup's both sockets)
  int sv[2];
  if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, sv) == 0) {
    t0 = now_s();
    for (int i = 0; i < iters; i++) {
      int a = dup(sv[0]);
      int b = dup(sv[1]);
      close(a); close(b);
    }
    dt = now_s() - t0;
    printf("dup2_close_ns=%.0f\n", dt / iters * 1e9);
    close(sv[0]); close(sv[1]);
  }

  // 4. 64 KiB malloc + free cost (per-connection buffer churn)
  iters = 200000;
  t0 = now_s();
  for (int i = 0; i < iters; i++) {
    char *volatile keep = malloc(65536);
    if (keep) ((volatile char *)keep)[0] = 1;
    free((void *)keep);
  }
  dt = now_s() - t0;
  printf("malloc64k_free_ns=%.0f\n", dt / iters * 1e9);
  return 0;
}
