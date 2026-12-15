//! Directory listing. On macOS this uses getattrlistbulk(2): one syscall
//! returns names, types, entry counts and sizes for many entries at once, so
//! there is no per-file lstat. Elsewhere it falls back to readdir + fstatat.

use std::ffi::{CStr, CString};
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind { File, Dir, Other }

pub struct Entry<'a> {
    pub name: &'a CStr,
    pub kind: Kind,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u32,
    pub size: u64, // allocated bytes (or apparent bytes when apparent=true)
    /// Modification time in Unix seconds.
    pub mtime: u64,
    pub mtime_ns: u64,
    /// Number of entries inside a directory (excluding . and ..), when known.
    pub dir_entries: Option<u32>,
    /// Identifies the data this file shares with its full clones (APFS
    /// `clonefile`, `cp -c`). Only meaningful when `clone_refs > 1` or
    /// `shares_all_blocks` is true.
    pub clone_id: u64,
    /// How many files share all of this file's blocks, this one included.
    /// Populated directly when `eager_clones` is true; otherwise 1 until
    /// looked up via [`clone_refcnt`] when `shares_all_blocks` is true.
    pub clone_refs: u32,
    /// True when APFS reports `EF_SHARES_ALL_BLOCKS` (full clone with other
    /// copies on the volume), used to lazily resolve `clone_refs` once per
    /// unique `(dev, clone_id)`.
    pub shares_all_blocks: bool,
}

/// Returns `(total_bytes, available_bytes)` for the filesystem containing `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut sv) } != 0 {
        return None;
    }
    let frsize = sv.f_frsize as u64;
    let total = (sv.f_blocks as u64).saturating_mul(frsize);
    let avail = (sv.f_bavail as u64).saturating_mul(frsize);
    Some((total, avail))
}

/// Open `name` relative to the directory fd `parent` (or an absolute/relative
/// path when parent is AT_FDCWD), refusing to follow a symlink.
pub fn open_dir(parent: RawFd, name: &CStr) -> Option<RawFd> {
    let fd = unsafe {
        libc::openat(parent, name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    (fd >= 0).then_some(fd)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::ptr::read_unaligned as rd;
    use std::sync::atomic::{AtomicBool, Ordering};

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const CMN_NAME: u32 = 0x0000_0001;
    const CMN_DEVID: u32 = 0x0000_0002;
    const CMN_OBJTYPE: u32 = 0x0000_0008;
    const CMN_MODTIME: u32 = 0x0000_0400;
    const CMN_FILEID: u32 = 0x0200_0000;
    const CMN_ERROR: u32 = 0x2000_0000;
    const CMN_RETURNED: u32 = 0x8000_0000;
    const DIR_ENTRYCOUNT: u32 = 0x0000_0002;
    const DIR_ALLOCSIZE: u32 = 0x0000_0008;
    const FILE_LINKCOUNT: u32 = 0x0000_0001;
    const FILE_TOTALSIZE: u32 = 0x0000_0002;
    const FILE_ALLOCSIZE: u32 = 0x0000_0004;
    // Extended common attributes: passed in `forkattr` with FSOPT_ATTR_CMN_EXTENDED.
    const CMNEXT_CLONEID: u32 = 0x0000_0100;
    const CMNEXT_EXT_FLAGS: u32 = 0x0000_0200;
    const CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;
    const EF_SHARES_ALL_BLOCKS: u64 = 0x0000_0040;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
    const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x0000_0020;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16, reserved: u16,
        commonattr: u32, volattr: u32, dirattr: u32, fileattr: u32, forkattr: u32,
    }

    /// Set once the kernel itself rejects the clone attributes with ERANGE/EINVAL
    /// (a macOS too old to know them), so later listings skip them.
    static NO_CLONE_ATTRS: AtomicBool = AtomicBool::new(false);

    /// Fetch `ATTR_CMNEXT_CLONE_REFCNT` for a single entry relative to `dir_fd`
    /// (or `AT_FDCWD` for a full path). Called lazily at most once per unique
    /// `(dev, clone_id)` when `EF_SHARES_ALL_BLOCKS` is set.
    pub fn clone_refcnt(dir_fd: RawFd, name: &CStr) -> u32 {
        if NO_CLONE_ATTRS.load(Ordering::Relaxed) {
            return 1;
        }
        let al = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT, reserved: 0,
            commonattr: CMN_RETURNED,
            volattr: 0, dirattr: 0, fileattr: 0,
            forkattr: CMNEXT_CLONE_REFCNT,
        };
        let mut buf = [0u8; 32];
        let r = unsafe {
            libc::getattrlistat(
                dir_fd,
                name.as_ptr(),
                &al as *const _ as *mut libc::c_void,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if r != 0 {
            if let Some(libc::ERANGE | libc::EINVAL) = std::io::Error::last_os_error().raw_os_error() {
                NO_CLONE_ATTRS.store(true, Ordering::Relaxed);
            }
            return 1;
        }
        unsafe {
            let p = buf.as_ptr();
            let r_ext = rd(p.add(4 + 16) as *const u32);
            if r_ext & CMNEXT_CLONE_REFCNT != 0 {
                rd(p.add(4 + 20) as *const u32).max(1)
            } else {
                1
            }
        }
    }

    thread_local! {
        static BUF: std::cell::RefCell<Vec<u8>> = std::cell::RefCell::new(vec![0u8; 256 * 1024]);
    }

    /// Calls `f` for every entry in the directory open at `fd`.
    /// When `expected` is `Some(k)`, skips the trailing EOF syscall once all `k`
    /// entries have been read comfortably within the buffer.
    /// When `eager_clones` is false (the default), asks for `CMNEXT_CLONEID |
    /// CMNEXT_EXT_FLAGS` so non-cloned files avoid the expensive per-file
    /// `CMNEXT_CLONE_REFCNT` lookup; when `eager_clones` is true (dense unique
    /// clone subtrees), requests `CMNEXT_CLONE_REFCNT` directly in bulk.
    /// Returns false if the listing failed.
    pub fn list(
        fd: RawFd,
        apparent: bool,
        eager_clones: bool,
        expected: Option<u32>,
        mut f: impl FnMut(Entry<'_>),
    ) -> bool {
        // Clones only matter for space on disk, so apparent sizes skip them.
        // Volumes that don't track clones (HFS+, NFS, ...) just leave the
        // extended attributes out of what they return.
        let mut clones = !apparent && !NO_CLONE_ATTRS.load(Ordering::Relaxed);
        let mut al = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT, reserved: 0,
            commonattr: CMN_RETURNED | CMN_ERROR | CMN_NAME | CMN_DEVID | CMN_OBJTYPE | CMN_MODTIME | CMN_FILEID,
            volattr: 0,
            dirattr: DIR_ENTRYCOUNT | if apparent { 0 } else { DIR_ALLOCSIZE },
            fileattr: FILE_LINKCOUNT | if apparent { FILE_TOTALSIZE } else { FILE_ALLOCSIZE },
            forkattr: if !clones {
                0
            } else if eager_clones {
                CMNEXT_CLONEID | CMNEXT_CLONE_REFCNT
            } else {
                CMNEXT_CLONEID | CMNEXT_EXT_FLAGS
            },
        };
        BUF.with(|b| {
            let mut buf = b.borrow_mut();
            let buf_len = buf.len();
            let mut seen: u32 = 0;
            let mut retry_errno: Option<i32> = None;
            loop {
                let n = unsafe {
                    libc::getattrlistbulk(fd, &al as *const _ as *mut libc::c_void,
                        buf.as_mut_ptr() as *mut libc::c_void, buf_len,
                        if clones { FSOPT_ATTR_CMN_EXTENDED } else { 0 })
                };
                if n < 0 && clones && seen == 0 {
                    // The clone attributes may be what failed (e.g. an older
                    // kernel answering ERANGE/EINVAL, or a virtual/FUSE mount
                    // answering ENOTSUP). Retry this directory once without them.
                    retry_errno = std::io::Error::last_os_error().raw_os_error();
                    clones = false;
                    al.forkattr = 0;
                    continue;
                }
                if n < 0 { return false; }
                if let Some(err) = retry_errno.take() {
                    // Only disable process-wide if the kernel itself doesn't
                    // recognize the attribute bits; a per-mount ENOTSUP shouldn't
                    // disable clone tracking on APFS volumes during `--cross`.
                    if matches!(err, libc::ERANGE | libc::EINVAL) {
                        NO_CLONE_ATTRS.store(true, Ordering::Relaxed);
                    }
                }
                if n == 0 { return true; }
                let base = buf.as_ptr();
                let mut p = base;
                for _ in 0..n {
                    unsafe {
                        let entry_len = rd(p as *const u32) as usize;
                        let mut q = p.add(4);
                        // returned attribute_set_t
                        let r_cmn = rd(q as *const u32);
                        let r_dir = rd(q.add(8) as *const u32);
                        let r_file = rd(q.add(12) as *const u32);
                        let r_ext = rd(q.add(16) as *const u32);
                        q = q.add(20);
                        let mut err = 0u32;
                        if r_cmn & CMN_ERROR != 0 { err = rd(q as *const u32); q = q.add(4); }
                        let mut name = CStr::from_bytes_with_nul_unchecked(b"\0");
                        if r_cmn & CMN_NAME != 0 {
                            let off = rd(q as *const i32) as isize;
                            name = CStr::from_ptr(q.offset(off) as *const libc::c_char);
                            q = q.add(8);
                        }
                        let mut dev = 0u64;
                        if r_cmn & CMN_DEVID != 0 { dev = rd(q as *const i32) as u32 as u64; q = q.add(4); }
                        let mut objtype = 0u32;
                        if r_cmn & CMN_OBJTYPE != 0 { objtype = rd(q as *const u32); q = q.add(4); }
                        let mut mtime = 0u64;
                        let mut nanos = 0;
                        if r_cmn & CMN_MODTIME != 0 {
                            let ts = rd(q as *const libc::timespec);
                            mtime = ts.tv_sec.max(0) as u64;
                            nanos = ts.tv_nsec as u64;
                            q = q.add(std::mem::size_of::<libc::timespec>());
                        }
                        let mut ino = 0u64;
                        if r_cmn & CMN_FILEID != 0 { ino = rd(q as *const u64); q = q.add(8); }
                        let mut e = Entry {
                            name, dev, ino, nlink: 1, size: 0, mtime, dir_entries: None,
                            mtime_ns: mtime.saturating_mul(1_000_000_000).saturating_add(nanos),
                            clone_id: 0, clone_refs: 1, shares_all_blocks: false,
                            kind: match objtype { VREG => Kind::File, VDIR => Kind::Dir, _ => Kind::Other },
                        };
                        if r_dir & DIR_ENTRYCOUNT != 0 { e.dir_entries = Some(rd(q as *const u32)); q = q.add(4); }
                        if r_dir & DIR_ALLOCSIZE != 0 { e.size = rd(q as *const u64); q = q.add(8); }
                        if r_file & FILE_LINKCOUNT != 0 { e.nlink = rd(q as *const u32); q = q.add(4); }
                        if r_file & FILE_TOTALSIZE != 0 { e.size = rd(q as *const u64); q = q.add(8); }
                        if r_file & FILE_ALLOCSIZE != 0 { e.size = rd(q as *const u64); q = q.add(8); }
                        // Extended common attributes follow the dir/file ones.
                        if r_ext & CMNEXT_CLONEID != 0 { e.clone_id = rd(q as *const u64); q = q.add(8); }
                        if r_ext & CMNEXT_EXT_FLAGS != 0 {
                            e.shares_all_blocks = (rd(q as *const u64) & EF_SHARES_ALL_BLOCKS) != 0;
                            q = q.add(8);
                        }
                        if r_ext & CMNEXT_CLONE_REFCNT != 0 { e.clone_refs = rd(q as *const u32).max(1); }
                        if err == 0 && !e.name.to_bytes().is_empty() { f(e); }
                        p = p.add(entry_len);
                    }
                }
                seen = seen.saturating_add(n as u32);
                let used = unsafe { p.offset_from(base) as usize };
                if let Some(exp) = expected {
                    if seen >= exp && used < buf_len / 2 {
                        return true;
                    }
                }
            }
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;

    pub fn clone_refcnt(_dir_fd: RawFd, _name: &CStr) -> u32 { 1 }

    pub fn list(
        fd: RawFd,
        apparent: bool,
        _eager_clones: bool,
        _expected: Option<u32>,
        mut f: impl FnMut(Entry<'_>),
    ) -> bool {
        // Read entries via /proc-free fdopendir on a dup so the caller keeps fd.
        let dfd = unsafe { libc::dup(fd) };
        if dfd < 0 { return false; }
        let dir = unsafe { libc::fdopendir(dfd) };
        if dir.is_null() { unsafe { libc::close(dfd) }; return false; }
        loop {
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() { break; }
            let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let b = name.to_bytes();
            if b == b"." || b == b".." { continue; }
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 { continue; }
            let fmt = st.st_mode & libc::S_IFMT;
            f(Entry {
                name,
                kind: if fmt == libc::S_IFDIR { Kind::Dir } else if fmt == libc::S_IFREG { Kind::File } else { Kind::Other },
                dev: st.st_dev as u64, ino: st.st_ino as u64, nlink: st.st_nlink as u32,
                size: if apparent { st.st_size as u64 } else { st.st_blocks as u64 * 512 },
                mtime: st.st_mtime.max(0) as u64,
                mtime_ns: (st.st_mtime.max(0) as u64).saturating_mul(1_000_000_000)
                    .saturating_add(st.st_mtime_nsec as u64),
                dir_entries: None,
                clone_id: 0, clone_refs: 1, shares_all_blocks: false,
            });
        }
        unsafe { libc::closedir(dir) };
        true
    }
}

pub use imp::{clone_refcnt, list};
