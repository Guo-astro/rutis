// npm forwards TERM to its script child even when both received it from the
// foreground group. After the launcher starts the host in that group, move
// only the waiting Node process. The host keeps its terminal and job control.
// These are the POSIX pid_t (int on Linux and Darwin) and the Node-API
// module initializer ABI. Resolve both from the running process so the
// Linux platform package works with both glibc and musl.
extern int getpid(void);
extern int getpgrp(void);
extern int setpgid(int, int);
extern int napi_throw_error(void *, const char *, const char *);

void *napi_register_module_v1(void *env, void *exports) {
    if (getpgrp() != getpid() && setpgid(0, 0) != 0)
        napi_throw_error(env, 0, "cannot isolate the npm signal forwarder");
    return exports;
}
