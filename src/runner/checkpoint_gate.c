/* Controller-owned XeTeX fork point. Loaded only inside the pinned gVisor runtime. */
#define _GNU_SOURCE
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define BODY "/out/hlatex-body.tex"
#define PNG "/out/hlatex-raster"
#define MAX_CHAPTER_BYTES (2U << 20)
#define MAX_PNG (64U << 20)
#define MAX_PREFIX_OUTPUT (8U << 20)
#define NO_PAGE 82

static int protocol;
static int passed_gate;
static int interruptible;
static FILE *(*libc_fopen)(const char *, const char *);
static FILE *(*libc_fopen64)(const char *, const char *);
static int (*libc_fclose)(FILE *);
static int (*libc_getc)(FILE *);
static int (*libc_fgetc)(FILE *);
static int (*libc_uflow)(FILE *);
static int (*libc_stat)(const char *, struct stat *);
static const char *source_path;
static struct stat source_identity;
static FILE *source_stream;
static unsigned int opens;
static unsigned int source_reads;
static const char *jobname;
static int indexed_shipout;
static time_t source_epoch;
static char map[4160];
static char busy_map[4160];

static void input_failure(const char *reason) {
    dprintf(STDERR_FILENO, "HLATEX checkpoint input: %s (%u opens, %u reads)\n", reason, opens, source_reads);
    _exit(80);
}

struct file_position {
    int fd;
    int writable;
    off_t offset;
};

struct output_file {
    char name[256];
    dev_t device;
    ino_t inode;
    size_t size;
    unsigned char *prefix;
};

__attribute__((constructor)) static void activate(void) {
    libc_fopen = dlsym(RTLD_NEXT, "fopen");
    libc_fopen64 = dlsym(RTLD_NEXT, "fopen64");
    libc_fclose = dlsym(RTLD_NEXT, "fclose");
    libc_getc = dlsym(RTLD_NEXT, "getc");
    libc_fgetc = dlsym(RTLD_NEXT, "fgetc");
    libc_uflow = dlsym(RTLD_NEXT, "__uflow");
    libc_stat = dlsym(RTLD_NEXT, "stat");
    protocol = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    source_path = getenv("HLATEX_CHECKPOINT_INPUT");
    interruptible = source_path && getenv("HLATEX_CHECKPOINT_CANCEL");
    const char *epoch = getenv("SOURCE_DATE_EPOCH");
    source_epoch = epoch ? (time_t)strtoll(epoch, NULL, 10) : 0;
    jobname = getenv("HLATEX_CHECKPOINT_JOBNAME");
    if (!jobname) {
        jobname = "main";
    }
    if (strlen(jobname) > 4096 || strchr(jobname, '/')) {
        _exit(70);
    }
    snprintf(map, sizeof(map), "/out/%s.synctex%s", jobname, indexed_shipout ? "" : ".gz");
    snprintf(busy_map, sizeof(busy_map), "/out/%s.synctex(busy)", jobname);
    if (!libc_fopen || !libc_fopen64 || !libc_fclose || !libc_getc || !libc_fgetc || !libc_uflow || !libc_stat ||
        protocol < 0 || dup2(STDERR_FILENO, STDOUT_FILENO) < 0) {
        _exit(70);
    }
    if (source_path && (strlen(source_path) > 4096 || libc_stat(BODY, &source_identity) < 0 ||
        !S_ISREG(source_identity.st_mode) || source_identity.st_size <= 0 ||
        source_identity.st_size >= MAX_CHAPTER_BYTES)) {
        _exit(70);
    }
    unsetenv("LD_PRELOAD");
}

static int transfer(int fd, void *memory, size_t remaining, int writing) {
    char *bytes = memory;
    while (remaining > 0) {
        ssize_t count = writing ? write(fd, bytes, remaining) : read(fd, bytes, remaining);
        if (count < 0 && errno == EINTR) {
            continue;
        }
        if (count <= 0) {
            return 0;
        }
        bytes += count;
        remaining -= (size_t)count;
    }
    return 1;
}

static void copy_bytes(int input, int output, uint32_t remaining) {
    char bytes[65536];
    while (remaining > 0) {
        size_t length = remaining < sizeof(bytes) ? remaining : sizeof(bytes);
        if (!transfer(input, bytes, length, 0) || !transfer(output, bytes, length, 1)) {
            _exit(71);
        }
        remaining -= length;
    }
}


static int exit_code(pid_t child) {
    if (child < 0) {
        return -1;
    }
    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    return waited == child && WIFEXITED(status) ? WEXITSTATUS(status) : -1;
}

static int wait_success(pid_t child) {
    return exit_code(child) == 0;
}

static long now_ms(void) {
    struct timespec stamp;
    if (clock_gettime(CLOCK_MONOTONIC, &stamp) < 0) {
        _exit(72);
    }
    return stamp.tv_sec * 1000 + stamp.tv_nsec / 1000000;
}

static size_t capture_positions(struct file_position *positions, size_t capacity) {
    if (fflush(NULL) == EOF) {
        _exit(73);
    }
    DIR *directory = opendir("/proc/self/fd");
    if (!directory) {
        _exit(73);
    }
    size_t count = 0;
    for (struct dirent *entry; (entry = readdir(directory));) {
        if (entry->d_name[0] == '.') {
            continue;
        }
        int fd = atoi(entry->d_name);
        struct stat info;
        if (fstat(fd, &info) == 0 && S_ISREG(info.st_mode)) {
            if (count == capacity) {
                _exit(73);
            }
            off_t offset = lseek(fd, 0, SEEK_CUR);
            int flags = fcntl(fd, F_GETFL);
            if (offset < 0 || flags < 0) {
                _exit(73);
            }
            positions[count++] =
                (struct file_position){fd, (flags & O_ACCMODE) != O_RDONLY, offset};
        }
    }
    closedir(directory);
    return count;
}

static void reset_positions(const struct file_position *positions, size_t count) {
    for (size_t i = 0; i < count; ++i) {
        struct file_position position = positions[i];
        if (position.writable && ftruncate(position.fd, position.offset) < 0) {
            _exit(74);
        }
        if (lseek(position.fd, position.offset, SEEK_SET) < 0) {
            _exit(74);
        }
    }
}

static int ordinary_entry(const char *name) {
    return strcmp(name, ".") != 0 && strcmp(name, "..") != 0;
}

static struct dirent *next_output(DIR *directory) {
    errno = 0;
    struct dirent *entry = readdir(directory);
    if (!entry && errno) {
        _exit(79);
    }
    return entry;
}

static size_t capture_output(struct output_file *files, size_t capacity) {
    DIR *output = opendir("/out");
    if (!output) {
        _exit(79);
    }
    size_t count = 0;
    size_t remaining = MAX_PREFIX_OUTPUT;
    for (struct dirent *entry; (entry = next_output(output));) {
        if (!ordinary_entry(entry->d_name)) {
            continue;
        }
        if (count == capacity || strlen(entry->d_name) >= sizeof(files[0].name)) {
            _exit(79);
        }
        int fd = openat(dirfd(output), entry->d_name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK);
        struct stat info;
        if (fd < 0 || fstat(fd, &info) < 0 || !S_ISREG(info.st_mode) || info.st_nlink != 1 ||
            info.st_size < 0 || (uintmax_t)info.st_size > remaining) {
            _exit(79);
        }
        struct output_file *file = &files[count++];
        strcpy(file->name, entry->d_name);
        file->device = info.st_dev;
        file->inode = info.st_ino;
        file->size = (size_t)info.st_size;
        file->prefix = malloc(file->size ? file->size : 1);
        if (!file->prefix || !transfer(fd, file->prefix, file->size, 0) || close(fd) < 0) {
            _exit(79);
        }
        remaining -= file->size;
    }
    closedir(output);
    return count;
}

static void reset_output(const struct output_file *files, size_t count) {
    DIR *output = opendir("/out");
    if (!output) {
        _exit(79);
    }
    char added[128][sizeof(files[0].name)];
    size_t additions = 0;
    for (struct dirent *entry; (entry = next_output(output));) {
        if (!ordinary_entry(entry->d_name)) {
            continue;
        }
        size_t index = 0;
        while (index < count && strcmp(entry->d_name, files[index].name) != 0) {
            ++index;
        }
        if (index != count) {
            continue;
        }
        if (additions == sizeof(added) / sizeof(*added) || strlen(entry->d_name) >= sizeof(added[0])) {
            _exit(79);
        }
        strcpy(added[additions++], entry->d_name);
    }
    for (size_t i = 0; i < additions; ++i) {
        // A new directory is outside the checkpoint's state model.
        if (unlinkat(dirfd(output), added[i], 0) < 0) {
            _exit(79);
        }
    }
    for (size_t i = 0; i < count; ++i) {
        const struct output_file *file = &files[i];
        int fd = openat(dirfd(output), file->name, O_RDWR | O_NOFOLLOW | O_NONBLOCK);
        struct stat info;
        if (fd < 0 || fstat(fd, &info) < 0 || !S_ISREG(info.st_mode) || info.st_nlink != 1 ||
            info.st_dev != file->device || info.st_ino != file->inode ||
            info.st_size < (off_t)file->size) {
            dprintf(STDERR_FILENO, "HLATEX checkpoint output changed\n");
            _exit(79);
        }
        unsigned char buffer[32768];
        for (size_t offset = 0; offset < file->size;) {
            size_t remaining = file->size - offset;
            size_t size = remaining < sizeof(buffer) ? remaining : sizeof(buffer);
            if (!transfer(fd, buffer, size, 0) || memcmp(file->prefix + offset, buffer, size) != 0) {
                dprintf(STDERR_FILENO, "HLATEX checkpoint output changed\n");
                _exit(79);
            }
            offset += size;
        }
        if (ftruncate(fd, (off_t)file->size) < 0 || close(fd) < 0) {
            _exit(79);
        }
    }
    closedir(output);
}

static uint32_t read_edit(int streaming, uint32_t *line, uint32_t *column) {
    uint32_t length;
    do {
        if (!transfer(STDIN_FILENO, &length, sizeof(length), 0)) {
            _exit(0);
        }
        // A cancel arriving after a frame started belongs to the previous turn.
    } while (interruptible && length == 0);
    if (!length || length > MAX_CHAPTER_BYTES) {
        _exit(75);
    }
    uint32_t hint = 0;
    if (streaming) {
        if (!transfer(STDIN_FILENO, &hint, sizeof(hint), 0) || hint > 10000 ||
            !transfer(STDIN_FILENO, line, sizeof(*line), 0) || !*line || *line > MAX_CHAPTER_BYTES) {
            _exit(75);
        }
    }
    int body;
    if (source_path) {
        if (!transfer(STDIN_FILENO, column, sizeof(*column), 0) ||
            !*column || *column > MAX_CHAPTER_BYTES ||
            length > MAX_CHAPTER_BYTES - (uint32_t)source_identity.st_size) {
            _exit(75);
        }
        struct stat info;
        body = open(BODY, O_WRONLY | O_APPEND | O_NOFOLLOW);
        if (body < 0 || fstat(body, &info) < 0 || info.st_dev != source_identity.st_dev ||
            info.st_ino != source_identity.st_ino || info.st_size != source_identity.st_size) {
            _exit(75);
        }
    } else {
        body = open(BODY, O_CREAT | O_WRONLY | O_TRUNC | O_NOFOLLOW, 0600);
    }
    if (body < 0) {
        _exit(75);
    }
    copy_bytes(STDIN_FILENO, body, length);
    if (close(body) < 0) {
        _exit(75);
    }
    unlink("/out/main.pdf");
    if (!streaming && !getenv("HLATEX_CHECKPOINT_XDV")) {
        unlink("/out/main.aux");
        unlink("/out/main.out");
    }
    unlink(map);
    unlink(PNG);
    return hint;
}

static int superseded(void) {
    if (!interruptible) {
        return 0;
    }
    struct pollfd input = {STDIN_FILENO, POLLIN, 0};
    int readable;
    do {
        readable = poll(&input, 1, 0);
    } while (readable < 0 && errno == EINTR);
    if (readable < 0) {
        _exit(75);
    }
    if (!readable) {
        return 0;
    }
    uint32_t command;
    if (input.revents & POLLIN) {
        if (!transfer(STDIN_FILENO, &command, sizeof(command), 0) || command != 0) {
            _exit(75);
        }
    }
    return 1;
}

static int mapped_page(const char *xdv, uint32_t line, uint32_t column) {
    /* Query the same nodes as 'synctex view'. Reject an ambiguous physical page. */
    static void *lib;
    if (!lib) {
        lib = dlopen("libsynctex.so.2", RTLD_NOW | RTLD_LOCAL);
    }
    if (!lib) {
        return 0;
    }
    typedef struct synctex_scanner_t Scanner;
    typedef struct synctex_node_t Node;
    Scanner *(*open_scanner)(const char *, const char *, int) =
        dlsym(lib, "synctex_scanner_new_with_output_file");
    int (*free_scanner)(Scanner *) = dlsym(lib, "synctex_scanner_free");
    long (*query)(Scanner *, const char *, int, int, int) = dlsym(lib, "synctex_display_query");
    Node *(*next)(Scanner *) = dlsym(lib, "synctex_scanner_next_result");
    int (*node_page)(Node *) = dlsym(lib, "synctex_node_page");
    if (!open_scanner || !free_scanner || !query || !next || !node_page) {
        return 0;
    }
    Scanner *scanner = open_scanner(xdv, NULL, 1);
    if (!scanner) {
        return 0;
    }
    int page = 0;
    if (query(scanner, source_path, (int)line, (int)column, 0) > 0) {
        for (Node *node; (node = next(scanner)) != NULL;) {
            int current = node_page(node);
            if (current < 1 || current > 10000 || (page && current != page)) {
                page = 0;
                break;
            }
            page = current;
        }
    }
    free_scanner(scanner);
    return page;
}

struct conversion {
    pid_t pid;
    int pdf;
    int resident;
    int completed;
    uint32_t rgb_bytes;
    int early;
};

static struct conversion no_conversion(void) {
    return (struct conversion){.pid = -1, .pdf = -1};
}

static int pending_conversion(struct conversion driver) {
    return driver.pid > 0 || driver.resident;
}


static void discard_conversion(struct conversion driver) {
    close(driver.pdf);
    if (driver.completed) {
        return;
    }
    kill(driver.pid, SIGTERM);
    wait_success(driver.pid);
}


static struct conversion convert_page(const char *xdv, uint32_t page) {
    int pdf[2];
    if (pipe2(pdf, O_CLOEXEC) < 0) {
        _exit(76);
    }
    pid_t pid = fork();
    if (pid == 0) {
        if (dup2(pdf[1], STDOUT_FILENO) < 0) {
            _exit(76);
        }
        char number[sizeof("4294967295")];
        snprintf(number, sizeof(number), "%u", page);
        const char *exe = "/usr/bin/xdvipdfmx";
        execl(exe, "/usr/bin/xdvipdfmx", "-q", "-E", "-z", "1", "-s", number, "-o", "/proc/self/fd/1", xdv, (char *)NULL);
        _exit(76);
    }
    close(pdf[1]);
    if (pid < 0) {
        _exit(76);
    }
    return (struct conversion){.pid = pid, .pdf = pdf[0]};
}

static int render_native_with(uint32_t hint, uint32_t line, uint32_t column,
                              struct conversion indexed) {
    char xdv[4160];
    snprintf(xdv, sizeof(xdv), "/out/%s.xdv", jobname);
    long started = now_ms();
    long driver_started = started;
    const char *role = getenv("HLATEX_CHECKPOINT_TITLE");
    int title = role && *role == '1';
    if (title) {
        hint = 1;
    }
    int indexed_turn = pending_conversion(indexed);
    struct conversion driver = indexed_turn ? indexed : (hint ? convert_page(xdv, hint) : no_conversion());
    int page = title ? 1 : mapped_page(xdv, line, column);
    long mapped = now_ms();
    int hit = pending_conversion(driver) && page == (int)hint;
    if (pending_conversion(driver) && !hit) {
        discard_conversion(driver);
    }
    if (!page) {
        return NO_PAGE;
    }
    if (!hit) {
        driver_started = now_ms();
        driver = convert_page(xdv, (uint32_t)page);
    }
    char number[7];
    int length = snprintf(number, sizeof(number), "%d\n", page);
    if (!transfer(protocol, number, (size_t)length, 1)) {
        _exit(76);
    }
    long converted_at;
    int converted;
    pid_t raster = fork();
    if (raster == 0) {
        if (dup2(driver.pdf, STDIN_FILENO) < 0 || dup2(protocol, STDOUT_FILENO) < 0) {
            _exit(76);
        }
        const char *dpi = getenv("HLATEX_CHECKPOINT_DPI");
        const char *exe = "/usr/bin/pdftoppm";
        const char *input = "-";
        execl(exe, exe, "-f", "1", "-l", "1", "-r", dpi ? dpi : "96", "-x", "0", "-y", "0",
              "-W", "4096", "-H", "4096", "-singlefile", input, (char *)NULL);
        _exit(76);
    }
    close(driver.pdf);
    converted = wait_success(driver.pid);
    converted_at = now_ms();
    int rasterized = wait_success(raster);
    dprintf(STDERR_FILENO, "HLATEX XDV %.3f %.3f %.3f %d %.3f %.3f\n",
            started / 1000.0, mapped / 1000.0, converted_at / 1000.0, hit,
            driver_started / 1000.0, now_ms() / 1000.0);
    return converted && rasterized ? 0 : 76;
}

static int render_native(uint32_t hint, uint32_t line, uint32_t column) {
    return render_native_with(hint, line, column, no_conversion());
}


static int render(int streaming, uint32_t hint, uint32_t line, uint32_t column) {
    const char *anchor = getenv("HLATEX_CHECKPOINT_ANCHOR");
    char source[4160];
    if (streaming) {
        snprintf(source, sizeof(source), "%u:%u:%s", line, column, source_path ? source_path : BODY);
        anchor = source;
    }
    if (!anchor) {
        _exit(76);
    }
    pid_t child = fork();
    if (child == 0) {
        if (getenv("HLATEX_CHECKPOINT_NATIVE_RENDER")) {
            _exit(render_native(hint, line, column));
        }
        int output = streaming ? protocol : open(PNG, O_CREAT | O_WRONLY | O_EXCL, 0600);
        if (output < 0 || dup2(output, STDOUT_FILENO) < 0) {
            _exit(76);
        }
        close(output);
        if (getenv("HLATEX_CHECKPOINT_XDV")) {
            char page[sizeof("4294967295")];
            snprintf(page, sizeof(page), "%u", hint);
            execl("/bin/sh", "/bin/sh", "/mnt/render_xdv.sh", anchor, page, jobname, (char *)NULL);
        } else {
            execl("/bin/sh", "/bin/sh", "/mnt/render.sh", "/out/main.pdf", anchor, (char *)NULL);
        }
        _exit(76);
    }
    return exit_code(child);
}

static void send_page(int rendered) {
    uint32_t length = 0;
    int png = open(PNG, O_RDONLY | O_NOFOLLOW);
    struct stat info;
    if (rendered && png >= 0 && fstat(png, &info) == 0 && S_ISREG(info.st_mode) &&
        info.st_size <= MAX_PNG) {
        length = (uint32_t)info.st_size;
    }
    if (!transfer(protocol, &length, sizeof(length), 1)) {
        _exit(77);
    }
    copy_bytes(png, protocol, length);
    if (png >= 0) {
        close(png);
    }
    if (!length) {
        _exit(77);
    }
}

static void checkpoint(void) {
    passed_gate = 1;
    struct file_position positions[128];
    size_t count = capture_positions(positions, sizeof(positions) / sizeof(*positions));
    int streaming = getenv("HLATEX_CHECKPOINT_STREAM") != NULL;
    int prefork = getenv("HLATEX_CHECKPOINT_PREFORK") != NULL;
    struct output_file outputs[128];
    size_t output_count = streaming ? capture_output(outputs, sizeof(outputs) / sizeof(*outputs)) : 0;
    if (!transfer(protocol, "READY\n", 6, 1)) {
        _exit(78);
    }
    for (;;) {
        int wake[2];
        pid_t tex = -1;
        if (prefork) {
            if (pipe2(wake, O_CLOEXEC) < 0) {
                _exit(78);
            }
            tex = fork();
            if (tex == 0) {
                close(wake[1]);
                close(protocol);
                char resume;
                if (!transfer(wake[0], &resume, 1, 0) || resume != 'R') {
                    _exit(0);
                }
                close(wake[0]);
                return;
            }
            close(wake[0]);
            if (tex < 0) {
                _exit(78);
            }
        }
        uint32_t line = 0;
        uint32_t column = 1;
        uint32_t hint = read_edit(streaming, &line, &column);
        long started = now_ms();
        int typeset = -1;
        if (prefork) {
            if (!transfer(wake[1], "R", 1, 1) || close(wake[1]) < 0) {
                _exit(78);
            }
        } else {
            tex = fork();
            if (tex == 0) {
                close(protocol);
                return;
            }
        }
        if (typeset < 0) {
            typeset = wait_success(tex);
        }
        long rendered = now_ms();
        int abandoned = superseded();
        int render_code = NO_PAGE;
        if (typeset && !abandoned) {
            render_code = render(streaming, hint, line, column);
        }
        int complete = render_code == 0;
        long render_ms = now_ms() - rendered;
        dprintf(STDERR_FILENO, "HLATEX timings tex=%ld render=%ld\n", rendered - started, render_ms);
        if (!streaming) {
            send_page(complete);
        } else if (!complete && render_code != NO_PAGE) {
            // A renderer might have already written part of its frame.
            _exit(77);
        }
        // The child renames its inherited SyncTeX file. Return the inode and the
        // shared open-file offsets to their state at the checkpoint boundary.
        // A TeX error can leave the file under its original busy name.
        if (rename(map, busy_map) < 0 && (typeset || errno != ENOENT)) {
            _exit(78);
        }
        if (streaming) {
            reset_output(outputs, output_count);
        }
        reset_positions(positions, count);
        if (streaming && !transfer(protocol, complete ? "DONE\n" : "MISS\n", 5, 1)) {
            _exit(78);
        }
    }
}

static FILE *opened(FILE *stream) {
    if (source_path && stream && !passed_gate) {
        struct stat info;
        if (fstat(fileno(stream), &info) == 0 && info.st_dev == source_identity.st_dev &&
            info.st_ino == source_identity.st_ino) {
            if (++opens != 1) {
                input_failure("input opened twice before the boundary");
            }
            source_stream = stream;
        }
    }
    return stream;
}

FILE *fopen(const char *path, const char *mode) {
    if (!source_path && !passed_gate && strcmp(path, "/mnt/hlatex-fork-gate.tex") == 0) {
        checkpoint();
    }
    return opened(libc_fopen(path, mode));
}

FILE *fopen64(const char *path, const char *mode) {
    if (!source_path && !passed_gate && strcmp(path, "/mnt/hlatex-fork-gate.tex") == 0) {
        checkpoint();
    }
    return opened(libc_fopen64(path, mode));
}

int fclose(FILE *stream) {
    if (stream == source_stream && !passed_gate) {
        input_failure("input closed before the boundary");
    }
    return libc_fclose(stream);
}

static void read_boundary(FILE *stream) {
    if (stream != source_stream || passed_gate) {
        return;
    }
    off_t offset = ftello(stream);
    ++source_reads;
    if (offset >= source_identity.st_size) {
        if (offset != source_identity.st_size || fflush(stream) ||
            lseek(fileno(stream), 0, SEEK_CUR) != offset || feof(stream)) {
            input_failure("input offset or stdio buffer was inconsistent");
        }
        checkpoint();
    }
}

int getc(FILE *stream) {
    read_boundary(stream);
    return libc_getc(stream);
}

int fgetc(FILE *stream) {
    read_boundary(stream);
    return libc_fgetc(stream);
}

/* XeTeX's unlocked read reaches this glibc entry when its input buffer is empty. */
int __uflow(FILE *stream) {
    read_boundary(stream);
    return libc_uflow(stream);
}

int stat(const char *path, struct stat *info) {
    int status = libc_stat(path, info);
    if (status == 0 && source_path && info->st_dev == source_identity.st_dev &&
        info->st_ino == source_identity.st_ino) {
        if (passed_gate) {
            info->st_mtim.tv_sec = source_epoch;
            info->st_mtim.tv_nsec = 0;
            return status;
        }
        // Kpathsea checks readability while resolving an input name. XeTeX's
        // own attribute queries can observe the truncated file before the fork.
        Dl_info caller;
        const void *address = __builtin_return_address(0);
        int resolved = dladdr(address, &caller);
        const char *file = resolved && caller.dli_fname ? caller.dli_fname : "";
        const char *slash = strrchr(file, '/');
        const char *name = slash ? slash + 1 : file;
        if (strncmp(name, "libkpathsea.so.", sizeof("libkpathsea.so.") - 1) != 0) {
            if (resolved) {
                dprintf(STDERR_FILENO, "\nHLATEX checkpoint input: metadata caller %s+%lx\n", name,
                        (unsigned long)((uintptr_t)address - (uintptr_t)caller.dli_fbase));
            } else {
                dprintf(STDERR_FILENO, "\nHLATEX checkpoint input: metadata caller unavailable\n");
            }
            input_failure("chapter metadata queried from TeX");
        }
    }
    return status;
}
