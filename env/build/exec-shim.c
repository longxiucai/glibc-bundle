#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/*
 * shim 里的 dlsym 引用必须落在 **libdl.so.2** 上，不能落在 libc.so.6：
 * 老宿主（glibc < 2.34，例如 Kylin V10 的 2.28）只在 libdl 里导出 dlsym，
 * libc.so.6 里一个都没有。写成 libc 归属时懒加载能靠 ld.so 跨库回退侥幸解析，
 * 但只要子进程是 full-RELRO（自带 DF_BIND_NOW）或调用方设了 LD_BIND_NOW，
 * 启动即解析就会报
 *   relocation error: symbol dlsym version GLIBC_2.17 not defined in file libc.so.6
 * 子进程直接 127 死掉——真机上就是 bundle 里的 appstream-util 挂在这里。
 *
 * x86_64 靠 `.symver dlsym,dlsym@GLIBC_2.2.5` 天然落在 libdl 上，所以没这个症状。
 * aarch64 最老的版本节点（2.17）随 Ubuntu 24.04 一起被并进了 libc，钉它等于钉错文件；
 * 这里改成**不带版本**引用，并强制保留 libdl.so.2 的 DT_NEEDED（新版 libdl 只是
 * 几个符号的转发壳，链接器会当已满足而丢弃，所以必须 --no-as-needed -l:libdl.so.2）。
 * 不带版本 + libdl 先入库，解析结果与 x86_64 等价：老宿主拿到 libdl 的 2.17 实现，
 * 新宿主拿到 libc 的实现。
 */
#if defined(__x86_64__)
__asm__(".symver dlsym,dlsym@GLIBC_2.2.5");
#elif defined(__aarch64__)
__asm__(".symver dlsym,dlsym@");
#endif

typedef int (*execve_fn)(const char *, char *const[], char *const[]);
typedef int (*execvp_fn)(const char *, char *const[]);
typedef int (*execvpe_fn)(const char *, char *const[], char *const[]);
typedef void *(*dlopen_fn)(const char *, int);
typedef int (*posix_spawn_fn)(
    pid_t *, const char *, const posix_spawn_file_actions_t *,
    const posix_spawnattr_t *, char *const[], char *const[]);
typedef int (*posix_spawnp_fn)(
    pid_t *, const char *, const posix_spawn_file_actions_t *,
    const posix_spawnattr_t *, char *const[], char *const[]);

static execve_fn real_execve;
static execvp_fn real_execvp;
static execvpe_fn real_execvpe;
static dlopen_fn real_dlopen;
static posix_spawn_fn real_posix_spawn;
static posix_spawnp_fn real_posix_spawnp;

extern char **environ;

static void init_real(void) {
    if (!real_execve) real_execve = (execve_fn)dlsym(RTLD_NEXT, "execve");
    if (!real_execvp) real_execvp = (execvp_fn)dlsym(RTLD_NEXT, "execvp");
    if (!real_execvpe) real_execvpe = (execvpe_fn)dlsym(RTLD_NEXT, "execvpe");
    if (!real_dlopen) real_dlopen = (dlopen_fn)dlsym(RTLD_NEXT, "dlopen");
    if (!real_posix_spawn) real_posix_spawn = (posix_spawn_fn)dlsym(RTLD_NEXT, "posix_spawn");
    if (!real_posix_spawnp) real_posix_spawnp = (posix_spawnp_fn)dlsym(RTLD_NEXT, "posix_spawnp");
}

static int same_path(const char *left, const char *right) {
    return left && right && strcmp(left, right) == 0;
}

static int is_elf_file(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    char magic[4];
    ssize_t count = read(fd, magic, sizeof(magic));
    close(fd);
    return count == (ssize_t)sizeof(magic)
        && memcmp(magic, "\x7f" "ELF", sizeof(magic)) == 0;
}

static int path_inside_root(const char *path, const char *root) {
    size_t root_length = strlen(root);
    return strncmp(path, root, root_length) == 0
        && (path[root_length] == '/' || path[root_length] == '\0');
}

static char *search_path(const char *file) {
    const char *path = getenv("PATH");
    if (!path || !*path) path = "/usr/local/bin:/usr/bin:/bin";
    char *copy = strdup(path);
    if (!copy) return NULL;
    char *save = NULL;
    for (char *entry = strtok_r(copy, ":", &save); entry;
         entry = strtok_r(NULL, ":", &save)) {
        if (!*entry) continue;
        size_t needed = strlen(entry) + strlen(file) + 2;
        char *candidate = malloc(needed);
        if (!candidate) continue;
        snprintf(candidate, needed, "%s/%s", entry, file);
        if (access(candidate, X_OK) == 0) {
            free(copy);
            return candidate;
        }
        free(candidate);
    }
    free(copy);
    return NULL;
}

static char *resolve_executable(const char *pathname, int use_path_search) {
    if (!pathname || !*pathname) return NULL;
    if (use_path_search && strchr(pathname, '/') == NULL) {
        char *found = search_path(pathname);
        if (!found) return NULL;
        char *resolved = realpath(found, NULL);
        free(found);
        return resolved;
    }
    char *resolved = realpath(pathname, NULL);
    if (resolved) return resolved;
    if (pathname[0] == '/') return strdup(pathname);
    return NULL;
}

static char *library_path_entry(const char *value) {
    size_t needed = strlen(value) + 17;
    char *entry = malloc(needed);
    if (!entry) return NULL;
    snprintf(entry, needed, "LD_LIBRARY_PATH=%s", value);
    return entry;
}

static char *strip_bundle_entries(const char *value, const char *root) {
    char *copy = strdup(value);
    if (!copy) return NULL;
    char *kept = calloc(1, strlen(value) + 1);
    if (!kept) {
        free(copy);
        return NULL;
    }
    char *save = NULL;
    for (char *part = strtok_r(copy, ":", &save); part;
         part = strtok_r(NULL, ":", &save)) {
        if (path_inside_root(part, root)) continue;
        if (*kept) strcat(kept, ":");
        strcat(kept, part);
    }
    free(copy);
    return kept;
}

/* 只有继承到的搜索路径真的含解包目录时才需要接管，避免无谓改写宿主 exec。 */
static int environment_is_poisoned(char *const envp[], const char *root) {
    if (!envp) envp = environ;
    for (int index = 0; envp[index]; index++) {
        const char *entry = envp[index];
        if (strncmp(entry, "LD_LIBRARY_PATH=", 16) != 0) continue;
        char *copy = strdup(entry + 16);
        if (!copy) return 0;
        int found = 0;
        char *save = NULL;
        for (char *part = strtok_r(copy, ":", &save); part;
             part = strtok_r(NULL, ":", &save)) {
            if (path_inside_root(part, root)) {
                found = 1;
                break;
            }
        }
        free(copy);
        return found;
    }
    return 0;
}

/* base 的冒号分隔列表里是否已有该条目。 */
static int contains_component(const char *base, const char *part) {
    size_t length = strlen(part);
    const char *cursor = base;
    while (cursor) {
        if (strncmp(cursor, part, length) == 0
            && (cursor[length] == ':' || cursor[length] == '\0')) return 1;
        cursor = strchr(cursor, ':');
        if (cursor) cursor++;
    }
    return 0;
}

/*
 * 内嵌路径优先，再追加 extra 中尚未出现的条目，这样 AppRun 自己算出的
 * 私有库目录不会被丢掉。返回完整的环境变量条目。
 */
static char *merge_library_entry(const char *base, const char *extra) {
    size_t needed = strlen(base) + strlen(extra) + 18;
    char *merged = malloc(needed);
    if (!merged) return NULL;
    snprintf(merged, needed, "LD_LIBRARY_PATH=%s", base);
    if (!*extra) return merged;

    char *copy = strdup(extra);
    if (!copy) return merged;
    char *save = NULL;
    for (char *part = strtok_r(copy, ":", &save); part;
         part = strtok_r(NULL, ":", &save)) {
        if (!*part || contains_component(merged + 16, part)) continue;
        if (strlen(merged) + strlen(part) + 2 >= needed) continue;
        strcat(merged, ":");
        strcat(merged, part);
    }
    free(copy);
    return merged;
}

/*
 * library_path 非空表示内嵌路径优先并追加原有条目；strip_root 非空表示剔除
 * 解包目录。两者都为空时返回 NULL，代表环境保持原样。
 */
static char **build_environment(char *const envp[], const char *library_path,
    const char *strip_root) {
    if (!library_path && !strip_root) return NULL;
    if (!envp) envp = environ;
    int count = 0;
    while (envp[count]) count++;

    char **output = calloc((size_t)count + 2, sizeof(char *));
    if (!output) return NULL;

    int written = 0;
    int handled = 0;
    for (int index = 0; index < count; index++) {
        const char *entry = envp[index];
        if (strncmp(entry, "LD_LIBRARY_PATH=", 16) != 0) {
            output[written++] = strdup(entry);
            continue;
        }
        if (library_path) {
            output[written++] = merge_library_entry(library_path, entry + 16);
            handled = 1;
            continue;
        }
        char *kept = strip_bundle_entries(entry + 16, strip_root);
        if (kept && *kept) output[written++] = library_path_entry(kept);
        free(kept);
        handled = 1;
    }
    if (!handled && library_path && *library_path) {
        output[written++] = library_path_entry(library_path);
    }
    output[written] = NULL;
    for (int index = 0; index < written; index++) {
        if (!output[index]) {
            while (index >= 0) free(output[index--]);
            free(output);
            return NULL;
        }
    }
    return output;
}

static void free_environment(char **envp) {
    if (!envp) return;
    for (int index = 0; envp[index]; index++) free(envp[index]);
    free(envp);
}

static char **prepend_loader(const char *loader, const char *library_path,
    const char *target, char *const argv[]) {
    int argc = 0;
    while (argv && argv[argc]) argc++;
    char **output = calloc((size_t)argc + 5, sizeof(char *));
    if (!output) return NULL;
    output[0] = (char *)loader;
    output[1] = (char *)"--library-path";
    output[2] = (char *)library_path;
    output[3] = (char *)target;
    for (int index = 1; index < argc; index++) output[index + 3] = argv[index];
    output[argc + 3] = NULL;
    return output;
}

struct bundle_context {
    const char *root;
    const char *loader;
    const char *library_path;
    const char *program;
    const char *original;
    int patched;
};

static void load_context(struct bundle_context *context) {
    const char *patched = getenv("GLIBC_BUNDLE_PATCHED_EXECS");
    context->root = getenv("GLIBC_BUNDLE_ROOT");
    context->loader = getenv("GLIBC_BUNDLE_LOADER");
    context->library_path = getenv("GLIBC_BUNDLE_LIBRARY_PATH");
    context->program = getenv("GLIBC_BUNDLE_PROGRAM");
    context->original = getenv("GLIBC_BUNDLE_ORIGINAL");
    context->patched = patched && strcmp(patched, "1") == 0;
}

/*
 * 目标是否需要内嵌 glibc：命中时通过 resolved 返回绝对路径。
 * 只在 patched 模式下顺带解析宿主路径，交给调用方决定是否净化环境。
 */
static int classify_target(const char *pathname, const struct bundle_context *context,
    int use_path_search, char **resolved) {
    *resolved = NULL;
    if (!context->root || !context->library_path) return 0;
    if (!context->patched && !context->loader) return 0;

    const char *target = pathname;
    if (same_path(pathname, "/proc/self/exe") && context->program) {
        target = context->program;
    } else if (context->patched && same_path(pathname, context->original)
        && context->program) {
        target = context->program;
    }
    if (context->loader && same_path(target, context->loader)) return 0;

    char *found = resolve_executable(target, use_path_search);
    if (!found) {
        if (!context->patched) return 0;
        found = resolve_executable(pathname, use_path_search);
        if (!found) return 0;
    }
    if (!path_inside_root(found, context->root)) {
        if (context->patched) {
            *resolved = found;
            return 0;
        }
        free(found);
        return 0;
    }
    if (!is_elf_file(found)) {
        free(found);
        return 0;
    }
    *resolved = found;
    return 1;
}

/*
 * 所有 exec 入口共用一条判定。*taken 为 1 表示已接管（返回值即 exec 结果），
 * 为 0 表示未接管，调用方继续执行 libc 原始实现。
 */
static int handle_exec(const char *pathname, char *const argv[], char *const envp[],
    int use_path_search, int *taken) {
    *taken = 0;
    struct bundle_context context;
    load_context(&context);
    if (!context.root) return -1;

    char *resolved = NULL;
    int bundled = classify_target(pathname, &context, use_path_search, &resolved);
    int result;

    if (bundled) {
        *taken = 1;
        if (context.patched) {
            char **environment = build_environment(envp, context.library_path, NULL);
            if (!environment) {
                free(resolved);
                errno = ENOMEM;
                return -1;
            }
            result = real_execve(resolved, argv, environment);
            free_environment(environment);
        } else {
            char **rewritten = prepend_loader(context.loader, context.library_path,
                resolved, argv);
            if (!rewritten) {
                free(resolved);
                errno = ENOMEM;
                return -1;
            }
            result = real_execve(context.loader, rewritten, envp);
            free(rewritten);
        }
        free(resolved);
        return result;
    }

    if (!context.patched || !resolved) return -1;

    /* 宿主程序不能看见内嵌搜索路径，否则宿主 loader 与内嵌 libc 混配直接崩。 */
    if (!environment_is_poisoned(envp, context.root)) {
        free(resolved);
        return -1;
    }
    char **environment = build_environment(envp, NULL, context.root);
    if (!environment) return -1;
    *taken = 1;
    result = real_execve(resolved, argv, environment);
    free_environment(environment);
    free(resolved);
    return result;
}

static int handle_posix_spawn(pid_t *pid, const char *path,
    const posix_spawn_file_actions_t *file_actions, const posix_spawnattr_t *attrp,
    char *const argv[], char *const envp[], int use_path_search, int *taken) {
    *taken = 0;
    struct bundle_context context;
    load_context(&context);
    if (!context.root || !pid) return -1;

    char *resolved = NULL;
    int bundled = classify_target(path, &context, use_path_search, &resolved);

    if (bundled) {
        *taken = 1;
        int result;
        if (context.patched) {
            char **environment = build_environment(envp, context.library_path, NULL);
            if (!environment) {
                free(resolved);
                return ENOMEM;
            }
            result = real_posix_spawn(pid, resolved, file_actions, attrp, argv, environment);
            free_environment(environment);
        } else {
            char **rewritten = prepend_loader(context.loader, context.library_path,
                resolved, argv);
            if (!rewritten) {
                free(resolved);
                return ENOMEM;
            }
            result = real_posix_spawn(pid, context.loader, file_actions, attrp,
                rewritten, envp);
            free(rewritten);
        }
        free(resolved);
        return result;
    }

    if (!context.patched || !resolved) return -1;
    if (!environment_is_poisoned(envp, context.root)) {
        free(resolved);
        return -1;
    }
    char **environment = build_environment(envp, NULL, context.root);
    if (!environment) return -1;
    *taken = 1;
    int result = real_posix_spawn(pid, resolved, file_actions, attrp, argv, environment);
    free_environment(environment);
    free(resolved);
    return result;
}

/* 收集变长参数并吃掉结尾的 NULL，让 execle 还能继续取 envp。 */
static char **collect_argv(const char *arg0, va_list *arguments) {
    int count = 1;
    while (1) {
        va_list cursor;
        va_copy(cursor, *arguments);
        const char *peek = va_arg(cursor, const char *);
        va_end(cursor);
        if (!peek) break;
        count++;
    }
    char **argv = calloc((size_t)count + 1, sizeof(char *));
    if (!argv) return NULL;
    argv[0] = (char *)arg0;
    for (int index = 1; index < count; index++) {
        argv[index] = va_arg(*arguments, char *);
    }
    va_arg(*arguments, const char *);
    argv[count] = NULL;
    return argv;
}

static int exec_list(const char *pathname, const char *arg0, va_list *arguments,
    char *const envp[], int use_path_search) {
    char **argv = collect_argv(arg0, arguments);
    if (!argv) return -1;
    if (!envp) envp = environ;
    int taken;
    int result = handle_exec(pathname, argv, envp, use_path_search, &taken);
    if (!taken) {
        if (use_path_search) result = real_execvp(pathname, argv);
        else result = real_execve(pathname, argv, envp);
    }
    free(argv);
    return result;
}

int execve(const char *pathname, char *const argv[], char *const envp[]) {
    init_real();
    int taken;
    int result = handle_exec(pathname, argv, envp, 0, &taken);
    if (taken) return result;
    return real_execve(pathname, argv, envp);
}

int execv(const char *pathname, char *const argv[]) {
    init_real();
    int taken;
    int result = handle_exec(pathname, argv, environ, 0, &taken);
    if (taken) return result;
    return real_execve(pathname, argv, environ);
}

int execvp(const char *file, char *const argv[]) {
    init_real();
    int taken;
    int result = handle_exec(file, argv, environ, 1, &taken);
    if (taken) return result;
    return real_execvp(file, argv);
}

int execvpe(const char *file, char *const argv[], char *const envp[]) {
    init_real();
    int taken;
    int result = handle_exec(file, argv, envp, 1, &taken);
    if (taken) return result;
    if (real_execvpe) return real_execvpe(file, argv, envp);
    return real_execve(file, argv, envp);
}

int execl(const char *pathname, const char *arg0, ...) {
    init_real();
    va_list arguments;
    va_start(arguments, arg0);
    int result = exec_list(pathname, arg0, &arguments, NULL, 0);
    va_end(arguments);
    return result;
}

int execlp(const char *file, const char *arg0, ...) {
    init_real();
    va_list arguments;
    va_start(arguments, arg0);
    int result = exec_list(file, arg0, &arguments, NULL, 1);
    va_end(arguments);
    return result;
}

int execle(const char *pathname, const char *arg0, ...) {
    init_real();
    va_list arguments;
    va_start(arguments, arg0);
    char **argv = collect_argv(arg0, &arguments);
    char *const *envp = argv ? va_arg(arguments, char *const *) : NULL;
    int result = -1;
    if (argv) {
        int taken;
        result = handle_exec(pathname, argv, (char *const *)envp, 0, &taken);
        if (!taken) result = real_execve(pathname, argv, (char *const *)envp);
        free(argv);
    }
    va_end(arguments);
    return result;
}

int posix_spawn(pid_t *pid, const char *path,
    const posix_spawn_file_actions_t *file_actions, const posix_spawnattr_t *attrp,
    char *const argv[], char *const envp[]) {
    init_real();
    int taken;
    int result = handle_posix_spawn(pid, path, file_actions, attrp, argv, envp, 0, &taken);
    if (taken) return result;
    return real_posix_spawn(pid, path, file_actions, attrp, argv, envp);
}

int posix_spawnp(pid_t *pid, const char *file,
    const posix_spawn_file_actions_t *file_actions, const posix_spawnattr_t *attrp,
    char *const argv[], char *const envp[]) {
    init_real();
    int taken;
    int result = handle_posix_spawn(pid, file, file_actions, attrp, argv, envp, 1, &taken);
    if (taken) return result;
    return real_posix_spawnp(pid, file, file_actions, attrp, argv, envp);
}

void *dlopen(const char *filename, int flag) {
    init_real();
    const char *redirects = getenv("GLIBC_BUNDLE_DLOPEN_REDIRECT");
    if (filename && redirects && *redirects) {
        char *copy = strdup(redirects);
        if (copy) {
            char *save = NULL;
            for (char *entry = strtok_r(copy, "|", &save); entry;
                 entry = strtok_r(NULL, "|", &save)) {
                char *separator = strchr(entry, '=');
                if (!separator) continue;
                *separator = '\0';
                const char *from = entry;
                const char *to = separator + 1;
                size_t from_length = strlen(from);
                if (strncmp(filename, from, from_length) == 0
                    && (filename[from_length] == '/' || filename[from_length] == '\0')) {
                    size_t needed = strlen(to) + strlen(filename + from_length) + 1;
                    char *replacement = malloc(needed);
                    if (replacement) {
                        snprintf(replacement, needed, "%s%s", to, filename + from_length);
                        void *handle = real_dlopen(replacement, flag);
                        free(replacement);
                        free(copy);
                        return handle;
                    }
                }
            }
            free(copy);
        }
    }
    return real_dlopen(filename, flag);
}
