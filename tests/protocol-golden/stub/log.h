#ifndef SEAFGW_GOLDEN_LOG_H
#define SEAFGW_GOLDEN_LOG_H
#include <stdio.h>
#define seaf_warning(fmt, ...) fprintf(stderr, fmt, ##__VA_ARGS__)
#endif
