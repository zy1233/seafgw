#ifndef SEAFGW_GOLDEN_UTILS_H
#define SEAFGW_GOLDEN_UTILS_H
#include <sys/types.h>
#include <stdint.h>
ssize_t readn (int fd, void *buf, size_t n);
ssize_t writen (int fd, const void *buf, size_t n);
void rawdata_to_hex (const unsigned char *rawdata, char *hex_str, int n_bytes);
#endif
