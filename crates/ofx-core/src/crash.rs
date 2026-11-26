//! Where a crash happened: a process hosting plug-ins calls [`report_crashes`] and, when a
//! plug-in crashes it, writes the exception, the module and offset it happened in and a stack
//! trace to stderr before the process ends, each line starting with [`CRASH_PREFIX`]. The first
//! line (`<prefix> exception 0x… in module+0x…`) is what a parent process can quote. Windows
//! x64 only (elsewhere it does nothing).

#![allow(unsafe_code)]

/// Every line of a crash report starts with this.
pub const CRASH_PREFIX: &str = "[ofx crash]";

/// Report the next unhandled exception (a crash) on stderr.
pub fn report_crashes() {
    #[cfg(all(windows, target_arch = "x86_64"))]
    // SAFETY: installs a process-wide filter function with the signature Windows expects.
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(win::filter));
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
mod win {
    use std::ffi::c_void;
    use std::io::Write;

    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        ADDRESS_MODE, CONTEXT, EXCEPTION_POINTERS, STACKFRAME64, SYMBOL_INFO, StackWalk64, SymFromAddr, SymFunctionTableAccess64, SymGetModuleBase64,
        SymInitialize,
    };
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThread};

    use super::CRASH_PREFIX;

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
    const IMAGE_FILE_MACHINE_AMD64: u32 = 0x8664;
    const ADDR_MODE_FLAT: ADDRESS_MODE = 3;
    const MAX_FRAMES: usize = 32;

    /// `name+0xoffset` of the module holding `addr`.
    fn module_of(addr: u64) -> String {
        let mut module: HMODULE = std::ptr::null_mut();
        // SAFETY: with FROM_ADDRESS the "name" is an address; UNCHANGED_REFCOUNT takes no
        // reference; the file name goes into a local buffer of the length passed.
        unsafe {
            if GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                addr as usize as *const u16,
                &mut module,
            ) == 0
            {
                return format!("0x{addr:X} (no module)");
            }
            let mut buf = [0u16; 1024];
            let n = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) as usize;
            let path = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
            let name = path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string();
            format!("{name}+0x{:X}", addr.wrapping_sub(module as u64))
        }
    }

    /// The symbol at `addr`, when the module has one (exports, or a PDB next to it).
    fn symbol_of(process: *mut c_void, addr: u64) -> Option<String> {
        // SYMBOL_INFO followed by room for the name
        let mut buf = [0u64; (std::mem::size_of::<SYMBOL_INFO>() + 512) / 8 + 1];
        let info = buf.as_mut_ptr().cast::<SYMBOL_INFO>();
        let mut displacement = 0u64;
        // SAFETY: `info` points at a zeroed buffer large enough for the struct and MaxNameLen
        // name bytes; dbghelp writes within it.
        unsafe {
            (*info).SizeOfStruct = std::mem::size_of::<SYMBOL_INFO>() as u32;
            (*info).MaxNameLen = 500;
            if SymFromAddr(process, addr, &mut displacement, info) == 0 {
                return None;
            }
            let len = ((*info).NameLen as usize).min(500);
            let name = std::slice::from_raw_parts((*info).Name.as_ptr().cast::<u8>(), len);
            Some(format!("{}+0x{displacement:X}", String::from_utf8_lossy(name)))
        }
    }

    pub(super) unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows passes valid exception and context records to the filter; the context
        // is copied before StackWalk64 changes it. Nothing here unwinds (writes ignore errors).
        unsafe {
            let Some(info) = info.as_ref() else { return EXCEPTION_CONTINUE_SEARCH };
            let (Some(rec), Some(ctx)) = (info.ExceptionRecord.as_ref(), info.ContextRecord.as_ref()) else { return EXCEPTION_CONTINUE_SEARCH };
            let code = rec.ExceptionCode as u32;
            let addr = rec.ExceptionAddress as u64;
            let mut head = format!("{CRASH_PREFIX} exception 0x{code:08X} in {}", module_of(addr));
            if code == 0xC000_0005 && rec.NumberParameters >= 2 {
                let kind = match rec.ExceptionInformation[0] {
                    0 => "reading",
                    1 => "writing",
                    8 => "executing",
                    _ => "accessing",
                };
                head.push_str(&format!(" {kind} 0x{:X}", rec.ExceptionInformation[1]));
            }
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{head}");
            let process = GetCurrentProcess();
            SymInitialize(process, std::ptr::null(), 1);
            let mut context: CONTEXT = *ctx;
            let mut frame: STACKFRAME64 = std::mem::zeroed();
            frame.AddrPC.Offset = context.Rip;
            frame.AddrPC.Mode = ADDR_MODE_FLAT;
            frame.AddrStack.Offset = context.Rsp;
            frame.AddrStack.Mode = ADDR_MODE_FLAT;
            frame.AddrFrame.Offset = context.Rbp;
            frame.AddrFrame.Mode = ADDR_MODE_FLAT;
            for i in 0..MAX_FRAMES {
                let ok = StackWalk64(
                    IMAGE_FILE_MACHINE_AMD64,
                    process,
                    GetCurrentThread(),
                    &mut frame,
                    (&raw mut context).cast(),
                    None,
                    Some(SymFunctionTableAccess64),
                    Some(SymGetModuleBase64),
                    None,
                );
                if ok == 0 || frame.AddrPC.Offset == 0 {
                    break;
                }
                let pc = frame.AddrPC.Offset;
                let sym = symbol_of(process, pc).map(|s| format!(" ({s})")).unwrap_or_default();
                let _ = writeln!(err, "{CRASH_PREFIX}   #{i} {}{sym}", module_of(pc));
            }
            let _ = err.flush();
            EXCEPTION_CONTINUE_SEARCH
        }
    }
}
