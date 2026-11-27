//! Moves the protocol off file descriptor 1 so plug-ins that `printf` can't corrupt it: the
//! original stdout is duplicated for the protocol, then stdout (the OS handle and the C
//! runtime's descriptor) is pointed at stderr.

#![allow(unsafe_code)]

use std::fs::File;
use std::io::{BufReader, BufWriter, Stdin};

pub fn protocol_streams() -> Result<(BufReader<Stdin>, BufWriter<File>), String> {
    let out = take_stdout()?;
    Ok((BufReader::with_capacity(1 << 20, std::io::stdin()), BufWriter::with_capacity(1 << 20, out)))
}

#[cfg(windows)]
fn take_stdout() -> Result<File, String> {
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    unsafe extern "C" {
        fn _dup2(from: std::ffi::c_int, to: std::ffi::c_int) -> std::ffi::c_int;
    }
    // SAFETY: Win32 calls with handles of this process and valid out-pointers; the duplicated
    // handle is owned by the returned `File` alone.
    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        if stdout.is_null() || stdout == INVALID_HANDLE_VALUE {
            return Err("no stdout".into());
        }
        let mut proto: HANDLE = std::ptr::null_mut();
        let me = GetCurrentProcess();
        if DuplicateHandle(me, stdout, me, &mut proto, 0, 0, DUPLICATE_SAME_ACCESS) == 0 {
            return Err(format!("DuplicateHandle: {}", std::io::Error::last_os_error()));
        }
        let stderr = GetStdHandle(STD_ERROR_HANDLE);
        SetStdHandle(STD_OUTPUT_HANDLE, stderr);
        // The shared C runtime's descriptor 1, which plug-ins built with /MD print through.
        _dup2(2, 1);
        Ok(File::from_raw_handle(proto as RawHandle))
    }
}

#[cfg(unix)]
fn take_stdout() -> Result<File, String> {
    use std::os::fd::FromRawFd;
    // SAFETY: plain descriptor calls; the duplicate is owned by the returned `File` alone.
    unsafe {
        let proto = libc::dup(1);
        if proto < 0 {
            return Err(format!("dup: {}", std::io::Error::last_os_error()));
        }
        libc::dup2(2, 1);
        Ok(File::from_raw_fd(proto))
    }
}

/// Exits without running plug-ins' process-exit code: some hang or crash in their DLL
/// detach / `atexit` handlers, and FilmCraft has its answers already.
pub fn fast_exit(code: i32) -> ! {
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        // SAFETY: terminating our own process; nothing runs after this.
        unsafe { TerminateProcess(GetCurrentProcess(), code as u32) };
    }
    #[cfg(unix)]
    {
        // SAFETY: `_exit` skips atexit handlers, which is the point.
        unsafe { libc::_exit(code) };
    }
    #[allow(unreachable_code)]
    std::process::exit(code)
}

/// Ties the processes this one starts (and theirs) to its life: when it ends, however it ends,
/// they end too. On Windows this process joins a new job object that kills its members when its
/// last handle closes (processes that ask to break away may); elsewhere children call
/// [`die_with_parent`] themselves.
#[cfg(windows)]
pub fn contain_children() -> Result<(), String> {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: Win32 calls with a job handle created here and a zero-initialised plain-data limit
    // structure of the size passed. The job handle is never closed: it lives as long as this
    // process, which is what ends the job.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return Err(format!("CreateJobObject: {}", std::io::Error::last_os_error()));
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        let size = u32::try_from(std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>()).unwrap_or(0);
        if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const info).cast(), size) == 0 {
            return Err(format!("SetInformationJobObject: {}", std::io::Error::last_os_error()));
        }
        if AssignProcessToJobObject(job, GetCurrentProcess()) == 0 {
            return Err(format!("AssignProcessToJobObject: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn contain_children() -> Result<(), String> {
    Ok(())
}

/// Ends this process when the process that started it ends (Linux; elsewhere a child notices
/// its closed stdin instead, unless a plug-in hangs it).
pub fn die_with_parent() {
    #[cfg(target_os = "linux")]
    // SAFETY: `prctl(PR_SET_PDEATHSIG, SIGKILL)` takes plain integers.
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }
}

/// The file name of the program that started this process (`effectcraft-cli.exe`), when the
/// system says (Windows, Linux).
#[cfg(windows)]
pub fn parent_program() -> Option<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
    let me = std::process::id();
    // SAFETY: a process snapshot is walked with an entry whose `dwSize` is set, as the API asks;
    // the handle is closed on every path.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return None;
        }
        let mut e = PROCESSENTRY32W { dwSize: u32::try_from(std::mem::size_of::<PROCESSENTRY32W>()).unwrap_or(0), ..Default::default() };
        let mut entries = Vec::new();
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            entries.push((e.th32ProcessID, e.th32ParentProcessID, String::from_utf16_lossy(&e.szExeFile[..n])));
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
        let parent = entries.iter().find(|(pid, _, _)| *pid == me)?.1;
        entries.into_iter().find(|(pid, _, _)| *pid == parent).map(|(_, _, name)| name)
    }
}

#[cfg(target_os = "linux")]
pub fn parent_program() -> Option<String> {
    let parent = std::os::unix::process::parent_id();
    let exe = std::fs::read_link(format!("/proc/{parent}/exe")).ok()?;
    Some(exe.file_name()?.to_string_lossy().into_owned())
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn parent_program() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_parent_program_is_found() {
        // the test harness was started by cargo (or a shell, or an IDE): something with a name
        if cfg!(any(windows, target_os = "linux")) {
            let name = super::parent_program().expect("parent program");
            assert!(!name.is_empty());
        }
    }
}
