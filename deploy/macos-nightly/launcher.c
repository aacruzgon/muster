// "Muster Nightly": the program launchd starts for the nightly macOS run (README.md).
//
// The run's VMs, mirror and logs are on an external disk, which macOS's privacy control (TCC)
// guards under launchd. TCC never asks about a system program such as /bin/bash, it just
// refuses, and Full Disk Access for /bin/bash would cover every script on the Mac. So launchd
// starts this program, which the user can allow on removable volumes by itself. It runs
// nightly-macos.sh as its child, not in its place, so TCC holds this program responsible for
// what the script, git and tart open. It takes no arguments and runs only that script.

#include <errno.h>
#include <limits.h>
#include <pwd.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static volatile sig_atomic_t child;

static void forward(int sig) {
  if (child > 0) kill(child, sig);
}

int main(void) {
  char script[PATH_MAX];
#ifdef NIGHTLY_SCRIPT // for trying the launcher on another script
  snprintf(script, sizeof script, "%s", NIGHTLY_SCRIPT);
#else
  // From the password database, not $HOME, which whoever starts the program can set.
  const struct passwd *user = getpwuid(getuid());
  if (user == NULL) {
    fprintf(stderr, "muster-nightly: no home directory for uid %u\n", getuid());
    return 1;
  }
  snprintf(script, sizeof script, "%s/.local/libexec/muster-macos-nightly/nightly-macos.sh",
           user->pw_dir);
#endif

  // Signals wait until the child's pid is known; the child starts with none blocked.
  const int stops[] = {SIGHUP, SIGINT, SIGTERM};
  sigset_t blocked, previous;
  sigemptyset(&blocked);
  for (size_t i = 0; i < sizeof stops / sizeof *stops; i++) sigaddset(&blocked, stops[i]);
  sigprocmask(SIG_BLOCK, &blocked, &previous);

  posix_spawnattr_t attr;
  posix_spawnattr_init(&attr);
  posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETSIGMASK);
  posix_spawnattr_setsigmask(&attr, &previous);

  // -p: bash reads no $BASH_ENV and takes no functions from the environment.
  char *argv[] = {"/bin/bash", "-p", script, NULL};
  pid_t pid;
  int error = posix_spawn(&pid, argv[0], NULL, &attr, argv, environ);
  posix_spawnattr_destroy(&attr);
  if (error != 0) {
    fprintf(stderr, "muster-nightly: can't start /bin/bash: %s\n", strerror(error));
    return 1;
  }
  child = pid;

  struct sigaction action = {.sa_handler = forward};
  sigemptyset(&action.sa_mask);
  for (size_t i = 0; i < sizeof stops / sizeof *stops; i++) sigaction(stops[i], &action, NULL);
  sigprocmask(SIG_SETMASK, &previous, NULL);

  int status;
  while (waitpid(pid, &status, 0) < 0) {
    if (errno != EINTR) {
      perror("muster-nightly: waitpid");
      return 1;
    }
  }
  return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
