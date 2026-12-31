/*
 * check: what the machine of this demo does, and how all of it is checked.
 *
 *   check run MIB SECONDS PORT DIRECTORY     inside the machine
 *   check ask ADDRESS PORT SECONDS           on its server, outside of the machine
 *
 * Both stop once the time is over, or earlier when `ask` is told to (SIGTERM): it has the machine come to its end then.
 *
 * `run` works on the machine's memory, disk and network at the same time, and checks every byte that it wrote. What a
 * page holds follows from its number and from how often it was written, so a page that is old, torn or another one's
 * is found out. `ask` sends requests of all lengths and checks every byte of the answers.
 */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

enum { PAGE = 4096, WORDS = PAGE / 8, SCATTERED = 2048, BLOCK = 1 << 20, BLOCKS = 4, FILES = 4, SPARE = 64 };

/* What each kind of thing starts its numbers from, so that none is taken for another. */
#define OF_REQUEST (3ull << 40)
#define OF_ANSWER (5ull << 40)
#define OF_FILE (7ull << 40)

static struct {
    uint64_t filled, checked, scattered, disk, network, rounds, wrong; /* bytes, but for the rounds */
} did;
static bool stop, told, ended;

#define ADD(what, much) __atomic_add_fetch(&did.what, (much), __ATOMIC_RELAXED)
#define READ(what) __atomic_load_n(&did.what, __ATOMIC_RELAXED)
#define OVER __atomic_load_n(&stop, __ATOMIC_RELAXED)

static double now(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec + t.tv_nsec * 1e-9;
}

static uint64_t mix(uint64_t x)
{
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdull;
    x ^= x >> 33;
    x *= 0xc4ceb9fe1a85ec53ull;
    return x ^ x >> 33;
}

/* Writes the `words` numbers that follow from `seed`. */
static void fill(uint64_t *at, uint64_t words, uint64_t seed)
{
    uint64_t value = mix(seed + 1);
    for (uint64_t i = 0; i < words; i++, value += 0x9e3779b97f4a7c15ull)
        at[i] = value;
}

/* How many bytes at `at` lie in numbers that are not those that follow from `seed`; they are told, and counted. It is told
 * too where they lie, and what they are instead: what the round before left there, the next one's, or nothing at all. */
static uint64_t wrong(const uint64_t *at, uint64_t words, uint64_t seed, const char *what, uint64_t which)
{
    uint64_t value = mix(seed + 1), bytes = 0, first = 0, last = 0;
    for (uint64_t i = 0; i < words; i++, value += 0x9e3779b97f4a7c15ull)
        if (at[i] != value) {
            first = bytes ? first : i;
            last = i;
            bytes += 8;
        }
    if (bytes) {
        uint64_t was = mix(seed - (1ull << 32) + 1), next = mix(seed + (1ull << 32) + 1), before = 0, after = 0, none = 0;
        for (uint64_t i = 0; i < words; i++, was += 0x9e3779b97f4a7c15ull, next += 0x9e3779b97f4a7c15ull) {
            before += at[i] == was;
            after += at[i] == next;
            none += at[i] == 0;
        }
        ADD(wrong, bytes);
        printf("check: WRONG: %s %lu, in %lu bytes, numbers %lu to %lu of %lu: %lu are the round before's, %lu the next one's, "
               "%lu are 0\n",
               what, which, bytes, first, last, words, before, after, none);
    }
    return bytes;
}

static void failed(const char *what)
{
    ADD(wrong, 1);
    printf("check: WRONG: %s: %s\n", what, strerror(errno));
}

/* ---- Memory: every processor has a part of it, fills it, and then goes through it again and again. ---- */

static struct {
    char *at;
    uint64_t pages, threads, ready;
} memory;

static uint64_t seed_of(uint64_t page, uint64_t round)
{
    return page + (round << 32);
}

/* Waits while a machine that grows as it runs has less than SPARE MiB of memory left: it goes on once it has more. */
static void waits_for_memory(void)
{
    for (; getenv("grows") && !OVER; usleep(50000)) {
        FILE *says = fopen("/proc/meminfo", "r");
        char line[128];
        unsigned long left = ~0ul;
        while (says && fgets(line, sizeof line, says))
            if (sscanf(line, "MemAvailable: %lu", &left) == 1)
                break;
        if (says)
            fclose(says);
        if (left / 1024 >= SPARE)
            return;
    }
}

/* Reads pages all over the memory again and again, some of them far more often than others, and writes every fourth anew: one
 * in a hundred is what more than half of all is about. Every processor has pages of its own, and these lie side by side. */
static void uses_unevenly(uint64_t id)
{
    uint64_t pages = memory.pages / memory.threads, random = mix(id + 1), nth;
    uint32_t *round = calloc(pages, sizeof *round);

    while (!OVER) {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        double place = (random >> 11) * 0x1p-53;
        place *= place, place *= place, place *= place;
        nth = (uint64_t)(place * pages) * 1000003 % pages;
        uint64_t page = nth * memory.threads + id, *at = (uint64_t *)(memory.at + page * PAGE);
        wrong(at, WORDS, seed_of(page, round[nth]), "page", page);
        if (random % 4 == 0)
            fill(at, WORDS, seed_of(page, ++round[nth]));
        ADD(checked, PAGE);
    }
    for (nth = 0; nth < pages && READ(filled) == memory.pages * PAGE; nth++) {
        uint64_t page = nth * memory.threads + id;
        wrong((uint64_t *)(memory.at + page * PAGE), WORDS, seed_of(page, round[nth]), "page", page);
        ADD(checked, PAGE);
    }
    free(round);
}

static void *works_on_memory(void *argument)
{
    uint64_t id = (uintptr_t)argument, round = 0;
    uint64_t from = memory.pages * id / memory.threads, to = memory.pages * (id + 1) / memory.threads;
    uint64_t end = from, page = from;

    for (; end < to && !OVER; end++) {
        if (end % 1024 == 0)
            waits_for_memory();
        fill((uint64_t *)(memory.at + end * PAGE), WORDS, seed_of(end, 0));
        ADD(filled, PAGE);
    }
    __atomic_add_fetch(&memory.ready, 1, __ATOMIC_RELAXED);
    while (__atomic_load_n(&memory.ready, __ATOMIC_RELAXED) < memory.threads)
        usleep(10000);

    if (getenv("uneven")) {
        uses_unevenly(id);
        return NULL;
    }
    while (!OVER) {
        for (page = from; page < end && !OVER; page++) {
            uint64_t *at = (uint64_t *)(memory.at + page * PAGE);
            wrong(at, WORDS, seed_of(page, round), "page", page);
            fill(at, WORDS, seed_of(page, round + 1));
            ADD(checked, PAGE);
        }
        if (page == end) {
            round++;
            page = from;
            if (id == 0)
                ADD(rounds, 1);
        }
    }

    /* At the end all of it is read once more: the pages before `page` are a round ahead of the rest. */
    for (uint64_t p = from; p < end; p++) {
        wrong((uint64_t *)(memory.at + p * PAGE), WORDS, seed_of(p, round + (p < page)), "page", p);
        ADD(checked, PAGE);
    }
    return NULL;
}

/* The same on a few pages that are picked at random, so that some of what is needed is always somewhere else. */
static void *works_all_over(void *argument)
{
    static uint64_t round[SCATTERED];
    char *at = mmap(NULL, (size_t)SCATTERED * PAGE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    uint64_t random = 88172645463325252ull;

    (void)argument;
    for (uint64_t page = 0; page < SCATTERED; page++)
        fill((uint64_t *)(at + page * PAGE), WORDS, seed_of(page, 0));
    while (!OVER) {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        uint64_t page = random % SCATTERED;
        wrong((uint64_t *)(at + page * PAGE), WORDS, seed_of(page, round[page]), "scattered page", page);
        fill((uint64_t *)(at + page * PAGE), WORDS, seed_of(page, ++round[page]));
        ADD(scattered, PAGE);
        usleep(5000);
    }
    return NULL;
}

/* ---- Disk: a file is written through to the disk, dropped from the machine's memory, and read back. ---- */

static void reads_back(int file, uint64_t *block, uint64_t number)
{
    posix_fadvise(file, 0, 0, POSIX_FADV_DONTNEED);
    lseek(file, 0, SEEK_SET);
    for (uint64_t k = 0; k < BLOCKS; k++) {
        memset(block, 0, BLOCK);
        if (read(file, block, BLOCK) != BLOCK)
            failed("a file cannot be read");
        wrong(block, BLOCK / 8, OF_FILE + number * BLOCKS + k, "file", number);
        ADD(disk, BLOCK);
    }
}

static void *works_on_disk(void *argument)
{
    static uint64_t block[BLOCK / 8];
    const char *directory = argument;
    char path[256];
    uint64_t number = 0;

    for (; !OVER; number++) {
        snprintf(path, sizeof path, "%s/file-%lu", directory, number % FILES);
        int file = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
        if (file < 0) {
            failed("a file cannot be made");
            return NULL;
        }
        for (uint64_t k = 0; k < BLOCKS; k++) {
            fill(block, BLOCK / 8, OF_FILE + number * BLOCKS + k);
            if (write(file, block, BLOCK) != BLOCK)
                failed("a file cannot be written");
        }
        if (fsync(file))
            failed("a file does not reach the disk");
        reads_back(file, block, number);
        close(file);
        for (int k = 0; k < 100 && !OVER; k++)
            usleep(20000);
    }
    /* At the end every file that is still there is read once more. */
    for (uint64_t n = number > FILES ? number - FILES : 0; n < number; n++) {
        snprintf(path, sizeof path, "%s/file-%lu", directory, n % FILES);
        int file = open(path, O_RDONLY);
        reads_back(file, block, n);
        close(file);
    }
    return NULL;
}

/* ---- Network: a request says how long it is and what its bytes follow from; the answer is as long. One without any
 * bytes asks the machine to come to its end. ---- */

struct head {
    uint32_t bytes, seed;
};

static bool sends(int to, const void *at, size_t bytes)
{
    for (const char *p = at; bytes;) {
        ssize_t sent = send(to, p, bytes, MSG_NOSIGNAL);
        if (sent < 0 && errno == EINTR) /* told to come to its end: this one is seen through */
            continue;
        if (sent <= 0)
            return false;
        p += sent;
        bytes -= sent;
    }
    return true;
}

static bool receives(int from, void *at, size_t bytes)
{
    for (char *p = at; bytes;) {
        ssize_t got = recv(from, p, bytes, 0);
        if (got < 0 && errno == EINTR)
            continue;
        if (got <= 0)
            return false;
        p += got;
        bytes -= got;
    }
    return true;
}

static void *answers(void *argument)
{
    int with = (int)(intptr_t)argument, yes = 1;
    uint64_t *at = malloc(BLOCK), number = 0;
    struct head head;

    setsockopt(with, IPPROTO_TCP, TCP_NODELAY, &yes, sizeof yes);
    while (receives(with, &head, sizeof head) && head.bytes <= BLOCK && receives(with, at, head.bytes)) {
        if (head.bytes == 0)
            __atomic_store_n(&told, true, __ATOMIC_RELAXED);
        wrong(at, head.bytes / 8, OF_REQUEST + head.seed, "request", number++);
        fill(at, head.bytes / 8, OF_ANSWER + head.seed);
        if (!sends(with, at, head.bytes))
            break;
        ADD(network, 2ull * head.bytes);
    }
    close(with);
    free(at);
    return NULL;
}

static void *listens(void *argument)
{
    struct sockaddr_in at = { .sin_family = AF_INET, .sin_port = htons((uint16_t)(uintptr_t)argument) };
    int listener = socket(AF_INET, SOCK_STREAM, 0), yes = 1;

    setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof yes);
    if (bind(listener, (struct sockaddr *)&at, sizeof at) || listen(listener, 16)) {
        failed("nothing can be answered");
        return NULL;
    }
    for (;;) {
        intptr_t with = accept(listener, NULL, NULL);
        pthread_t thread;
        if (with >= 0 && pthread_create(&thread, NULL, answers, (void *)with) == 0)
            pthread_detach(thread);
    }
}

/* Says every second how far the others are, also while they read everything once more at the end. */
static void *tells(void *argument)
{
    double began = *(double *)argument, said = 0;

    while (!__atomic_load_n(&ended, __ATOMIC_RELAXED)) {
        usleep(100000);
        double passed = now() - began;
        if (passed - said >= 1) {
            said = passed;
            printf("check: %.1f s, filled %lu MiB, checked %lu MiB, uses %lu, wrong bytes %lu\n", passed,
                   READ(filled) >> 20, READ(checked) >> 20, READ(checked) / PAGE, READ(wrong));
        }
    }
    return NULL;
}

static int run(uint64_t mib, double seconds, int port, char *directory)
{
    pthread_t threads[64], all_over, on_disk, listening, telling;
    double began = now();

    memory.pages = mib * (1 << 20) / PAGE;
    memory.threads = sysconf(_SC_NPROCESSORS_ONLN);
    memory.at = mmap(NULL, memory.pages * PAGE, PROT_READ | PROT_WRITE,
                     MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
    if (memory.at == MAP_FAILED || memory.threads > 64) {
        perror("check: the machine's memory cannot be had");
        return 1;
    }
    pthread_create(&listening, NULL, listens, (void *)(uintptr_t)port);
    for (uint64_t id = 0; id < memory.threads; id++)
        pthread_create(&threads[id], NULL, works_on_memory, (void *)(uintptr_t)id);
    pthread_create(&all_over, NULL, works_all_over, NULL);
    pthread_create(&on_disk, NULL, works_on_disk, directory);
    pthread_create(&telling, NULL, tells, &began);

    while (now() - began < seconds && !__atomic_load_n(&told, __ATOMIC_RELAXED))
        usleep(100000);
    __atomic_store_n(&stop, true, __ATOMIC_RELAXED);
    for (uint64_t id = 0; id < memory.threads; id++)
        pthread_join(threads[id], NULL);
    pthread_join(all_over, NULL);
    pthread_join(on_disk, NULL);
    __atomic_store_n(&ended, true, __ATOMIC_RELAXED);
    pthread_join(telling, NULL);
    printf("check: the end, filled %lu MiB, checked %lu MiB, rounds %lu, scattered %lu MiB, disk %lu MiB, network %lu KiB, "
           "wrong bytes %lu\n",
           READ(filled) >> 20, READ(checked) >> 20, READ(rounds), READ(scattered) >> 20, READ(disk) >> 20,
           READ(network) >> 10, READ(wrong));
    return READ(wrong) != 0;
}

/* ---- The other end of the network ---- */

static int connects(const char *address, int port)
{
    struct sockaddr_in at = { .sin_family = AF_INET, .sin_port = htons(port) };
    struct timeval patience = { .tv_sec = 60 };
    int with = socket(AF_INET, SOCK_STREAM, 0), yes = 1;

    inet_pton(AF_INET, address, &at.sin_addr);
    setsockopt(with, SOL_SOCKET, SO_RCVTIMEO, &patience, sizeof patience);
    setsockopt(with, SOL_SOCKET, SO_SNDTIMEO, &patience, sizeof patience);
    setsockopt(with, IPPROTO_TCP, TCP_NODELAY, &yes, sizeof yes);
    if (connect(with, (struct sockaddr *)&at, sizeof at) == 0)
        return with;
    close(with);
    return -1;
}

static int by_length(const void *a, const void *b)
{
    double x = *(const double *)a, y = *(const double *)b;
    return (x > y) - (x < y);
}

static void is_told(int signal)
{
    (void)signal;
    __atomic_store_n(&told, true, __ATOMIC_RELAXED);
}

static int ask(const char *address, int port, double seconds)
{
    enum { MOST = 1 << 16 };
    static double took[MOST];
    static uint64_t at[BLOCK / 8];
    double end = now() + seconds, said = now(), most = 0;
    uint64_t random = 1234567, answered = 0, broken = 0;
    int with = -1;

    signal(SIGTERM, is_told);
    while (now() < end && !__atomic_load_n(&told, __ATOMIC_RELAXED)) {
        if (with < 0 && (with = connects(address, port)) < 0) {
            usleep(300000);
            continue;
        }
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        struct head head = { .bytes = 8 * (1 + random % 8192), .seed = (uint32_t)(random >> 20) };
        double began = now();
        fill(at, head.bytes / 8, OF_REQUEST + head.seed);
        if (!sends(with, &head, sizeof head) || !sends(with, at, head.bytes) || !receives(with, at, head.bytes)) {
            broken++;
            close(with);
            with = -1;
            continue;
        }
        wrong(at, head.bytes / 8, OF_ANSWER + head.seed, "answer", answered);
        took[answered++ % MOST] = now() - began;
        most = now() - began > most ? now() - began : most;
        if (now() - said >= 1) {
            said = now();
            printf("ask: answers %lu, broken connections %lu, slowest %.0f ms, wrong bytes %lu\n", answered, broken,
                   most * 1e3, READ(wrong));
        }
        usleep(200000);
    }
    if (__atomic_load_n(&told, __ATOMIC_RELAXED) && (with >= 0 || (with = connects(address, port)) >= 0))
        sends(with, &(struct head){ .bytes = 0 }, sizeof(struct head));
    uint64_t kept = answered < MOST ? answered : MOST;
    qsort(took, kept, sizeof *took, by_length);
    printf("ask: the end, answers %lu, broken connections %lu, half within %.1f ms, slowest %.0f ms, wrong bytes %lu\n",
           answered, broken, kept ? took[kept / 2] * 1e3 : 0, most * 1e3, READ(wrong));
    return READ(wrong) != 0;
}

int main(int count, char **words)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (count == 6 && strcmp(words[1], "run") == 0)
        return run(strtoull(words[2], NULL, 0), atof(words[3]), atoi(words[4]), words[5]);
    if (count == 5 && strcmp(words[1], "ask") == 0)
        return ask(words[2], atoi(words[3]), atof(words[4]));
    fprintf(stderr, "usage: check run MIB SECONDS PORT DIRECTORY | check ask ADDRESS PORT SECONDS\n");
    return 2;
}
