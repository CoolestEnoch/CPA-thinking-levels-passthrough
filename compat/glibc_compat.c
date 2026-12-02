#include <stddef.h>

typedef unsigned int pthread_key_t;

extern int __xstat64(int ver, const char *path, void *buf);
extern int __fxstat64(int ver, int fd, void *buf);

extern int __compat_pthread_key_create(pthread_key_t *key, void (*destructor)(void *));
extern int __compat_pthread_key_delete(pthread_key_t key);
extern int __compat_pthread_setspecific(pthread_key_t key, const void *value);

__asm__(".symver __compat_pthread_key_create,pthread_key_create@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_key_delete,pthread_key_delete@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_setspecific,pthread_setspecific@GLIBC_2.2.5");

/* x86_64 Linux 上 _STAT_VER_LINUX 固定为 1 */
int __wrap_stat64(const char *path, void *buf) {
    return __xstat64(1, path, buf);
}

int __wrap_fstat64(int fd, void *buf) {
    return __fxstat64(1, fd, buf);
}

int __wrap_pthread_key_create(pthread_key_t *key, void (*destructor)(void *)) {
    return __compat_pthread_key_create(key, destructor);
}

int __wrap_pthread_key_delete(pthread_key_t key) {
    return __compat_pthread_key_delete(key);
}

int __wrap_pthread_setspecific(pthread_key_t key, const void *value) {
    return __compat_pthread_setspecific(key, value);
}
