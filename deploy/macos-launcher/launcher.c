// The program launchd starts for a Mac job that needs the external disk: "Muster Nightly"
// (deploy/macos-nightly) and "Muster Backup" (deploy/backup), each built by build.sh.
//
// macOS's privacy control (TCC) guards external disks under launchd. It never asks about a
// system program such as /bin/bash or /usr/bin/python3, it just refuses, and Full Disk Access
// for one of those would cover every script on the Mac. So launchd starts this program, which
// the user can allow on removable volumes by itself. It runs the job's script as its child,
// not in its place, so TCC holds this program responsible for what the script and the
// programs it starts open. It takes no arguments and runs only the command built into it.
//
// The build defines:
//   LAUNCHER_NAME         the name in its error messages
//   LAUNCHER_INTERPRETER  the program that runs the script
//   LAUNCHER_OPTION       the interpreter's option, before the script
//   LAUNCHER_SCRIPT       the script: a path under the user's home, or an absolute one
//   LAUNCHER_ARGUMENT     optional: the script's argument

#include <errno.h>
#include <limits.h>
#include <pwd.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef LAUNCHER_ARGUMENT
#define LAUNCHER_ARGUMENT NULL // ends argv after the script
#endif

extern char **environ;

static volatile sig_atomic_t child;

static void forward(int sig) {
  if (child > 0) kill(child, sig);
}

int main(void) {
  char script[PATH_MAX];
  if (LAUNCHER_SCRIPT[0] == '/') {
    snprintf(script, sizeof script, "%s", LAUNCHER_SCRIPT);
  } else {
    // From the password database, not $HOME, which whoever starts the program can set.
    const struct passwd *user = getpwuid(getuid());
    if (user == NULL) {
      fprintf(stderr, "%s: no home directory for uid %u\n", LAUNCHER_NAME, getuid());
      return 1;
    }
    snprintf(script, sizeof script, "%s/%s", user->pw_dir, LAUNCHER_SCRIPT);
  }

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

  char *argv[] = {LAUNCHER_INTERPRETER, LAUNCHER_OPTION, script, LAUNCHER_ARGUMENT, NULL};
  pid_t pid;
  int error = posix_spawn(&pid, argv[0], NULL, &attr, argv, environ);
  posix_spawnattr_destroy(&attr);
  if (error != 0) {
    fprintf(stderr, "%s: can't start %s: %s\n", LAUNCHER_NAME, argv[0], strerror(error));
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
      fprintf(stderr, "%s: waitpid: %s\n", LAUNCHER_NAME, strerror(errno));
      return 1;
    }
  }
  return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
