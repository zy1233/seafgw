# SPDX-License-Identifier: AGPL-3.0-or-later
# POSIX checks for a seafgw mount: python3 -I posix_check.py <directory in a library>
import os, errno, sys
base = sys.argv[1]
os.chdir(base)
res = []
def chk(name, fn, exp):
    try:
        fn(); got = 0
    except OSError as e:
        got = errno.errorcode[e.errno]
    ok = (got == exp) if not isinstance(exp, tuple) else got in exp
    res.append(ok)
    print(("ok  " if ok else "BAD ") + f"{name}: expected {exp}, got {got}")
def w(p, data=b"x"):
    with open(p, "wb") as f: f.write(data)
import shutil
for p in ("t",):
    if os.path.exists(p): shutil.rmtree(p)
os.mkdir("t"); os.chdir("t")
w("a", b"aaa"); w("b", b"bb")
chk("rename file over file", lambda: os.rename("a", "b"), 0)
chk("old name gone", lambda: os.stat("a"), "ENOENT")
chk("content moved", lambda: (open("b","rb").read()==b"aaa") or (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
os.mkdir("d1"); os.mkdir("d2"); w("d1/f")
chk("rename dir over empty dir", lambda: os.rename("d1", "d2"), 0)
chk("d2/f exists", lambda: os.stat("d2/f"), 0)
os.mkdir("d3"); w("d3/g")
chk("rename dir over non-empty dir", lambda: os.rename("d2", "d3"), ("ENOTEMPTY","EEXIST"))
chk("rename file over dir", lambda: os.rename("b", "d3"), "EISDIR")
chk("rename dir over file", lambda: os.rename("d3", "b"), "ENOTDIR")
chk("rename dir into own subdir", lambda: os.rename("d2", "d2/sub"), "EINVAL")
chk("O_EXCL on existing", lambda: os.open("b", os.O_CREAT|os.O_EXCL|os.O_WRONLY), "EEXIST")
chk("rmdir non-empty", lambda: os.rmdir("d3"), ("ENOTEMPTY","EEXIST"))
chk("unlink dir", lambda: os.unlink("d3"), ("EISDIR","EPERM"))
chk("rmdir file", lambda: os.rmdir("b"), "ENOTDIR")
chk("mkdir existing", lambda: os.mkdir("d3"), "EEXIST")
chk("open missing", lambda: os.open("nope", os.O_RDONLY), "ENOENT")
chk("open file as dir", lambda: os.listdir("b"), "ENOTDIR")
chk("create under file", lambda: os.open("b/x", os.O_CREAT|os.O_WRONLY), "ENOTDIR")
chk("truncate grow", lambda: os.truncate("b", 10000), 0)
chk("size after grow", lambda: None if os.stat("b").st_size == 10000 else (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
fd = os.open("b", os.O_RDWR)
chk("ftruncate shrink", lambda: os.ftruncate(fd, 2), 0)
chk("fstat after shrink", lambda: None if os.fstat(fd).st_size == 2 else (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
os.close(fd)
chk("read after shrink", lambda: None if open("b","rb").read()==b"aa" else (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
chk("hard link", lambda: os.link("b", "b2"), ("EPERM","ENOTSUP","EOPNOTSUPP","ENOSYS"))
chk("symlink", lambda: os.symlink("b", "s"), ("EPERM","ENOTSUP","EOPNOTSUPP","ENOSYS"))
chk("mkfifo", lambda: os.mkfifo("p"), ("EPERM","ENOTSUP","EOPNOTSUPP","ENOSYS"))
# open file, unlink, keep reading
w("u", b"keep")
fd = os.open("u", os.O_RDONLY); os.unlink("u")
chk("read after unlink", lambda: None if os.read(fd, 10)==b"keep" else (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
os.close(fd)
chk("unlinked gone", lambda: os.stat("u"), "ENOENT")
# rename open file then write via old fd
fd = os.open("c", os.O_CREAT|os.O_WRONLY); os.write(fd, b"12"); os.rename("c", "c2"); os.write(fd, b"34"); os.close(fd)
chk("write through fd after rename", lambda: None if open("c2","rb").read()==b"1234" else (_ for _ in ()).throw(OSError(errno.EIO,"")), 0)
chk("long name 255", lambda: w("x"*255), 0)
chk("name 256", lambda: w("y"*256), "ENAMETOOLONG")
os.chdir(".."); 
print(f"{sum(res)}/{len(res)} ok")
