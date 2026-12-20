/* Offline process stand-in: managed daemon -> extension -> fixed Mez helper.
 * No sockets, vendor code, or telemetry are opened by this fixture. */
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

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
        const char *helper = getenv("MEZ_TEST_ROUTE_HELPER"), *home = getenv("MEZ_TEST_HELPER_HOME");
        return helper && home ? resolve_as_writer(helper, home) : 2;
    }
    if (argc != 7) return 2;
    if (getenv("MEZ_TEST_REPEAT_ROUTE") == NULL) return resolve(argv);
    char request;
    while (read(STDIN_FILENO, &request, 1) == 1) {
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
        if (request != 'r' && request != 'h' && request != 'e') return 2;
        int status = request == 'r' ? resolve(argv) : observe(argv, request);
        if (status != 0) return status;
    }
    // Reap any bounded relinker after stdin closes, including on test failure.
    while (waitpid(-1, NULL, 0) > 0 || errno == EINTR) {}
    return 0;
}
