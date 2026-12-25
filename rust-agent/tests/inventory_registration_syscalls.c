/* Linker wrappers provide Linux samples to the unmodified Hemlock runtime. */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/sysinfo.h>
#include <unistd.h>

long __real_sysconf(int name);
int __real_stat(const char *path, struct stat *buf);

long __wrap_sysconf(int name) {
    if (name != _SC_NPROCESSORS_ONLN) {
        return __real_sysconf(name);
    }
    const char *sample = getenv("ORACLE_ACTIVE") ? getenv("ORACLE_CPU") : NULL;
    return sample ? strtol(sample, NULL, 10) : 7;
}

int __wrap_sysinfo(struct sysinfo *info) {
    static unsigned int reads;
    int total = reads++ % 2 == 0;
    const char *sample = getenv("ORACLE_ACTIVE") ? getenv("ORACLE_RAM") : NULL;
    const char *failure = total ? "unavailable-total" : "unavailable-free";
    const char *overflow = total ? "overflow-total" : "overflow-free";
    if (sample && strcmp(sample, failure) == 0) {
        errno = EIO;
        return -1;
    }

    memset(info, 0, sizeof(*info));
    info->mem_unit = total ? 2048 : 1024;
    if (sample && strcmp(sample, "zero") == 0) {
        return 0;
    }
    if (total) {
        info->totalram = 4097;
        if (sample && strcmp(sample, overflow) == 0) {
            info->totalram = 1UL << 40;
        }
    } else {
        info->freeram = 3073;
        info->bufferram = 1023;
        if (sample && strcmp(sample, overflow) == 0) {
            info->freeram = 1UL << 41;
        }
    }
    return 0;
}

int __wrap_stat(const char *path, struct stat *buf) {
    /* Never stat host thermal directories. Match the shell's tree for this tick. */
    if (strcmp(path, "/sys/class/thermal") == 0 || strcmp(path, "/sys/class/hwmon") == 0) {
        const char *root = getenv(getenv("ORACLE_ACTIVE") ? "ORACLE_SYSFS" : "ORACLE_INITIAL_SYSFS");
        if (root) {
            char fixture[4096];
            int n = snprintf(fixture, sizeof(fixture), "%s%s", root, path + strlen("/sys"));
            if (n < 0 || (size_t)n >= sizeof(fixture)) {
                errno = ENAMETOOLONG;
                return -1;
            }
            return __real_stat(fixture, buf);
        }
        if (getenv("ORACLE_CPU_TEMP")) {
            return __real_stat(".", buf);
        }
        errno = ENOENT;
        return -1;
    }
    return __real_stat(path, buf);
}
