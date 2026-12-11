/* Stub header: lets seafile-server common/cdc/cdc.c build outside its tree. */
#ifndef SEAFGW_GOLDEN_COMMON_H
#define SEAFGW_GOLDEN_COMMON_H
#include <glib.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>
typedef struct stat SeafStat;
#define seaf_fstat fstat
#define seaf_util_open open
#endif
