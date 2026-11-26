//! OpenCL, loaded at run time (`OpenCL.dll` / `libOpenCL.so.1`, the ICD loader), for plug-ins
//! that render with OFX 1.5 OpenCL buffers (`kOfxImageEffectPropOpenCLRenderSupported`).
//!
//! OFX hands OpenCL plug-ins one `cl_mem` buffer per image (in `kOfxImagePropData`) and an
//! in-order command queue (`kOfxImageEffectPropOpenCLCommandQueue`). The helper opens the first
//! GPU device it finds (preferring one that can import FilmCraft's GPU memory), creates a
//! context and a queue on it, and keeps them for its lifetime.
//!
//! FilmCraft's exported GPU memory is imported with `cl_khr_external_memory` (+ `_win32` /
//! `_opaque_fd` / `_dx` for the handle type) when the device has it.
//!
//! The declarations are transcribed by hand from the Khronos OpenCL headers `CL/cl.h` and
//! `CL/cl_ext.h` (Apache-2.0, <https://github.com/KhronosGroup/OpenCL-Headers>).

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::{Mutex, PoisonError};

use ofx_protocol::GpuHandleKind;
use libloading::Library;

type ClInt = i32;
type ClUint = u32;
type ClPlatform = *mut c_void;
type ClDevice = *mut c_void;
type ClContext = *mut c_void;
type ClQueue = *mut c_void;
type ClMem = *mut c_void;
type ClEvent = *mut c_void;

const CL_SUCCESS: ClInt = 0;
const CL_TRUE: ClUint = 1;
const CL_PLATFORM_NAME: ClUint = 0x0902;
const CL_DEVICE_TYPE_GPU: u64 = 1 << 2;
const CL_DEVICE_MEM_BASE_ADDR_ALIGN: ClUint = 0x1019;
const CL_DEVICE_NAME: ClUint = 0x102B;
const CL_DEVICE_VENDOR: ClUint = 0x102C;
const CL_DEVICE_VERSION: ClUint = 0x102F;
const CL_DEVICE_EXTENSIONS: ClUint = 0x1030;
const CL_CONTEXT_PLATFORM: isize = 0x1084;
const CL_MEM_READ_WRITE: u64 = 1;
const CL_BUFFER_CREATE_TYPE_REGION: ClUint = 0x1220;
// cl_khr_external_memory and its handle-type extensions (cl_ext.h)
const CL_DEVICE_EXTERNAL_MEMORY_IMPORT_HANDLE_TYPES_KHR: ClUint = 0x204F;
const CL_MEM_DEVICE_HANDLE_LIST_KHR: u64 = 0x2051;
const CL_MEM_DEVICE_HANDLE_LIST_END_KHR: u64 = 0;
const CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_FD_KHR: ClUint = 0x2060;
const CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_WIN32_KHR: ClUint = 0x2061;
const CL_EXTERNAL_MEMORY_HANDLE_D3D12_RESOURCE_KHR: ClUint = 0x2066;

/// `cl_buffer_region`.
#[repr(C)]
struct BufferRegion {
    origin: usize,
    size: usize,
}

type CopyRectFn = unsafe extern "system" fn(
    ClQueue,
    ClMem,
    ClMem,
    *const usize,
    *const usize,
    *const usize,
    usize,
    usize,
    usize,
    usize,
    ClUint,
    *const ClEvent,
    *mut ClEvent,
) -> ClInt;
type WriteRectFn = unsafe extern "system" fn(
    ClQueue,
    ClMem,
    ClUint,
    *const usize,
    *const usize,
    *const usize,
    usize,
    usize,
    usize,
    usize,
    *const c_void,
    ClUint,
    *const ClEvent,
    *mut ClEvent,
) -> ClInt;
type InfoFn<T> = unsafe extern "system" fn(T, ClUint, usize, *mut c_void, *mut usize) -> ClInt;
type ExternalMemObjectsFn = unsafe extern "system" fn(ClQueue, ClUint, *const ClMem, ClUint, *const ClEvent, *mut ClEvent) -> ClInt;

struct Api {
    get_platform_ids: unsafe extern "system" fn(ClUint, *mut ClPlatform, *mut ClUint) -> ClInt,
    get_platform_info: InfoFn<ClPlatform>,
    get_device_ids: unsafe extern "system" fn(ClPlatform, u64, ClUint, *mut ClDevice, *mut ClUint) -> ClInt,
    get_device_info: InfoFn<ClDevice>,
    create_context: unsafe extern "system" fn(*const isize, ClUint, *const ClDevice, *const c_void, *mut c_void, *mut ClInt) -> ClContext,
    create_queue_with_properties: Option<unsafe extern "system" fn(ClContext, ClDevice, *const u64, *mut ClInt) -> ClQueue>,
    create_queue: Option<unsafe extern "system" fn(ClContext, ClDevice, u64, *mut ClInt) -> ClQueue>,
    create_buffer: unsafe extern "system" fn(ClContext, u64, usize, *mut c_void, *mut ClInt) -> ClMem,
    create_buffer_with_properties: Option<unsafe extern "system" fn(ClContext, *const u64, u64, usize, *mut c_void, *mut ClInt) -> ClMem>,
    create_sub_buffer: unsafe extern "system" fn(ClMem, u64, ClUint, *const c_void, *mut ClInt) -> ClMem,
    release_mem: unsafe extern "system" fn(ClMem) -> ClInt,
    release_queue: unsafe extern "system" fn(ClQueue) -> ClInt,
    release_context: unsafe extern "system" fn(ClContext) -> ClInt,
    write_buffer: unsafe extern "system" fn(ClQueue, ClMem, ClUint, usize, usize, *const c_void, ClUint, *const ClEvent, *mut ClEvent) -> ClInt,
    read_buffer: unsafe extern "system" fn(ClQueue, ClMem, ClUint, usize, usize, *mut c_void, ClUint, *const ClEvent, *mut ClEvent) -> ClInt,
    copy_buffer: unsafe extern "system" fn(ClQueue, ClMem, ClMem, usize, usize, usize, ClUint, *const ClEvent, *mut ClEvent) -> ClInt,
    /// `clEnqueueCopyBufferRect` (OpenCL 1.1).
    copy_buffer_rect: Option<CopyRectFn>,
    /// `clEnqueueWriteBufferRect` (OpenCL 1.1).
    write_buffer_rect: Option<WriteRectFn>,
    finish: unsafe extern "system" fn(ClQueue) -> ClInt,
    get_extension_function: Option<unsafe extern "system" fn(ClPlatform, *const c_char) -> *mut c_void>,
}

/// A GPU device's context and in-order queue for plug-in renders.
pub struct OpenCl {
    api: Api,
    _library: Library,
    device: ClDevice,
    context: ClContext,
    queue: ClQueue,
    pub device_name: String,
    /// External memory handle types the device imports (empty without `cl_khr_external_memory`).
    import_types: Vec<ClUint>,
    /// `CL_DEVICE_MEM_BASE_ADDR_ALIGN` in bytes (sub-buffer origins must be multiples).
    align: usize,
    acquire: Option<ExternalMemObjectsFn>,
    release: Option<ExternalMemObjectsFn>,
    /// Freed buffers, kept for the next frame of the same size: (bytes, cl_mem).
    pool: Mutex<Vec<(usize, usize)>>,
    /// Memory imported from FilmCraft, by allocation id: (cl_mem, size).
    imports: Mutex<HashMap<u64, (usize, u64)>>,
}

fn check(what: &str, r: ClInt) -> Result<(), String> {
    if r == CL_SUCCESS { Ok(()) } else { Err(format!("{what} failed (OpenCL error {r})")) }
}

/// One device found while choosing.
struct Candidate {
    platform: ClPlatform,
    device: ClDevice,
    name: String,
    import_types: Vec<ClUint>,
}

impl OpenCl {
    /// Loads the ICD loader and opens a GPU device, or explains why not.
    pub fn open() -> Result<OpenCl, String> {
        let name = if cfg!(windows) { "OpenCL.dll" } else { "libOpenCL.so.1" };
        // SAFETY: loading the OpenCL ICD loader runs its initialisers, which is what every
        // OpenCL application does.
        let library = unsafe { Library::new(name) }.map_err(|e| format!("no OpenCL ({name}): {e}"))?;
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the symbol has the signature cl.h declares for it, which the field
                // type transcribes.
                *unsafe { library.get(concat!($name, "\0").as_bytes()) }.map_err(|e| format!("OpenCL lacks {}: {e}", $name))?
            };
        }
        macro_rules! opt_sym {
            ($name:literal) => {
                // SAFETY: as in `sym!`.
                unsafe { library.get(concat!($name, "\0").as_bytes()) }.ok().map(|s| *s)
            };
        }
        let api = Api {
            get_platform_ids: sym!("clGetPlatformIDs"),
            get_platform_info: sym!("clGetPlatformInfo"),
            get_device_ids: sym!("clGetDeviceIDs"),
            get_device_info: sym!("clGetDeviceInfo"),
            create_context: sym!("clCreateContext"),
            create_queue_with_properties: opt_sym!("clCreateCommandQueueWithProperties"),
            create_queue: opt_sym!("clCreateCommandQueue"),
            create_buffer: sym!("clCreateBuffer"),
            create_buffer_with_properties: opt_sym!("clCreateBufferWithProperties"),
            create_sub_buffer: sym!("clCreateSubBuffer"),
            release_mem: sym!("clReleaseMemObject"),
            release_queue: sym!("clReleaseCommandQueue"),
            release_context: sym!("clReleaseContext"),
            write_buffer: sym!("clEnqueueWriteBuffer"),
            read_buffer: sym!("clEnqueueReadBuffer"),
            copy_buffer: sym!("clEnqueueCopyBuffer"),
            copy_buffer_rect: opt_sym!("clEnqueueCopyBufferRect"),
            write_buffer_rect: opt_sym!("clEnqueueWriteBufferRect"),
            finish: sym!("clFinish"),
            get_extension_function: opt_sym!("clGetExtensionFunctionAddressForPlatform"),
        };
        let chosen = choose_device(&api)?;
        let props = [CL_CONTEXT_PLATFORM, chosen.platform as isize, 0];
        let mut err = CL_SUCCESS;
        // SAFETY: a zero-terminated property list naming the device's platform, one valid
        // device, no callback, and a valid out-pointer for the error.
        let context = unsafe { (api.create_context)(props.as_ptr(), 1, &chosen.device, std::ptr::null(), std::ptr::null_mut(), &mut err) };
        if context.is_null() || err != CL_SUCCESS {
            return Err(format!("clCreateContext failed (OpenCL error {err})"));
        }
        let queue = match create_queue(&api, context, chosen.device) {
            Ok(q) => q,
            Err(e) => {
                // SAFETY: the context is ours and unused.
                unsafe { (api.release_context)(context) };
                return Err(e);
            }
        };
        let align = device_uint(&api, chosen.device, CL_DEVICE_MEM_BASE_ADDR_ALIGN).map_or(4096, |bits| (bits as usize / 8).max(1));
        let ext_fn = |name: &str| -> Option<ExternalMemObjectsFn> {
            let get = api.get_extension_function?;
            let name = std::ffi::CString::new(name).ok()?;
            // SAFETY: a valid platform and a NUL-terminated name.
            let p = unsafe { get(chosen.platform, name.as_ptr()) };
            // SAFETY: a non-null result is the named function, whose signature cl_ext.h gives
            // and `ExternalMemObjectsFn` transcribes.
            (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, ExternalMemObjectsFn>(p) })
        };
        let (acquire, release) = (ext_fn("clEnqueueAcquireExternalMemObjectsKHR"), ext_fn("clEnqueueReleaseExternalMemObjectsKHR"));
        Ok(OpenCl {
            device: chosen.device,
            context,
            queue,
            device_name: chosen.name,
            import_types: if api.create_buffer_with_properties.is_some() { chosen.import_types } else { Vec::new() },
            align,
            acquire,
            release,
            api,
            _library: library,
            pool: Mutex::new(Vec::new()),
            imports: Mutex::new(HashMap::new()),
        })
    }

    /// The queue, as the pointer OFX's `kOfxImageEffectPropOpenCLCommandQueue` carries.
    pub fn queue(&self) -> *mut c_void {
        self.queue
    }

    /// Whether memory FilmCraft exports as `kind` can be imported.
    pub fn can_import(&self, kind: GpuHandleKind) -> bool {
        self.import_types.contains(&cl_handle_type(kind))
    }

    /// Whether FilmCraft's exported memory on this OS can be imported (FilmCraft exports Vulkan
    /// opaque handles).
    pub fn can_import_filmcraft_memory(&self) -> bool {
        self.can_import(if cfg!(windows) { GpuHandleKind::VulkanOpaqueWin32 } else { GpuHandleKind::VulkanOpaqueFd })
    }

    pub fn finish(&self) -> Result<(), String> {
        // SAFETY: `queue` is ours and alive.
        check("clFinish", unsafe { (self.api.finish)(self.queue) })
    }

    pub fn alloc(&self, bytes: usize) -> Result<ClBuffer<'_>, String> {
        let bytes = bytes.max(1);
        {
            let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(i) = pool.iter().position(|(len, _)| *len == bytes) {
                let (_, mem) = pool.swap_remove(i);
                return Ok(ClBuffer { cl: self, mem: mem as ClMem, len: bytes, owner: Owner::Pool, external: std::ptr::null_mut() });
            }
        }
        let mut err = CL_SUCCESS;
        // SAFETY: a valid context, no host pointer, a valid out-pointer.
        let mem = unsafe { (self.api.create_buffer)(self.context, CL_MEM_READ_WRITE, bytes, std::ptr::null_mut(), &mut err) };
        if mem.is_null() || err != CL_SUCCESS {
            return Err(format!("clCreateBuffer of {bytes} bytes failed (OpenCL error {err})"));
        }
        Ok(ClBuffer { cl: self, mem, len: bytes, owner: Owner::Pool, external: std::ptr::null_mut() })
    }

    /// A buffer on FilmCraft's allocation `id` (imported on first use, kept after), `offset`
    /// bytes in, valid for `bytes`. Takes ownership of `handle` (a duplicate made for this
    /// process): it is closed once imported, or at once when `id` is known already.
    pub fn import_cached(&self, id: u64, kind: GpuHandleKind, handle: u64, size: u64, offset: u64, bytes: u64) -> Result<ClBuffer<'_>, String> {
        let mut imports = self.imports.lock().unwrap_or_else(PoisonError::into_inner);
        let known = imports.get(&id).copied();
        let (base, alloc) = match known {
            Some((mem, alloc)) => {
                close_handle(kind, handle);
                (mem as ClMem, alloc)
            }
            None => {
                if imports.len() >= 32 {
                    for (_, (mem, _)) in imports.drain() {
                        // SAFETY: an import of ours nobody renders with now (one request at a
                        // time).
                        unsafe { (self.api.release_mem)(mem as ClMem) };
                    }
                }
                let imported = self.import_raw(kind, handle, size);
                close_handle(kind, handle);
                let mem = imported?;
                imports.insert(id, (mem as usize, size));
                (mem, size)
            }
        };
        let end = offset.checked_add(bytes).ok_or("offset overflows")?;
        if end > alloc {
            return Err(format!("image of {bytes} bytes at {offset} lies outside its {alloc}-byte GPU allocation"));
        }
        let len = usize::try_from(bytes).map_err(|_| "image too large")?;
        if offset == 0 {
            return Ok(ClBuffer { cl: self, mem: base, len, owner: Owner::Borrowed, external: base });
        }
        // A cl_mem has no offset of its own: images further in get a sub-buffer.
        let origin = usize::try_from(offset).map_err(|_| "offset too large")?;
        if origin % self.align != 0 {
            return Err(format!("image offset {offset} is not a multiple of the device's {}-byte buffer alignment", self.align));
        }
        let region = BufferRegion { origin, size: len.max(1) };
        let mut err = CL_SUCCESS;
        // SAFETY: `base` is a live buffer, the region lies inside it (checked above) and is
        // aligned, and `err` is a valid out-pointer.
        let sub = unsafe { (self.api.create_sub_buffer)(base, CL_MEM_READ_WRITE, CL_BUFFER_CREATE_TYPE_REGION, (&raw const region).cast(), &mut err) };
        if sub.is_null() || err != CL_SUCCESS {
            return Err(format!("clCreateSubBuffer failed (OpenCL error {err})"));
        }
        Ok(ClBuffer { cl: self, mem: sub, len, owner: Owner::Release, external: base })
    }

    fn import_raw(&self, kind: GpuHandleKind, handle: u64, size: u64) -> Result<ClMem, String> {
        let Some(create) = self.api.create_buffer_with_properties else {
            return Err("this OpenCL driver can't import external memory (no clCreateBufferWithProperties)".into());
        };
        if !self.can_import(kind) {
            return Err(format!("the OpenCL device {} can't import {kind:?} memory", self.device_name));
        }
        let size = usize::try_from(size).map_err(|_| "allocation too large")?;
        // The handle, then the devices it is for (a sub-list with its own end marker), then the
        // list's terminating 0.
        let props: [u64; 6] =
            [u64::from(cl_handle_type(kind)), handle, CL_MEM_DEVICE_HANDLE_LIST_KHR, self.device as u64, CL_MEM_DEVICE_HANDLE_LIST_END_KHR, 0];
        let mut err = CL_SUCCESS;
        // SAFETY: a valid context, a zero-terminated property list naming one handle and our
        // device, no host pointer, a valid out-pointer.
        let mem = unsafe { create(self.context, props.as_ptr(), CL_MEM_READ_WRITE, size, std::ptr::null_mut(), &mut err) };
        if mem.is_null() || err != CL_SUCCESS {
            return Err(format!("importing GPU memory into OpenCL failed (clCreateBufferWithProperties: OpenCL error {err})"));
        }
        Ok(mem)
    }

    /// Hands imported buffers to OpenCL before the plug-in uses them
    /// (`clEnqueueAcquireExternalMemObjectsKHR`).
    pub fn acquire(&self, buffers: &[&ClBuffer<'_>]) -> Result<(), String> {
        self.external_op("clEnqueueAcquireExternalMemObjectsKHR", self.acquire, buffers)
    }

    /// Hands imported buffers back after the render (`clEnqueueReleaseExternalMemObjectsKHR`).
    pub fn release(&self, buffers: &[&ClBuffer<'_>]) -> Result<(), String> {
        self.external_op("clEnqueueReleaseExternalMemObjectsKHR", self.release, buffers)
    }

    fn external_op(&self, what: &str, f: Option<ExternalMemObjectsFn>, buffers: &[&ClBuffer<'_>]) -> Result<(), String> {
        let mut mems: Vec<ClMem> = buffers.iter().map(|b| b.external).filter(|m| !m.is_null()).collect();
        mems.sort_unstable();
        mems.dedup();
        let (Some(f), false) = (f, mems.is_empty()) else { return Ok(()) };
        let n = ClUint::try_from(mems.len()).map_err(|_| "too many buffers")?;
        // SAFETY: `mems` are live buffers created from external memory on this queue's
        // context; no events.
        check(what, unsafe { f(self.queue, n, mems.as_ptr(), 0, std::ptr::null(), std::ptr::null_mut()) })
    }
}

impl Drop for OpenCl {
    fn drop(&mut self) {
        // SAFETY: everything below is ours; buffers borrow `self`, so none is alive any more.
        unsafe {
            (self.api.finish)(self.queue);
            for (_, mem) in self.pool.get_mut().unwrap_or_else(PoisonError::into_inner).drain(..) {
                (self.api.release_mem)(mem as ClMem);
            }
            for (_, (mem, _)) in self.imports.get_mut().unwrap_or_else(PoisonError::into_inner).drain() {
                (self.api.release_mem)(mem as ClMem);
            }
            (self.api.release_queue)(self.queue);
            (self.api.release_context)(self.context);
        }
    }
}

fn cl_handle_type(kind: GpuHandleKind) -> ClUint {
    match kind {
        GpuHandleKind::VulkanOpaqueWin32 => CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_WIN32_KHR,
        GpuHandleKind::VulkanOpaqueFd => CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_FD_KHR,
        GpuHandleKind::D3d12Resource => CL_EXTERNAL_MEMORY_HANDLE_D3D12_RESOURCE_KHR,
    }
}

/// Closes an imported OS handle (Win32 handles; file descriptors are left alone, as on the CUDA
/// path).
fn close_handle(kind: GpuHandleKind, handle: u64) {
    #[cfg(windows)]
    if kind != GpuHandleKind::VulkanOpaqueFd && handle != 0 {
        // SAFETY: the handle was duplicated into this process for us, and is closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as usize as windows_sys::Win32::Foundation::HANDLE) };
    }
    #[cfg(not(windows))]
    let _ = (kind, handle);
}

fn create_queue(api: &Api, context: ClContext, device: ClDevice) -> Result<ClQueue, String> {
    let mut err = CL_SUCCESS;
    // In order, no profiling: the default (empty, zero-terminated) properties.
    let queue = if let Some(create) = api.create_queue_with_properties {
        let props = [0u64];
        // SAFETY: a valid context and device, a zero-terminated property list.
        unsafe { create(context, device, props.as_ptr(), &mut err) }
    } else if let Some(create) = api.create_queue {
        // SAFETY: as above (OpenCL 1.x entry point).
        unsafe { create(context, device, 0, &mut err) }
    } else {
        return Err("OpenCL has no clCreateCommandQueue".into());
    };
    if queue.is_null() || err != CL_SUCCESS {
        return Err(format!("creating an OpenCL command queue failed (OpenCL error {err})"));
    }
    Ok(queue)
}

/// The first GPU device that can import FilmCraft's memory, else the first GPU device.
fn choose_device(api: &Api) -> Result<Candidate, String> {
    let mut n = 0;
    // SAFETY: counting platforms with a valid out-pointer.
    check("clGetPlatformIDs", unsafe { (api.get_platform_ids)(0, std::ptr::null_mut(), &mut n) })?;
    let mut platforms = vec![std::ptr::null_mut(); n.min(64) as usize];
    let count = ClUint::try_from(platforms.len()).unwrap_or(0);
    // SAFETY: `platforms` has room for `count` ids.
    check("clGetPlatformIDs", unsafe { (api.get_platform_ids)(count, platforms.as_mut_ptr(), std::ptr::null_mut()) })?;
    let mut found = Vec::new();
    for &platform in &platforms {
        let mut n = 0;
        // SAFETY: counting the platform's GPU devices (an error means none).
        if unsafe { (api.get_device_ids)(platform, CL_DEVICE_TYPE_GPU, 0, std::ptr::null_mut(), &mut n) } != CL_SUCCESS || n == 0 {
            continue;
        }
        let mut devices = vec![std::ptr::null_mut(); n.min(64) as usize];
        let count = ClUint::try_from(devices.len()).unwrap_or(0);
        // SAFETY: `devices` has room for `count` ids.
        if unsafe { (api.get_device_ids)(platform, CL_DEVICE_TYPE_GPU, count, devices.as_mut_ptr(), std::ptr::null_mut()) } != CL_SUCCESS {
            continue;
        }
        let platform_name = info_string(api.get_platform_info, platform, CL_PLATFORM_NAME).unwrap_or_default();
        for device in devices {
            let extensions = info_string(api.get_device_info, device, CL_DEVICE_EXTENSIONS).unwrap_or_default();
            let has = |e: &str| extensions.split_ascii_whitespace().any(|x| x == e);
            let import_types =
                if has("cl_khr_external_memory") { device_uints(api, device, CL_DEVICE_EXTERNAL_MEMORY_IMPORT_HANDLE_TYPES_KHR) } else { Vec::new() };
            // A handle type counts only with its extension.
            let import_types: Vec<ClUint> = import_types
                .into_iter()
                .filter(|t| match *t {
                    CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_WIN32_KHR => has("cl_khr_external_memory_win32"),
                    CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_FD_KHR => has("cl_khr_external_memory_opaque_fd"),
                    CL_EXTERNAL_MEMORY_HANDLE_D3D12_RESOURCE_KHR => has("cl_khr_external_memory_dx"),
                    _ => false,
                })
                .collect();
            let name = info_string(api.get_device_info, device, CL_DEVICE_NAME).unwrap_or_else(|| "OpenCL GPU".into());
            let vendor = info_string(api.get_device_info, device, CL_DEVICE_VENDOR).unwrap_or_default();
            let version = info_string(api.get_device_info, device, CL_DEVICE_VERSION).unwrap_or_default();
            log::debug!("OpenCL device {name} ({vendor}, {version}, platform {platform_name}); imports {import_types:x?}");
            found.push(Candidate { platform, device, name: format!("{name} ({version}, {platform_name})"), import_types });
        }
    }
    let wanted = if cfg!(windows) { CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_WIN32_KHR } else { CL_EXTERNAL_MEMORY_HANDLE_OPAQUE_FD_KHR };
    let best = found.iter().position(|c| c.import_types.contains(&wanted)).unwrap_or(0);
    if found.is_empty() {
        return Err("no OpenCL GPU device".into());
    }
    Ok(found.swap_remove(best))
}

/// A string-valued `clGet*Info` query.
fn info_string<T: Copy>(f: InfoFn<T>, object: T, what: ClUint) -> Option<String> {
    let mut len = 0usize;
    // SAFETY: asking for the size only, with a valid out-pointer.
    if unsafe { f(object, what, 0, std::ptr::null_mut(), &mut len) } != CL_SUCCESS || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len.min(1 << 16)];
    // SAFETY: `buf` has room for `buf.len()` bytes.
    if unsafe { f(object, what, buf.len(), buf.as_mut_ptr().cast(), std::ptr::null_mut()) } != CL_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(buf.get(..end).unwrap_or_default()).trim().to_string())
}

fn device_uint(api: &Api, device: ClDevice, what: ClUint) -> Option<ClUint> {
    let mut v: ClUint = 0;
    // SAFETY: a `cl_uint` query into a `cl_uint`.
    let r = unsafe { (api.get_device_info)(device, what, std::mem::size_of::<ClUint>(), (&raw mut v).cast(), std::ptr::null_mut()) };
    (r == CL_SUCCESS).then_some(v)
}

/// A `cl_uint[]`-valued device query (empty when the device doesn't know it).
fn device_uints(api: &Api, device: ClDevice, what: ClUint) -> Vec<ClUint> {
    let mut len = 0usize;
    // SAFETY: asking for the size only.
    if unsafe { (api.get_device_info)(device, what, 0, std::ptr::null_mut(), &mut len) } != CL_SUCCESS {
        return Vec::new();
    }
    let mut v = vec![0 as ClUint; (len / std::mem::size_of::<ClUint>()).min(64)];
    let bytes = v.len() * std::mem::size_of::<ClUint>();
    // SAFETY: `v` has room for `bytes` bytes.
    if bytes == 0 || unsafe { (api.get_device_info)(device, what, bytes, v.as_mut_ptr().cast(), std::ptr::null_mut()) } != CL_SUCCESS {
        return Vec::new();
    }
    v
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// Ours; back to the pool on drop.
    Pool,
    /// The cached import itself; kept.
    Borrowed,
    /// A sub-buffer of an import; released on drop.
    Release,
}

/// An OpenCL buffer.
pub struct ClBuffer<'a> {
    cl: &'a OpenCl,
    mem: ClMem,
    pub len: usize,
    owner: Owner,
    /// The imported buffer this one lies in (acquired around a render), or null.
    external: ClMem,
}

impl ClBuffer<'_> {
    /// The `cl_mem`, as the pointer OFX's `kOfxImagePropData` carries.
    pub fn handle(&self) -> usize {
        self.mem as usize
    }

    pub fn upload(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("upload larger than the buffer".into());
        }
        // SAFETY: blocking write of `data.len()` ≤ `len` bytes from a live slice.
        check("clEnqueueWriteBuffer", unsafe {
            (self.cl.api.write_buffer)(self.cl.queue, self.mem, CL_TRUE, 0, data.len(), data.as_ptr().cast(), 0, std::ptr::null(), std::ptr::null_mut())
        })
    }

    pub fn download(&self, data: &mut [u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("download larger than the buffer".into());
        }
        // SAFETY: blocking read of `data.len()` ≤ `len` bytes into a live slice.
        check("clEnqueueReadBuffer", unsafe {
            (self.cl.api.read_buffer)(self.cl.queue, self.mem, CL_TRUE, 0, data.len(), data.as_mut_ptr().cast(), 0, std::ptr::null(), std::ptr::null_mut())
        })
    }

    pub fn copy_from(&self, other: &ClBuffer<'_>) -> Result<(), String> {
        let n = self.len.min(other.len);
        if n == 0 || self.mem == other.mem {
            return Ok(());
        }
        // SAFETY: both buffers have at least `n` bytes; queued on our in-order queue.
        check("clEnqueueCopyBuffer", unsafe {
            (self.cl.api.copy_buffer)(self.cl.queue, other.mem, self.mem, 0, 0, n, 0, std::ptr::null(), std::ptr::null_mut())
        })
    }
}

impl ClBuffer<'_> {
    /// Copies `rect` of `src` into this buffer (both pitched; checked to lie inside both).
    pub fn copy_rect_from(&self, src: &ClBuffer<'_>, rect: &crate::region::Rect2d) -> Result<(), String> {
        if !rect.fits(src.len, self.len) {
            return Err("2D copy outside its buffers".into());
        }
        if rect.width == 0 || rect.rows == 0 {
            return Ok(());
        }
        let copy = self.cl.api.copy_buffer_rect.ok_or("this OpenCL lacks clEnqueueCopyBufferRect")?;
        let origin = |offset: usize, pitch: usize| [offset % pitch.max(1), offset / pitch.max(1), 0];
        let (so, d_o) = (origin(rect.src_offset, rect.src_pitch), origin(rect.dst_offset, rect.dst_pitch));
        let region = [rect.width, rect.rows, 1];
        // SAFETY: rows that `fits` checked lie inside both buffers; queued on our in-order queue.
        check("clEnqueueCopyBufferRect", unsafe {
            copy(
                self.cl.queue,
                src.mem,
                self.mem,
                so.as_ptr(),
                d_o.as_ptr(),
                region.as_ptr(),
                rect.src_pitch,
                0,
                rect.dst_pitch,
                0,
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        })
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
        let write = self.cl.api.write_buffer_rect.ok_or("this OpenCL lacks clEnqueueWriteBufferRect")?;
        let zeros = vec![0u8; width.checked_mul(rows).ok_or("2D clear too large")?];
        let origin = [offset % pitch.max(1), offset / pitch.max(1), 0];
        let host = [0usize; 3];
        let region = [width, rows, 1];
        // SAFETY: a blocking write of rows that `fits` checked lie inside the buffer, from a
        // live host buffer of exactly `width × rows` bytes.
        check("clEnqueueWriteBufferRect", unsafe {
            write(
                self.cl.queue,
                self.mem,
                CL_TRUE,
                origin.as_ptr(),
                host.as_ptr(),
                region.as_ptr(),
                pitch,
                0,
                width,
                0,
                zeros.as_ptr().cast(),
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        })
    }
}

impl Drop for ClBuffer<'_> {
    fn drop(&mut self) {
        match self.owner {
            Owner::Borrowed => {}
            Owner::Release => {
                // SAFETY: a sub-buffer of ours, released once; OpenCL keeps it alive until
                // queued work using it is done.
                unsafe { (self.cl.api.release_mem)(self.mem) };
            }
            Owner::Pool => {
                let mut pool = self.cl.pool.lock().unwrap_or_else(PoisonError::into_inner);
                pool.push((self.len, self.mem as usize));
                // Keep a few frames' worth; free the oldest.
                while pool.len() > 8 {
                    let (_, old) = pool.remove(0);
                    // SAFETY: created by `clCreateBuffer`, no longer referenced, released once.
                    unsafe { (self.cl.api.release_mem)(old as ClMem) };
                }
            }
        }
    }
}
