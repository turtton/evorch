/*
 * The `security` stand-in of ADR 0053 (D2), for the pinned Claude Code on macOS.
 *
 * The child's Seatbelt profile keeps every Keychain closed. The pinned CLI composes its credential
 * storage as the Keychain first and `<store>/.credentials.json` second, and runs `security` found
 * through PATH. A `security` that cannot be started makes the CLI's strict Keychain read fail, and
 * the CLI then refuses or skips the refresh write. This program is the only `security` on the
 * child's PATH and says that the Keychain holds no item, so every read and write goes to the file.
 *
 * - `find-generic-password` and `delete-generic-password`: exit 44 ("item not found"), the code
 *   the CLI treats as no item.
 * - anything else (`add-generic-password`, `-i`, `show-keychain-info`, unknown): exit 1, which the
 *   CLI treats as a failed write that is not transient, so it writes the file instead.
 *
 * It reads no file, opens no socket and talks to no service. It never prints, logs or keeps an
 * argument or its input: a `-i` command (which carries the credential, hex-encoded) is read from
 * standard input and discarded, so the CLI's write to the pipe completes before the exit.
 */
#include <string.h>
#include <unistd.h>

#define ITEM_NOT_FOUND 44
#define REFUSED 1
#define DRAIN_LIMIT (1 << 20)

static void drain_stdin(void) {
    char buffer[4096];
    size_t total = 0;
    for (;;) {
        ssize_t got = read(STDIN_FILENO, buffer, sizeof buffer);
        if (got <= 0) return;
        total += (size_t)got;
        if (total >= DRAIN_LIMIT) return;
    }
}

static void say(const char *text) {
    size_t length = strlen(text);
    while (length > 0) {
        ssize_t wrote = write(STDERR_FILENO, text, length);
        if (wrote <= 0) return;
        text += wrote;
        length -= (size_t)wrote;
    }
}

int main(int argc, char **argv) {
    const char *command = argc > 1 ? argv[1] : "";
    if (strcmp(command, "find-generic-password") == 0 || strcmp(command, "delete-generic-password") == 0) {
        say("security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain.\n");
        return ITEM_NOT_FOUND;
    }
    if (strcmp(command, "-i") == 0) drain_stdin();
    say("security: this evorch sandbox has no keychain.\n");
    return REFUSED;
}
