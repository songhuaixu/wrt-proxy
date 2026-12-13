#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <poll.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <unistd.h>

typedef struct mbedtls_ssl_context mbedtls_ssl_context;
typedef struct mbedtls_ssl_config mbedtls_ssl_config;
typedef struct mbedtls_x509_crt mbedtls_x509_crt;
typedef struct mbedtls_x509_crl mbedtls_x509_crl;
typedef int (*Send)(void *, const unsigned char *, size_t);
typedef int (*Receive)(void *, unsigned char *, size_t);

enum {
    WANT_READ = -0x6900,
    WANT_WRITE = -0x6880,
    PEER_CLOSE_NOTIFY = -0x7880,
    SOCKET_SEND_FAILED = -0x004e,
    SOCKET_RECV_FAILED = -0x004c,
};

static void load(const char *path) {
    if (!dlopen(path, RTLD_NOW | RTLD_GLOBAL)) exit(2);
}

static void *require_symbol(const char *name) {
    void *symbol = dlsym(RTLD_DEFAULT, name);
    if (!symbol) exit(2);
    return symbol;
}

#define API(ret, name, ...) ret (*name)(__VA_ARGS__) = require_symbol(#name)

static void *allocate(size_t size) {
    void *memory = calloc(1, size);
    if (!memory) exit(2);
    return memory;
}

static int entropy(void *arg, unsigned char *out, size_t len) {
    (void)arg;
    while (len) {
        ssize_t count = getrandom(out, len, 0);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) return -1;
        out += count;
        len -= (size_t)count;
    }
    return 0;
}

static int send_raw(void *ctx, const unsigned char *buf, size_t len) {
    ssize_t count = send(*(int *)ctx, buf, len, MSG_NOSIGNAL);
    if (count < 0 && (errno == EAGAIN || errno == EINTR)) return WANT_WRITE;
    return count < 0 ? SOCKET_SEND_FAILED : (int)count;
}

static int recv_raw(void *ctx, unsigned char *buf, size_t len) {
    ssize_t count = recv(*(int *)ctx, buf, len, 0);
    if (count < 0 && (errno == EAGAIN || errno == EINTR)) return WANT_READ;
    return count < 0 ? SOCKET_RECV_FAILED : (int)count;
}

static short wait_for(int result) {
    if (result == WANT_READ) return POLLIN;
    if (result == WANT_WRITE) return POLLOUT;
    return 0;
}

static bool wait_socket(int fd, short events) {
    if (!events) return false;
    struct pollfd p = { .fd = fd, .events = events };
    int result;
    do { result = poll(&p, 1, -1); } while (result < 0 && errno == EINTR);
    return result > 0;
}

static int dial(const char *host, const char *port) {
    struct addrinfo hint = { .ai_family = AF_UNSPEC, .ai_socktype = SOCK_STREAM };
    struct addrinfo *addresses;
    if (getaddrinfo(host, port, &hint, &addresses)) return -1;
    int connected = -1;
    for (struct addrinfo *address = addresses; address; address = address->ai_next) {
        int fd = socket(address->ai_family, SOCK_STREAM | SOCK_NONBLOCK, address->ai_protocol);
        if (fd < 0) continue;
        int error = 0;
        socklen_t length = sizeof(error);
        if (!connect(fd, address->ai_addr, address->ai_addrlen) ||
            (errno == EINPROGRESS && wait_socket(fd, POLLOUT) &&
             !getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &length) && !error)) {
            connected = fd;
            break;
        }
        close(fd);
    }
    freeaddrinfo(addresses);
    return connected;
}

static bool proxy_connect(int fd) {
    static const unsigned char request[] =
        "CONNECT ipinfo.cv:443 HTTP/1.1\r\nHost: ipinfo.cv:443\r\n\r\n";
    for (size_t off = 0; off < sizeof(request) - 1;) {
        int result = send_raw(&fd, request + off, sizeof(request) - 1 - off);
        if (result > 0) off += (size_t)result;
        else if (!wait_socket(fd, wait_for(result))) return false;
    }
    unsigned char response[2048];
    for (size_t used = 0; used < sizeof(response);) {
        int result = recv_raw(&fd, response + used, 1);
        if (result != 1) {
            if (!wait_socket(fd, wait_for(result))) return false;
            continue;
        }
        used++;
        if (used >= 13 && !memcmp(response + used - 4, "\r\n\r\n", 4))
            return (!memcmp(response, "HTTP/1.1 200", 12) ||
                    !memcmp(response, "HTTP/1.0 200", 12)) &&
                   (response[12] == ' ' || response[12] == '\r');
    }
    return false;
}

static mbedtls_ssl_context *configure(const char *host, const char *bundle, int *fd) {
    load("/usr/lib/libmbedcrypto.so.16");
    load("/usr/lib/libmbedx509.so.7");
    load("/usr/lib/libmbedtls.so.21");
    API(int32_t, psa_crypto_init, void);
    if (psa_crypto_init()) exit(2);
    API(void, mbedtls_ssl_init, mbedtls_ssl_context *);
    API(void, mbedtls_ssl_config_init, mbedtls_ssl_config *);
    API(void, mbedtls_x509_crt_init, mbedtls_x509_crt *);
    API(int, mbedtls_x509_crt_parse_file, mbedtls_x509_crt *, const char *);
    API(int, mbedtls_ssl_config_defaults, mbedtls_ssl_config *, int, int, int);
    API(void, mbedtls_ssl_conf_authmode, mbedtls_ssl_config *, int);
    API(void, mbedtls_ssl_conf_ca_chain, mbedtls_ssl_config *, mbedtls_x509_crt *, mbedtls_x509_crl *);
    API(void, mbedtls_ssl_conf_rng, mbedtls_ssl_config *, int (*)(void *, unsigned char *, size_t), void *);
    API(int, mbedtls_ssl_setup, mbedtls_ssl_context *, const mbedtls_ssl_config *);
    API(int, mbedtls_ssl_set_hostname, mbedtls_ssl_context *, const char *);
    API(void, mbedtls_ssl_set_bio, mbedtls_ssl_context *, void *, Send, Receive,
        int (*)(void *, unsigned char *, size_t, uint32_t));

    // Initializer sizes from the fingerprinted ARM libraries in mbed.rs.
    mbedtls_ssl_context *tls = allocate(0x130);
    mbedtls_ssl_config *config = allocate(0xd4);
    mbedtls_x509_crt *certs = allocate(0x198);
    mbedtls_ssl_init(tls);
    mbedtls_ssl_config_init(config);
    mbedtls_x509_crt_init(certs);
    if (mbedtls_x509_crt_parse_file(certs, bundle) ||
        mbedtls_ssl_config_defaults(config, 0, 0, 0)) exit(2);
    mbedtls_ssl_conf_authmode(config, 2);
    mbedtls_ssl_conf_ca_chain(config, certs, NULL);
    mbedtls_ssl_conf_rng(config, entropy, NULL);
    if (mbedtls_ssl_setup(tls, config) || mbedtls_ssl_set_hostname(tls, host)) exit(2);
    mbedtls_ssl_set_bio(tls, fd, send_raw, recv_raw, NULL);
    return tls;
}

struct buffer {
    unsigned char bytes[4096];
    size_t start;
    size_t end;
};

static void drain(struct buffer *buffer, size_t count) {
    buffer->start += count;
    if (buffer->start == buffer->end) buffer->start = buffer->end = 0;
}

static bool ready(short revents, short events) {
    return (revents & (events | POLLERR | POLLHUP | POLLNVAL)) != 0;
}

static int bridge(int fd, mbedtls_ssl_context *tls) {
    API(int, mbedtls_ssl_read, mbedtls_ssl_context *, unsigned char *, size_t);
    API(int, mbedtls_ssl_write, mbedtls_ssl_context *, const unsigned char *, size_t);
    API(int, mbedtls_ssl_check_pending, const mbedtls_ssl_context *);
    struct buffer from_input = {0}, from_tls = {0};
    short writing = 0, reading = POLLIN;
    bool closed = false;
    if (fcntl(STDOUT_FILENO, F_SETFL, O_NONBLOCK) < 0) return 4;
    while (!closed || from_tls.end) {
        // Writes returning WANT need the same arguments. A TLS read waiting
        // to write protocol data must finish before sending application data.
        bool can_read = !closed && !from_tls.end && !writing;
        bool can_write = !closed && from_input.end && reading != POLLOUT;
        bool pending = can_read && reading == POLLIN && mbedtls_ssl_check_pending(tls);
        struct pollfd p[] = {
            { !closed && !from_input.end ? STDIN_FILENO : -1, POLLIN, 0 },
            { from_tls.end ? STDOUT_FILENO : -1, POLLOUT, 0 },
            { closed ? -1 : fd, (short)((can_read ? reading : 0) |
                (can_write ? (writing ? writing : POLLOUT) : 0)), 0 },
        };
        if (poll(p, 3, pending ? 0 : -1) < 0) {
            if (errno == EINTR) continue;
            return 4;
        }
        if (p[1].revents) {
            ssize_t count = write(STDOUT_FILENO, from_tls.bytes + from_tls.start,
                                  from_tls.end - from_tls.start);
            if (count > 0) drain(&from_tls, (size_t)count);
            else if (count == 0 || (errno != EAGAIN && errno != EINTR)) return 4;
        }
        if (p[0].revents) {
            ssize_t count = read(STDIN_FILENO, from_input.bytes, sizeof(from_input.bytes));
            if (count == 0) return 0;
            if (count > 0) from_input.end = (size_t)count;
            else if (errno != EAGAIN && errno != EINTR) return 4;
        }
        if (can_write && ready(p[2].revents, writing ? writing : POLLOUT)) {
            int count = mbedtls_ssl_write(tls, from_input.bytes + from_input.start,
                                          from_input.end - from_input.start);
            writing = wait_for(count);
            if (count > 0) drain(&from_input, (size_t)count);
            else if (!writing) return 4;
        }
        if (can_read && !writing && (pending || ready(p[2].revents, reading))) {
            int count = mbedtls_ssl_read(tls, from_tls.bytes, sizeof(from_tls.bytes));
            reading = wait_for(count);
            if (count > 0) from_tls.end = (size_t)count;
            else if (count == 0 || count == PEER_CLOSE_NOTIFY) closed = true;
            else if (!reading) return 4;
            if (count > 0) reading = POLLIN;
        }
    }
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 3 || (strcmp(argv[1], "score") && strcmp(argv[1], "wecom"))) return 2;
    if (prctl(PR_SET_NAME, "wrt-tls-mbed", 0, 0, 0) ||
        prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0) || getppid() == 1) return 2;
    signal(SIGPIPE, SIG_IGN);
    bool score = !strcmp(argv[1], "score");
    const char *host = score ? "ipinfo.cv" : "openws.work.weixin.qq.com";
    int fd = -1;
    mbedtls_ssl_context *tls = configure(host, argv[2], &fd);
    API(int, mbedtls_ssl_handshake, mbedtls_ssl_context *);
    API(uint32_t, mbedtls_ssl_get_verify_result, const mbedtls_ssl_context *);
    static const char setup[] = "Setup: OK\n";
    static const char verified[] = "Verification: OK\n";
    char go;
    if (write(STDERR_FILENO, setup, sizeof(setup) - 1) != sizeof(setup) - 1 ||
        read(STDIN_FILENO, &go, 1) != 1 || go != 'G') return 2;
    fd = dial(score ? "127.0.0.1" : host, score ? "17989" : "443");
    if (fd < 0 || (score && !proxy_connect(fd))) return 3;
    int result;
    while ((result = mbedtls_ssl_handshake(tls)) && wait_socket(fd, wait_for(result))) {}
    if (result || mbedtls_ssl_get_verify_result(tls)) return 3;
    if (write(STDERR_FILENO, verified, sizeof(verified) - 1) != sizeof(verified) - 1) return 3;
    return bridge(fd, tls);
}
