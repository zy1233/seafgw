/* Golden-output tool for the seafgw chunker.
 *
 * Links seafile-server's own common/cdc/cdc.c and rabin-checksum.c (built by
 * gen.sh from a seafile-server checkout) and prints, for one input file,
 * one line per block: "<offset> <len> <sha1>". seafgw's Rust chunker must
 * print the same lines.
 *
 * SPDX-License-Identifier: AGPL-3.0-or-later
 */
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <openssl/sha.h>
#include "common.h"
#include "utils.h"
#include "cdc.h"

ssize_t readn (int fd, void *buf, size_t n) {
    size_t left = n; char *p = buf;
    while (left > 0) {
        ssize_t r = read (fd, p, left);
        if (r < 0) { if (errno == EINTR) continue; return -1; }
        if (r == 0) break;
        left -= r; p += r;
    }
    return n - left;
}
ssize_t writen (int fd, const void *buf, size_t n) { return write (fd, buf, n); }
void rawdata_to_hex (const unsigned char *raw, char *hex, int n) {
    static const char d[] = "0123456789abcdef";
    for (int i = 0; i < n; i++) { hex[2*i] = d[raw[i] >> 4]; hex[2*i+1] = d[raw[i] & 15]; }
    hex[2*n] = '\0';
}

static int print_block (const char *repo_id, int version, CDCDescriptor *chunk,
                        struct SeafileCrypt *crypt, uint8_t *checksum, gboolean write_data)
{
    char hex[41];
    SHA1 ((unsigned char *)chunk->block_buf, chunk->len, checksum);
    rawdata_to_hex (checksum, hex, 20);
    printf ("%llu %u %s\n", (unsigned long long)chunk->offset, chunk->len, hex);
    return 0;
}

int main (int argc, char **argv) {
    if (argc != 2) { fprintf (stderr, "usage: %s FILE\n", argv[0]); return 2; }
    cdc_init ();
    CDCFileDescriptor fd;
    memset (&fd, 0, sizeof fd);
    fd.write_block = print_block;
    if (filename_chunk_cdc (argv[1], &fd, NULL, FALSE, NULL) < 0) return 1;
    return 0;
}
