use std::ffi::{CStr, OsStr};
use std::mem::{MaybeUninit, size_of};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

// Layouts from Darwin's <sys/proc_info.h>, not exported by libc.
const PROC_PIDFDPIPEINFO: i32 = 6;
const PROX_FDTYPE_PIPE: u32 = 6;
const FREAD: u32 = 1;

#[repr(C)]
struct PipeFdInfo {
    open_flags: u32,
    status: u32,
    offset: i64,
    fd_type: i32,
    guard_flags: u32,
    stat: libc::vinfo_stat,
    handle: u64,
    peer: u64,
    pipe_status: i32,
    reserved: i32,
}

fn pipe_info(pid: i32, fd: i32) -> Option<PipeFdInfo> {
    let mut info = MaybeUninit::<PipeFdInfo>::uninit();
    let bytes = size_of::<PipeFdInfo>() as i32;
    // The kernel writes at most bytes. Only read the struct on a complete result.
    let count = unsafe {
        libc::proc_pidfdinfo(pid, fd, PROC_PIDFDPIPEINFO, info.as_mut_ptr().cast(), bytes)
    };
    (count == bytes).then(|| unsafe { info.assume_init() })
}

fn process(pid: i32) -> Option<libc::proc_bsdinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let bytes = size_of::<libc::proc_bsdinfo>() as i32;
    // The kernel writes at most bytes. Only read the struct on a complete result.
    let count = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            bytes,
        )
    };
    (count == bytes).then(|| unsafe { info.assume_init() })
}

pub(super) fn parent_executable() -> Option<PathBuf> {
    let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // proc_pidpath writes at most the supplied number of bytes.
    if unsafe { libc::proc_pidpath(libc::getppid(), path.as_mut_ptr().cast(), path.len() as u32) }
        <= 0
    {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

fn process_name(info: &libc::proc_bsdinfo) -> &[u8] {
    // The array is valid for this lifetime. Stop at NUL even if the kernel filled the buffer.
    let bytes =
        unsafe { std::slice::from_raw_parts(info.pbi_comm.as_ptr().cast(), info.pbi_comm.len()) };
    bytes.split(|&byte| byte == 0).next().unwrap_or_default()
}

/// The kernel identifies each pipe endpoint. The harness must hold the matching read end.
pub(super) fn stdout_pipe() -> Option<bool> {
    let own = pipe_info(std::process::id() as i32, 1)?;
    if own.handle == 0 || own.peer == 0 {
        return Some(false);
    }
    let mut parent = unsafe { libc::getppid() };
    while parent > 1 {
        let Some(info) = process(parent) else {
            break;
        };
        let shell = super::SHELLS
            .iter()
            .any(|name| name.as_bytes() == process_name(&info));
        if pipe_info(parent, 1).is_some_and(|pipe| pipe.handle == own.handle) {
            parent = info.pbi_ppid as i32;
            continue;
        }
        if shell {
            return Some(false);
        }
        return Some(holds_read_end(parent, &info, own.peer));
    }
    Some(false)
}

fn holds_read_end(pid: i32, info: &libc::proc_bsdinfo, peer: u64) -> bool {
    let mut fds =
        vec![MaybeUninit::<libc::proc_fdinfo>::uninit(); (info.pbi_nfiles as usize + 8).min(4096)];
    let bytes = (size_of::<libc::proc_fdinfo>() * fds.len()) as i32;
    // The kernel writes whole entries and returns their byte length.
    let count = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            bytes,
        )
    };
    let entries = count.max(0) as usize / size_of::<libc::proc_fdinfo>();
    fds.into_iter().take(entries).any(|fd| {
        let fd = unsafe { fd.assume_init() };
        fd.proc_fdtype == PROX_FDTYPE_PIPE
            && pipe_info(pid, fd.proc_fd)
                .is_some_and(|pipe| pipe.handle == peer && pipe.open_flags & FREAD != 0)
    })
}

pub(super) fn stdout_file() -> Option<PathBuf> {
    let mut path = [0; libc::MAXPATHLEN as usize];
    // F_GETPATH takes a writable MAXPATHLEN buffer and writes a NUL-terminated path.
    if unsafe { libc::fcntl(1, libc::F_GETPATH, path.as_mut_ptr()) } != 0 {
        return None;
    }
    let path = CStr::from_bytes_until_nul(&path).ok()?;
    Some(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}
