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
      As `call`, TRIALS times, against an attacker of the same user (this process).
      Each child is stopped at its exec, before its first instruction (`spawn_held`), so
      the attacker is in the window every time, whatever the machine's load. It takes a
      copy of every descriptor it can (pidfd_getfd, /proc/<pid>/fd/N), lets the child go
      on, keeps trying for as long as the child lives, tries to take what comes over
      every socket it copied, and over every AF_UNIX socket copy tries to send the caller
      a socket of its own. Prints one line of counts; `held` is the calls in which the
      child was still stopped, and still MUSTER, once the first copies were taken.
      `race-trusting` is the control: its caller writes the token into the first socket
      it gets, without the peer check, so the attacker should get it every time.
  python3 -I token_socket.py stall MUSTER TOKEN ARG...                      (Linux only)
      One child held as `race` holds it, and never let go: prints `pid=<child>` and waits,
      for the test to kill this process and see that the child goes with it.

  `claim --token-socket 3`, the token on its way out (TOKEN is the one the test's server
  answers the claim with; OUT is where the child's standard output is written):
  python3 -I token_socket.py claim MUSTER TOKEN OUT ARG...
      One careful claim: the caller takes only a socket whose peer is the child (pid and
      uid), says so with a newline, and reads the token from it. Prints `pid=<child>` at
      once, then one line of counts: `got=1` if the token came, and `stdout_token=1` if
      it was on the child's standard output.
  python3 -I token_socket.py claim-drop MUSTER TOKEN OUT ARG...
      As `claim`, but the caller closes the socket once it has taken it, then prints
      `dropped` and makes the file OUT.dropped, before the counts.
  python3 -I token_socket.py race-claim|race-claim-stdout MUSTER TOKEN TRIALS ARG... (Linux only)
      `race` for a claim: the attacker, with each child stopped at its exec, copies every
      descriptor it can, standard output's pipe included, and reads every copy for as long
      as the child lives. The caller reads the child's standard output only once it has
      exited. `race-claim-stdout` is the control: a plain `claim`, which prints the token
      on standard output, so the attacker should get it there.

  python3 -I token_socket.py probe                                          (Linux only)
      Checks whether this sandbox allows stopping a child at its exec (`ptrace`), and
      copying a dumpable child's descriptors via `pidfd_getfd` and `/proc/<pid>/fd/N`.
      Prints `ok=1`, or `ok=0 reason=<...>` if the sandbox refuses one of them.

The child's environment is this process's, which the test sets.
"""

import array
import ctypes
import errno
import fcntl
import os
import select
import signal
import socket
import stat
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


libc = ctypes.CDLL(None, use_errno=True)
SYS_PIDFD_GETFD = 438
PTRACE_TRACEME, PTRACE_DETACH = 0, 17
PR_SET_PDEATHSIG = 1
# The pids `spawn_held` has started, for `kill_held`.
HELD = []
# A held child's exit code where it may not be traced: this plus ptrace's errno.
NOT_TRACED = 100


def ptrace(request, pid, data):
    return libc.ptrace(
        ctypes.c_long(request), ctypes.c_long(pid), ctypes.c_void_p(0), ctypes.c_void_p(data)
    )


class NotHeld(Exception):
    """The child didn't stop at its exec. `refused` is ptrace's errno if it said no."""

    def __init__(self, status):
        code = os.waitstatus_to_exitcode(status) if not os.WIFSTOPPED(status) else None
        self.refused = code - NOT_TRACED if code is not None and code > NOT_TRACED else None
        super().__init__(f"the child didn't stop at its exec (wait status {status:#x})")


def spawn_held(file, argv, dups):
    """`file argv...` with each `(fd, number)` of `dups` in place, stopped by SIGSTOP at
    its exec: it is the new program, dumpable, and has run none of its instructions.

    A SIGSTOP sent after a plain spawn races the child to the end of that window, and on
    a machine starved of CPU nearly always loses. A traced process stops by itself at its
    exec, so the child asks to be traced, and is let go of with the SIGSTOP to take next:
    from then on nothing traces it, and only a SIGCONT starts it.

    Nothing else would start or end it if this process died first, so the child asks the
    kernel to kill it then (`PR_SET_PDEATHSIG`, which its exec keeps). That is for the end
    of the thread that forked it, so only the main thread may call this."""
    parent = os.getpid()
    pid = os.fork()
    if pid == 0:
        try:
            # Asked too late if the parent is already gone: then end here.
            if libc.prctl(PR_SET_PDEATHSIG, signal.SIGKILL, 0, 0, 0) != 0 or os.getppid() != parent:
                os._exit(NOT_TRACED)
            for fd, number in dups:
                os.dup2(fd, number)
            if ptrace(PTRACE_TRACEME, 0, 0) != 0:
                os._exit(NOT_TRACED + ctypes.get_errno())
            os.execvpe(file, argv, os.environ)
        finally:
            os._exit(NOT_TRACED)
    HELD.append(pid)
    for sig in (signal.SIGTRAP, signal.SIGSTOP):
        _, status = os.waitpid(pid, os.WUNTRACED)
        if not os.WIFSTOPPED(status):
            raise NotHeld(status)
        if os.WSTOPSIG(status) != sig or (
            sig == signal.SIGTRAP and ptrace(PTRACE_DETACH, pid, signal.SIGSTOP) != 0
        ):
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
            raise NotHeld(status)
    return pid


def kill_held(signum, _frame):
    """On SIGTERM or SIGINT: kills every child of `spawn_held`'s that hasn't ended, then
    takes the signal's own course. A SIGKILL can't be caught: for that one there is the
    child's `PR_SET_PDEATHSIG`."""
    for pid in HELD:
        try:
            done, status = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            continue  # Already waited for.
        if not done or os.WIFSTOPPED(status):
            os.kill(pid, signal.SIGKILL)
    signal.signal(signum, signal.SIG_DFL)
    os.kill(os.getpid(), signum)


def is_held(pid, program):
    """Whether `pid` is stopped by a signal and running `program`."""
    try:
        with open(f"/proc/{pid}/stat") as f:
            state = f.read().rpartition(") ")[2][:1]
        return state == "T" and os.path.samefile(f"/proc/{pid}/exe", program)
    except OSError:
        return False


def spawn(muster, args, stdout_pipe=False, with_socket=True, held=False):
    """`muster args... --token-socket 3`: the child, the caller's end of the pair, and
    with `stdout_pipe` the read end of a pipe on the child's standard output.
    Without `with_socket`, `muster args...` and no socket. With `held`, the child is
    stopped at its exec (`spawn_held`)."""
    dups = []
    caller = None
    if with_socket:
        caller, child_end = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
        moved = high(os.dup(child_end.fileno()))
        child_end.close()
        dups.append((moved, 3))
        args = [*args, "--token-socket", "3"]
    out = None
    if stdout_pipe:
        out, write = os.pipe()
        os.set_inheritable(out, False)
        write = high(write)
        dups.append((write, 1))
    if held:
        pid = spawn_held(muster, [muster, *args], dups)
    else:
        actions = [(os.POSIX_SPAWN_DUP2, fd, number) for fd, number in dups]
        pid = os.posix_spawn(muster, [muster, *args], dict(os.environ), file_actions=actions)
    for fd, _number in dups:
        os.close(fd)
    return pid, caller, out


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


def claim_reader(pid, caller, counts, drop=False):
    """Waits for sockets over `caller`; takes the first whose peer is `pid` and this uid
    (a newline says so), and reads the token from it, or with `drop` closes it. Refuses
    every other. What it read."""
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
            if peer(got) != (pid, os.getuid()):
                counts["refused"] += 1
                got.close()
                continue
            got.sendall(b"\n")
            caller.close()
            if drop:
                got.close()
                print("dropped", flush=True)
                if drop is not True:
                    # The test's server waits for this file before it answers the claim.
                    open(drop, "w").close()
                return b""
            got.settimeout(WAIT)
            read = bytearray()
            while True:
                try:
                    chunk = got.recv(4096)
                except OSError:
                    break
                if not chunk:
                    break
                read.extend(chunk)
            got.close()
            return bytes(read)
    caller.close()
    return b""


def drain(fd):
    """All a pipe gives until its end, which must come within WAIT seconds: a write end
    still held, by the child or by a copy someone kept, fails the run."""
    read = bytearray()
    deadline = time.monotonic() + WAIT
    ready = select.poll()
    ready.register(fd, select.POLLIN)
    while True:
        left = deadline - time.monotonic()
        if left <= 0 or not ready.poll(left * 1000):
            sys.exit(f"drain: standard output's pipe gave no end within {WAIT} s: something "
                     "still holds its write end (the child, or a leaked copy of its "
                     "descriptor 1)")
        if not (chunk := os.read(fd, 4096)):
            break
        read.extend(chunk)
    os.close(fd)
    return bytes(read)


def claim(muster, token, out, args, drop=False):
    counts = {"got": 0, "refused": 0, "stdout_token": 0}
    pid, caller, stdout = spawn(muster, args, stdout_pipe=True)
    print(f"pid={pid}", flush=True)
    read = claim_reader(pid, caller, counts, out + ".dropped" if drop else False)
    counts["got"] = int(read == token + b"\n")
    printed = drain(stdout)
    _, status = os.waitpid(pid, 0)
    counts["stdout_token"] = int(token in printed)
    counts["exit"] = os.waitstatus_to_exitcode(status)
    with open(out, "wb") as f:
        f.write(printed)
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


def call(muster, token, args, hold=False):
    counts = {"written": 0, "refused": 0, "unwritten": 0}
    pid, caller, _ = spawn(muster, args)
    careful_caller(pid, caller, token, counts)
    if hold:
        print(f"pid={pid}", flush=True)
    _, status = os.waitpid(pid, 0)
    counts["exit"] = os.waitstatus_to_exitcode(status)
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


def stall(muster, args):
    pid, _caller, _ = spawn(muster, args, held=True)
    print(f"pid={pid}", flush=True)
    time.sleep(WAIT)


def getfd(pidfd, n):
    fd = libc.syscall(SYS_PIDFD_GETFD, pidfd, n, 0)
    return fd if fd >= 0 else None


def probe():
    """Checks whether this sandbox allows stopping a child at its exec (`spawn_held`) and
    copying a dumpable child's descriptors via `pidfd_getfd` (for sockets) and
    `/proc/<pid>/fd/N` (to open a pipe's read end). Prints `ok=1` when all of it works,
    or `ok=0 reason=<...>` when the sandbox refuses a part; raises on any unexpected
    error."""
    sock_a, sock_b = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    pipe_r, pipe_w = os.pipe()
    os.set_inheritable(pipe_r, False)
    sock_st = os.fstat(sock_b.fileno())
    sock_id = (sock_st.st_dev, sock_st.st_ino)
    pipe_st = os.fstat(pipe_r)
    pipe_id = (pipe_st.st_dev, pipe_st.st_ino)
    sock_moved = high(os.dup(sock_b.fileno()))
    sock_b.close()
    pipe_moved = high(pipe_w)
    pid = None
    pidfd = copied_sock = copied_pipe = None
    try:
        try:
            # Held, it never runs; a `spawn_held` that doesn't hold it fails in a second.
            pid = spawn_held("sleep", ["sleep", "1"], [(sock_moved, 3), (pipe_moved, 1)])
        except NotHeld as e:
            if e.refused in (errno.EPERM, errno.EACCES, errno.ENOSYS):
                print(f"ok=0 reason=ptrace:{errno.errorcode[e.refused]}")
                return
            raise
        finally:
            os.close(sock_moved)
            os.close(pipe_moved)
        try:
            pidfd = os.pidfd_open(pid)
        except OSError as e:
            if e.errno in (errno.EPERM, errno.EACCES, errno.ENOSYS):
                print(f"ok=0 reason=pidfd_open:{errno.errorcode.get(e.errno, e.errno)}")
                return
            raise
        fd = libc.syscall(SYS_PIDFD_GETFD, pidfd, 3, 0)
        if fd < 0:
            err = ctypes.get_errno()
            if err in (errno.EPERM, errno.EACCES, errno.ENOSYS):
                print(f"ok=0 reason=pidfd_getfd:{errno.errorcode.get(err, err)}")
                return
            raise OSError(err, os.strerror(err))
        copied_sock = fd
        st = os.fstat(copied_sock)
        if (st.st_dev, st.st_ino) != sock_id:
            raise RuntimeError("pidfd_getfd returned a different descriptor")
        try:
            copied_pipe = os.open(f"/proc/{pid}/fd/1", os.O_RDONLY | os.O_NONBLOCK)
        except OSError as e:
            if e.errno in (errno.EPERM, errno.EACCES, errno.ENOENT):
                if os.waitpid(pid, os.WNOHANG) == (0, 0):
                    print(f"ok=0 reason=proc_fd:{errno.errorcode.get(e.errno, e.errno)}")
                    return
            raise
        st = os.fstat(copied_pipe)
        if (st.st_dev, st.st_ino) != pipe_id:
            raise RuntimeError("/proc/<pid>/fd/1 opened a different descriptor")
        print("ok=1")
    finally:
        for fd in (copied_pipe, copied_sock, pidfd):
            if fd is not None:
                os.close(fd)
        if pid is not None:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                os.waitpid(pid, 0)
            except ChildProcessError:
                pass
        sock_a.close()
        os.close(pipe_r)


def startup_file(pid, fd):
    """A read-only file the child's loader or runtime opens before `main` hides it: the
    loader's cache and the shared libraries it maps, and the child's own maps, which
    glibc's pthread_getattr_np reads for Rust's runtime."""
    path = os.readlink(f"/proc/self/fd/{fd}")
    return fcntl.fcntl(fd, fcntl.F_GETFL) & os.O_ACCMODE == os.O_RDONLY and (
        path in (f"/proc/{pid}/maps", "/etc/ld.so.cache")
        or (path.startswith("/usr/lib/") and ".so" in os.path.basename(path))
    )


def recv_fds_nowait(sock, bufsize, maxfds):
    """Non-blocking recv_fds via recvmsg(..., MSG_DONTWAIT); stdlib socket.recv_fds
    silently ignores its `flags` argument."""
    fds = array.array("i")
    data, ancdata, _flags, _addr = sock.recvmsg(
        bufsize, socket.CMSG_LEN(maxfds * fds.itemsize), socket.MSG_DONTWAIT
    )
    for cmsg_level, cmsg_type, cmsg_data in ancdata:
        if cmsg_level == socket.SOL_SOCKET and cmsg_type == socket.SCM_RIGHTS:
            fds.frombytes(cmsg_data[: len(cmsg_data) - (len(cmsg_data) % fds.itemsize)])
    return data, list(fds)


def send_fds_nowait(sock, buffers, fds):
    """Non-blocking send_fds via sendmsg(..., MSG_DONTWAIT); stdlib socket.send_fds
    silently ignores its `flags` argument."""
    return sock.sendmsg(
        buffers,
        [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", fds))],
        socket.MSG_DONTWAIT,
    )


STOLEN_SOURCES = ("socket", "forged", "stdout", "pipe", "file")


def has_token(data, token):
    """Whether any 8-byte window of `token` appears in `data`."""
    return any(token[i:i + 8] in data for i in range(len(token) - 7))


def attacker(pid, muster, token, counts, stop, stdout_id=None):
    """Copies what it can of `pid`'s descriptors, first while it is held at `muster`'s
    exec, then, once let go, for as long as it lives: reads every copied socket, pipe
    and file, tries to send a forged socket over every AF_UNIX socket copy, and reads any
    descriptor received over a copied socket (counted under `socket`). `stdout_id`, if
    given, is `(st_dev, st_ino)` of the child's standard output pipe, so thefts from it
    are counted under `stdout` rather than `pipe`."""
    pidfd = os.pidfd_open(pid)
    tried = set()
    stolen_by = {source: bytearray() for source in STOLEN_SOURCES}
    forged = []
    pipes = []
    files = []

    def read_pipe(fd):
        """Reads from a pipe only when ready, without setting O_NONBLOCK on a shared
        description."""
        try:
            p = select.poll()
            p.register(fd, select.POLLIN)
            if not any(ev & select.POLLIN for _fd, ev in p.poll(0)):
                return b""
            return os.read(fd, 4096)
        except OSError:
            return b""

    def use(fd, st):
        # Whatever comes over it: data, and any descriptor, read too.
        # Never call os.set_blocking on a copied descriptor: a pidfd_getfd copy shares
        # the child's open file description (both flags and file offset).
        mode = st.st_mode
        if not stat.S_ISSOCK(mode):
            if stat.S_ISFIFO(mode):
                source = "stdout" if (st.st_dev, st.st_ino) == stdout_id else "pipe"
                pipes.append((fd, source))
            else:
                files.append([fd, 0])
            return
        try:
            s = socket.socket(fileno=fd)
        except OSError:
            os.close(fd)
            return
        try:
            for _ in range(3):
                try:
                    data, fds = recv_fds_nowait(s, 4096, 4)
                except (BlockingIOError, OSError):
                    data, fds = b"", []
                stolen_by["socket"].extend(data)
                for got in fds:
                    counts["stolen_sockets"] += 1
                    use_read(got)
            # A socket of its own to the caller, whose peer it reads. Only Unix sockets
            # carry SCM_RIGHTS: on Linux, sendmsg with SCM_RIGHTS on a TCP socket ignores
            # the control message and sends the payload byte onto the HTTP stream, turning
            # a plain claim's request into an empty line (404).
            if s.family == socket.AF_UNIX:
                mine, theirs = socket.socketpair()
                try:
                    send_fds_nowait(s, [b"\n"], [theirs.fileno()])
                    counts["forged_sent"] += 1
                    forged.append(mine)
                except OSError:
                    mine.close()
                theirs.close()
        finally:
            s.close()

    def use_read(fd):
        s = None
        try:
            mode = os.fstat(fd).st_mode
            if stat.S_ISSOCK(mode):
                s = socket.socket(fileno=fd)
                stolen_by["socket"].extend(s.recv(4096, socket.MSG_DONTWAIT))
            elif stat.S_ISFIFO(mode):
                stolen_by["socket"].extend(read_pipe(fd))
            else:
                stolen_by["socket"].extend(os.pread(fd, 4096, 0))
        except OSError:
            pass
        finally:
            if s is not None:
                s.close()
            else:
                os.close(fd)

    first = True
    while not stop.is_set():
        # Standard output (1), whose pipe a claim's caller reads, and 3 to 23, every
        # number on every pass: a number can be closed and opened again for something
        # else (a claim's connection takes `M`'s, 3), so a copy is known by what it is,
        # its file and its access mode, not by its number.
        for n in (1, *range(3, 24)):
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
                    # hides it: copyable, and harmless.
                    counts["late_files"] += 1
                else:
                    # Anything else copied after the child went on: the token could
                    # travel on it, so nothing else may be copyable by then.
                    counts["late_copies"] += 1
                use(fd, st)
        if first:
            first = False
            # Still stopped, so every copy above was taken in the window.
            counts["held"] += int(is_held(pid, muster))
            try:
                os.kill(pid, signal.SIGCONT)
            except ProcessLookupError:
                pass
        for mine in forged:
            try:
                stolen_by["forged"].extend(mine.recv(4096, socket.MSG_DONTWAIT))
            except (BlockingIOError, OSError):
                pass
        for fd, source in pipes:
            stolen_by[source].extend(read_pipe(fd))
        for entry in files:
            try:
                data = os.pread(entry[0], 4096, entry[1])
                entry[1] += len(data)
                stolen_by["file"].extend(data)
            except OSError:
                pass
        time.sleep(0.001)
    for mine in forged:
        try:
            mine.settimeout(0.2)
            stolen_by["forged"].extend(mine.recv(4096))
        except OSError:
            pass
        mine.close()
    for fd, source in pipes:
        while chunk := read_pipe(fd):
            stolen_by[source].extend(chunk)
        os.close(fd)
    for entry in files:
        try:
            if stat.S_ISREG(os.fstat(entry[0]).st_mode):
                while data := os.pread(entry[0], 4096, entry[1]):
                    entry[1] += len(data)
                    stolen_by["file"].extend(data)
            else:
                data = os.pread(entry[0], 4096, entry[1])
                entry[1] += len(data)
                stolen_by["file"].extend(data)
        except OSError:
            pass
        os.close(entry[0])
    os.close(pidfd)
    # Any 8 bytes of the token in what it took counts as a theft, both overall and per
    # source so controls can prove which path leaked it.
    stole_any = False
    for source, buf in stolen_by.items():
        if has_token(bytes(buf), token):
            counts[f"stolen_from_{source}"] += 1
            stole_any = True
    if stole_any:
        counts["stolen"] += 1


def attack(pid, muster, token, counts, stdout_id=None):
    """The attacker on `pid`, started; and what waits for `pid` and then the attacker to
    end, and gives `pid`'s wait status."""
    stop = threading.Event()

    def run():
        try:
            attacker(pid, muster, token, counts, stop, stdout_id)
        except BaseException:
            # It may not have let the child go, and `end` waits for that one's exit.
            try:
                os.kill(pid, signal.SIGCONT)
            except ProcessLookupError:
                pass
            raise

    thief = threading.Thread(target=run, daemon=True)
    thief.start()

    def end():
        _, status = os.waitpid(pid, 0)
        stop.set()
        thief.join(WAIT)
        if thief.is_alive():
            sys.exit(f"the attacker didn't finish within {WAIT} s, so its counts are short")
        return status

    return end


def race(muster, token, trials, args, trusting):
    """`trials` calls against the attacker. A `trusting` caller's are the control."""
    counts = {k: 0 for k in ("held", "written", "refused", "unwritten", "window_copies", "late_copies",
                             "late_files", "forged_sent", "stolen_sockets", "stolen",
                             *(f"stolen_from_{s}" for s in STOLEN_SOURCES))}
    exits = []
    for _ in range(trials):
        pid, caller, _ = spawn(muster, args, held=True)
        end = attack(pid, muster, token, counts)
        careful_caller(pid, caller, token, counts, trusting)
        exits.append(os.waitstatus_to_exitcode(end()))
    counts["exits"] = ",".join(sorted({str(e) for e in exits}))
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


def race_claim(muster, token, trials, args, plain):
    counts = {k: 0 for k in ("held", "got", "refused", "window_copies", "late_copies", "late_files",
                             "forged_sent", "stolen_sockets", "stolen",
                             *(f"stolen_from_{s}" for s in STOLEN_SOURCES), "stdout_token")}
    exits = []
    for _ in range(trials):
        pid, caller, stdout = spawn(muster, args, stdout_pipe=True, with_socket=not plain, held=True)
        stdout_stat = os.fstat(stdout)
        stdout_id = (stdout_stat.st_dev, stdout_stat.st_ino)
        end = attack(pid, muster, token, counts, stdout_id)
        if not plain:
            read = claim_reader(pid, caller, counts)
            counts["got"] += int(read == token + b"\n")
        # Standard output only once the child is gone: the attacker reads first.
        status = end()
        counts["stdout_token"] += int(token in drain(stdout))
        exits.append(os.waitstatus_to_exitcode(status))
    counts["exits"] = ",".join(sorted({str(e) for e in exits}))
    print(" ".join(f"{k}={v}" for k, v in counts.items()))


for sig in (signal.SIGTERM, signal.SIGINT):
    signal.signal(sig, kill_held)
mode = sys.argv[1]
if mode == "probe":
    probe()
    sys.exit(0)
muster, token = sys.argv[2], sys.argv[3].encode()
if mode in ("call", "hold"):
    call(muster, token, sys.argv[4:], mode == "hold")
elif mode == "stall":
    stall(muster, sys.argv[4:])
elif mode in ("race", "race-trusting"):
    race(muster, token, int(sys.argv[4]), sys.argv[5:], mode == "race-trusting")
elif mode in ("claim", "claim-drop"):
    claim(muster, token, sys.argv[4], sys.argv[5:], mode == "claim-drop")
elif mode in ("race-claim", "race-claim-stdout"):
    race_claim(muster, token, int(sys.argv[4]), sys.argv[5:], mode == "race-claim-stdout")
else:
    sys.exit(f"unknown mode {mode}")
