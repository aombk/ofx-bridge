//! The CUDA driver API, loaded at run time (`nvcuda.dll` / `libcuda.so.1`), for plug-ins that
//! render with CUDA (`kOfxImageEffectPropCudaRenderSupported`).
//!
//! OFX hands CUDA plug-ins device pointers to linear, pitched RGBA float buffers and a stream.
//! The helper renders in the device's primary context, the one the CUDA runtime that plug-ins
//! link uses, so both sides see the same allocations.
//!
//! Function signatures follow NVIDIA's public `cuda.h` (driver API, `_v2` entry points).

#![allow(unsafe_code)]

use std::ffi::{c_char, c_int, c_uint, c_void};

use libloading::Library;

type CUresult = c_int;
type CUdevice = c_int;
type CUcontext = *mut c_void;
type CUstream = *mut c_void;
type CUdeviceptr = u64;
type CUexternalMemory = *mut c_void;

const CUDA_SUCCESS: CUresult = 0;

/// `CUDA_EXTERNAL_MEMORY_HANDLE_DESC` (cuda.h): handle type, the handle union (Win32 handle and
/// name, or a file descriptor), size and flags.
#[repr(C)]
struct ExternalMemoryHandleDesc {
    kind: c_uint,
    handle: [u64; 2],
    size: u64,
    flags: c_uint,
    reserved: [c_uint; 16],
}

/// `CUDA_EXTERNAL_MEMORY_BUFFER_DESC`.
#[repr(C)]
struct ExternalMemoryBufferDesc {
    offset: u64,
    size: u64,
    flags: c_uint,
    reserved: [c_uint; 16],
}

/// `CUDA_MEMCPY2D` (cuda.h, `_v2`): a 2D copy between pitched memory.
#[repr(C)]
struct Memcpy2d {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: c_uint,
    src_host: *const c_void,
    src_device: CUdeviceptr,
    src_array: *mut c_void,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: c_uint,
    dst_host: *mut c_void,
    dst_device: CUdeviceptr,
    dst_array: *mut c_void,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

/// `CU_MEMORYTYPE_DEVICE`.
const MEMORYTYPE_DEVICE: c_uint = 2;

pub const HANDLE_OPAQUE_FD: c_uint = 1;
pub const HANDLE_OPAQUE_WIN32: c_uint = 2;
pub const HANDLE_D3D12_RESOURCE: c_uint = 5;
const CUDA_EXTERNAL_MEMORY_DEDICATED: c_uint = 1;

struct Api {
    init: unsafe extern "system" fn(c_uint) -> CUresult,
    device_get: unsafe extern "system" fn(*mut CUdevice, c_int) -> CUresult,
    device_get_name: unsafe extern "system" fn(*mut c_char, c_int, CUdevice) -> CUresult,
    primary_ctx_retain: unsafe extern "system" fn(*mut CUcontext, CUdevice) -> CUresult,
    ctx_set_current: unsafe extern "system" fn(CUcontext) -> CUresult,
    stream_create: unsafe extern "system" fn(*mut CUstream, c_uint) -> CUresult,
    stream_synchronize: unsafe extern "system" fn(CUstream) -> CUresult,
    mem_alloc: unsafe extern "system" fn(*mut CUdeviceptr, usize) -> CUresult,
    mem_free: unsafe extern "system" fn(CUdeviceptr) -> CUresult,
    memcpy_htod: unsafe extern "system" fn(CUdeviceptr, *const c_void, usize) -> CUresult,
    memcpy_dtoh: unsafe extern "system" fn(*mut c_void, CUdeviceptr, usize) -> CUresult,
    memcpy_dtod: unsafe extern "system" fn(CUdeviceptr, CUdeviceptr, usize) -> CUresult,
    memcpy_2d: Option<unsafe extern "system" fn(*const Memcpy2d) -> CUresult>,
    memset_d2d8: Option<unsafe extern "system" fn(CUdeviceptr, usize, u8, usize, usize) -> CUresult>,
    host_register: Option<unsafe extern "system" fn(*mut c_void, usize, c_uint) -> CUresult>,
    host_unregister: Option<unsafe extern "system" fn(*mut c_void) -> CUresult>,
    import_external_memory: Option<unsafe extern "system" fn(*mut CUexternalMemory, *const ExternalMemoryHandleDesc) -> CUresult>,
    external_memory_get_mapped_buffer: Option<unsafe extern "system" fn(*mut CUdeviceptr, CUexternalMemory, *const ExternalMemoryBufferDesc) -> CUresult>,
    destroy_external_memory: Option<unsafe extern "system" fn(CUexternalMemory) -> CUresult>,
}

/// A CUDA device's primary context and a stream for plug-in renders.
pub struct Cuda {
    api: Api,
    _library: Library,
    context: CUcontext,
    stream: CUstream,
    pub device_name: String,
    /// Freed device buffers, kept for the next frame of the same size (allocation is slow).
    pool: std::sync::Mutex<Vec<(usize, CUdeviceptr)>>,
    /// Memory imported from FilmCraft, by allocation id: (import, mapped pointer, size).
    imports: std::sync::Mutex<std::collections::HashMap<u64, (CUexternalMemory, CUdeviceptr, u64)>>,
}

fn check(what: &str, r: CUresult) -> Result<(), String> {
    if r == CUDA_SUCCESS { Ok(()) } else { Err(format!("{what} failed (CUDA error {r})")) }
}

impl Cuda {
    /// Loads the driver and opens device 0, or explains why not.
    pub fn open() -> Result<Cuda, String> {
        let name = if cfg!(windows) { "nvcuda.dll" } else { "libcuda.so.1" };
        // SAFETY: loading NVIDIA's driver library runs its initialisers, which is what every
        // CUDA application does.
        let library = unsafe { Library::new(name) }.map_err(|e| format!("no CUDA driver ({name}): {e}"))?;
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the symbol has the signature cuda.h declares for it, which the field
                // type transcribes.
                *unsafe { library.get(concat!($name, "\0").as_bytes()) }.map_err(|e| format!("CUDA driver lacks {}: {e}", $name))?
            };
        }
        macro_rules! opt_sym {
            ($name:literal) => {
                // SAFETY: as in `sym!`.
                unsafe { library.get(concat!($name, "\0").as_bytes()) }.ok().map(|s| *s)
            };
        }
        let api = Api {
            init: sym!("cuInit"),
            device_get: sym!("cuDeviceGet"),
            device_get_name: sym!("cuDeviceGetName"),
            primary_ctx_retain: sym!("cuDevicePrimaryCtxRetain"),
            ctx_set_current: sym!("cuCtxSetCurrent"),
            stream_create: sym!("cuStreamCreate"),
            stream_synchronize: sym!("cuStreamSynchronize"),
            mem_alloc: sym!("cuMemAlloc_v2"),
            mem_free: sym!("cuMemFree_v2"),
            memcpy_htod: sym!("cuMemcpyHtoD_v2"),
            memcpy_dtoh: sym!("cuMemcpyDtoH_v2"),
            memcpy_dtod: sym!("cuMemcpyDtoD_v2"),
            memcpy_2d: opt_sym!("cuMemcpy2D_v2"),
            memset_d2d8: opt_sym!("cuMemsetD2D8_v2"),
            host_register: opt_sym!("cuMemHostRegister_v2"),
            host_unregister: opt_sym!("cuMemHostUnregister"),
            import_external_memory: opt_sym!("cuImportExternalMemory"),
            external_memory_get_mapped_buffer: opt_sym!("cuExternalMemoryGetMappedBuffer"),
            destroy_external_memory: opt_sym!("cuDestroyExternalMemory"),
        };
        // SAFETY: plain driver calls with valid out-pointers, in the order cuda.h requires.
        unsafe {
            check("cuInit", (api.init)(0))?;
            let mut device = 0;
            check("cuDeviceGet", (api.device_get)(&mut device, 0))?;
            let mut name = [0 as c_char; 256];
            let device_name = if (api.device_get_name)(name.as_mut_ptr(), 255, device) == CUDA_SUCCESS {
                std::ffi::CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned()
            } else {
                String::from("CUDA device 0")
            };
            let mut context = std::ptr::null_mut();
            check("cuDevicePrimaryCtxRetain", (api.primary_ctx_retain)(&mut context, device))?;
            check("cuCtxSetCurrent", (api.ctx_set_current)(context))?;
            let mut stream = std::ptr::null_mut();
            // CU_STREAM_NON_BLOCKING
            check("cuStreamCreate", (api.stream_create)(&mut stream, 1))?;
            Ok(Cuda {
                api,
                _library: library,
                context,
                stream,
                device_name,
                pool: std::sync::Mutex::new(Vec::new()),
                imports: std::sync::Mutex::new(std::collections::HashMap::new()),
            })
        }
    }

    /// Makes the context current on the calling thread (plug-ins render on the request thread).
    pub fn make_current(&self) -> Result<(), String> {
        // SAFETY: `context` is the retained primary context.
        check("cuCtxSetCurrent", unsafe { (self.api.ctx_set_current)(self.context) })
    }

    /// Whether the driver can import external memory (FilmCraft's exported GPU buffers).
    pub fn can_import(&self) -> bool {
        self.api.import_external_memory.is_some() && self.api.external_memory_get_mapped_buffer.is_some()
    }

    /// The stream, as the pointer OFX's `kOfxImageEffectPropCudaStream` carries.
    pub fn stream(&self) -> *mut c_void {
        self.stream
    }

    /// Pins host memory (a shared memory view) so copies to and from it run at full speed.
    /// Returns whether it worked; unpinned memory still copies, only slower.
    pub fn pin(&self, ptr: *mut u8, len: usize) -> bool {
        let Some(register) = self.api.host_register else { return false };
        // SAFETY: `ptr` / `len` is a mapping the caller owns and unpins with `unpin` before
        // unmapping; CU_MEMHOSTREGISTER_PORTABLE (1).
        unsafe { register(ptr.cast(), len, 1) == CUDA_SUCCESS }
    }

    pub fn unpin(&self, ptr: *mut u8) {
        if let Some(unregister) = self.api.host_unregister {
            // SAFETY: `ptr` was pinned with `pin`.
            unsafe { unregister(ptr.cast()) };
        }
    }

    pub fn synchronize(&self) -> Result<(), String> {
        // SAFETY: `stream` is ours and alive.
        check("cuStreamSynchronize", unsafe { (self.api.stream_synchronize)(self.stream) })
    }

    pub fn alloc(&self, bytes: usize) -> Result<DeviceBuffer<'_>, String> {
        let bytes = bytes.max(1);
        {
            let mut pool = self.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(i) = pool.iter().position(|(len, _)| *len == bytes) {
                let (_, ptr) = pool.swap_remove(i);
                return Ok(DeviceBuffer { cuda: self, ptr, len: bytes, owned: true, external: std::ptr::null_mut() });
            }
        }
        let mut ptr = 0;
        // SAFETY: valid out-pointer; the context is current.
        check("cuMemAlloc", unsafe { (self.api.mem_alloc)(&mut ptr, bytes.max(1)) })?;
        Ok(DeviceBuffer { cuda: self, ptr, len: bytes, owned: true, external: std::ptr::null_mut() })
    }

    /// The device pointer of FilmCraft's allocation `id` (imported on first use, kept after),
    /// `offset` bytes in, valid for `bytes`. Takes ownership of `handle` (a duplicate made for
    /// this process): it is closed once imported, or at once when `id` is known already.
    pub fn import_cached(&self, id: u64, kind: c_uint, handle: u64, size: u64, dedicated: bool, offset: u64, bytes: u64) -> Result<DeviceBuffer<'_>, String> {
        let mut imports = self.imports.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let known = imports.get(&id).copied();
        let (base, alloc) = match known {
            Some((_, ptr, alloc)) => {
                close_handle(kind, handle);
                (ptr, alloc)
            }
            None => {
                if imports.len() >= 32 {
                    for (_, (ext, _, _)) in imports.drain() {
                        if let Some(destroy) = self.api.destroy_external_memory {
                            // SAFETY: an import of ours nobody renders with now (one request at
                            // a time).
                            unsafe { destroy(ext) };
                        }
                    }
                }
                let imported = self.import_raw(kind, handle, size, dedicated);
                close_handle(kind, handle);
                let (ext, ptr) = imported?;
                imports.insert(id, (ext, ptr, size));
                (ptr, size)
            }
        };
        let end = offset.checked_add(bytes).ok_or("offset overflows")?;
        if end > alloc {
            return Err(format!("image of {bytes} bytes at {offset} lies outside its {alloc}-byte GPU allocation"));
        }
        Ok(DeviceBuffer {
            cuda: self,
            ptr: base.saturating_add(offset),
            len: usize::try_from(bytes).unwrap_or(0),
            owned: false,
            external: std::ptr::null_mut(),
        })
    }

    fn import_raw(&self, kind: c_uint, handle: u64, size: u64, dedicated: bool) -> Result<(CUexternalMemory, CUdeviceptr), String> {
        let (Some(import), Some(map)) = (self.api.import_external_memory, self.api.external_memory_get_mapped_buffer) else {
            return Err("this CUDA driver can't import external memory".into());
        };
        let desc = ExternalMemoryHandleDesc {
            kind,
            handle: [handle, 0],
            size,
            flags: if dedicated || kind == HANDLE_D3D12_RESOURCE { CUDA_EXTERNAL_MEMORY_DEDICATED } else { 0 },
            reserved: [0; 16],
        };
        let mut ext = std::ptr::null_mut();
        // SAFETY: `desc` is a fully initialised descriptor; `ext` a valid out-pointer.
        check("cuImportExternalMemory", unsafe { import(&mut ext, &desc) })?;
        let buf = ExternalMemoryBufferDesc { offset: 0, size, flags: 0, reserved: [0; 16] };
        let mut ptr = 0;
        // SAFETY: `ext` was just imported and `buf` covers exactly its size.
        if let Err(e) = check("cuExternalMemoryGetMappedBuffer", unsafe { map(&mut ptr, ext, &buf) }) {
            if let Some(destroy) = self.api.destroy_external_memory {
                // SAFETY: `ext` is ours and unused.
                unsafe { destroy(ext) };
            }
            return Err(e);
        }
        Ok((ext, ptr))
    }
}

/// Closes an imported OS handle (Win32 handles; CUDA owns imported file descriptors).
fn close_handle(kind: c_uint, handle: u64) {
    #[cfg(windows)]
    if kind != HANDLE_OPAQUE_FD && handle != 0 {
        // SAFETY: the handle was duplicated into this process for us, and is closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as usize as windows_sys::Win32::Foundation::HANDLE) };
    }
    #[cfg(not(windows))]
    let _ = (kind, handle);
}

/// Device memory, freed on drop.
pub struct DeviceBuffer<'a> {
    cuda: &'a Cuda,
    pub ptr: u64,
    pub len: usize,
    owned: bool,
    external: CUexternalMemory,
}

impl DeviceBuffer<'_> {
    pub fn upload(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("upload larger than the buffer".into());
        }
        // SAFETY: `ptr` has `len` ≥ `data.len()` bytes.
        check("cuMemcpyHtoD", unsafe { (self.cuda.api.memcpy_htod)(self.ptr, data.as_ptr().cast(), data.len()) })
    }
    pub fn download(&self, data: &mut [u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("download larger than the buffer".into());
        }
        // SAFETY: as in `upload`.
        check("cuMemcpyDtoH", unsafe { (self.cuda.api.memcpy_dtoh)(data.as_mut_ptr().cast(), self.ptr, data.len()) })
    }
    pub fn copy_from(&self, other: &DeviceBuffer<'_>) -> Result<(), String> {
        let n = self.len.min(other.len);
        // SAFETY: both buffers have at least `n` bytes.
        check("cuMemcpyDtoD", unsafe { (self.cuda.api.memcpy_dtod)(self.ptr, other.ptr, n) })
    }

    /// Copies `rect` of `src` into this buffer (both pitched; checked to lie inside both).
    pub fn copy_rect_from(&self, src: &DeviceBuffer<'_>, rect: &crate::region::Rect2d) -> Result<(), String> {
        if !rect.fits(src.len, self.len) {
            return Err("2D copy outside its buffers".into());
        }
        if rect.width == 0 || rect.rows == 0 {
            return Ok(());
        }
        let copy = self.cuda.api.memcpy_2d.ok_or("this CUDA driver lacks cuMemcpy2D")?;
        let desc = Memcpy2d {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: MEMORYTYPE_DEVICE,
            src_host: std::ptr::null(),
            src_device: src.ptr.saturating_add(rect.src_offset as u64),
            src_array: std::ptr::null_mut(),
            src_pitch: rect.src_pitch,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: MEMORYTYPE_DEVICE,
            dst_host: std::ptr::null_mut(),
            dst_device: self.ptr.saturating_add(rect.dst_offset as u64),
            dst_array: std::ptr::null_mut(),
            dst_pitch: rect.dst_pitch,
            width_in_bytes: rect.width,
            height: rect.rows,
        };
        // SAFETY: a fully initialised descriptor of device-to-device rows that `fits` checked
        // lie inside both allocations.
        check("cuMemcpy2D", unsafe { copy(&desc) })
    }

    /// Zeroes `rows` rows of `width` bytes, `pitch` apart, from `offset` (checked to lie inside).
    pub fn clear_rect(&self, offset: usize, pitch: usize, width: usize, rows: usize) -> Result<(), String> {
        let rect = crate::region::Rect2d { src_offset: offset, src_pitch: pitch, dst_offset: offset, dst_pitch: pitch, width, rows };
        if !rect.fits(self.len, self.len) {
            return Err("2D clear outside its buffer".into());
        }
        if width == 0 || rows == 0 {
            return Ok(());
        }
        let set = self.cuda.api.memset_d2d8.ok_or("this CUDA driver lacks cuMemsetD2D8")?;
        // SAFETY: rows that `fits` checked lie inside the allocation.
        check("cuMemsetD2D8", unsafe { set(self.ptr.saturating_add(offset as u64), pitch.max(width), 0, width, rows) })
    }
}

impl Drop for DeviceBuffer<'_> {
    fn drop(&mut self) {
        if !self.external.is_null() {
            if let Some(destroy) = self.cuda.api.destroy_external_memory {
                // SAFETY: the mapping and its import are ours; destroying the import frees both.
                unsafe { destroy(self.external) };
            }
        } else if self.owned && self.ptr != 0 {
            let mut pool = self.cuda.pool.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            pool.push((self.len, self.ptr));
            // Keep a few frames' worth; free the oldest.
            while pool.len() > 8 {
                let (_, old) = pool.remove(0);
                // SAFETY: allocated by `cuMemAlloc`, no longer referenced, freed once.
                unsafe { (self.cuda.api.mem_free)(old) };
            }
        }
    }
}
