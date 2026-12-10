/* Preloaded into bitgit by faults.sh: SIGKILLs the process when it hard-links
 * a file into an `archive/` directory, i.e. when `done` archives the task
 * manifest. Fires once: KILL_LINK_ONCE names a marker file it creates. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static void maybe_die(const char *to) {
  const char *once = getenv("KILL_LINK_ONCE");
  if (!once || !to || !strstr(to, "/archive/")) return;
  int fd = open(once, O_CREAT | O_EXCL | O_WRONLY, 0644);
  if (fd < 0) return;
  close(fd);
  kill(getpid(), SIGKILL);
}

#ifdef __APPLE__
static int my_link(const char *a, const char *b) { maybe_die(b); return link(a, b); }
static int my_linkat(int fa, const char *a, int fb, const char *b, int fl) {
  maybe_die(b);
  return linkat(fa, a, fb, b, fl);
}
__attribute__((used, section("__DATA,__interpose"))) static struct {
  const void *repl, *orig;
} interposers[] = {{(const void *)my_link, (const void *)link},
                   {(const void *)my_linkat, (const void *)linkat}};
#else
#include <dlfcn.h>
int link(const char *a, const char *b) {
  maybe_die(b);
  return ((int (*)(const char *, const char *))dlsym(RTLD_NEXT, "link"))(a, b);
}
int linkat(int fa, const char *a, int fb, const char *b, int fl) {
  maybe_die(b);
  return ((int (*)(int, const char *, int, const char *, int))dlsym(RTLD_NEXT, "linkat"))(fa, a, fb, b, fl);
}
#endif
