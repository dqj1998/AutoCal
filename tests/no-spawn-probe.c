#include <arpa/inet.h>
#include <errno.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <sys/socket.h>
#include <unistd.h>

extern char **environ;

int main(int argc, char **argv) {
    if (argc == 3 && strcmp(argv[1], "--network") == 0) {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        if (fd < 0) return 9;
        struct sockaddr_in address = {
            .sin_family = AF_INET,
            .sin_port = htons((unsigned short)atoi(argv[2])),
            .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
        };
        int result = connect(fd, (struct sockaddr *)&address, sizeof(address));
        int denied = result == -1 && errno == EPERM;
        close(fd);
        return denied ? 0 : 10;
    }
    if (argc == 6 && strcmp(argv[1], "--files") == 0) {
        for (int i = 2; i < 5; i++) {
            FILE *file = fopen(argv[i], "w");
            int allowed = i == 2 && strcmp(argv[5], "allow-marker") == 0;
            if (file != NULL) {
                if (!allowed) {
                    fclose(file);
                    fprintf(stderr, "protected path was writable\n");
                    return 5;
                }
                fputs("native marker\n", file);
                if (fclose(file) != 0) return 6;
            } else if (allowed || errno != EPERM) {
                fprintf(stderr, "unexpected file access result\n");
                return 7;
            }
        }
        return 0;
    }
    if (argc != 1) return 97;
    pid_t pid = fork();
    if (pid == 0) _exit(97);
    if (pid > 0) {
        waitpid(pid, NULL, 0);
        fprintf(stderr, "fork unexpectedly succeeded\n");
        return 1;
    }
    if (errno != EPERM) return 2;
    char *args[] = {argv[0], "child", NULL};
    int error = posix_spawn(&pid, argv[0], NULL, NULL, args, environ);
    if (error == 0) {
        waitpid(pid, NULL, 0);
        fprintf(stderr, "self posix_spawn unexpectedly succeeded\n");
        return 3;
    }
    if (error != EPERM) return 4;
    char *exec_args[] = {"/usr/bin/true", NULL};
    execve(exec_args[0], exec_args, environ);
    if (errno != EPERM) return 8;
    puts("PASS fork and self-posix_spawn denied");
    return 0;
}
