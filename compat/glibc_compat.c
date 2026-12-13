#include <stddef.h>

typedef unsigned long int pthread_t;
typedef unsigned int pthread_key_t;

extern int __xstat64(int ver, const char *path, void *buf);
extern int __fxstat64(int ver, int fd, void *buf);

extern int __compat_pthread_key_create(pthread_key_t *key, void (*destructor)(void *));
extern int __compat_pthread_key_delete(pthread_key_t key);
extern int __compat_pthread_setspecific(pthread_key_t key, const void *value);
extern int __compat_pthread_create(pthread_t *thread, const void *attr, void *(*start_routine)(void *), void *arg);
extern int __compat_pthread_join(pthread_t thread, void **retval);
extern int __compat_pthread_detach(pthread_t thread);
extern int __compat_pthread_getattr_np(pthread_t thread, void *attr);
extern int __compat_pthread_attr_setstacksize(void *attr, size_t stacksize);
extern int __compat_pthread_attr_getstack(const void *attr, void **stackaddr, size_t *stacksize);
extern int __compat_pthread_attr_getguardsize(const void *attr, size_t *guardsize);
extern void *__compat_dlsym(void *handle, const char *symbol);

__asm__(".symver __compat_pthread_key_create,pthread_key_create@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_key_delete,pthread_key_delete@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_setspecific,pthread_setspecific@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_create,pthread_create@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_join,pthread_join@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_detach,pthread_detach@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_getattr_np,pthread_getattr_np@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_attr_setstacksize,pthread_attr_setstacksize@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_attr_getstack,pthread_attr_getstack@GLIBC_2.2.5");
__asm__(".symver __compat_pthread_attr_getguardsize,pthread_attr_getguardsize@GLIBC_2.2.5");
__asm__(".symver __compat_dlsym,dlsym@GLIBC_2.2.5");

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

int __wrap_pthread_create(pthread_t *thread, const void *attr, void *(*start_routine)(void *), void *arg) {
    return __compat_pthread_create(thread, attr, start_routine, arg);
}

int __wrap_pthread_join(pthread_t thread, void **retval) {
    return __compat_pthread_join(thread, retval);
}

int __wrap_pthread_detach(pthread_t thread) {
    return __compat_pthread_detach(thread);
}

int __wrap_pthread_getattr_np(pthread_t thread, void *attr) {
    return __compat_pthread_getattr_np(thread, attr);
}

int __wrap_pthread_attr_setstacksize(void *attr, size_t stacksize) {
    return __compat_pthread_attr_setstacksize(attr, stacksize);
}

int __wrap_pthread_attr_getstack(const void *attr, void **stackaddr, size_t *stacksize) {
    return __compat_pthread_attr_getstack(attr, stackaddr, stacksize);
}

int __wrap_pthread_attr_getguardsize(const void *attr, size_t *guardsize) {
    return __compat_pthread_attr_getguardsize(attr, guardsize);
}

int __wrap_pthread_setname_np(pthread_t thread, const char *name) {
    (void)thread;
    (void)name;
    return 0;
}

void *__wrap_dlsym(void *handle, const char *symbol) {
    return __compat_dlsym(handle, symbol);
}
