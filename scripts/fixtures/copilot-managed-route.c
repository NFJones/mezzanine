/* Offline managed daemon and extension host: only local fixture sockets. */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static int write_all(int fd, const char *bytes, size_t len) {
    while (len) {
        ssize_t n = write(fd, bytes, len);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        bytes += n;
        len -= (size_t)n;
    }
    return 0;
}

static int resolve_as_writer(const char *helper, const char *home);

/* One retained writer reads test-owned socket/body pairs. Prefix the socket
 * with '!' to close after submission without receiving the server's reply.
 * '-' closes the host without killing its daemon. */
static int exchange_frames(void) {
    const char *commands = getenv("MEZ_TEST_CLASSIC_COMMAND_FD");
    if (!commands) return 16;
    int command_fd = atoi(commands);
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    char path[sizeof(addr.sun_path) + 2], body[8192], frame[8449];
    while (fgets(path, sizeof(path), stdin)) {
        size_t len = strlen(path);
        if (!len || path[len - 1] != '\n') return 16;
        path[--len] = 0;
        if (!strcmp(path, "-")) return 0;
        if (!strcmp(path, "@route")) {
            const char *helper = getenv("MEZ_TEST_ROUTE_HELPER");
            const char *home = getenv("MEZ_TEST_HELPER_HOME");
            if (!helper || !home || resolve_as_writer(helper, home)) return 16;
            continue;
        }
        if (!strcmp(path, "@end") || !strcmp(path, "@reopen")) {
            const char command = path[1] == 'e' ? 'e' : 's';
            if (write_all(command_fd, &command, 1)) return 16;
            continue;
        }
        int discard_reply = path[0] == '!';
        const char *destination = path + discard_reply;
        if (!*destination || strlen(destination) >= sizeof(addr.sun_path) ||
            !fgets(body, sizeof(body), stdin)) return 17;
        strcpy(addr.sun_path, destination);
        int peer = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (peer < 0) return 18;
        struct timeval timeout = {.tv_sec = 3};
        if (setsockopt(peer, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) ||
            setsockopt(peer, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) ||
            connect(peer, (struct sockaddr *)&addr, sizeof(addr))) return 19;
        len = strlen(body);
        if (!len || body[len - 1] != '\n') return 20;
        int head = snprintf(frame, sizeof(frame),
            "Content-Length: %zu\r\nContent-Type: application/vnd.mezzanine.control+json; version=1\r\n\r\n", --len);
        if (head < 0 || (size_t)head >= sizeof(frame) ||
            write_all(peer, frame, (size_t)head) || write_all(peer, body, len)) return 21;
        if (discard_reply) {
            close(peer);
            if (write_all(STDOUT_FILENO, "reply-discarded\n", 16)) return 31;
            continue;
        }
        size_t used = 0;
        while (used < sizeof(frame) - 1) {
            ssize_t n = read(peer, frame + used, sizeof(frame) - 1 - used);
            if (n < 0 && errno == EINTR) continue;
            if (n <= 0) return 22;
            used += (size_t)n;
            frame[used] = 0;
            char *payload = strstr(frame, "\r\n\r\n");
            if (!payload) continue;
            size_t size;
            if (sscanf(frame, "Content-Length: %zu", &size) != 1 || size > 8192) return 23;
            payload += 4;
            if (used - (size_t)(payload - frame) < size) continue;
            if (write_all(STDOUT_FILENO, payload, size) || write_all(STDOUT_FILENO, "\n", 1)) return 24;
            break;
        }
        close(peer);
        if (used == sizeof(frame) - 1) return 25;
    }
    return 0;
}

static int resolve_as_writer(const char *helper, const char *home) {
    pid_t child = fork();
    if (child < 0) return 4;
    if (child == 0) {
        if (setenv("HOME", home, 1) != 0) _exit(5);
        if (getenv("MEZ_TEST_FORGED_ASSOCIATION") != NULL &&
            setenv("MEZ_PAIRING", getenv("MEZ_TEST_FORGED_ASSOCIATION"), 1) != 0) _exit(5);
        execl(helper, helper, "copilot-pairing-route", (char *)0);
        _exit(6);
    }
    int status;
    pid_t result;
    do { result = waitpid(child, &status, 0); } while (result < 0 && errno == EINTR);
    return result == child && WIFEXITED(status) ? WEXITSTATUS(status) : 7;
}

static int resolve(char **argv) {
    pid_t writer = fork();
    if (writer < 0) return 3;
    if (writer == 0) {
        if (getenv("MEZ_TEST_UNSUPPORTED_WRITER") != NULL)
            _exit(resolve_as_writer(argv[5], argv[6]));
        if (setenv("MEZ_TEST_ROUTE_HELPER", argv[5], 1) != 0 ||
            setenv("MEZ_TEST_HELPER_HOME", argv[6], 1) != 0) _exit(5);
        execl(argv[0], argv[0], "/fixture/preloads/extension_bootstrap.mjs", (char *)0);
        _exit(6);
    }
    int status;
    pid_t result;
    do { result = waitpid(writer, &status, 0); } while (result < 0 && errno == EINTR);
    return result == writer && WIFEXITED(status) ? WEXITSTATUS(status) : 8;
}

/* The managed process is the direct parent of both the hook and its relinker. */
static int observe(char **argv, char request) {
    const char *event = request == 'e' ? "sessionEnd" : "sessionStart";
    const char *payload = request == 'e'
        ? "{\"sessionId\":\"fixture\",\"timestamp\":43,\"reason\":\"complete\"}"
        : request == 's'
            ? "{\"sessionId\":\"fixture\",\"timestamp\":44,\"source\":\"startup\"}"
            : "{\"sessionId\":\"fixture\",\"timestamp\":42,\"source\":\"startup\",\"prompt\":\"PRIVATE\"}";
    size_t length = strlen(payload);
    int input[2];
    if (pipe(input) != 0) return 9;
    pid_t child = fork();
    if (child < 0) return 10;
    if (child == 0) {
        close(input[1]);
        if (dup2(input[0], STDIN_FILENO) < 0) _exit(11);
        close(input[0]);
        execl(argv[5], argv[5], "copilot-route-hook", event, (char *)0);
        _exit(12);
    }
    close(input[0]);
    ssize_t written = write(input[1], payload, length);
    close(input[1]);
    int status;
    pid_t result;
    do { result = waitpid(child, &status, 0); } while (result < 0 && errno == EINTR);
    return written == (ssize_t)length && result == child && WIFEXITED(status) ? WEXITSTATUS(status) : 13;
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "/fixture/preloads/extension_bootstrap.mjs") == 0) {
        if (getenv("MEZ_TEST_MANAGED_WRITER")) return exchange_frames();
        const char *helper = getenv("MEZ_TEST_ROUTE_HELPER"), *home = getenv("MEZ_TEST_HELPER_HOME");
        return helper && home ? resolve_as_writer(helper, home) : 2;
    }
    if (argc != 7) return 2;
    if (getenv("MEZ_TEST_REPEAT_ROUTE") == NULL) return resolve(argv);
    char request;
    while (read(STDIN_FILENO, &request, 1) == 1) {
        if (request == 'x' || request == 'y') {
            int commands[2];
            if (pipe(commands) != 0) return 26;
            pid_t writer = fork();
            if (writer < 0) return 26;
            if (writer == 0) {
                close(commands[0]);
                char fd[32];
                int fd_len = snprintf(fd, sizeof(fd), "%d", commands[1]);
                if (fd_len < 0 || (size_t)fd_len >= sizeof(fd) ||
                    setenv("MEZ_TEST_CLASSIC_COMMAND_FD", fd, 1)) _exit(27);
                if (setenv("MEZ_TEST_ROUTE_HELPER", argv[5], 1) ||
                    setenv("MEZ_TEST_HELPER_HOME", argv[6], 1)) _exit(27);
                char extension[4096];
                int len = snprintf(extension, sizeof(extension), "%s/.copilot/extensions/%s/extension.mjs",
                    argv[6], request == 'x' ? "mezzanine" : "unrelated");
                if (len < 0 || (size_t)len >= sizeof(extension) || setenv("EXTENSION_PATH", extension, 1)) _exit(27);
                if (setenv("SESSION_ID", "fixture", 1) || setenv("MEZ_TEST_MANAGED_WRITER", "1", 1)) _exit(27);
                execl(argv[0], argv[0], "/fixture/preloads/extension_bootstrap.mjs", (char *)0);
                _exit(28);
            }
            close(commands[1]);
            char command;
            ssize_t n;
            do {
                n = read(commands[0], &command, 1);
                if (n == 1 && ((command != 'e' && command != 's') || observe(argv, command))) return 29;
            } while (n > 0 || (n < 0 && errno == EINTR));
            close(commands[0]);
            if (n < 0) return 29;
            int status;
            pid_t result;
            do { result = waitpid(writer, &status, 0); } while (result < 0 && errno == EINTR);
            if (result != writer || !WIFEXITED(status) || WEXITSTATUS(status)) return 29;
            if (write_all(STDOUT_FILENO, "writer-exited\n", 14)) return 30;
            continue;
        }
        if (request == 'w') {
            // Deliver an already queued record without producing a new hook.
            pid_t worker = fork();
            if (worker < 0) return 14;
            if (worker == 0) {
                execl(argv[5], argv[5], "copilot-pairing-worker", (char *)0);
                _exit(15);
            }
            continue;
        }
        if (request != 'r' && request != 'h' && request != 'e' && request != 's') return 2;
        int status = request == 'r' ? resolve(argv) : observe(argv, request);
        if (status != 0) return status;
    }
    // Reap any bounded relinker after stdin closes, including on test failure.
    while (waitpid(-1, NULL, 0) > 0 || errno == EINTR) {}
    return 0;
}
