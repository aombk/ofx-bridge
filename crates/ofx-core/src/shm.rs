//! Opening the shared memory regions FilmCraft creates (`filmcraft_platform::shared_memory`),
//! creating such regions (a front-end's own pictures, which the host pins for GPU copies), and
//! mapping a file (EffectCraft's frame exchange file).

#![allow(unsafe_code)]

/// A mapped region; unmapped on drop.
pub struct Mapping {
    ptr: *mut u8,
    len: usize,
    /// The section handle of a region made here, kept open so its name stays (0: none).
    #[cfg(windows)]
    section: usize,
    /// The name of a region made here, forgotten with it.
    #[cfg(unix)]
    made: Option<String>,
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

    /// A new region of `len` bytes named `name` (letters, digits, `-`), which [`Mapping::open`]
    /// opens by name while this mapping lives (on Unix in this process only: no name is left in
    /// the system, so nothing stays behind however the process ends).
    pub fn create(name: &str, len: u64) -> Result<Mapping, String> {
        let len = usize::try_from(len).map_err(|_| "shared memory too large")?;
        if len == 0 || len > (1 << 31) {
            return Err(format!("shared memory of {len} bytes"));
        }
        if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("bad shared memory name".into());
        }
        imp::create(name, len)
    }

    /// The first `len` bytes of `file` (which must be that long), shared with the file: what is
    /// written here is in the file, and what others write to the file is seen here.
    pub fn file(file: &std::fs::File, len: u64) -> Result<Mapping, String> {
        let len = usize::try_from(len).map_err(|_| "file too large to map")?;
        if len == 0 {
            return Err("an empty file can't be mapped".into());
        }
        imp::file(file, len)
    }

    /// The mapped bytes. Safe to hand out while nobody else uses the mapping meanwhile: the
    /// front-end serves one request at a time.
    #[allow(clippy::mut_from_ref)]
    pub fn bytes(&self) -> &mut [u8] {
        // SAFETY: `ptr` maps `len` bytes for the mapping's life; see above for aliasing.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    pub fn base(&self) -> *mut u8 {
        self.ptr
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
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
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
    };

    /// A view of `len` bytes of section `h`; the handle is closed unless `keep` (a named region
    /// made here: its name lasts while a handle is open).
    fn view(h: HANDLE, len: usize, what: &str, keep: bool) -> Result<Mapping, String> {
        if h.is_null() {
            return Err(format!("CreateFileMapping {what}: {}", std::io::Error::last_os_error()));
        }
        // SAFETY: `h` is a section handle we own; mapping it, then closing the handle.
        unsafe {
            let view = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, len);
            if view.Value.is_null() || !keep {
                CloseHandle(h);
            }
            if view.Value.is_null() {
                return Err(format!("MapViewOfFile {what}: {}", std::io::Error::last_os_error()));
            }
            Ok(Mapping { ptr: view.Value.cast(), len, section: if keep { h as usize } else { 0 } })
        }
    }

    pub fn create(name: &str, len: usize) -> Result<Mapping, String> {
        let wide: Vec<u16> = format!("Local\\{name}").encode_utf16().chain(Some(0)).collect();
        let size = len as u64;
        // SAFETY: a page-file backed section with a NUL-terminated name.
        let h = unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, (size >> 32) as u32, size as u32, wide.as_ptr()) };
        view(h, len, name, true)
    }

    pub fn file(file: &std::fs::File, len: usize) -> Result<Mapping, String> {
        use std::os::windows::io::AsRawHandle;
        let size = len as u64;
        // SAFETY: a section of the open file's first `len` bytes (the file is that long).
        let h = unsafe { CreateFileMappingW(file.as_raw_handle(), std::ptr::null(), PAGE_READWRITE, (size >> 32) as u32, size as u32, std::ptr::null()) };
        view(h, len, "of the frame exchange file", false)
    }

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
            Ok(Mapping { ptr: view.Value.cast(), len, section: 0 })
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: unmapping our own view once, closing our own section handle once.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() });
                if self.section != 0 {
                    CloseHandle(self.section as HANDLE);
                }
            }
        }
    }
}

#[cfg(unix)]
mod imp {
    use std::collections::HashMap;
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::sync::{Mutex, PoisonError};

    use super::Mapping;

    /// The regions made here, by name. POSIX names outlive the process that made them (they
    /// fill `/dev/shm` until a restart), so a region's name is removed at once and this process
    /// opens it through the descriptor kept here.
    static MADE: Mutex<Option<HashMap<String, File>>> = Mutex::new(None);

    fn made<R>(f: impl FnOnce(&mut HashMap<String, File>) -> R) -> R {
        f(MADE.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_with(HashMap::new))
    }

    fn map(fd: i32, len: usize, what: &str) -> Result<Mapping, String> {
        // SAFETY: mapping `len` bytes of an open descriptor shared.
        let p = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
        if p == libc::MAP_FAILED {
            return Err(format!("mmap {what}: {}", std::io::Error::last_os_error()));
        }
        Ok(Mapping { ptr: p.cast(), len, made: None })
    }

    pub fn create(name: &str, len: usize) -> Result<Mapping, String> {
        let c = std::ffi::CString::new(format!("/{name}")).map_err(|e| e.to_string())?;
        // SAFETY: POSIX calls with a valid name; the descriptor is owned by the `File` alone.
        let file = unsafe {
            let fd = libc::shm_open(c.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, 0o600);
            if fd < 0 {
                return Err(format!("shm_open {name}: {}", std::io::Error::last_os_error()));
            }
            libc::shm_unlink(c.as_ptr());
            File::from_raw_fd(fd)
        };
        file.set_len(len as u64).map_err(|e| format!("ftruncate {name}: {e}"))?;
        let mut m = map(file.as_raw_fd(), len, name)?;
        made(|all| all.insert(name.to_string(), file));
        m.made = Some(name.to_string());
        Ok(m)
    }

    pub fn file(file: &File, len: usize) -> Result<Mapping, String> {
        map(file.as_raw_fd(), len, "the frame exchange file")
    }

    pub fn open(name: &str, len: usize) -> Result<Mapping, String> {
        if let Some(m) = made(|all| all.get(name).map(|f| map(f.as_raw_fd(), len, name))) {
            return m;
        }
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
            Ok(Mapping { ptr: p.cast(), len, made: None })
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            if let Some(name) = &self.made {
                made(|all| all.remove(name));
            }
            // SAFETY: unmapping our own mapping once.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Mapping;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn a_region_made_here_opens_by_name_and_a_file_maps_both_ways() {
        let name = format!("ofx-core-test-{}", std::process::id());
        let a = Mapping::create(&name, 4096).expect("create");
        let b = Mapping::open(&name, 4096).expect("open by name");
        a.bytes()[10] = 7;
        assert_eq!(b.bytes()[10], 7);
        #[cfg(target_os = "linux")]
        assert!(!std::path::Path::new("/dev/shm").join(&name).exists(), "no name stays behind in the system");
        let path = std::env::temp_dir().join(format!("ofx-core-map-{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&path).expect("file");
        f.write_all(&[1u8; 8192]).expect("write");
        let m = Mapping::file(&f, 8192).expect("map the file");
        // the file's writes are seen in the mapping, the mapping's in the file, also as it grows
        f.seek(SeekFrom::Start(100)).and_then(|_| f.write_all(&[5])).expect("write");
        assert_eq!(m.bytes()[100], 5);
        m.bytes()[200] = 9;
        f.seek(SeekFrom::Start(16384)).and_then(|_| f.write_all(&[3])).expect("grow while mapped");
        drop(m);
        let bytes = std::fs::read(&path).expect("read");
        assert_eq!((bytes[200], bytes[16384]), (9, 3));
        let _ = std::fs::remove_file(&path);
    }
}
