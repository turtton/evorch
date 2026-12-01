#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <sys/syscall.h>
#include <unistd.h>

int poll(struct pollfd *fds, nfds_t count, int timeout) {
    int (*real_poll)(struct pollfd *, nfds_t, int) = dlsym(RTLD_NEXT, "poll");
    // In the isolated launch, the zero-time poll of a single pidfd is the
    // liveness check after ExecOk. The handshake polls the socket and pidfd
    // together. Signal via that pidfd and wait for actual death, not a delay.
    if (count == 1 && timeout == 0 && fds[0].events == POLLIN &&
        syscall(SYS_pidfd_send_signal, fds[0].fd, SIGKILL, NULL, 0) == 0) {
        int ready;
        do {
            ready = real_poll(fds, count, -1);
        } while (ready < 0 && errno == EINTR);
        return ready;
    }
    return real_poll(fds, count, timeout);
}
