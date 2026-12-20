/* Offline process stand-in: managed daemon -> extension -> fixed Mez helper.
 * No sockets, vendor code, or telemetry are opened by this fixture. */
#include <errno.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

static int resolve(char **argv) {
    pid_t writer = fork();
    if (writer < 0) return 3;
    if (writer == 0) {
        pid_t helper = fork();
        if (helper < 0) _exit(4);
        if (helper == 0) {
            if (setenv("HOME", argv[6], 1) != 0) _exit(5);
            if (getenv("MEZ_TEST_FORGED_ASSOCIATION") != NULL &&
                setenv("MEZ_PAIRING", getenv("MEZ_TEST_FORGED_ASSOCIATION"), 1) != 0) _exit(5);
            execl(argv[5], argv[5], "copilot-pairing-route", (char *)0);
            _exit(6);
        }
        int status;
        pid_t result;
        do { result = waitpid(helper, &status, 0); } while (result < 0 && errno == EINTR);
        _exit(result == helper && WIFEXITED(status) ? WEXITSTATUS(status) : 7);
    }
    int status;
    pid_t result;
    do { result = waitpid(writer, &status, 0); } while (result < 0 && errno == EINTR);
    return result == writer && WIFEXITED(status) ? WEXITSTATUS(status) : 8;
}

int main(int argc, char **argv) {
    if (argc != 7) return 2;
    if (getenv("MEZ_TEST_REPEAT_ROUTE") == NULL) return resolve(argv);
    char request;
    while (read(STDIN_FILENO, &request, 1) == 1) {
        if (request != 'r') return 2;
        int status = resolve(argv);
        if (status != 0) return status;
    }
    return 0;
}
