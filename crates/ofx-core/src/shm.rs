//! Opening the shared memory regions FilmCraft creates (`filmcraft_platform::shared_memory`).

#![allow(unsafe_code)]

/// A mapped region; unmapped on drop.
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: plain memory; the protocol orders every access (one request at a time).
unsafe impl Send for Mapping {}

impl Mapping {
    pub fn open(name: &str, len: u64) -> Result<Mapping, String> {
        let len = usize::try_from(len).map_err(|_| "shared memory too large")?;
        if len == 0 || len > (1 << 31) {
            return Err(format!("shared memory of {len} bytes"));
        }
        if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("bad shared memory name".into());
        }
        imp::open(name, len)
    }

    pub fn base(&self) -> *mut u8 {
        self.ptr
    }
    pub fn len(&self) -> usize {
        self.len
    }

    /// `len` bytes at `offset`, or `None` when they don't fit the region.
    pub fn range(&self, offset: u64, len: u64) -> Option<*mut u8> {
        let end = offset.checked_add(len)?;
        if end > self.len as u64 {
            return None;
        }
        // SAFETY: `offset + len` is within the mapping, checked above.
        Some(unsafe { self.ptr.add(usize::try_from(offset).ok()?) })
    }
}

#[cfg(windows)]
mod imp {
    use super::Mapping;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Memory::{FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile};

    pub fn open(name: &str, len: usize) -> Result<Mapping, String> {
        let wide: Vec<u16> = format!("Local\\{name}").encode_utf16().chain(Some(0)).collect();
        // SAFETY: Win32 calls with a NUL-terminated name; the handle is closed once the view is
        // mapped (the view keeps the section alive).
        unsafe {
            let h = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr());
            if h.is_null() {
                return Err(format!("OpenFileMapping {name}: {}", std::io::Error::last_os_error()));
            }
            let view = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, len);
            CloseHandle(h);
            if view.Value.is_null() {
                return Err(format!("MapViewOfFile {name}: {}", std::io::Error::last_os_error()));
            }
            Ok(Mapping { ptr: view.Value.cast(), len })
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: unmapping our own view once.
            unsafe { UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() }) };
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::Mapping;

    pub fn open(name: &str, len: usize) -> Result<Mapping, String> {
        let c = std::ffi::CString::new(format!("/{name}")).map_err(|e| e.to_string())?;
        // SAFETY: POSIX calls with a valid name; the descriptor is closed after mapping.
        unsafe {
            let fd = libc::shm_open(c.as_ptr(), libc::O_RDWR, 0);
            if fd < 0 {
                return Err(format!("shm_open {name}: {}", std::io::Error::last_os_error()));
            }
            let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            libc::close(fd);
            if p == libc::MAP_FAILED {
                return Err(format!("mmap {name}: {}", std::io::Error::last_os_error()));
            }
            Ok(Mapping { ptr: p.cast(), len })
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: unmapping our own mapping once.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}
