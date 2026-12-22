/*
 * The macOS launcher between an owner and its target (ADR 0052, step 5).
 *
 * The owner executes it as `launcher <fault> <control fd> <program> <args...>`
 * with the target's environment, directory and standard streams; the states
 * and the protocol are described in `owned/launcher.rs`. It is a separate,
 * small image so that executing it costs little: the kernel validates the
 * whole image on every exec, which takes about a millisecond per megabyte.
 */
#include <errno.h>
#include <libproc.h>
#include <limits.h>
#include <mach/mach.h>
#include <signal.h>
#include <spawn.h>
#include <stdlib.h>
#include <string.h>
#include <sys/event.h>
#include <sys/proc_info.h>
#include <sys/wait.h>
#include <unistd.h>

enum {
    READY = 'R',
    ACK = 'A',
    EXECUTED = 'X',
    EXEC_FAILED = 'E',
    STATUS = 'S',
    LAUNCHER_FAILED = 125,
};

static const int stop_signals[] = {SIGPIPE, SIGINT, SIGTERM, SIGHUP, SIGQUIT};
#define STOP_SIGNALS (sizeof stop_signals / sizeof stop_signals[0])

static int write_all(int fd, const unsigned char *bytes, size_t length) {
    while (length > 0) {
        ssize_t written = write(fd, bytes, length);
        if (written > 0) {
            bytes += written;
            length -= (size_t)written;
        } else if (written < 0 && errno == EINTR) {
            continue;
        } else {
            return 0;
        }
    }
    return 1;
}

/* A message: its tag and four little-endian bytes. */
static int send_message(int fd, unsigned char tag, int value) {
    unsigned int bits = (unsigned int)value;
    unsigned char message[5] = {
        tag,
        (unsigned char)(bits & 0xff),
        (unsigned char)((bits >> 8) & 0xff),
        (unsigned char)((bits >> 16) & 0xff),
        (unsigned char)((bits >> 24) & 0xff),
    };
    return write_all(fd, message, sizeof message);
}

static ssize_t read_byte(int fd, unsigned char *byte) {
    for (;;) {
        ssize_t got = read(fd, byte, 1);
        if (got < 0 && errno == EINTR) {
            continue;
        }
        return got;
    }
}

/*
 * The members of this process's group, from the kernel, this process among
 * them; a zombie is listed until it is reaped. The count, or -1 when the
 * listing failed or did not fit.
 */
static int group_members(pid_t *members, int capacity) {
    int bytes = proc_listpids(PROC_PGRP_ONLY, (uint32_t)getpgrp(), members,
                              capacity * (int)sizeof members[0]);
    if (bytes < 0 || bytes >= capacity * (int)sizeof members[0]) {
        return -1;
    }
    return bytes / (int)sizeof members[0];
}

/*
 * Owner loss or a failure of the control channel (ADR 0053 D4): kills every
 * other member of the group, reaps its own child, and exits only once the
 * kernel lists no member but itself. Until then its pid, the group id, is not
 * reused, so a restarted core that finds it running waits for it, and one that
 * finds it gone knows the group is empty. A listing that fails is retried; the
 * launcher never exits while it cannot tell.
 */
static void __attribute__((noreturn)) stop_group(void) {
    enum { CAPACITY = 4096 };
    static pid_t members[CAPACITY];
    pid_t self = getpid();
    for (;;) {
        int count = group_members(members, CAPACITY);
        int others = 0;
        for (int i = 0; i < count; i++) {
            if (members[i] != self) {
                kill(members[i], SIGKILL);
                others++;
            }
        }
        while (waitpid(-1, NULL, WNOHANG) > 0) {
        }
        if (count > 0 && others == 0) {
            _exit(LAUNCHER_FAILED);
        }
        /* A member that was just killed becomes a zombie and is then reaped by
         * its parent (this process for the target, launchd for the others). */
        usleep(2000);
    }
}

/*
 * Closes every descriptor except the standard streams and `control`, from the
 * kernel's list of this process's descriptors, or one by one up to the
 * descriptor limit when the list does not fit.
 */
static void close_other_descriptors(int control) {
    enum { ENTRIES = 4096 };
    static struct proc_fdinfo listing[ENTRIES];
    int size = (int)sizeof listing;
    int bytes = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, listing, size);
    if (bytes > 0 && bytes < size) {
        int count = bytes / (int)sizeof listing[0];
        for (int i = 0; i < count; i++) {
            int fd = listing[i].proc_fd;
            if (fd > 2 && fd != control) {
                close(fd);
            }
        }
    } else {
        int limit = getdtablesize();
        for (int fd = 3; fd < limit; fd++) {
            if (fd != control) {
                close(fd);
            }
        }
    }
}

/*
 * Leaves the task only its bootstrap port among the Mach ports a child
 * inherits (ADR 0052, profile item 6): no exception port and no registered
 * port, so every service the target reaches goes through the profile's
 * `mach-lookup` rule. The target inherits this state from the launcher.
 */
static int reset_inherited_ports(void) {
    mach_port_t task = mach_task_self();
    kern_return_t result = task_set_exception_ports(
        task, EXC_MASK_ALL, MACH_PORT_NULL, EXCEPTION_DEFAULT, THREAD_STATE_NONE);
    if (result == KERN_SUCCESS) {
        result = mach_ports_register(task, NULL, 0);
    }
    return result == KERN_SUCCESS;
}

/*
 * Spawns the target in this group with only the standard streams, the stop
 * signals at their default action and no signal blocked. 0 and the pid, or the
 * error of executing it.
 */
static int spawn(char **target, char **envp, pid_t *child) {
    posix_spawnattr_t attributes;
    posix_spawn_file_actions_t actions;
    int error = posix_spawnattr_init(&attributes);
    if (error != 0) {
        return error;
    }
    error = posix_spawn_file_actions_init(&actions);
    if (error != 0) {
        posix_spawnattr_destroy(&attributes);
        return error;
    }
    sigset_t defaults;
    sigemptyset(&defaults);
    for (size_t i = 0; i < STOP_SIGNALS; i++) {
        sigaddset(&defaults, stop_signals[i]);
    }
    sigaddset(&defaults, SIGCHLD);
    sigset_t unblocked;
    sigemptyset(&unblocked);
    int steps[] = {
        posix_spawnattr_setflags(
            &attributes,
            POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK),
        posix_spawnattr_setsigdefault(&attributes, &defaults),
        posix_spawnattr_setsigmask(&attributes, &unblocked),
        posix_spawn_file_actions_addinherit_np(&actions, 0),
        posix_spawn_file_actions_addinherit_np(&actions, 1),
        posix_spawn_file_actions_addinherit_np(&actions, 2),
    };
    for (size_t i = 0; i < sizeof steps / sizeof steps[0] && error == 0; i++) {
        error = steps[i];
    }
    if (error == 0) {
        error = posix_spawnp(child, target[0], &actions, &attributes, target, envp);
    }
    posix_spawn_file_actions_destroy(&actions);
    posix_spawnattr_destroy(&attributes);
    return error;
}

/*
 * Steps 4 and 5: reports the target's status once, and kills the group on
 * end-of-file or any failure of the control channel.
 */
static void __attribute__((noreturn)) supervise(int control, int queue, pid_t target) {
    int reported = 0;
    for (;;) {
        if (!reported) {
            int status = 0;
            pid_t reaped = waitpid(target, &status, WNOHANG);
            if (reaped == target) {
                if (!send_message(control, STATUS, status)) {
                    stop_group();
                }
                reported = 1;
            } else if (reaped < 0) {
                if (errno == EINTR) {
                    continue;
                }
                stop_group();
            }
        }
        struct kevent fired;
        int count = kevent(queue, NULL, 0, &fired, 1, NULL);
        if (count < 0) {
            if (errno == EINTR) {
                continue;
            }
            stop_group();
        }
        if (count == 1 && fired.filter == EVFILT_READ) {
            unsigned char byte;
            ssize_t got = read_byte(control, &byte);
            if (got == 0 || (got < 0 && errno != EAGAIN)) {
                stop_group();
            }
        }
    }
}

int main(int argc, char **argv, char **envp) {
    if (argc < 4) {
        _exit(LAUNCHER_FAILED);
    }
    int exit_before_ready = strcmp(argv[1], "exit-before-ready") == 0;
    int exit_after_ack = strcmp(argv[1], "exit-after-ack") == 0;
    int truncate_exec_report = strcmp(argv[1], "truncate-exec-report") == 0;
    char *end = NULL;
    errno = 0;
    long parsed = strtol(argv[2], &end, 10);
    if (errno != 0 || end == argv[2] || *end != '\0' || parsed <= 2 || parsed > INT_MAX) {
        _exit(LAUNCHER_FAILED);
    }
    int control = (int)parsed;
    char **target = argv + 3;

    sigset_t unblocked;
    sigemptyset(&unblocked);
    sigprocmask(SIG_SETMASK, &unblocked, NULL);
    for (size_t i = 0; i < STOP_SIGNALS; i++) {
        signal(stop_signals[i], SIG_IGN);
    }
    signal(SIGCHLD, SIG_DFL);
    close_other_descriptors(control);
    if (exit_before_ready || !reset_inherited_ports()) {
        _exit(LAUNCHER_FAILED);
    }
    if (!send_message(control, READY, (int)getpid())) {
        _exit(LAUNCHER_FAILED);
    }
    unsigned char ack = 0;
    if (read_byte(control, &ack) != 1 || ack != ACK) {
        _exit(LAUNCHER_FAILED);
    }
    if (exit_after_ack) {
        _exit(LAUNCHER_FAILED);
    }
    if (truncate_exec_report) {
        const unsigned char part[2] = {EXECUTED, 0};
        write_all(control, part, sizeof part);
        _exit(LAUNCHER_FAILED);
    }
    int queue = kqueue();
    if (queue < 0) {
        _exit(LAUNCHER_FAILED);
    }
    /* Registered before the spawn, so the target's exit cannot be missed. */
    struct kevent changes[2];
    EV_SET(&changes[0], (uintptr_t)control, EVFILT_READ, EV_ADD, 0, 0, NULL);
    EV_SET(&changes[1], SIGCHLD, EVFILT_SIGNAL, EV_ADD, 0, 0, NULL);
    if (kevent(queue, changes, 2, NULL, 0, NULL) < 0) {
        _exit(LAUNCHER_FAILED);
    }
    pid_t child = 0;
    int error = spawn(target, envp, &child);
    if (error != 0) {
        /* Nothing runs; the owner kills and reaps the launcher. */
        send_message(control, EXEC_FAILED, error);
        unsigned char byte;
        while (read_byte(control, &byte) > 0) {
        }
        _exit(LAUNCHER_FAILED);
    }
    for (int stream = 0; stream <= 2; stream++) {
        close(stream);
    }
    if (!send_message(control, EXECUTED, (int)child)) {
        stop_group();
    }
    supervise(control, queue, child);
}
