#define _GNU_SOURCE
#include "executor.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <limits.h>
#include <poll.h>
#include <pwd.h>
#include <security/pam_appl.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/signalfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

/* The interpreter, libc, libpam and all PAM modules come from the guest. */
#define PAM_FUNCTIONS(X) \
    X(pam_start) X(pam_end) X(pam_set_item) X(pam_get_item) X(pam_acct_mgmt) \
    X(pam_setcred) X(pam_open_session) X(pam_close_session) X(pam_putenv) \
    X(pam_getenvlist) X(pam_strerror)

static struct {
#define DECLARE(name) __typeof__(&name) name;
    PAM_FUNCTIONS(DECLARE)
#undef DECLARE
} pam;

static int report_fd;

static bool report(int fd, uint32_t stage, int value) {
    const struct status_record record = {stage, value};
    ssize_t n;
    do {
        n = write(fd, &record, sizeof(record));
    } while (n < 0 && errno == EINTR);
    return n == sizeof(record);
}

static int failure(enum failure_stage stage, int error) {
    report(report_fd, stage, error ? error : EIO);
    return 125;
}

static bool load_pam(void) {
    void *library = dlopen("libpam.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!library) {
        fprintf(stderr, "PAM: %s\n", dlerror());
        return false;
    }
#define LOAD(name)                                                        \
    pam.name = (__typeof__(pam.name))dlsym(library, #name);                 \
    if (!pam.name) {                                                      \
        fprintf(stderr, "PAM: could not resolve %s\n", #name);           \
        return false;                                                     \
    }
    PAM_FUNCTIONS(LOAD)
#undef LOAD
    return true;
}

static int conversation(int count, const struct pam_message **messages,
                        struct pam_response **reply, void *data) {
    (void)data;
    if (count < 1 || count > PAM_MAX_NUM_MSG)
        return PAM_CONV_ERR;
    for (int i = 0; i < count; ++i) {
        if (messages[i]->msg_style != PAM_TEXT_INFO && messages[i]->msg_style != PAM_ERROR_MSG)
            return PAM_CONV_ERR; /* The caller selects the account; there is no password prompt. */
        if (messages[i]->msg)
            fprintf(stderr, "%s\n", messages[i]->msg);
    }
    *reply = calloc((size_t)count, sizeof(**reply));
    return *reply ? PAM_SUCCESS : PAM_BUF_ERR;
}

struct account {
    uid_t uid;
    gid_t gid;
    const char *name;
    const char *home;
    const char *shell;
};

static int pam_default(pam_handle_t *handle, const char *name, const char *value) {
    char *entry;
    if (asprintf(&entry, "%s=%s", name, value) < 0)
        return PAM_BUF_ERR;
    int code = pam.pam_putenv(handle, entry);
    free(entry);
    return code;
}

static int pam_environment(pam_handle_t *handle, const struct account *account,
                           char **first, char **last) {
    const char *const defaults[][2] = {
        {"HOME", account->home}, {"USER", account->name}, {"LOGNAME", account->name},
        {"SHELL", account->shell}, {"PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"},
        {"TERM", "dumb"},
    };
    for (size_t i = 0; i < sizeof(defaults) / sizeof(defaults[0]); ++i) {
        int code = pam_default(handle, defaults[i][0], defaults[i][1]);
        if (code != PAM_SUCCESS)
            return code;
    }
    for (; first != last; ++first) {
        int code = pam.pam_putenv(handle, *first);
        if (code != PAM_SUCCESS)
            return code;
    }
    return PAM_SUCCESS;
}

static int check_user(pam_handle_t *handle, const struct account *account) {
    const void *user;
    int code = pam.pam_get_item(handle, PAM_USER, &user);
    if (code != PAM_SUCCESS)
        return code;
    return user && !strcmp(user, account->name) ? PAM_SUCCESS : PAM_PERM_DENIED;
}

static void pam_error(pam_handle_t *handle, const char *operation, int code) {
    if (code != PAM_SUCCESS)
        fprintf(stderr, "PAM %s: %s (%d)\n", operation, pam.pam_strerror(handle, code), code);
}

static int pam_errno(int code) {
    switch (code) {
    case PAM_PERM_DENIED:
    case PAM_ACCT_EXPIRED:
    case PAM_NEW_AUTHTOK_REQD:
        return EACCES;
    case PAM_USER_UNKNOWN:
        return ENOENT;
    case PAM_BUF_ERR:
        return ENOMEM;
    default:
        return EIO;
    }
}

static void target_failed(int fd, enum failure_stage stage, int error) {
    report(fd, stage, error);
    _exit(125);
}

static void run_target(int fd, const struct account *account, const char *path,
                       char *const argv[], char *const env[], const sigset_t *original) {
    /* PAM modules can open descriptors after the worker's initial pruning. */
    if (syscall(SYS_close_range, 3U, ~0U, 1U << 2) < 0) /* CLOSE_RANGE_CLOEXEC */
        target_failed(fd, STAGE_DESCRIPTORS, errno);
    if (setpgid(0, 0) < 0 || tcsetpgrp(STDIN_FILENO, getpgrp()) < 0)
        target_failed(fd, STAGE_SESSION, errno);
    if (fchown(STDIN_FILENO, account->uid, account->gid) < 0 || fchmod(STDIN_FILENO, 0600) < 0)
        target_failed(fd, STAGE_TERMINAL_OWNERSHIP, errno);
    if (setresgid(account->gid, account->gid, account->gid) < 0)
        target_failed(fd, STAGE_GROUP, errno);
    if (setresuid(account->uid, account->uid, account->uid) < 0)
        target_failed(fd, STAGE_USER, errno);
    if (chdir(account->home) < 0)
        target_failed(fd, STAGE_HOME, errno);
    const struct sigaction action = {.sa_handler = SIG_DFL};
    if (sigaction(SIGPIPE, &action, NULL) < 0 || sigprocmask(SIG_SETMASK, original, NULL) < 0)
        target_failed(fd, STAGE_SIGNALS, errno);
    if (!report(fd, STATUS_EXECUTED, 0))
        _exit(125);
    execve(path, argv, env);
    target_failed(fd, STAGE_EXEC, errno);
}

struct target_result {
    bool executed;
};

/* The child writes its last pre-exec milestone, then either an errno or EOF.
 * The executor's own exec never closes the guardian's launch handshake. */
static void observe_exec(int fd, pid_t child, struct target_result *result) {
    bool attempting = false;
    for (;;) {
        struct status_record record;
        ssize_t n = read(fd, &record, sizeof(record));
        if (n < 0 && errno == EINTR)
            continue;
        if (n == sizeof(record) && record.stage == STATUS_EXECUTED && !attempting) {
            attempting = true;
            continue;
        }
        if (n == sizeof(record)) {
            report(report_fd, record.stage, record.value);
            return;
        }
        if (n != 0) {
            failure(STAGE_EXECUTOR, n < 0 ? errno : EIO);
            return;
        }
        if (attempting) {
            siginfo_t info = {0};
            /* A signal observed this early can end the child before exec. */
            if (waitid(P_PID, child, &info, WEXITED | WNOHANG | WNOWAIT) == 0 &&
                (info.si_pid == 0 || info.si_code == CLD_EXITED))
                result->executed = report(report_fd, STATUS_EXECUTED, 0);
        }
        return;
    }
}

static void hangup(pid_t child) {
    /* The child sets up its group itself. Signal the child directly if it
     * has not reached setpgid yet, and wake a job stopped on the terminal. */
    if (kill(-child, SIGHUP) < 0 && errno == ESRCH)
        kill(child, SIGHUP);
    kill(-child, SIGCONT);
}

static struct target_result supervise(const struct account *account, const char *path,
                                     char *const argv[], char *const env[], int events,
                                     const sigset_t *original) {
    struct target_result result = {0};
    int pipe[2];
    if (pipe2(pipe, O_CLOEXEC) < 0) {
        failure(STAGE_DESCRIPTORS, errno);
        return result;
    }
    pid_t child = fork();
    int fork_error = errno;
    if (child == 0) {
        close(pipe[0]);
        close(report_fd);
        run_target(pipe[1], account, path, argv, env, original);
    }
    close(pipe[1]);
    if (child < 0) {
        failure(STAGE_EXECUTOR, fork_error);
        close(pipe[0]);
        return result;
    }

    struct pollfd fds[] = {{pipe[0], POLLIN, 0}, {events, POLLIN, 0}};
    while (fds[0].fd >= 0) {
        if (poll(fds, 2, -1) < 0) {
            if (errno == EINTR)
                continue;
            break;
        }
        if (fds[1].revents & POLLIN) {
            struct signalfd_siginfo signal;
            if (read(events, &signal, sizeof(signal)) == sizeof(signal) &&
                (signal.ssi_signo == SIGTERM || signal.ssi_signo == SIGHUP))
                hangup(child);
        }
        /* POLLIN alone is just the pre-exec milestone. Wait for closure so
         * observe_exec cannot block while a stop is pending. */
        if (fds[0].revents & (POLLHUP | POLLERR)) {
            observe_exec(pipe[0], child, &result);
            fds[0].fd = -1;
        } else if (fds[0].revents & POLLIN) {
            fds[0].events = 0;
        }
    }
    close(pipe[0]);
    for (;;) {
        int status;
        pid_t reaped = waitpid(child, &status, WNOHANG);
        if (reaped == child) {
            // PAM cleanup can still be running when the host stops observing.
            if (result.executed && WIFEXITED(status))
                report(report_fd, STATUS_EXITED, WEXITSTATUS(status));
            if (result.executed && WIFSIGNALED(status))
                report(report_fd, STATUS_SIGNALED, WTERMSIG(status));
            break;
        }
        if (reaped < 0) {
            if (errno == EINTR)
                continue;
            break;
        }
        struct signalfd_siginfo signal;
        if (read(events, &signal, sizeof(signal)) == sizeof(signal) &&
            (signal.ssi_signo == SIGTERM || signal.ssi_signo == SIGHUP))
            hangup(child);
    }
    /* Session-leader exit hangs up the foreground group. Move the terminal
     * back before closing PAM so that surviving descendants do not get it. */
    if (tcsetpgrp(STDIN_FILENO, getpgrp()) < 0 && errno != ENOTTY)
        perror("PAM shell: restore terminal foreground group");
    return result;
}

static struct target_result start_session(const struct account *account, const char *tty,
                                          char **env_first, char **env_last, const char *path,
                                          char **argv, int events, const sigset_t *original) {
    struct target_result result = {0};
    const struct pam_conv conv = {.conv = conversation};
    pam_handle_t *handle = NULL;
    int code = pam.pam_start("login", account->name, &conv, &handle);
    if (code != PAM_SUCCESS) {
        pam_error(NULL, "start", code);
        failure(STAGE_PAM, pam_errno(code));
        return result;
    }
    bool credentials = false, opened = false;
    const char *operation = "set terminal";
    code = pam.pam_set_item(handle, PAM_TTY, tty);
    if (code != PAM_SUCCESS)
        goto finish;
    operation = "set environment";
    code = pam_environment(handle, account, env_first, env_last);
    if (code != PAM_SUCCESS)
        goto finish;
    operation = "account check";
    code = pam.pam_acct_mgmt(handle, 0);
    if (code != PAM_SUCCESS)
        goto finish;
    operation = "verify account";
    code = check_user(handle, account);
    if (code != PAM_SUCCESS)
        goto finish;

    /* As with systemd, failure to establish optional credentials does not
     * override the account and session stacks' decisions. */
    credentials = true;
    pam_error(handle, "establish credentials", pam.pam_setcred(handle, PAM_ESTABLISH_CRED));
    operation = "open session";
    code = pam.pam_open_session(handle, 0);
    if (code != PAM_SUCCESS)
        goto finish;
    opened = true;
    operation = "verify account";
    code = check_user(handle, account);
    if (code != PAM_SUCCESS)
        goto finish;
    operation = "read environment";
    char **environment = pam.pam_getenvlist(handle);
    if (!environment) {
        code = PAM_BUF_ERR;
        goto finish;
    }
    result = supervise(account, path, argv, environment, events, original);
    for (char **entry = environment; *entry; ++entry)
        free(*entry);
    free(environment);

finish:
    if (code != PAM_SUCCESS) {
        pam_error(handle, operation, code);
        failure(STAGE_PAM, pam_errno(code));
    }
    if (opened)
        pam_error(handle, "close session", pam.pam_close_session(handle, 0));
    if (credentials)
        pam_error(handle, "delete credentials", pam.pam_setcred(handle, PAM_DELETE_CRED));
    pam_error(NULL, "end", pam.pam_end(handle, code));
    return result;
}

static int parse_fd(const char *text) {
    char *end;
    errno = 0;
    long fd = strtol(text, &end, 10);
    if (errno || *end || fd < 3 || fd > INT_MAX)
        return -1;
    return (int)fd;
}

struct request {
    const char *user;
    char *environment[MAX_REQUEST_ENVIRONMENT];
    size_t environment_count;
    const char *path;
    char *argv[MAX_REQUEST_ARGUMENTS + 1];
};

static char *next_string(char **cursor, const char *end) {
    char *start = *cursor;
    char *nul = memchr(start, '\0', (size_t)(end - start));
    if (nul)
        *cursor = nul + 1;
    return nul ? start : NULL;
}

static bool read_request(struct request *request, char *start, size_t length) {
    const char *end = start + length;
    request->user = next_string(&start, end);
    if (!request->user || !*request->user)
        return false;
    for (;;) {
        char *entry = next_string(&start, end);
        if (!entry)
            return false;
        if (!*entry)
            break;
        if (request->environment_count == MAX_REQUEST_ENVIRONMENT)
            return false;
        request->environment[request->environment_count++] = entry;
    }
    if (start == end)
        return true;
    char *path = next_string(&start, end);
    if (!path || *path != '/')
        return false;
    request->path = path;
    size_t count = 0;
    while (start != end) {
        if (count == MAX_REQUEST_ARGUMENTS)
            return false;
        request->argv[count] = next_string(&start, end);
        if (!request->argv[count++])
            return false;
    }
    if (!count)
        request->argv[0] = path;
    return true;
}

int main(int argc, char **argv) {
    if (argc != 3)
        return 125;
    report_fd = parse_fd(argv[1]);
    int input = parse_fd(argv[2]);
    if (report_fd < 0 || input < 0 || report_fd == input)
        return 125;
    if (fcntl(report_fd, F_SETFD, FD_CLOEXEC) < 0)
        return failure(STAGE_DESCRIPTORS, errno);
    if (geteuid() != 0)
        return failure(STAGE_EXECUTOR, EPERM);
    struct stat attributes;
    if (fstat(input, &attributes) < 0)
        return failure(STAGE_EXECUTOR, errno);
    if (!S_ISREG(attributes.st_mode) || attributes.st_size < 1 || attributes.st_size > MAX_REQUEST_BYTES)
        return failure(STAGE_EXECUTOR, EINVAL);
    size_t length = (size_t)attributes.st_size;
    char *data = mmap(NULL, length, PROT_READ, MAP_PRIVATE, input, 0);
    int map_error = errno;
    close(input);
    if (data == MAP_FAILED)
        return failure(STAGE_MEMORY, map_error);
    struct request request = {0};
    if (!read_request(&request, data, length))
        return failure(STAGE_EXECUTOR, EINVAL);

    sigset_t watched, blocked, original;
    sigemptyset(&watched);
    sigaddset(&watched, SIGTERM);
    sigaddset(&watched, SIGHUP);
    sigaddset(&watched, SIGCHLD);
    blocked = watched;
    sigaddset(&blocked, SIGTTOU); /* The child takes the terminal foreground group. */
    const struct sigaction ignore_pipe = {.sa_handler = SIG_IGN};
    if (sigprocmask(SIG_BLOCK, &blocked, &original) < 0 || sigaction(SIGPIPE, &ignore_pipe, NULL) < 0)
        return failure(STAGE_SIGNALS, errno);
    int events = signalfd(-1, &watched, SFD_CLOEXEC);
    if (events < 0)
        return failure(STAGE_SIGNALS, errno);
    char tty[PATH_MAX];
    if (ttyname_r(STDIN_FILENO, tty, sizeof(tty)) || tcgetpgrp(STDIN_FILENO) != getpgrp())
        return failure(STAGE_SESSION, ENOTTY);

    errno = 0;
    struct passwd *pw = getpwnam(request.user);
    if (!pw)
        return failure(STAGE_ACCOUNT, errno ? errno : ENOENT);
    const struct account account = {
        pw->pw_uid, pw->pw_gid, strdup(pw->pw_name), strdup(pw->pw_dir),
        strdup(pw->pw_shell[0] ? pw->pw_shell : "/bin/sh"),
    };
    if (!account.name || !account.home || !account.shell)
        return failure(STAGE_MEMORY, ENOMEM);
    if (account.home[0] != '/')
        return failure(STAGE_HOME, EINVAL);
    if (initgroups(account.name, account.gid) < 0)
        return failure(STAGE_SUPPLEMENTARY_GROUPS, errno);

    const char *path = request.path;
    if (!path) {
        path = account.shell;
        const char *basename = strrchr(path, '/');
        if (path[0] != '/' || !basename[1])
            return failure(STAGE_SHELL, EINVAL);
        if (asprintf(&request.argv[0], "-%s", basename + 1) < 0)
            return failure(STAGE_MEMORY, ENOMEM);
    }

    if (!load_pam())
        return failure(STAGE_EXECUTOR, ENOENT);
    struct target_result result = start_session(&account, tty, request.environment,
        request.environment + request.environment_count, path, request.argv, events, &original);
    return result.executed ? 0 : 125;
}
