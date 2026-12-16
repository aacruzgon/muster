"""The caller's side of `muster ... --token-socket 3`, for tests/token_fd.rs.

Python, because the caller receives a descriptor (SCM_RIGHTS) and reads its peer's
credentials, which Rust's standard library can't do and the workspace's `unsafe` ban
keeps nix's raw descriptors from doing in a test.

usage:
  python3 -I token_socket.py call MUSTER TOKEN ARG...
      One careful call: `MUSTER ARG... --token-socket 3`, the token written only into
      a socket whose peer is the child (pid and uid). Prints one line of counts.
  python3 -I token_socket.py hold MUSTER TOKEN ARG...
      As `call`, but prints `pid=<child>` as soon as the token is written, before it
      waits for the child, so the test can look at the child while it runs.
  python3 -I token_socket.py race|race-trusting MUSTER TOKEN TRIALS ARG...    (Linux only)
      As `call`, TRIALS times, against an attacker of the same user (this process)
      that stops each child right after its exec, takes a copy of every descriptor it
      can (pidfd_getfd, /proc/<pid>/fd/N) while it is dumpable, keeps trying for as long
      as the child lives, and with every socket it copied tries to take what comes over
      it and to send the caller a socket of its own. Prints one line of counts.
      `race-trusting` is the control: its caller writes the token into the first socket
      it gets, without the peer check, so the attacker should get it.

The child's environment is this process's, which the test sets.
"""

import ctypes
import errno
import fcntl
import os
import select
import signal
import socket
import struct
import sys
import threading
import time

WAIT = 15


def high(fd):
    """The descriptor moved to 50 or above, so dup2 onto 3 is never a no-op."""
    moved = fcntl.fcntl(fd, fcntl.F_DUPFD_CLOEXEC, 50)
    os.close(fd)
    return moved


def peer(sock):
    """The pid and uid of a Unix socket's peer."""
    if sys.platform == "darwin":
        sol_local, local_peercred, local_peerpid = 0, 0x001, 0x002
        pid = struct.unpack("i", sock.getsockopt(sol_local, local_peerpid, 4))[0]
        # struct xucred: u_int cr_version; uid_t cr_uid; ...
        cred = sock.getsockopt(sol_local, local_peercred, 76)
        uid = struct.unpack_from("I", cred, 4)[0]
        return pid, uid
    pid, uid, _gid = struct.unpack("iII", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    return pid, uid


def spawn(muster, args):
    """`muster args... --token-socket 3`: the child, and the caller's end of the pair."""
    caller, child_end = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    moved = high(os.dup(child_end.fileno()))
    child_end.close()
    pid = os.posix_spawn(
        muster,
        [muster, *args, "--token-socket", "3"],
        dict(os.environ),
        file_actions=[(os.POSIX_SPAWN_DUP2, moved, 3)],
    )
    os.close(moved)
    return pid, caller


def careful_caller(pid, caller, token, counts, trusting=False):
    """Waits for sockets over `caller`; writes the token into the first whose peer is
    `pid` and this uid, and refuses every other. A `trusting` caller doesn't check."""
    caller.settimeout(WAIT)
    deadline = time.monotonic() + WAIT
    while time.monotonic() < deadline:
        try:
            _data, fds, _flags, _addr = socket.recv_fds(caller, 1, 4)
        except (TimeoutError, OSError):
            break
        if not fds and not _data:
            break
        for fd in fds:
            got = socket.socket(fileno=fd)
            if trusting or peer(got) == (pid, os.getuid()):
                got.sendall(token + b"\n")
                got.close()
                counts["written"] += 1
                caller.close()
                return
            counts["refused"] += 1
            got.close()
    counts["unwritten"] += 1
    caller.close()


def call(muster, token, args, hold=False):
    counts = {"written": 0, "refused": 0, "unwritten": 0}
    pid, caller = spawn(muster, args)
    careful_caller(pid, caller, token, counts)
    if hold:
        print(f"pid={pid}", flush=True)
    _, status = os.waitpid(pid, 0)
    counts["exit"] = os.waitstatus_to_exitcode(status)
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


libc = ctypes.CDLL(None, use_errno=True)
SYS_PIDFD_GETFD = 438


def getfd(pidfd, n):
    fd = libc.syscall(SYS_PIDFD_GETFD, pidfd, n, 0)
    return fd if fd >= 0 else None


def startup_file(pid, fd):
    """A read-only file the child's loader or runtime opens before `main` hides it: the
    loader's cache and the shared libraries it maps, and the child's own maps, which
    glibc's pthread_getattr_np reads for Rust's runtime."""
    path = os.readlink(f"/proc/self/fd/{fd}")
    return fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY and (
        path in (f"/proc/{pid}/maps", "/etc/ld.so.cache")
        or (path.startswith("/usr/lib/") and ".so" in os.path.basename(path))
    )


def attacker(pid, token, counts, stop):
    """Copies what it can of `pid`'s descriptors, for as long as it lives, and tries
    every socket copy both ways."""
    try:
        pidfd = os.pidfd_open(pid)
    except OSError:
        os.kill(pid, signal.SIGCONT)
        return
    tried = set()
    stolen = bytearray()
    forged = []

    def use(fd):
        # Whatever comes over it: data, and any descriptor, read too.
        try:
            os.set_blocking(fd, False)
            s = socket.socket(fileno=fd)
        except OSError:
            os.close(fd)
            return
        try:
            for _ in range(3):
                try:
                    data, fds, _f, _a = socket.recv_fds(s, 4096, 4, socket.MSG_DONTWAIT)
                except (BlockingIOError, OSError):
                    data, fds = b"", []
                stolen.extend(data)
                for got in fds:
                    counts["stolen_sockets"] += 1
                    use_read(got)
            # A socket of its own to the caller, whose peer it reads.
            mine, theirs = socket.socketpair()
            try:
                socket.send_fds(s, [b"\n"], [theirs.fileno()])
                counts["forged_sent"] += 1
                forged.append(mine)
            except OSError:
                mine.close()
            theirs.close()
        finally:
            s.close()

    def use_read(fd):
        try:
            os.set_blocking(fd, False)
            stolen.extend(os.read(fd, 4096))
        except OSError:
            pass
        finally:
            os.close(fd)

    first = True
    while not stop.is_set():
        # 3 to 23, every number on every pass: a number can be closed and opened again
        # for something else, so a copy is known by what it is, its file and its access
        # mode, not by its number.
        for n in range(3, 24):
            for how in ("getfd", "proc"):
                fd = None
                if how == "getfd":
                    fd = getfd(pidfd, n)
                else:
                    try:
                        fd = os.open(f"/proc/{pid}/fd/{n}", os.O_RDONLY | os.O_NONBLOCK)
                    except OSError:
                        fd = None
                if fd is None:
                    continue
                st = os.fstat(fd)
                key = (st.st_dev, st.st_ino, fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE)
                if key in tried:
                    os.close(fd)
                    continue
                tried.add(key)
                if first:
                    counts["window_copies"] += 1
                elif startup_file(pid, fd):
                    # A file the child's loader or runtime opens read-only before `main`
                    # hides it (the SIGSTOP can land while it is still in ld.so):
                    # copyable, and harmless.
                    counts["late_files"] += 1
                else:
                    # Anything else copied after the child went on: the token could
                    # travel on it, so nothing else may be copyable by then.
                    counts["late_copies"] += 1
                use(fd)
        if first:
            first = False
            os.kill(pid, signal.SIGCONT)
        for mine in forged:
            try:
                mine.setblocking(False)
                stolen.extend(mine.recv(4096))
            except (BlockingIOError, OSError):
                pass
        time.sleep(0.001)
    for mine in forged:
        try:
            mine.settimeout(0.2)
            stolen.extend(mine.recv(4096))
        except OSError:
            pass
        mine.close()
    os.close(pidfd)
    # Any 8 bytes of the token in what it took counts as a theft.
    taken = bytes(stolen)
    if any(token[i:i + 8] in taken for i in range(len(token) - 7)):
        counts["stolen"] += 1


def race(muster, token, trials, args, trusting):
    counts = {k: 0 for k in ("written", "refused", "unwritten", "window_copies", "late_copies",
                             "late_files", "forged_sent", "stolen_sockets", "stolen")}
    exits = []
    for _ in range(trials):
        pid, caller = spawn(muster, args)
        # Stopped right after its exec: the dumpable window, held open.
        os.kill(pid, signal.SIGSTOP)
        stop = threading.Event()
        thief = threading.Thread(target=attacker, args=(pid, token, counts, stop), daemon=True)
        thief.start()
        careful_caller(pid, caller, token, counts, trusting)
        _, status = os.waitpid(pid, 0)
        stop.set()
        thief.join(5)
        exits.append(os.waitstatus_to_exitcode(status))
    counts["exits"] = ",".join(sorted({str(e) for e in exits}))
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


mode, muster, token = sys.argv[1], sys.argv[2], sys.argv[3].encode()
if mode in ("call", "hold"):
    call(muster, token, sys.argv[4:], mode == "hold")
elif mode in ("race", "race-trusting"):
    race(muster, token, int(sys.argv[4]), sys.argv[5:], mode == "race-trusting")
else:
    sys.exit(f"unknown mode {mode}")
