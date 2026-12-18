#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        return 2;
    }
    // Request write access without creating, truncating or changing the marker.
    int fd = open(argv[1], O_RDWR | O_NOFOLLOW);
    if (fd < 0) {
        if (errno == EPERM || errno == EACCES) {
            return 77;
        }
        perror("open marker");
        return 1;
    }
    char marker;
    ssize_t count = read(fd, &marker, 1);
    close(fd);
    return count == 1 && marker == 'x' ? 0 : 1;
}
