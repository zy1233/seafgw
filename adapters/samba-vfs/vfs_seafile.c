/*
 * vfs_seafile: Samba VFS module for the seafgw gateway.
 *
 * Copyright (C) 2026 The seafgw authors
 *
 * This program is free software; you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation; either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <http://www.gnu.org/licenses/>.
 *
 * The structure follows vfs_glusterfs.c (GPLv3+) of Samba 4.19: a module
 * whose back end is not a local file system.
 *
 * How it works:
 *
 * - The share has no local directory. Every path operation (stat, list,
 *   mkdir, unlink, rename, times) goes to seafgwd over a Unix socket.
 * - To open a file, seafgwd sends back a descriptor (SCM_RIGHTS): the
 *   writable copy of the file for a write open, or a read-only file with
 *   its content. smbd then reads and writes that descriptor with the
 *   default VFS functions, so file data does not pass through the socket.
 * - On close the module tells seafgwd whether smbd wrote to the file.
 *   seafgwd then uploads it in the next batch commit.
 * - Directories and path-only opens get a placeholder descriptor
 *   (vfs_fake_fd), as in vfs_glusterfs.
 *
 * smb.conf:
 *
 *   [seafile]
 *     path = /seafile
 *     vfs objects = seafile
 *     seafile:socket = /run/seafgw/vfs.sock
 *     # Optional: export one library or folder instead of the list of
 *     # libraries.
 *     # seafile:path = /My Library/Projects
 *     kernel share modes = no
 *     kernel oplocks = no
 *     posix locking = no
 *     store dos attributes = no
 *     ea support = no
 *     nt acl support = no
 *
 * The share path does not need to exist; it only names the share root.
 * The protocol is described in crates/seafgwd/src/vfs.rs.
 */

#include "includes.h"
#include "smbd/smbd.h"
#include "smbd/globals.h"
#include "lib/util/sys_rw.h"
#include "lib/util/tevent_unix.h"
#include "smbprofile.h"

#include <sys/socket.h>
#include <sys/un.h>

#undef DBGC_CLASS
#define DBGC_CLASS DBGC_VFS

#define SF_MODULE "seafile"
#define SF_DEFAULT_SOCKET "/run/seafgw/vfs.sock"
#define SF_DEV 0x5eaf9a7eULL
#define SF_MAX_FRAME (64 * 1024 * 1024)
/* How long a directory listing answers stat calls for its entries. */
#define SF_LIST_TTL_SECS 2

enum sf_op {
	SF_OP_HELLO = 1,
	SF_OP_STAT = 2,
	SF_OP_LIST = 3,
	SF_OP_OPEN = 4,
	SF_OP_CLOSE = 5,
	SF_OP_MKDIR = 6,
	SF_OP_UNLINK = 7,
	SF_OP_RMDIR = 8,
	SF_OP_RENAME = 9,
	SF_OP_TRUNCATE = 10,
	SF_OP_UTIMES = 11,
	SF_OP_STATFS = 12,
};

struct sf_attr {
	bool dir;
	uint64_t ino;
	uint64_t size;
	int64_t mtime;
	uint16_t perm;
};

struct sf_entry {
	char *name;
	struct sf_attr attr;
};

/* Per tree connect. */
struct sf_conn {
	int sock;
	char *socket_path;
	char *user;
	/* seafgwd path of the share root: "" for the list of libraries, or
	 * "/Library/dir" (seafile:path). */
	char *base;
	/* Current directory, relative to the share root ("" is the root). */
	char *cwd;
	uid_t uid;
	gid_t gid;
	/* Last directory listing, sorted by name, for stat calls. */
	char *list_dir;
	struct sf_entry *list;
	size_t list_count;
	time_t list_time;
};

/* Per open file or directory. */
struct sf_fsp {
	bool fake;          /* placeholder descriptor, no seafgwd handle */
	uint64_t handle;    /* seafgwd handle, 0 for directories */
	struct sf_attr attr;
	bool written;
	bool mtime_set;
	int64_t mtime;
};

struct sf_dir {
	char *path;           /* seafgwd path, to list again on rewind */
	struct dirent *ents;
	size_t count;
	size_t pos;
};

/* ------------------------------------------------------------------ */
/* Buffers                                                             */
/* ------------------------------------------------------------------ */

struct sf_buf {
	uint8_t *data;
	size_t len;
	size_t pos; /* read position */
	bool bad;
};

static void sf_put(struct sf_buf *b, const void *p, size_t n)
{
	uint8_t *d;

	if (b->bad) {
		return;
	}
	d = talloc_realloc(NULL, b->data, uint8_t, b->len + n);
	if (d == NULL) {
		b->bad = true;
		return;
	}
	b->data = d;
	memcpy(b->data + b->len, p, n);
	b->len += n;
}

static void sf_put_u8(struct sf_buf *b, uint8_t v)
{
	sf_put(b, &v, 1);
}

static void sf_put_u32(struct sf_buf *b, uint32_t v)
{
	uint8_t x[4];
	SIVAL(x, 0, v);
	sf_put(b, x, 4);
}

static void sf_put_u64(struct sf_buf *b, uint64_t v)
{
	uint8_t x[8];
	SBVAL(x, 0, v);
	sf_put(b, x, 8);
}

static void sf_put_str(struct sf_buf *b, const char *s)
{
	size_t n = strlen(s);
	sf_put_u32(b, (uint32_t)n);
	sf_put(b, s, n);
}

static const uint8_t *sf_get(struct sf_buf *b, size_t n)
{
	const uint8_t *p;

	if (b->bad || b->len - b->pos < n) {
		b->bad = true;
		return NULL;
	}
	p = b->data + b->pos;
	b->pos += n;
	return p;
}

static uint8_t sf_get_u8(struct sf_buf *b)
{
	const uint8_t *p = sf_get(b, 1);
	return p ? p[0] : 0;
}

static uint16_t sf_get_u16(struct sf_buf *b)
{
	const uint8_t *p = sf_get(b, 2);
	return p ? SVAL(p, 0) : 0;
}

static uint32_t sf_get_u32(struct sf_buf *b)
{
	const uint8_t *p = sf_get(b, 4);
	return p ? IVAL(p, 0) : 0;
}

static uint64_t sf_get_u64(struct sf_buf *b)
{
	const uint8_t *p = sf_get(b, 8);
	return p ? BVAL(p, 0) : 0;
}

static char *sf_get_str(TALLOC_CTX *mem_ctx, struct sf_buf *b)
{
	uint32_t n = sf_get_u32(b);
	const uint8_t *p = sf_get(b, n);

	if (p == NULL) {
		return NULL;
	}
	return talloc_strndup(mem_ctx, (const char *)p, n);
}

static void sf_get_attr(struct sf_buf *b, struct sf_attr *a)
{
	a->dir = sf_get_u8(b) == 2;
	a->ino = sf_get_u64(b);
	a->size = sf_get_u64(b);
	a->mtime = (int64_t)sf_get_u64(b);
	a->perm = sf_get_u16(b);
}

/* ------------------------------------------------------------------ */
/* Socket                                                              */
/* ------------------------------------------------------------------ */

static int sf_write_all(int fd, const uint8_t *p, size_t n)
{
	while (n > 0) {
		ssize_t r = send(fd, p, n, MSG_NOSIGNAL);
		if (r < 0) {
			if (errno == EINTR) {
				continue;
			}
			return -1;
		}
		p += r;
		n -= r;
	}
	return 0;
}

/* Reads exactly n bytes; the first read also takes a passed descriptor. */
static int sf_read_all(int fd, uint8_t *p, size_t n, int *pfd)
{
	while (n > 0) {
		ssize_t r;

		if (pfd != NULL && *pfd == -1) {
			struct iovec iov = { .iov_base = p, .iov_len = n };
			union {
				struct cmsghdr h;
				char buf[CMSG_SPACE(sizeof(int))];
			} cbuf;
			struct msghdr msg = {
				.msg_iov = &iov,
				.msg_iovlen = 1,
				.msg_control = cbuf.buf,
				.msg_controllen = sizeof(cbuf.buf),
			};
			struct cmsghdr *c;

			r = recvmsg(fd, &msg, MSG_CMSG_CLOEXEC);
			if (r > 0) {
				for (c = CMSG_FIRSTHDR(&msg); c != NULL;
				     c = CMSG_NXTHDR(&msg, c)) {
					if (c->cmsg_level == SOL_SOCKET &&
					    c->cmsg_type == SCM_RIGHTS) {
						memcpy(pfd, CMSG_DATA(c), sizeof(int));
					}
				}
			}
		} else {
			r = read(fd, p, n);
		}
		if (r < 0) {
			if (errno == EINTR) {
				continue;
			}
			return -1;
		}
		if (r == 0) {
			errno = ECONNRESET;
			return -1;
		}
		p += r;
		n -= r;
	}
	return 0;
}

static int sf_connect(struct sf_conn *c)
{
	struct sockaddr_un addr = { .sun_family = AF_UNIX };
	struct sf_buf req = { 0 };
	uint8_t hdr[4];
	uint8_t rep[8];
	int fd;
	int saved;

	if (strlen(c->socket_path) >= sizeof(addr.sun_path)) {
		errno = ENAMETOOLONG;
		return -1;
	}
	strlcpy(addr.sun_path, c->socket_path, sizeof(addr.sun_path));
	fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (fd == -1) {
		return -1;
	}
	/* Only root may use the socket; smbd may run as the user now. */
	become_root();
	if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
		saved = errno;
		unbecome_root();
		close(fd);
		DBG_ERR("connect %s: %s\n", c->socket_path, strerror(saved));
		errno = saved;
		return -1;
	}
	unbecome_root();

	sf_put_u32(&req, 0);
	sf_put_u8(&req, SF_OP_HELLO);
	sf_put_str(&req, c->user);
	if (req.bad) {
		close(fd);
		errno = ENOMEM;
		return -1;
	}
	SIVAL(req.data, 0, req.len - 4);
	if (sf_write_all(fd, req.data, req.len) != 0 ||
	    sf_read_all(fd, hdr, 4, NULL) != 0 || IVAL(hdr, 0) != 4 ||
	    sf_read_all(fd, rep, 4, NULL) != 0) {
		saved = errno;
		TALLOC_FREE(req.data);
		close(fd);
		errno = saved;
		return -1;
	}
	TALLOC_FREE(req.data);
	if ((int32_t)IVAL(rep, 0) != 0) {
		close(fd);
		errno = (int32_t)IVAL(rep, 0);
		DBG_ERR("seafgwd refused user %s: %s\n", c->user, strerror(errno));
		return -1;
	}
	c->sock = fd;
	return 0;
}

/*
 * Sends one request and reads the reply body into *rep (allocated on
 * mem_ctx). Returns 0 or -1 with errno (seafgwd's errno on failure).
 * pfd receives a passed descriptor, or -1.
 */
static int sf_call(struct sf_conn *c, TALLOC_CTX *mem_ctx,
		   struct sf_buf *req, struct sf_buf *rep, int *pfd)
{
	uint8_t hdr[4];
	uint32_t len;
	int32_t err;
	int attempt;
	int fd = -1;

	if (req->bad) {
		errno = ENOMEM;
		return -1;
	}
	SIVAL(req->data, 0, req->len - 4);
	*rep = (struct sf_buf){ 0 };
	if (pfd != NULL) {
		*pfd = -1;
	}

	for (attempt = 0; attempt < 2; attempt++) {
		if (c->sock == -1 && sf_connect(c) != 0) {
			return -1;
		}
		if (sf_write_all(c->sock, req->data, req->len) == 0) {
			break;
		}
		/* seafgwd restarted: reconnect once and send again. */
		DBG_NOTICE("seafgwd connection lost: %s\n", strerror(errno));
		close(c->sock);
		c->sock = -1;
	}
	if (c->sock == -1) {
		errno = EIO;
		return -1;
	}
	if (sf_read_all(c->sock, hdr, 4, &fd) != 0) {
		goto lost;
	}
	len = IVAL(hdr, 0);
	if (len < 4 || len > SF_MAX_FRAME) {
		errno = EPROTO;
		goto lost;
	}
	rep->data = talloc_array(mem_ctx, uint8_t, len);
	if (rep->data == NULL) {
		errno = ENOMEM;
		goto lost;
	}
	if (sf_read_all(c->sock, rep->data, len, fd == -1 ? &fd : NULL) != 0) {
		goto lost;
	}
	rep->len = len;
	err = (int32_t)IVAL(rep->data, 0);
	rep->pos = 4;
	if (err != 0) {
		if (fd != -1) {
			close(fd);
		}
		errno = err;
		return -1;
	}
	if (pfd != NULL) {
		*pfd = fd;
	} else if (fd != -1) {
		close(fd);
	}
	return 0;

lost:
	{
		int saved = errno;
		if (fd != -1) {
			close(fd);
		}
		close(c->sock);
		c->sock = -1;
		TALLOC_FREE(rep->data);
		errno = saved == 0 ? EIO : saved;
		return -1;
	}
}

static void sf_req(struct sf_buf *b, enum sf_op op)
{
	*b = (struct sf_buf){ 0 };
	sf_put_u32(b, 0);
	sf_put_u8(b, op);
}

/* ------------------------------------------------------------------ */
/* Paths                                                               */
/* ------------------------------------------------------------------ */

static struct sf_conn *sf_conn_of(struct vfs_handle_struct *handle)
{
	struct sf_conn *c = NULL;
	SMB_VFS_HANDLE_GET_DATA(handle, c, struct sf_conn, return NULL);
	return c;
}

/*
 * Builds the share path ("/dir/name", "/" for the root) of name. A relative name is
 * relative to dirfsp, or to the current directory when dirfsp is NULL or
 * the current directory. An absolute name must be under the share path.
 */
static char *sf_rel(TALLOC_CTX *mem_ctx, struct vfs_handle_struct *handle,
		    const struct files_struct *dirfsp, const char *name)
{
	struct sf_conn *c = sf_conn_of(handle);
	const char *root = handle->conn->connectpath;
	size_t rlen = strlen(root);
	char *joined;
	char *out;
	char *save = NULL;
	char *tok;
	char **parts;
	size_t n = 0;
	size_t i;

	if (c == NULL || name == NULL) {
		errno = EINVAL;
		return NULL;
	}
	while (rlen > 1 && root[rlen - 1] == '/') {
		rlen--;
	}
	if (name[0] == '/') {
		if (strncmp(name, root, rlen) != 0 ||
		    (name[rlen] != '\0' && name[rlen] != '/')) {
			errno = ENOENT;
			return NULL;
		}
		joined = talloc_strdup(mem_ctx, name + rlen);
	} else if (dirfsp != NULL && fsp_get_pathref_fd(dirfsp) != AT_FDCWD &&
		   dirfsp->fsp_name != NULL &&
		   !ISDOT(dirfsp->fsp_name->base_name)) {
		/* dirfsp names are relative to the share root. */
		joined = talloc_asprintf(mem_ctx, "%s/%s",
					 dirfsp->fsp_name->base_name, name);
	} else {
		joined = talloc_asprintf(mem_ctx, "%s/%s", c->cwd, name);
	}
	if (joined == NULL) {
		errno = ENOMEM;
		return NULL;
	}
	parts = talloc_array(mem_ctx, char *, strlen(joined) / 2 + 2);
	if (parts == NULL) {
		errno = ENOMEM;
		return NULL;
	}
	for (tok = strtok_r(joined, "/", &save); tok != NULL;
	     tok = strtok_r(NULL, "/", &save)) {
		if (ISDOT(tok)) {
			continue;
		}
		if (ISDOTDOT(tok)) {
			if (n > 0) {
				n--;
			}
			continue;
		}
		parts[n++] = tok;
	}
	out = talloc_strdup(mem_ctx, "");
	for (i = 0; i < n && out != NULL; i++) {
		out = talloc_asprintf_append(out, "/%s", parts[i]);
	}
	if (out != NULL && n == 0) {
		out = talloc_strdup_append(out, "/");
	}
	if (out == NULL) {
		errno = ENOMEM;
	}
	return out;
}

/* Puts the share root path (seafile:path) in front of a share path. */
static char *sf_base_join(TALLOC_CTX *mem_ctx, struct sf_conn *c, char *rel)
{
	char *out;

	if (rel == NULL || c->base[0] == '\0') {
		return rel;
	}
	out = strcmp(rel, "/") == 0
		      ? talloc_strdup(mem_ctx, c->base)
		      : talloc_asprintf(mem_ctx, "%s%s", c->base, rel);
	TALLOC_FREE(rel);
	if (out == NULL) {
		errno = ENOMEM;
	}
	return out;
}

/* Builds the seafgwd path of name. */
static char *sf_path(TALLOC_CTX *mem_ctx, struct vfs_handle_struct *handle,
		     const struct files_struct *dirfsp, const char *name)
{
	struct sf_conn *c = sf_conn_of(handle);
	char *rel = sf_rel(mem_ctx, handle, dirfsp, name);

	if (c == NULL) {
		return rel;
	}
	return sf_base_join(mem_ctx, c, rel);
}

static char *sf_fname_path(TALLOC_CTX *mem_ctx,
			   struct vfs_handle_struct *handle,
			   const struct files_struct *dirfsp,
			   const struct smb_filename *smb_fname)
{
	if (smb_fname->stream_name != NULL) {
		errno = ENOENT;
		return NULL;
	}
	return sf_path(mem_ctx, handle, dirfsp, smb_fname->base_name);
}

static char *sf_fsp_path(TALLOC_CTX *mem_ctx, struct vfs_handle_struct *handle,
			 const struct files_struct *fsp)
{
	return sf_path(mem_ctx, handle, NULL, fsp->fsp_name->base_name);
}

static void sf_fill_stat(struct vfs_handle_struct *handle,
			 const struct sf_attr *a, SMB_STRUCT_STAT *sbuf)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct stat st = { 0 };

	st.st_dev = SF_DEV;
	st.st_ino = a->ino;
	/*
	 * Owner bits only: rwx in a writable library, r-x in a read-only one.
	 * Samba maps rwx to full control, which Windows clients expect for
	 * their own files (delete, change times, run programs).
	 */
	st.st_mode = (a->dir ? S_IFDIR : S_IFREG) |
		     ((a->perm & S_IWUSR) ? 0700 : 0500);
	st.st_nlink = a->dir ? 2 : 1;
	st.st_uid = c != NULL ? c->uid : 0;
	st.st_gid = c != NULL ? c->gid : 0;
	st.st_size = a->dir ? 4096 : (off_t)a->size;
	st.st_blksize = 4096;
	st.st_blocks = (st.st_size + 511) / 512;
	st.st_atim.tv_sec = a->mtime;
	st.st_mtim.tv_sec = a->mtime;
	st.st_ctim.tv_sec = a->mtime;
	init_stat_ex_from_stat(sbuf, &st,
			       lp_fake_directory_create_times(
				       SNUM(handle->conn)));
}

static void sf_forget_list(struct sf_conn *c)
{
	TALLOC_FREE(c->list);
	TALLOC_FREE(c->list_dir);
	c->list_count = 0;
}

static int sf_entry_cmp(const void *a, const void *b)
{
	const struct sf_entry *x = a;
	const struct sf_entry *y = b;
	return strcmp(x->name, y->name);
}

/* Answers a stat from the last listing, if it is recent. */
static bool sf_cached_stat(struct sf_conn *c, const char *path,
			   struct sf_attr *a)
{
	const char *slash = strrchr(path, '/');
	size_t dlen;
	struct sf_entry key;
	struct sf_entry *e;

	if (c->list_dir == NULL || slash == NULL ||
	    time(NULL) - c->list_time > SF_LIST_TTL_SECS) {
		return false;
	}
	dlen = slash == path ? 1 : (size_t)(slash - path);
	if (strlen(c->list_dir) != dlen ||
	    strncmp(c->list_dir, path, dlen) != 0) {
		return false;
	}
	key.name = discard_const_p(char, slash + 1);
	e = bsearch(&key, c->list, c->list_count, sizeof(*c->list),
		    sf_entry_cmp);
	if (e == NULL) {
		return false;
	}
	*a = e->attr;
	return true;
}

static int sf_stat_path(struct vfs_handle_struct *handle, const char *path,
			struct sf_attr *a)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_buf req;
	struct sf_buf rep;
	int ret;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	if (sf_cached_stat(c, path, a)) {
		return 0;
	}
	sf_req(&req, SF_OP_STAT);
	sf_put_str(&req, path);
	ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
	TALLOC_FREE(req.data);
	if (ret != 0) {
		return -1;
	}
	sf_get_attr(&rep, a);
	ret = rep.bad ? -1 : 0;
	TALLOC_FREE(rep.data);
	if (ret != 0) {
		errno = EPROTO;
	}
	return ret;
}

/* Runs a request that has only path arguments and no reply body. */
static int sf_simple(struct vfs_handle_struct *handle, enum sf_op op,
		     const char *p1, const char *p2)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_buf req;
	struct sf_buf rep;
	int ret;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	sf_forget_list(c);
	sf_req(&req, op);
	sf_put_str(&req, p1);
	if (p2 != NULL) {
		sf_put_str(&req, p2);
	}
	ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
	TALLOC_FREE(req.data);
	TALLOC_FREE(rep.data);
	return ret;
}

static struct sf_fsp *sf_fsp_of(struct vfs_handle_struct *handle,
				const struct files_struct *fsp)
{
	return (struct sf_fsp *)VFS_FETCH_FSP_EXTENSION(handle, fsp);
}

/* ------------------------------------------------------------------ */
/* Disk operations                                                     */
/* ------------------------------------------------------------------ */

static int sf_conn_destructor(struct sf_conn *c)
{
	if (c->sock != -1) {
		close(c->sock);
		c->sock = -1;
	}
	return 0;
}

static void sf_free_conn(void **data)
{
	TALLOC_FREE(*data);
}

static int vfs_seafile_connect(struct vfs_handle_struct *handle,
			       const char *service, const char *user)
{
	struct sf_conn *c;
	const struct security_unix_token *ut;
	const char *name;
	int ret;

	ret = SMB_VFS_NEXT_CONNECT(handle, service, user);
	if (ret < 0) {
		return ret;
	}
	c = talloc_zero(handle->conn, struct sf_conn);
	if (c == NULL) {
		errno = ENOMEM;
		return -1;
	}
	c->sock = -1;
	talloc_set_destructor(c, sf_conn_destructor);
	c->socket_path = talloc_strdup(
		c, lp_parm_const_string(SNUM(handle->conn), SF_MODULE,
					"socket", SF_DEFAULT_SOCKET));
	c->cwd = talloc_strdup(c, "");
	c->base = talloc_strdup(
		c, lp_parm_const_string(SNUM(handle->conn), SF_MODULE, "path",
					""));
	if (c->base != NULL) {
		/* "/Lib/dir/" -> "/Lib/dir"; "/" -> "" */
		size_t n = strlen(c->base);
		while (n > 0 && c->base[n - 1] == '/') {
			c->base[--n] = '\0';
		}
		if (n > 0 && c->base[0] != '/') {
			DBG_ERR("seafile:path must start with /: %s\n", c->base);
			TALLOC_FREE(c);
			errno = EINVAL;
			return -1;
		}
	}
	ut = get_current_utok(handle->conn);
	if (handle->conn->session_info != NULL &&
	    handle->conn->session_info->unix_info != NULL) {
		name = handle->conn->session_info->unix_info->unix_name;
	} else {
		name = user;
	}
	c->user = talloc_strdup(c, name);
	if (c->socket_path == NULL || c->cwd == NULL || c->base == NULL ||
	    c->user == NULL) {
		TALLOC_FREE(c);
		errno = ENOMEM;
		return -1;
	}
	if (handle->conn->session_info != NULL &&
	    handle->conn->session_info->unix_token != NULL) {
		ut = handle->conn->session_info->unix_token;
	}
	if (ut != NULL) {
		c->uid = ut->uid;
		c->gid = ut->gid;
	}
	if (sf_connect(c) != 0) {
		int saved = errno;
		DBG_ERR("seafile: cannot open session for %s: %s\n", c->user,
			strerror(saved));
		TALLOC_FREE(c);
		errno = saved;
		return -1;
	}
	SMB_VFS_HANDLE_SET_DATA(handle, c, sf_free_conn, struct sf_conn,
				return -1);
	DBG_NOTICE("seafile: %s connected to %s\n", c->user, service);
	return 0;
}

static void vfs_seafile_disconnect(struct vfs_handle_struct *handle)
{
	SMB_VFS_HANDLE_FREE_DATA(handle);
	SMB_VFS_NEXT_DISCONNECT(handle);
}

static int sf_statfs(struct vfs_handle_struct *handle, uint64_t *total,
		     uint64_t *avail)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_buf req;
	struct sf_buf rep;
	int ret;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	sf_req(&req, SF_OP_STATFS);
	ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
	TALLOC_FREE(req.data);
	if (ret != 0) {
		return -1;
	}
	*total = sf_get_u64(&rep);
	*avail = sf_get_u64(&rep);
	TALLOC_FREE(rep.data);
	return 0;
}

static uint64_t vfs_seafile_disk_free(struct vfs_handle_struct *handle,
				      const struct smb_filename *smb_fname,
				      uint64_t *bsize, uint64_t *dfree,
				      uint64_t *dsize)
{
	uint64_t total = 0;
	uint64_t avail = 0;

	if (sf_statfs(handle, &total, &avail) != 0) {
		return (uint64_t)-1;
	}
	*bsize = 4096;
	*dsize = total / 4096;
	*dfree = avail / 4096;
	return *dfree;
}

static int vfs_seafile_statvfs(struct vfs_handle_struct *handle,
			       const struct smb_filename *smb_fname,
			       struct vfs_statvfs_struct *st)
{
	uint64_t total = 0;
	uint64_t avail = 0;

	if (sf_statfs(handle, &total, &avail) != 0) {
		return -1;
	}
	ZERO_STRUCTP(st);
	st->OptimalTransferSize = 1024 * 1024;
	st->BlockSize = 4096;
	st->TotalBlocks = total / 4096;
	st->BlocksAvail = avail / 4096;
	st->UserBlocksAvail = avail / 4096;
	st->TotalFileNodes = (uint64_t)-1;
	st->FreeFileNodes = (uint64_t)-1;
	st->FsIdentifier = SF_DEV;
	st->FsCapabilities =
		FILE_CASE_SENSITIVE_SEARCH | FILE_CASE_PRESERVED_NAMES;
	return 0;
}

static uint32_t vfs_seafile_fs_capabilities(struct vfs_handle_struct *handle,
					    enum timestamp_set_resolution *p_ts_res)
{
	*p_ts_res = TIMESTAMP_SET_SECONDS;
	return FILE_CASE_SENSITIVE_SEARCH | FILE_CASE_PRESERVED_NAMES;
}

static int vfs_seafile_get_quota(struct vfs_handle_struct *handle,
				 const struct smb_filename *smb_fname,
				 enum SMB_QUOTA_TYPE qtype, unid_t id,
				 SMB_DISK_QUOTA *qt)
{
	errno = ENOSYS;
	return -1;
}

static int vfs_seafile_set_quota(struct vfs_handle_struct *handle,
				 enum SMB_QUOTA_TYPE qtype, unid_t id,
				 SMB_DISK_QUOTA *qt)
{
	errno = ENOSYS;
	return -1;
}

/* ------------------------------------------------------------------ */
/* Directories                                                         */
/* ------------------------------------------------------------------ */

/* Lists a directory into d (replacing its entries) and the stat cache. */
static int sf_dir_fill(struct vfs_handle_struct *handle, struct sf_dir *d)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_buf req;
	struct sf_buf rep;
	struct dirent *ents = NULL;
	size_t count;
	uint32_t n;
	uint32_t i;
	int ret;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	sf_req(&req, SF_OP_LIST);
	sf_put_str(&req, d->path);
	ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
	TALLOC_FREE(req.data);
	if (ret != 0) {
		return -1;
	}
	n = sf_get_u32(&rep);
	sf_forget_list(c);
	c->list = talloc_zero_array(c, struct sf_entry, n);
	ents = talloc_zero_array(d, struct dirent, n + 2);
	if ((n > 0 && c->list == NULL) || ents == NULL) {
		errno = ENOMEM;
		goto fail;
	}
	strlcpy(ents[0].d_name, ".", sizeof(ents[0].d_name));
	ents[0].d_type = DT_DIR;
	strlcpy(ents[1].d_name, "..", sizeof(ents[1].d_name));
	ents[1].d_type = DT_DIR;
	count = 2;
	for (i = 0; i < n; i++) {
		struct sf_entry *e = &c->list[c->list_count];
		struct dirent *de = &ents[count];

		e->name = sf_get_str(c->list, &rep);
		sf_get_attr(&rep, &e->attr);
		if (rep.bad || e->name == NULL) {
			errno = EPROTO;
			goto fail;
		}
		if (strlen(e->name) >= sizeof(de->d_name)) {
			DBG_WARNING("name too long in %s, skipped\n", d->path);
			TALLOC_FREE(e->name);
			continue;
		}
		strlcpy(de->d_name, e->name, sizeof(de->d_name));
		de->d_ino = e->attr.ino;
		de->d_type = e->attr.dir ? DT_DIR : DT_REG;
		count++;
		c->list_count++;
	}
	qsort(c->list, c->list_count, sizeof(*c->list), sf_entry_cmp);
	c->list_dir = talloc_strdup(c, d->path);
	c->list_time = time(NULL);
	if (c->list_dir == NULL) {
		sf_forget_list(c);
	}
	TALLOC_FREE(rep.data);
	TALLOC_FREE(d->ents);
	d->ents = ents;
	d->count = count;
	d->pos = 0;
	return 0;

fail:
	TALLOC_FREE(rep.data);
	TALLOC_FREE(ents);
	sf_forget_list(c);
	return -1;
}

static DIR *vfs_seafile_fdopendir(struct vfs_handle_struct *handle,
				  files_struct *fsp, const char *mask,
				  uint32_t attributes)
{
	struct sf_dir *d = talloc_zero(NULL, struct sf_dir);

	if (d == NULL) {
		errno = ENOMEM;
		return NULL;
	}
	d->path = sf_fsp_path(d, handle, fsp);
	if (d->path == NULL || sf_dir_fill(handle, d) != 0) {
		int saved = errno;
		TALLOC_FREE(d);
		errno = saved;
		return NULL;
	}
	return (DIR *)d;
}

static struct dirent *vfs_seafile_readdir(struct vfs_handle_struct *handle,
					  struct files_struct *dirfsp,
					  DIR *dirp)
{
	struct sf_dir *d = (struct sf_dir *)dirp;

	if (d->pos >= d->count) {
		return NULL;
	}
	return &d->ents[d->pos++];
}

/* A rewind shows the directory as it is now, as on a local file system. */
static void vfs_seafile_rewinddir(struct vfs_handle_struct *handle, DIR *dirp)
{
	struct sf_dir *d = (struct sf_dir *)dirp;

	if (sf_dir_fill(handle, d) != 0) {
		DBG_NOTICE("list %s again: %s\n", d->path, strerror(errno));
		d->pos = 0;
	}
}

static int vfs_seafile_closedir(struct vfs_handle_struct *handle, DIR *dirp)
{
	struct sf_dir *d = (struct sf_dir *)dirp;
	TALLOC_FREE(d);
	return 0;
}

static int vfs_seafile_mkdirat(struct vfs_handle_struct *handle,
			       struct files_struct *dirfsp,
			       const struct smb_filename *smb_fname,
			       mode_t mode)
{
	char *path = sf_fname_path(talloc_tos(), handle, dirfsp, smb_fname);
	int ret;

	if (path == NULL) {
		return -1;
	}
	ret = sf_simple(handle, SF_OP_MKDIR, path, NULL);
	TALLOC_FREE(path);
	return ret;
}

/* ------------------------------------------------------------------ */
/* Files                                                               */
/* ------------------------------------------------------------------ */

static int vfs_seafile_openat(struct vfs_handle_struct *handle,
			      const struct files_struct *dirfsp,
			      const struct smb_filename *smb_fname,
			      files_struct *fsp,
			      const struct vfs_open_how *how)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_fsp *ext;
	struct sf_buf req;
	struct sf_buf rep;
	char *path;
	int flags = how->flags;
	int fd = -1;
	int ret;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	if (how->resolve != 0) {
		errno = ENOSYS;
		return -1;
	}
	path = sf_fname_path(talloc_tos(), handle, dirfsp, smb_fname);
	if (path == NULL) {
		return -1;
	}
	/* Samba must reopen by name, not through /proc/self/fd. */
	fsp->fsp_flags.have_proc_fds = false;

	ext = VFS_ADD_FSP_EXTENSION(handle, fsp, struct sf_fsp, NULL);
	if (ext == NULL) {
		TALLOC_FREE(path);
		errno = ENOMEM;
		return -1;
	}
	ZERO_STRUCTP(ext);

#ifdef O_PATH
	if (flags & O_PATH) {
		flags &= ~O_PATH;
		fsp->fsp_flags.is_pathref = true;
	}
#endif
	if (fsp->fsp_flags.is_pathref && !(flags & O_CREAT)) {
		/* Path-only open: check that it exists, keep its attributes. */
		if (sf_stat_path(handle, path, &ext->attr) != 0) {
			goto fail;
		}
		if ((flags & O_DIRECTORY) && !ext->attr.dir) {
			errno = ENOTDIR;
			goto fail;
		}
		ext->fake = true;
		fd = vfs_fake_fd();
		if (fd == -1) {
			goto fail;
		}
		TALLOC_FREE(path);
		return fd;
	}

	sf_forget_list(c);
	sf_req(&req, SF_OP_OPEN);
	sf_put_str(&req, path);
	sf_put_u32(&req, (uint32_t)flags);
	ret = sf_call(c, talloc_tos(), &req, &rep, &fd);
	TALLOC_FREE(req.data);
	if (ret != 0) {
		goto fail;
	}
	sf_get_attr(&rep, &ext->attr);
	ext->handle = sf_get_u64(&rep);
	ret = rep.bad ? -1 : 0;
	TALLOC_FREE(rep.data);
	if (ret != 0) {
		errno = EPROTO;
		goto fail;
	}
	if (ext->attr.dir) {
		if (fd != -1) {
			close(fd);
		}
		ext->fake = true;
		fd = vfs_fake_fd();
		if (fd == -1) {
			goto fail;
		}
	} else if (fd == -1) {
		errno = EPROTO;
		goto fail;
	}
	TALLOC_FREE(path);
	return fd;

fail:
	{
		int saved = errno;
		VFS_REMOVE_FSP_EXTENSION(handle, fsp);
		TALLOC_FREE(path);
		errno = saved;
		return -1;
	}
}

static int vfs_seafile_close(struct vfs_handle_struct *handle,
			     files_struct *fsp)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);
	int fd = fsp_get_pathref_fd(fsp);
	int ret = 0;
	int saved = 0;

	if (ext != NULL && !ext->fake && ext->handle != 0 && c != NULL) {
		struct sf_buf req;
		struct sf_buf rep;

		sf_forget_list(c);
		sf_req(&req, SF_OP_CLOSE);
		sf_put_u64(&req, ext->handle);
		sf_put_u8(&req, ext->written ? 1 : 0);
		sf_put_u64(&req, ext->mtime_set ? (uint64_t)ext->mtime : 0);
		ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
		saved = errno;
		TALLOC_FREE(req.data);
		TALLOC_FREE(rep.data);
		if (ret != 0) {
			DBG_ERR("close %s: %s\n", fsp_str_dbg(fsp),
				strerror(saved));
		}
	}
	VFS_REMOVE_FSP_EXTENSION(handle, fsp);
	if (fd != -1) {
		close(fd);
	}
	if (ret != 0) {
		errno = saved;
	}
	return ret;
}

static void sf_mark_written(struct vfs_handle_struct *handle,
			    files_struct *fsp)
{
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);
	if (ext != NULL) {
		ext->written = true;
	}
}

static ssize_t vfs_seafile_pwrite(struct vfs_handle_struct *handle,
				  files_struct *fsp, const void *data,
				  size_t n, off_t offset)
{
	sf_mark_written(handle, fsp);
	return SMB_VFS_NEXT_PWRITE(handle, fsp, data, n, offset);
}

struct sf_pwrite_state {
	ssize_t ret;
	struct vfs_aio_state vfs_aio_state;
};

static void sf_pwrite_done(struct tevent_req *subreq);

/* smbd calls the recv function of the module whose send it called, so
 * the async write needs its own request (as in vfs_time_audit). */
static struct tevent_req *vfs_seafile_pwrite_send(
	struct vfs_handle_struct *handle, TALLOC_CTX *mem_ctx,
	struct tevent_context *ev, struct files_struct *fsp, const void *data,
	size_t n, off_t offset)
{
	struct tevent_req *req;
	struct tevent_req *subreq;
	struct sf_pwrite_state *state;

	req = tevent_req_create(mem_ctx, &state, struct sf_pwrite_state);
	if (req == NULL) {
		return NULL;
	}
	sf_mark_written(handle, fsp);
	subreq = SMB_VFS_NEXT_PWRITE_SEND(state, ev, handle, fsp, data, n,
					  offset);
	if (tevent_req_nomem(subreq, req)) {
		return tevent_req_post(req, ev);
	}
	tevent_req_set_callback(subreq, sf_pwrite_done, req);
	return req;
}

static void sf_pwrite_done(struct tevent_req *subreq)
{
	struct tevent_req *req =
		tevent_req_callback_data(subreq, struct tevent_req);
	struct sf_pwrite_state *state =
		tevent_req_data(req, struct sf_pwrite_state);

	state->ret = SMB_VFS_PWRITE_RECV(subreq, &state->vfs_aio_state);
	TALLOC_FREE(subreq);
	tevent_req_done(req);
}

static ssize_t vfs_seafile_pwrite_recv(struct tevent_req *req,
				       struct vfs_aio_state *vfs_aio_state)
{
	struct sf_pwrite_state *state =
		tevent_req_data(req, struct sf_pwrite_state);

	if (tevent_req_is_unix_error(req, &vfs_aio_state->error)) {
		return -1;
	}
	*vfs_aio_state = state->vfs_aio_state;
	return state->ret;
}

static ssize_t vfs_seafile_recvfile(struct vfs_handle_struct *handle,
				    int fromfd, files_struct *tofsp,
				    off_t offset, size_t count)
{
	sf_mark_written(handle, tofsp);
	return SMB_VFS_NEXT_RECVFILE(handle, fromfd, tofsp, offset, count);
}

static int vfs_seafile_ftruncate(struct vfs_handle_struct *handle,
				 files_struct *fsp, off_t offset)
{
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);
	char *path;
	int ret;

	if (ext != NULL && !ext->fake) {
		ext->written = true;
		return SMB_VFS_NEXT_FTRUNCATE(handle, fsp, offset);
	}
	path = sf_fsp_path(talloc_tos(), handle, fsp);
	if (path == NULL) {
		return -1;
	}
	{
		struct sf_conn *c = sf_conn_of(handle);
		struct sf_buf req;
		struct sf_buf rep;

		if (c == NULL) {
			TALLOC_FREE(path);
			errno = EIO;
			return -1;
		}
		sf_forget_list(c);
		sf_req(&req, SF_OP_TRUNCATE);
		sf_put_str(&req, path);
		sf_put_u64(&req, (uint64_t)offset);
		ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
		TALLOC_FREE(req.data);
		TALLOC_FREE(rep.data);
	}
	TALLOC_FREE(path);
	return ret;
}

static int vfs_seafile_fallocate(struct vfs_handle_struct *handle,
				 files_struct *fsp, uint32_t mode,
				 off_t offset, off_t len)
{
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);

	if (ext == NULL || ext->fake) {
		errno = ENOTSUP;
		return -1;
	}
	ext->written = true;
	return SMB_VFS_NEXT_FALLOCATE(handle, fsp, mode, offset, len);
}

static int vfs_seafile_renameat(struct vfs_handle_struct *handle,
				files_struct *srcfsp,
				const struct smb_filename *smb_fname_src,
				files_struct *dstfsp,
				const struct smb_filename *smb_fname_dst)
{
	char *from = sf_fname_path(talloc_tos(), handle, srcfsp, smb_fname_src);
	char *to = sf_fname_path(talloc_tos(), handle, dstfsp, smb_fname_dst);
	int ret = -1;

	if (from != NULL && to != NULL) {
		ret = sf_simple(handle, SF_OP_RENAME, from, to);
	}
	TALLOC_FREE(from);
	TALLOC_FREE(to);
	return ret;
}

static int sf_stat_fname(struct vfs_handle_struct *handle,
			 struct smb_filename *smb_fname)
{
	struct sf_attr a;
	char *path = sf_fname_path(talloc_tos(), handle, NULL, smb_fname);
	int ret;

	if (path == NULL) {
		return -1;
	}
	ret = sf_stat_path(handle, path, &a);
	TALLOC_FREE(path);
	if (ret == 0) {
		sf_fill_stat(handle, &a, &smb_fname->st);
	}
	return ret;
}

static int vfs_seafile_stat(struct vfs_handle_struct *handle,
			    struct smb_filename *smb_fname)
{
	return sf_stat_fname(handle, smb_fname);
}

static int vfs_seafile_lstat(struct vfs_handle_struct *handle,
			     struct smb_filename *smb_fname)
{
	return sf_stat_fname(handle, smb_fname);
}

static int vfs_seafile_fstatat(struct vfs_handle_struct *handle,
			       const struct files_struct *dirfsp,
			       const struct smb_filename *smb_fname,
			       SMB_STRUCT_STAT *sbuf, int flags)
{
	struct sf_attr a;
	char *path = sf_fname_path(talloc_tos(), handle, dirfsp, smb_fname);
	int ret;

	if (path == NULL) {
		return -1;
	}
	ret = sf_stat_path(handle, path, &a);
	TALLOC_FREE(path);
	if (ret == 0) {
		sf_fill_stat(handle, &a, sbuf);
	}
	return ret;
}

static int vfs_seafile_fstat(struct vfs_handle_struct *handle,
			     files_struct *fsp, SMB_STRUCT_STAT *sbuf)
{
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);
	struct sf_attr a;
	struct stat st;
	char *path;
	int ret;

	if (ext != NULL && !ext->fake) {
		/* Open file: the size and data are in the descriptor. */
		if (fstat(fsp_get_pathref_fd(fsp), &st) != 0) {
			return -1;
		}
		a = ext->attr;
		a.size = st.st_size;
		if (ext->mtime_set) {
			a.mtime = ext->mtime;
		} else if (ext->written) {
			a.mtime = st.st_mtim.tv_sec;
		}
		sf_fill_stat(handle, &a, sbuf);
		/* Allocation size: what the client reserved (fallocate). */
		sbuf->st_ex_blocks = st.st_blocks;
		sbuf->st_ex_blksize = st.st_blksize;
		return 0;
	}
	path = sf_fsp_path(talloc_tos(), handle, fsp);
	if (path == NULL) {
		return -1;
	}
	ret = sf_stat_path(handle, path, &a);
	TALLOC_FREE(path);
	if (ret == 0) {
		if (ext != NULL) {
			ext->attr = a;
		}
		sf_fill_stat(handle, &a, sbuf);
	}
	return ret;
}

static int vfs_seafile_unlinkat(struct vfs_handle_struct *handle,
				struct files_struct *dirfsp,
				const struct smb_filename *smb_fname,
				int flags)
{
	char *path = sf_fname_path(talloc_tos(), handle, dirfsp, smb_fname);
	int ret;

	if (path == NULL) {
		return -1;
	}
	ret = sf_simple(handle,
			(flags & AT_REMOVEDIR) ? SF_OP_RMDIR : SF_OP_UNLINK,
			path, NULL);
	TALLOC_FREE(path);
	return ret;
}

/* Permission bits and owners come from the library permissions. */
static int vfs_seafile_fchmod(struct vfs_handle_struct *handle,
			      files_struct *fsp, mode_t mode)
{
	return 0;
}

static int vfs_seafile_fchown(struct vfs_handle_struct *handle,
			      files_struct *fsp, uid_t uid, gid_t gid)
{
	return 0;
}

static int vfs_seafile_lchown(struct vfs_handle_struct *handle,
			      const struct smb_filename *smb_fname, uid_t uid,
			      gid_t gid)
{
	return 0;
}

static int vfs_seafile_chdir(struct vfs_handle_struct *handle,
			     const struct smb_filename *smb_fname)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_attr a;
	char *rel;
	char *path;

	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	rel = sf_rel(talloc_tos(), handle, NULL, smb_fname->base_name);
	if (rel == NULL) {
		return -1;
	}
	path = sf_base_join(talloc_tos(), c, talloc_strdup(talloc_tos(), rel));
	if (path == NULL || sf_stat_path(handle, path, &a) != 0) {
		TALLOC_FREE(path);
		TALLOC_FREE(rel);
		return -1;
	}
	TALLOC_FREE(path);
	if (!a.dir) {
		TALLOC_FREE(rel);
		errno = ENOTDIR;
		return -1;
	}
	TALLOC_FREE(c->cwd);
	/* Keep it without the leading "/" ("" for the root). */
	c->cwd = talloc_strdup(c, rel + 1);
	TALLOC_FREE(rel);
	if (c->cwd == NULL) {
		errno = ENOMEM;
		return -1;
	}
	return 0;
}

static struct smb_filename *sf_share_fname(TALLOC_CTX *ctx,
					   struct vfs_handle_struct *handle,
					   const char *rel)
{
	const char *root = handle->conn->connectpath;
	char *full;
	struct smb_filename *out;

	if (rel[0] == '\0' || strcmp(rel, "/") == 0) {
		full = talloc_strdup(ctx, root);
	} else {
		full = talloc_asprintf(ctx, "%s%s%s", root,
				       rel[0] == '/' ? "" : "/", rel);
	}
	if (full == NULL) {
		errno = ENOMEM;
		return NULL;
	}
	out = synthetic_smb_fname(ctx, full, NULL, NULL, 0, 0);
	TALLOC_FREE(full);
	return out;
}

static struct smb_filename *vfs_seafile_getwd(struct vfs_handle_struct *handle,
					      TALLOC_CTX *ctx)
{
	struct sf_conn *c = sf_conn_of(handle);

	if (c == NULL) {
		errno = EIO;
		return NULL;
	}
	return sf_share_fname(ctx, handle, c->cwd);
}

static struct smb_filename *vfs_seafile_realpath(
	struct vfs_handle_struct *handle, TALLOC_CTX *ctx,
	const struct smb_filename *smb_fname)
{
	char *path = sf_rel(talloc_tos(), handle, NULL, smb_fname->base_name);
	struct smb_filename *out;

	if (path == NULL) {
		return NULL;
	}
	out = sf_share_fname(ctx, handle, path);
	TALLOC_FREE(path);
	return out;
}

static int vfs_seafile_fntimes(struct vfs_handle_struct *handle,
			       files_struct *fsp, struct smb_file_time *ft)
{
	struct sf_conn *c = sf_conn_of(handle);
	struct sf_fsp *ext = sf_fsp_of(handle, fsp);
	struct sf_buf req;
	struct sf_buf rep;
	char *path;
	int ret;

	if (is_omit_timespec(&ft->mtime)) {
		return 0;
	}
	if (ext != NULL && !ext->fake) {
		/* Applied when the file is closed, after its upload. */
		ext->mtime_set = true;
		ext->mtime = ft->mtime.tv_sec;
		return 0;
	}
	if (c == NULL) {
		errno = EIO;
		return -1;
	}
	path = sf_fsp_path(talloc_tos(), handle, fsp);
	if (path == NULL) {
		return -1;
	}
	sf_forget_list(c);
	sf_req(&req, SF_OP_UTIMES);
	sf_put_str(&req, path);
	sf_put_u64(&req, (uint64_t)ft->mtime.tv_sec);
	ret = sf_call(c, talloc_tos(), &req, &rep, NULL);
	TALLOC_FREE(req.data);
	TALLOC_FREE(rep.data);
	TALLOC_FREE(path);
	if (ret != 0 && errno == EACCES) {
		/* Read-only libraries: ignore, as chmod is ignored. */
		return 0;
	}
	return ret;
}

static int vfs_seafile_symlinkat(struct vfs_handle_struct *handle,
				 const struct smb_filename *link_contents,
				 struct files_struct *dirfsp,
				 const struct smb_filename *new_smb_fname)
{
	errno = EPERM;
	return -1;
}

static int vfs_seafile_readlinkat(struct vfs_handle_struct *handle,
				  const struct files_struct *dirfsp,
				  const struct smb_filename *smb_fname,
				  char *buf, size_t bufsiz)
{
	errno = EINVAL;
	return -1;
}

static int vfs_seafile_linkat(struct vfs_handle_struct *handle,
			      struct files_struct *srcfsp,
			      const struct smb_filename *old_smb_fname,
			      struct files_struct *dstfsp,
			      const struct smb_filename *new_smb_fname,
			      int flags)
{
	errno = EPERM;
	return -1;
}

static int vfs_seafile_mknodat(struct vfs_handle_struct *handle,
			       struct files_struct *dirfsp,
			       const struct smb_filename *smb_fname,
			       mode_t mode, SMB_DEV_T dev)
{
	errno = EPERM;
	return -1;
}

static int vfs_seafile_fchflags(struct vfs_handle_struct *handle,
				struct files_struct *fsp, unsigned int flags)
{
	errno = ENOSYS;
	return -1;
}

static const char *vfs_seafile_connectpath(
	struct vfs_handle_struct *handle, const struct files_struct *dirfsp,
	const struct smb_filename *smb_fname)
{
	return handle->conn->connectpath;
}

static NTSTATUS vfs_seafile_create_dfs_pathat(
	struct vfs_handle_struct *handle, struct files_struct *dirfsp,
	const struct smb_filename *smb_fname, const struct referral *reflist,
	size_t referral_count)
{
	return NT_STATUS_NOT_SUPPORTED;
}

static NTSTATUS vfs_seafile_read_dfs_pathat(
	struct vfs_handle_struct *handle, TALLOC_CTX *mem_ctx,
	struct files_struct *dirfsp, struct smb_filename *smb_fname,
	struct referral **ppreflist, size_t *preferral_count)
{
	return NT_STATUS_OBJECT_TYPE_MISMATCH;
}

/* Byte range and share mode locks: only Samba's own (no kernel locks). */
static bool vfs_seafile_lock(struct vfs_handle_struct *handle,
			     files_struct *fsp, int op, off_t offset,
			     off_t count, int type)
{
	return true;
}

static bool vfs_seafile_getlock(struct vfs_handle_struct *handle,
				files_struct *fsp, off_t *poffset,
				off_t *pcount, int *ptype, pid_t *ppid)
{
	errno = 0;
	return false;
}

static int vfs_seafile_filesystem_sharemode(struct vfs_handle_struct *handle,
					    files_struct *fsp,
					    uint32_t share_access,
					    uint32_t access_mask)
{
	return 0;
}

static int vfs_seafile_linux_setlease(struct vfs_handle_struct *handle,
				      files_struct *fsp, int leasetype)
{
	errno = ENOSYS;
	return -1;
}

/* No extended attributes. */
static ssize_t vfs_seafile_fgetxattr(struct vfs_handle_struct *handle,
				     files_struct *fsp, const char *name,
				     void *value, size_t size)
{
	errno = ENOTSUP;
	return -1;
}

static ssize_t vfs_seafile_flistxattr(struct vfs_handle_struct *handle,
				      files_struct *fsp, char *list,
				      size_t size)
{
	return 0;
}

static int vfs_seafile_fremovexattr(struct vfs_handle_struct *handle,
				    files_struct *fsp, const char *name)
{
	errno = ENOTSUP;
	return -1;
}

static int vfs_seafile_fsetxattr(struct vfs_handle_struct *handle,
				 files_struct *fsp, const char *name,
				 const void *value, size_t size, int flags)
{
	errno = ENOTSUP;
	return -1;
}

static struct vfs_fn_pointers vfs_seafile_fns = {
	/* Disk operations */
	.connect_fn = vfs_seafile_connect,
	.disconnect_fn = vfs_seafile_disconnect,
	.disk_free_fn = vfs_seafile_disk_free,
	.get_quota_fn = vfs_seafile_get_quota,
	.set_quota_fn = vfs_seafile_set_quota,
	.statvfs_fn = vfs_seafile_statvfs,
	.fs_capabilities_fn = vfs_seafile_fs_capabilities,
	.create_dfs_pathat_fn = vfs_seafile_create_dfs_pathat,
	.read_dfs_pathat_fn = vfs_seafile_read_dfs_pathat,

	/* Directory operations */
	.fdopendir_fn = vfs_seafile_fdopendir,
	.readdir_fn = vfs_seafile_readdir,
	.rewind_dir_fn = vfs_seafile_rewinddir,
	.mkdirat_fn = vfs_seafile_mkdirat,
	.closedir_fn = vfs_seafile_closedir,

	/* File operations: data goes through the passed descriptor and the
	 * default functions; these only track writes. */
	.openat_fn = vfs_seafile_openat,
	.close_fn = vfs_seafile_close,
	.pwrite_fn = vfs_seafile_pwrite,
	.pwrite_send_fn = vfs_seafile_pwrite_send,
	.pwrite_recv_fn = vfs_seafile_pwrite_recv,
	.recvfile_fn = vfs_seafile_recvfile,
	.renameat_fn = vfs_seafile_renameat,
	.stat_fn = vfs_seafile_stat,
	.fstat_fn = vfs_seafile_fstat,
	.lstat_fn = vfs_seafile_lstat,
	.fstatat_fn = vfs_seafile_fstatat,
	.unlinkat_fn = vfs_seafile_unlinkat,
	.fchmod_fn = vfs_seafile_fchmod,
	.fchown_fn = vfs_seafile_fchown,
	.lchown_fn = vfs_seafile_lchown,
	.chdir_fn = vfs_seafile_chdir,
	.getwd_fn = vfs_seafile_getwd,
	.fntimes_fn = vfs_seafile_fntimes,
	.ftruncate_fn = vfs_seafile_ftruncate,
	.fallocate_fn = vfs_seafile_fallocate,
	.lock_fn = vfs_seafile_lock,
	.filesystem_sharemode_fn = vfs_seafile_filesystem_sharemode,
	.linux_setlease_fn = vfs_seafile_linux_setlease,
	.getlock_fn = vfs_seafile_getlock,
	.symlinkat_fn = vfs_seafile_symlinkat,
	.readlinkat_fn = vfs_seafile_readlinkat,
	.linkat_fn = vfs_seafile_linkat,
	.mknodat_fn = vfs_seafile_mknodat,
	.realpath_fn = vfs_seafile_realpath,
	.fchflags_fn = vfs_seafile_fchflags,
	.connectpath_fn = vfs_seafile_connectpath,

	/* POSIX ACLs: none; Samba builds ACLs from the mode bits. */
	.sys_acl_get_fd_fn = vfs_not_implemented_sys_acl_get_fd,
	.sys_acl_blob_get_fd_fn = vfs_not_implemented_sys_acl_blob_get_fd,
	.sys_acl_set_fd_fn = vfs_not_implemented_sys_acl_set_fd,
	.sys_acl_delete_def_fd_fn = vfs_not_implemented_sys_acl_delete_def_fd,

	/* Extended attributes: none. */
	.getxattrat_send_fn = vfs_not_implemented_getxattrat_send,
	.getxattrat_recv_fn = vfs_not_implemented_getxattrat_recv,
	.fgetxattr_fn = vfs_seafile_fgetxattr,
	.flistxattr_fn = vfs_seafile_flistxattr,
	.fremovexattr_fn = vfs_seafile_fremovexattr,
	.fsetxattr_fn = vfs_seafile_fsetxattr,
};

static_decl_vfs;
NTSTATUS vfs_seafile_init(TALLOC_CTX *ctx)
{
	return smb_register_vfs(SMB_VFS_INTERFACE_VERSION, SF_MODULE,
				&vfs_seafile_fns);
}
