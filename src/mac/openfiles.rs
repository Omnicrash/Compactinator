//! Which files some app has open right now. macOS lets a file be replaced while an app holds it,
//! and the app then fails on its next write (a live database reports "readonly"), so passes leave
//! open files alone. Run as admin, this sees every app.

use std::collections::HashSet;
use std::ffi::CStr;
use std::path::PathBuf;

/// `struct proc_fileinfo` and `struct vnode_fdinfowithpath` from <sys/proc_info.h>.
#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

const PROC_PIDFDVNODEPATHINFO: i32 = 2;

pub fn open_files() -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    unsafe {
        let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if n <= 0 {
            return out;
        }
        let mut pids = vec![0i32; n as usize + 64];
        let n = libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as i32);
        for &pid in &pids[..n.max(0) as usize] {
            let size = libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0);
            if size <= 0 {
                continue;
            }
            let count = size as usize / std::mem::size_of::<libc::proc_fdinfo>();
            let mut fds: Vec<libc::proc_fdinfo> = vec![std::mem::zeroed(); count + 16];
            let got = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (fds.len() * std::mem::size_of::<libc::proc_fdinfo>()) as i32,
            );
            let got = got.max(0) as usize / std::mem::size_of::<libc::proc_fdinfo>();
            for fd in &fds[..got] {
                if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                    continue;
                }
                let mut info: VnodeFdInfoWithPath = std::mem::zeroed();
                let r = libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&mut info as *mut VnodeFdInfoWithPath).cast(),
                    std::mem::size_of::<VnodeFdInfoWithPath>() as i32,
                );
                if r > 0 {
                    let p = CStr::from_ptr(info.pvip.vip_path.as_ptr().cast());
                    out.insert(PathBuf::from(p.to_string_lossy().into_owned()));
                }
            }
        }
    }
    out
}
