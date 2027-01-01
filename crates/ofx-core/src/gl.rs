//! OpenGL for plug-ins that render with the OFX OpenGL render suite
//! (`kOfxImageEffectPropOpenGLRenderSupported`) and for interacts that draw with OpenGL (V1
//! overlays, parameter interacts without the Draw Suite).
//!
//! The helper opens one offscreen context on first use, never before: on Windows a legacy
//! (compatibility profile) WGL context on a hidden window, which is what OFX plug-ins expect
//! (fixed-function calls next to shaders). Rendering and drawing go into framebuffer objects, so
//! the window's own surface is never used. Other operating systems have no OpenGL here yet;
//! plug-ins render on the CPU there.
//!
//! Pictures live in GL buffer objects ([`GlBuffer`], the same role CUDA device memory and
//! OpenCL buffers have, so the render path is shared): uploaded from shared memory on the CPU
//! chain, or FilmCraft's exported GPU memory imported with `GL_EXT_memory_object` and
//! `GL_EXT_memory_object_win32`. A texture is made from a buffer when the plug-in loads it
//! (`clipLoadTexture`, a copy on the GPU through a pixel unpack buffer), and the output texture
//! the plug-in renders into is copied back into the output buffer (a pixel pack buffer).
//!
//! The entry points are transcribed by hand from the Khronos registry (`gl.xml`, Apache-2.0,
//! <https://github.com/KhronosGroup/OpenGL-Registry>) and Microsoft's `wingdi.h` WGL
//! declarations: about forty functions, which is less to review than a binding crate, and the
//! same way the helper reaches CUDA and OpenCL. `opengl32.dll` is loaded at run time
//! (`libloading`), so a helper that never needs OpenGL never loads a driver.

#![allow(unsafe_code)]
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::{Mutex, PoisonError};

use ofx_protocol::{GlView, GpuHandleKind, OverlayPixels, opaque_bounds, pack_rgba};

type GLenum = u32;
type GLuint = u32;
type GLint = i32;
type GLsizei = i32;
type GLbitfield = u32;
type GLsizeiptr = isize;
type GLintptr = isize;

const GL_NO_ERROR: GLenum = 0;
const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_RGBA: GLenum = 0x1908;
const GL_ALPHA: GLenum = 0x1906;
const GL_FLOAT: GLenum = 0x1406;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_RGBA8: GLint = 0x8058;
const GL_RGBA16: GLint = 0x805B;
const GL_RGBA16F: GLint = 0x881A;
const GL_RGBA32F: GLint = 0x8814;
const GL_ALPHA8: GLint = 0x803C;
const GL_ALPHA16: GLint = 0x803E;
const GL_ALPHA16F: GLint = 0x881C;
const GL_ALPHA32F: GLint = 0x8816;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_LINEAR: GLint = 0x2601;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_UNPACK_ROW_LENGTH: GLenum = 0x0CF2;
const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
const GL_UNPACK_SKIP_ROWS: GLenum = 0x0CF3;
const GL_UNPACK_SKIP_PIXELS: GLenum = 0x0CF4;
const GL_PACK_ROW_LENGTH: GLenum = 0x0D02;
const GL_PACK_ALIGNMENT: GLenum = 0x0D05;
const GL_PACK_SKIP_ROWS: GLenum = 0x0D03;
const GL_PACK_SKIP_PIXELS: GLenum = 0x0D04;
const GL_PIXEL_PACK_BUFFER: GLenum = 0x88EB;
const GL_PIXEL_UNPACK_BUFFER: GLenum = 0x88EC;
const GL_COPY_READ_BUFFER: GLenum = 0x8F36;
const GL_COPY_WRITE_BUFFER: GLenum = 0x8F37;
const GL_DYNAMIC_COPY: GLenum = 0x88EA;
const GL_FRAMEBUFFER: GLenum = 0x8D40;
const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;
const GL_COLOR_BUFFER_BIT: GLbitfield = 0x4000;
const GL_MODELVIEW: GLenum = 0x1700;
const GL_PROJECTION: GLenum = 0x1701;
const GL_TEXTURE: GLenum = 0x1702;
const GL_MODELVIEW_STACK_DEPTH: GLenum = 0x0BA3;
const GL_PROJECTION_STACK_DEPTH: GLenum = 0x0BA4;
const GL_TEXTURE_STACK_DEPTH: GLenum = 0x0BA5;
const GL_ATTRIB_STACK_DEPTH: GLenum = 0x0BB0;
const GL_CLIENT_ATTRIB_STACK_DEPTH: GLenum = 0x0BB1;
const GL_MAX_TEXTURE_SIZE: GLenum = 0x0D33;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_VENDOR: GLenum = 0x1F00;
const GL_RENDERER: GLenum = 0x1F01;
const GL_VERSION: GLenum = 0x1F02;
const GL_EXTENSIONS: GLenum = 0x1F03;
const DISABLED_STATES: [GLenum; 8] = [
    0x0B71, // GL_DEPTH_TEST
    0x0C11, // GL_SCISSOR_TEST
    0x0BE2, // GL_BLEND
    0x0DE1, // GL_TEXTURE_2D
    0x0B44, // GL_CULL_FACE
    0x0B50, // GL_LIGHTING
    0x0B90, // GL_STENCIL_TEST
    0x0BC0, // GL_ALPHA_TEST
];
// GL_EXT_memory_object, GL_EXT_memory_object_win32 / _fd
const GL_DEDICATED_MEMORY_OBJECT_EXT: GLenum = 0x9581;
const GL_HANDLE_TYPE_OPAQUE_FD_EXT: GLenum = 0x9586;
const GL_HANDLE_TYPE_OPAQUE_WIN32_EXT: GLenum = 0x9587;
const GL_HANDLE_TYPE_D3D12_RESOURCE_EXT: GLenum = 0x958A;

/// The GL entry points the helper calls (`system` is C on x64).
struct Api {
    get_error: unsafe extern "system" fn() -> GLenum,
    get_string: unsafe extern "system" fn(GLenum) -> *const u8,
    get_integerv: unsafe extern "system" fn(GLenum, *mut GLint),
    viewport: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    matrix_mode: unsafe extern "system" fn(GLenum),
    load_identity: unsafe extern "system" fn(),
    ortho: unsafe extern "system" fn(f64, f64, f64, f64, f64, f64),
    pop_matrix: unsafe extern "system" fn(),
    pop_attrib: unsafe extern "system" fn(),
    pop_client_attrib: unsafe extern "system" fn(),
    clear_color: unsafe extern "system" fn(f32, f32, f32, f32),
    clear: unsafe extern "system" fn(GLbitfield),
    color4f: unsafe extern "system" fn(f32, f32, f32, f32),
    color_mask: unsafe extern "system" fn(u8, u8, u8, u8),
    line_width: unsafe extern "system" fn(f32),
    disable: unsafe extern "system" fn(GLenum),
    scissor: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei),
    draw_buffer: unsafe extern "system" fn(GLenum),
    read_buffer: unsafe extern "system" fn(GLenum),
    gen_textures: unsafe extern "system" fn(GLsizei, *mut GLuint),
    delete_textures: unsafe extern "system" fn(GLsizei, *const GLuint),
    bind_texture: unsafe extern "system" fn(GLenum, GLuint),
    tex_image_2d: unsafe extern "system" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    tex_parameteri: unsafe extern "system" fn(GLenum, GLenum, GLint),
    get_tex_image: unsafe extern "system" fn(GLenum, GLint, GLenum, GLenum, *mut c_void),
    pixel_storei: unsafe extern "system" fn(GLenum, GLint),
    read_pixels: unsafe extern "system" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    finish: unsafe extern "system" fn(),
    // GL 1.5 – 3.1 (core in every driver this is worth trying on; looked up by name)
    gen_buffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    delete_buffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    bind_buffer: unsafe extern "system" fn(GLenum, GLuint),
    buffer_data: unsafe extern "system" fn(GLenum, GLsizeiptr, *const c_void, GLenum),
    buffer_sub_data: unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, *const c_void),
    get_buffer_sub_data: unsafe extern "system" fn(GLenum, GLintptr, GLsizeiptr, *mut c_void),
    copy_buffer_sub_data: Option<unsafe extern "system" fn(GLenum, GLenum, GLintptr, GLintptr, GLsizeiptr)>,
    gen_framebuffers: unsafe extern "system" fn(GLsizei, *mut GLuint),
    delete_framebuffers: unsafe extern "system" fn(GLsizei, *const GLuint),
    bind_framebuffer: unsafe extern "system" fn(GLenum, GLuint),
    framebuffer_texture_2d: unsafe extern "system" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    check_framebuffer_status: unsafe extern "system" fn(GLenum) -> GLenum,
    use_program: Option<unsafe extern "system" fn(GLuint)>,
    active_texture: Option<unsafe extern "system" fn(GLenum)>,
    // GL_EXT_memory_object (+ _win32)
    create_memory_objects: Option<unsafe extern "system" fn(GLsizei, *mut GLuint)>,
    delete_memory_objects: Option<unsafe extern "system" fn(GLsizei, *const GLuint)>,
    memory_object_parameteriv: Option<unsafe extern "system" fn(GLuint, GLenum, *const GLint)>,
    import_memory_win32_handle: Option<unsafe extern "system" fn(GLuint, u64, GLenum, *mut c_void)>,
    buffer_storage_mem: Option<unsafe extern "system" fn(GLenum, GLsizeiptr, GLuint, u64)>,
}

/// The offscreen OpenGL context, current on the helper's request thread while it is used.
pub struct Gl {
    api: Api,
    ctx: platform::Context,
    /// Renderer, version and vendor, for the log.
    pub description: String,
    /// `GL_MAX_TEXTURE_SIZE`.
    pub max_texture: i32,
    /// Handle types FilmCraft's memory can be imported as (`GL_EXT_memory_object_win32`).
    import_types: Vec<GpuHandleKind>,
    /// Freed buffers, kept for the next frame of the same size: (bytes, buffer name).
    pool: Mutex<Vec<(usize, GLuint)>>,
    /// Memory imported from FilmCraft, by allocation id: (memory object, size).
    imports: Mutex<HashMap<u64, (GLuint, u64)>>,
    /// The framebuffer overlays draw into, kept while their size stays: (fbo, texture, w, h).
    overlay_target: Mutex<Option<(GLuint, GLuint, i32, i32)>>,
}

fn check_errors(api: &Api, what: &str) -> Result<(), String> {
    let mut first = None;
    for _ in 0..16 {
        // SAFETY: a value-only query on the current context.
        let e = unsafe { (api.get_error)() };
        if e == GL_NO_ERROR {
            break;
        }
        first.get_or_insert(e);
    }
    match first {
        None => Ok(()),
        Some(e) => Err(format!("{what} failed (OpenGL error 0x{e:04x})")),
    }
}

impl Gl {
    /// Opens the offscreen context and loads the entry points, or explains why it can't.
    // (each transmute's target is the `Api` field it initialises, which spells the signature)
    #[allow(clippy::missing_transmute_annotations)]
    pub fn open() -> Result<Gl, String> {
        let ctx = platform::Context::create()?;
        let get = |name: &str| ctx.proc_address(name);
        macro_rules! sym {
            ($($name:literal),+) => {{
                let p = [$($name),+].into_iter().map(|n| get(n)).find(|p| !p.is_null());
                match p {
                    // SAFETY: the address is the named entry point of the current context, whose
                    // signature the field type transcribes from gl.xml.
                    Some(p) => unsafe { std::mem::transmute::<*const c_void, _>(p) },
                    None => return Err(format!("this OpenGL lacks {}", [$($name),+][0])),
                }
            }};
        }
        macro_rules! opt_sym {
            ($($name:literal),+) => {{
                let p = [$($name),+].into_iter().map(|n| get(n)).find(|p| !p.is_null());
                // SAFETY: as in `sym!`.
                p.map(|p| unsafe { std::mem::transmute::<*const c_void, _>(p) })
            }};
        }
        let api = Api {
            get_error: sym!("glGetError"),
            get_string: sym!("glGetString"),
            get_integerv: sym!("glGetIntegerv"),
            viewport: sym!("glViewport"),
            matrix_mode: sym!("glMatrixMode"),
            load_identity: sym!("glLoadIdentity"),
            ortho: sym!("glOrtho"),
            pop_matrix: sym!("glPopMatrix"),
            pop_attrib: sym!("glPopAttrib"),
            pop_client_attrib: sym!("glPopClientAttrib"),
            clear_color: sym!("glClearColor"),
            clear: sym!("glClear"),
            color4f: sym!("glColor4f"),
            color_mask: sym!("glColorMask"),
            line_width: sym!("glLineWidth"),
            disable: sym!("glDisable"),
            scissor: sym!("glScissor"),
            draw_buffer: sym!("glDrawBuffer"),
            read_buffer: sym!("glReadBuffer"),
            gen_textures: sym!("glGenTextures"),
            delete_textures: sym!("glDeleteTextures"),
            bind_texture: sym!("glBindTexture"),
            tex_image_2d: sym!("glTexImage2D"),
            tex_parameteri: sym!("glTexParameteri"),
            get_tex_image: sym!("glGetTexImage"),
            pixel_storei: sym!("glPixelStorei"),
            read_pixels: sym!("glReadPixels"),
            finish: sym!("glFinish"),
            gen_buffers: sym!("glGenBuffers", "glGenBuffersARB"),
            delete_buffers: sym!("glDeleteBuffers", "glDeleteBuffersARB"),
            bind_buffer: sym!("glBindBuffer", "glBindBufferARB"),
            buffer_data: sym!("glBufferData", "glBufferDataARB"),
            buffer_sub_data: sym!("glBufferSubData", "glBufferSubDataARB"),
            get_buffer_sub_data: sym!("glGetBufferSubData", "glGetBufferSubDataARB"),
            copy_buffer_sub_data: opt_sym!("glCopyBufferSubData"),
            gen_framebuffers: sym!("glGenFramebuffers", "glGenFramebuffersEXT"),
            delete_framebuffers: sym!("glDeleteFramebuffers", "glDeleteFramebuffersEXT"),
            bind_framebuffer: sym!("glBindFramebuffer", "glBindFramebufferEXT"),
            framebuffer_texture_2d: sym!("glFramebufferTexture2D", "glFramebufferTexture2DEXT"),
            check_framebuffer_status: sym!("glCheckFramebufferStatus", "glCheckFramebufferStatusEXT"),
            use_program: opt_sym!("glUseProgram"),
            active_texture: opt_sym!("glActiveTexture", "glActiveTextureARB"),
            create_memory_objects: opt_sym!("glCreateMemoryObjectsEXT"),
            delete_memory_objects: opt_sym!("glDeleteMemoryObjectsEXT"),
            memory_object_parameteriv: opt_sym!("glMemoryObjectParameterivEXT"),
            import_memory_win32_handle: opt_sym!("glImportMemoryWin32HandleEXT"),
            buffer_storage_mem: opt_sym!("glBufferStorageMemEXT"),
        };
        let string = |what: GLenum| -> String {
            // SAFETY: glGetString returns NULL or a static NUL-terminated string.
            let p = unsafe { (api.get_string)(what) };
            if p.is_null() {
                return String::new();
            }
            // SAFETY: non-null: a NUL-terminated string owned by the driver.
            unsafe { std::ffi::CStr::from_ptr(p.cast::<c_char>()) }.to_string_lossy().into_owned()
        };
        let version = string(GL_VERSION);
        let major = version.split(|c: char| !c.is_ascii_digit()).find(|s| !s.is_empty()).and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
        let description = format!("{} ({}, {})", string(GL_RENDERER), version, string(GL_VENDOR));
        if major < 3 {
            return Err(format!("OpenGL 3.0 or later is needed for float framebuffers; this is {description}"));
        }
        let extensions = string(GL_EXTENSIONS);
        let has = |e: &str| extensions.split_ascii_whitespace().any(|x| x == e);
        let mut max_texture = 0;
        // SAFETY: an integer query into a valid out-pointer.
        unsafe { (api.get_integerv)(GL_MAX_TEXTURE_SIZE, &mut max_texture) };
        let memory = has("GL_EXT_memory_object")
            && api.create_memory_objects.is_some()
            && api.delete_memory_objects.is_some()
            && api.memory_object_parameteriv.is_some()
            && api.buffer_storage_mem.is_some()
            && api.copy_buffer_sub_data.is_some();
        let import_types = if memory && has("GL_EXT_memory_object_win32") && api.import_memory_win32_handle.is_some() {
            vec![GpuHandleKind::VulkanOpaqueWin32, GpuHandleKind::D3d12Resource]
        } else {
            Vec::new()
        };
        check_errors(&api, "opening OpenGL")?;
        Ok(Gl {
            api,
            ctx,
            description,
            max_texture: max_texture.max(0),
            import_types,
            pool: Mutex::new(Vec::new()),
            imports: Mutex::new(HashMap::new()),
            overlay_target: Mutex::new(None),
        })
    }

    /// Makes the context current on this thread (a plug-in may have made one of its own
    /// current meanwhile).
    pub fn make_current(&self) -> Result<(), String> {
        self.ctx.make_current()
    }

    pub fn can_import(&self, kind: GpuHandleKind) -> bool {
        self.import_types.contains(&kind)
    }

    /// Whether FilmCraft's exported memory on this OS can be imported (Vulkan opaque handles).
    pub fn can_import_filmcraft_memory(&self) -> bool {
        self.can_import(if cfg!(windows) { GpuHandleKind::VulkanOpaqueWin32 } else { GpuHandleKind::VulkanOpaqueFd })
    }

    /// Errors a plug-in left behind, read and logged so they aren't taken for the host's.
    pub fn drain_errors(&self, who: &str) {
        if let Err(e) = check_errors(&self.api, who) {
            log::debug!("{e}");
        }
    }

    /// All queued work done (FilmCraft reads the output once the reply arrives).
    pub fn finish(&self) -> Result<(), String> {
        self.make_current()?;
        // SAFETY: no arguments; the context is current.
        unsafe { (self.api.finish)() };
        check_errors(&self.api, "glFinish")
    }

    /// Drops the pooled buffers (`flushResources`).
    pub fn flush(&self) -> bool {
        let pooled: Vec<(usize, GLuint)> = std::mem::take(&mut *self.pool.lock().unwrap_or_else(PoisonError::into_inner));
        if self.make_current().is_err() {
            return false;
        }
        for (_, b) in &pooled {
            // SAFETY: a buffer of ours nobody refers to any more.
            unsafe { (self.api.delete_buffers)(1, b) };
        }
        !pooled.is_empty()
    }

    fn new_buffer(&self) -> Result<GLuint, String> {
        let mut b = 0;
        // SAFETY: one name into a valid out-pointer.
        unsafe { (self.api.gen_buffers)(1, &mut b) };
        if b == 0 { Err("glGenBuffers gave no buffer".into()) } else { Ok(b) }
    }

    pub fn alloc(&self, bytes: usize) -> Result<GlBuffer<'_>, String> {
        let bytes = bytes.max(1);
        {
            let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(i) = pool.iter().position(|(len, _)| *len == bytes) {
                let (_, name) = pool.swap_remove(i);
                return Ok(GlBuffer { gl: self, name, len: bytes, owner: Owner::Pool });
            }
        }
        self.make_current()?;
        let size = GLsizeiptr::try_from(bytes).map_err(|_| "buffer too large")?;
        let name = self.new_buffer()?;
        // SAFETY: a buffer of ours bound to a copy target, storage of `size` bytes, no data.
        unsafe {
            (self.api.bind_buffer)(GL_COPY_WRITE_BUFFER, name);
            (self.api.buffer_data)(GL_COPY_WRITE_BUFFER, size, std::ptr::null(), GL_DYNAMIC_COPY);
            (self.api.bind_buffer)(GL_COPY_WRITE_BUFFER, 0);
        }
        if let Err(e) = check_errors(&self.api, &format!("allocating {bytes} bytes of OpenGL memory")) {
            // SAFETY: our own buffer, unused.
            unsafe { (self.api.delete_buffers)(1, &name) };
            return Err(e);
        }
        Ok(GlBuffer { gl: self, name, len: bytes, owner: Owner::Pool })
    }

    /// A buffer on FilmCraft's allocation `id` (imported on first use, kept after), `offset`
    /// bytes in, valid for `bytes`. Takes ownership of `handle` (a duplicate made for this
    /// process): it is closed once imported (GL doesn't take ownership of NT handles), or at once
    /// when `id` is known already.
    pub fn import_cached(
        &self,
        id: u64,
        kind: GpuHandleKind,
        handle: u64,
        size: u64,
        dedicated: bool,
        offset: u64,
        bytes: u64,
    ) -> Result<GlBuffer<'_>, String> {
        let result = self.import_inner(id, kind, handle, size, dedicated, offset, bytes);
        close_handle(kind, handle);
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn import_inner(&self, id: u64, kind: GpuHandleKind, handle: u64, size: u64, dedicated: bool, offset: u64, bytes: u64) -> Result<GlBuffer<'_>, String> {
        self.make_current()?;
        let (Some(create), Some(delete), Some(param), Some(import), Some(storage)) = (
            self.api.create_memory_objects,
            self.api.delete_memory_objects,
            self.api.memory_object_parameteriv,
            self.api.import_memory_win32_handle,
            self.api.buffer_storage_mem,
        ) else {
            return Err("this OpenGL driver can't import external memory (no GL_EXT_memory_object_win32)".into());
        };
        if !self.can_import(kind) {
            return Err(format!("OpenGL can't import {kind:?} memory"));
        }
        let mut imports = self.imports.lock().unwrap_or_else(PoisonError::into_inner);
        let (memory, alloc) = match imports.get(&id).copied() {
            Some(known) => known,
            None => {
                if imports.len() >= 32 {
                    for (_, (m, _)) in imports.drain() {
                        // SAFETY: an import of ours no buffer refers to now (buffers on it are
                        // deleted when each request ends).
                        unsafe { delete(1, &m) };
                    }
                }
                let mut m = 0;
                // SAFETY: one memory object name into a valid out-pointer.
                unsafe { create(1, &mut m) };
                if m == 0 {
                    return Err("glCreateMemoryObjectsEXT gave no memory object".into());
                }
                let gl_kind = match kind {
                    GpuHandleKind::VulkanOpaqueWin32 => GL_HANDLE_TYPE_OPAQUE_WIN32_EXT,
                    GpuHandleKind::D3d12Resource => GL_HANDLE_TYPE_D3D12_RESOURCE_EXT,
                    GpuHandleKind::VulkanOpaqueFd => GL_HANDLE_TYPE_OPAQUE_FD_EXT,
                };
                // A D3D12 resource is always dedicated memory.
                let flag: GLint = i32::from(dedicated || kind == GpuHandleKind::D3d12Resource);
                // SAFETY: our memory object, a valid parameter pointer, then the import of an NT
                // handle duplicated into this process for us (still open: closed by the caller).
                unsafe {
                    param(m, GL_DEDICATED_MEMORY_OBJECT_EXT, &flag);
                    import(m, size, gl_kind, handle as usize as *mut c_void);
                }
                if let Err(e) = check_errors(&self.api, "importing GPU memory into OpenGL (glImportMemoryWin32HandleEXT)") {
                    // SAFETY: our memory object, unused.
                    unsafe { delete(1, &m) };
                    return Err(e);
                }
                imports.insert(id, (m, size));
                (m, size)
            }
        };
        let end = offset.checked_add(bytes).ok_or("offset overflows")?;
        if end > alloc {
            return Err(format!("image of {bytes} bytes at {offset} lies outside its {alloc}-byte GPU allocation"));
        }
        let len = usize::try_from(bytes).map_err(|_| "image too large")?;
        let size = GLsizeiptr::try_from(bytes.max(1)).map_err(|_| "image too large")?;
        let name = self.new_buffer()?;
        // SAFETY: a new buffer of ours given storage in the imported memory object, `bytes` from
        // `offset` (checked to lie inside the allocation above).
        unsafe {
            (self.api.bind_buffer)(GL_COPY_WRITE_BUFFER, name);
            storage(GL_COPY_WRITE_BUFFER, size, memory, offset);
            (self.api.bind_buffer)(GL_COPY_WRITE_BUFFER, 0);
        }
        if let Err(e) = check_errors(&self.api, "binding imported GPU memory to an OpenGL buffer (glBufferStorageMemEXT)") {
            // SAFETY: our own buffer, unused.
            unsafe { (self.api.delete_buffers)(1, &name) };
            return Err(e);
        }
        Ok(GlBuffer { gl: self, name, len, owner: Owner::Release })
    }

    /// Resets the state a plug-in may rely on (or have left behind) and binds framebuffer `fbo`
    /// of `w` × `h` pixels, with an orthographic projection of `ortho` (left, right, bottom,
    /// top) onto it, cleared to transparent black.
    fn reset_state(&self, fbo: GLuint, w: i32, h: i32, ortho: [f64; 4]) {
        let a = &self.api;
        // SAFETY: value-only state calls on the current context; `fbo` is ours.
        unsafe {
            (a.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
            (a.draw_buffer)(GL_COLOR_ATTACHMENT0);
            (a.read_buffer)(GL_COLOR_ATTACHMENT0);
            (a.viewport)(0, 0, w, h);
            (a.scissor)(0, 0, w, h);
            for mode in [GL_TEXTURE, GL_PROJECTION, GL_MODELVIEW] {
                (a.matrix_mode)(mode);
                (a.load_identity)();
            }
            (a.matrix_mode)(GL_PROJECTION);
            (a.ortho)(ortho[0], ortho[1], ortho[2], ortho[3], -1.0, 1.0);
            (a.matrix_mode)(GL_MODELVIEW);
            for s in DISABLED_STATES {
                (a.disable)(s);
            }
            if let Some(f) = a.active_texture {
                f(GL_TEXTURE0);
            }
            if let Some(f) = a.use_program {
                f(0);
            }
            (a.bind_texture)(GL_TEXTURE_2D, 0);
            (a.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
            (a.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
            (a.color_mask)(1, 1, 1, 1);
            (a.color4f)(1.0, 1.0, 1.0, 1.0);
            (a.line_width)(1.0);
            (a.clear_color)(0.0, 0.0, 0.0, 0.0);
            (a.clear)(GL_COLOR_BUFFER_BIT);
        }
        self.reset_pixel_store();
    }

    fn reset_pixel_store(&self) {
        // SAFETY: value-only pixel-store calls on the current context.
        unsafe {
            for p in [GL_UNPACK_ROW_LENGTH, GL_UNPACK_SKIP_ROWS, GL_UNPACK_SKIP_PIXELS, GL_PACK_ROW_LENGTH, GL_PACK_SKIP_ROWS, GL_PACK_SKIP_PIXELS] {
                (self.api.pixel_storei)(p, 0);
            }
            (self.api.pixel_storei)(GL_UNPACK_ALIGNMENT, 4);
            (self.api.pixel_storei)(GL_PACK_ALIGNMENT, 4);
        }
    }

    /// Pops what a plug-in pushed and didn't pop (matrices, attributes), so a careless one can't
    /// overflow the stacks over many renders.
    fn unwind_stacks(&self) {
        let a = &self.api;
        let depth = |what: GLenum| {
            let mut v = 0;
            // SAFETY: an integer query into a valid out-pointer.
            unsafe { (a.get_integerv)(what, &mut v) };
            v.clamp(0, 1024)
        };
        // SAFETY: value-only calls; each pops one level that the query says exists.
        unsafe {
            for _ in 0..depth(GL_ATTRIB_STACK_DEPTH) {
                (a.pop_attrib)();
            }
            for _ in 0..depth(GL_CLIENT_ATTRIB_STACK_DEPTH) {
                (a.pop_client_attrib)();
            }
            for (mode, what) in [(GL_MODELVIEW, GL_MODELVIEW_STACK_DEPTH), (GL_PROJECTION, GL_PROJECTION_STACK_DEPTH), (GL_TEXTURE, GL_TEXTURE_STACK_DEPTH)] {
                (a.matrix_mode)(mode);
                for _ in 1..depth(what) {
                    (a.pop_matrix)();
                }
            }
            (a.matrix_mode)(GL_MODELVIEW);
        }
    }

    /// A framebuffer with a new `internal`-format texture of `w` × `h` attached: (fbo, texture).
    fn framebuffer(&self, w: i32, h: i32, internal: GLint, kind: GLenum) -> Result<(GLuint, GLuint), String> {
        let tex = self.texture(w, h, internal, GL_RGBA, kind, 0, None)?;
        let mut fbo = 0;
        // SAFETY: one name into a valid out-pointer, then binding and attaching our texture.
        let status = unsafe {
            (self.api.gen_framebuffers)(1, &mut fbo);
            (self.api.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
            (self.api.framebuffer_texture_2d)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0);
            (self.api.check_framebuffer_status)(GL_FRAMEBUFFER)
        };
        if status != GL_FRAMEBUFFER_COMPLETE || fbo == 0 {
            self.delete_framebuffer(fbo, tex);
            return Err(format!("an OpenGL framebuffer of {w} × {h} is incomplete (0x{status:04x})"));
        }
        check_errors(&self.api, "making an OpenGL framebuffer").inspect_err(|_| self.delete_framebuffer(fbo, tex))?;
        Ok((fbo, tex))
    }

    fn delete_framebuffer(&self, fbo: GLuint, tex: GLuint) {
        // SAFETY: names of ours (0 is ignored by GL).
        unsafe {
            (self.api.bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (self.api.delete_framebuffers)(1, &fbo);
            (self.api.delete_textures)(1, &tex);
        }
    }

    /// A new texture of `w` × `h`, filled from buffer `from` (rows `row_pixels` apart; `None`:
    /// left undefined) in `format` / `kind` pixels.
    #[allow(clippy::too_many_arguments)]
    fn texture(&self, w: i32, h: i32, internal: GLint, format: GLenum, kind: GLenum, row_pixels: i32, from: Option<GLuint>) -> Result<GLuint, String> {
        if w <= 0 || h <= 0 || w > self.max_texture || h > self.max_texture {
            return Err(format!("a {w} × {h} texture is beyond this OpenGL's {} pixels", self.max_texture));
        }
        let mut tex = 0;
        // SAFETY: one name into a valid out-pointer; parameters are values. With a pixel unpack
        // buffer bound the data pointer is an offset into it (0), and the buffer holds the rows
        // (checked by the caller); without one no data is read.
        unsafe {
            (self.api.gen_textures)(1, &mut tex);
            (self.api.bind_texture)(GL_TEXTURE_2D, tex);
            for (p, v) in [
                (GL_TEXTURE_MIN_FILTER, GL_LINEAR),
                (GL_TEXTURE_MAG_FILTER, GL_LINEAR),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE),
                (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                (self.api.tex_parameteri)(GL_TEXTURE_2D, p, v);
            }
            self.reset_pixel_store();
            (self.api.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, from.unwrap_or(0));
            if from.is_some() {
                (self.api.pixel_storei)(GL_UNPACK_ROW_LENGTH, row_pixels);
            }
            (self.api.tex_image_2d)(GL_TEXTURE_2D, 0, internal, w, h, 0, format, kind, std::ptr::null());
            (self.api.bind_buffer)(GL_PIXEL_UNPACK_BUFFER, 0);
            (self.api.pixel_storei)(GL_UNPACK_ROW_LENGTH, 0);
            (self.api.bind_texture)(GL_TEXTURE_2D, 0);
        }
        if let Err(e) = check_errors(&self.api, &format!("making a {w} × {h} OpenGL texture")) {
            // SAFETY: our own texture, unused.
            unsafe { (self.api.delete_textures)(1, &tex) };
            return Err(e);
        }
        Ok(tex)
    }

    /// The texture `clipLoadTexture` hands a plug-in for an image in `buf` (`bounds`, rows
    /// `row_bytes` apart, RGBA or alpha float), in `depth` (`OfxBitDepth…`; float when the
    /// plug-in asks for none or one FilmCraft doesn't know): (texture, the depth it has).
    /// (GL checks the rows lie inside the buffer: reading past its end is an error, not a read.)
    pub fn image_texture(&self, buf: GLuint, bounds: [i32; 4], row_bytes: i32, alpha: bool, depth: Option<&str>) -> Result<(GLuint, &'static str), String> {
        self.make_current()?;
        let (w, h) = (bounds[2].saturating_sub(bounds[0]), bounds[3].saturating_sub(bounds[1]));
        let px = if alpha { 4 } else { 16 };
        let row_pixels = row_bytes / px;
        if row_bytes <= 0 || row_bytes % px != 0 || row_pixels < w || h <= 0 {
            return Err("an image whose rows don't fit its row length".into());
        }
        let (internal, name) = match (depth.unwrap_or("OfxBitDepthFloat"), alpha) {
            ("OfxBitDepthByte", false) => (GL_RGBA8, "OfxBitDepthByte"),
            ("OfxBitDepthByte", true) => (GL_ALPHA8, "OfxBitDepthByte"),
            ("OfxBitDepthShort", false) => (GL_RGBA16, "OfxBitDepthShort"),
            ("OfxBitDepthShort", true) => (GL_ALPHA16, "OfxBitDepthShort"),
            ("OfxBitDepthHalf", false) => (GL_RGBA16F, "OfxBitDepthHalf"),
            ("OfxBitDepthHalf", true) => (GL_ALPHA16F, "OfxBitDepthHalf"),
            (_, false) => (GL_RGBA32F, "OfxBitDepthFloat"),
            (_, true) => (GL_ALPHA32F, "OfxBitDepthFloat"),
        };
        let tex = self.texture(w, h, internal, if alpha { GL_ALPHA } else { GL_RGBA }, GL_FLOAT, row_pixels, Some(buf))?;
        Ok((tex, name))
    }

    pub fn delete_texture(&self, tex: GLuint) {
        if self.make_current().is_ok() {
            // SAFETY: a texture of ours.
            unsafe { (self.api.delete_textures)(1, &tex) };
        }
    }

    /// The render target of a GL render: a float framebuffer of `w` × `h` (the output's
    /// bounds), bound, with pixel coordinates (origin at the output's bottom-left corner) as
    /// the projection, cleared.
    pub fn begin_target(&self, w: i32, h: i32) -> Result<Target, String> {
        self.make_current()?;
        self.drain_errors("before an OpenGL render");
        let (fbo, texture) = self.framebuffer(w, h, GL_RGBA32F, GL_FLOAT)?;
        self.reset_state(fbo, w, h, [0.0, f64::from(w), 0.0, f64::from(h)]);
        check_errors(&self.api, "setting up an OpenGL render").inspect_err(|_| self.delete_framebuffer(fbo, texture))?;
        Ok(Target { fbo, texture, w, h })
    }

    /// Binds the render target again (`clipLoadTexture` on the output: the host binds it).
    pub fn bind_target(&self, t: &Target) {
        if self.make_current().is_ok() {
            // SAFETY: value-only calls with our framebuffer.
            unsafe {
                (self.api.bind_framebuffer)(GL_FRAMEBUFFER, t.fbo);
                (self.api.draw_buffer)(GL_COLOR_ATTACHMENT0);
                (self.api.viewport)(0, 0, t.w, t.h);
            }
        }
    }

    /// After the render: what the plug-in drew into the target's texture goes into `out`
    /// (rows `row_bytes` apart), and the target is gone.
    pub fn end_target(&self, t: Target, out: Option<&GlBuffer<'_>>, row_bytes: usize) -> Result<(), String> {
        self.make_current()?;
        self.drain_errors("the plug-in's OpenGL render");
        self.unwind_stacks();
        let result = match out {
            None => Ok(()),
            Some(out) => {
                let need = row_bytes.checked_mul(usize::try_from(t.h).unwrap_or(0)).ok_or("output too large")?;
                let row_pixels = i32::try_from(row_bytes / 16).map_err(|_| "rows too long")?;
                if !row_bytes.is_multiple_of(16) || row_pixels < t.w || need > out.len {
                    Err("the output buffer is smaller than the render target".to_string())
                } else {
                    // SAFETY: with a pixel pack buffer bound the pointer is an offset (0) into
                    // it, and it holds `h` rows of `row_pixels` float RGBA pixels (checked above).
                    unsafe {
                        (self.api.bind_framebuffer)(GL_FRAMEBUFFER, 0);
                        self.reset_pixel_store();
                        (self.api.bind_texture)(GL_TEXTURE_2D, t.texture);
                        (self.api.bind_buffer)(GL_PIXEL_PACK_BUFFER, out.name);
                        (self.api.pixel_storei)(GL_PACK_ROW_LENGTH, row_pixels);
                        (self.api.get_tex_image)(GL_TEXTURE_2D, 0, GL_RGBA, GL_FLOAT, std::ptr::null_mut());
                        (self.api.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
                        (self.api.pixel_storei)(GL_PACK_ROW_LENGTH, 0);
                        (self.api.bind_texture)(GL_TEXTURE_2D, 0);
                    }
                    check_errors(&self.api, "reading the OpenGL render back")
                }
            }
        };
        self.delete_framebuffer(t.fbo, t.texture);
        result
    }

    /// Runs `draw` (an interact's draw action) into a transparent framebuffer covering `view`
    /// and returns what it returned (`None`: it wasn't run, the framebuffer couldn't be made) and
    /// what it drew: the pixels that aren't transparent, cropped, packed ([`pack_rgba`]), with the
    /// rectangle they cover; `None` when it drew nothing.
    pub fn draw_overlay<R>(&self, view: GlView, draw: impl FnOnce() -> R) -> (Option<R>, Result<Option<(OverlayPixels, Vec<u8>)>, String>) {
        let fbo = match self.overlay_framebuffer(view) {
            Ok(f) => f,
            Err(e) => return (None, Err(e)),
        };
        let r = draw();
        (Some(r), self.read_overlay(fbo))
    }

    /// The overlay framebuffer for `view`, bound and cleared, its projection the view's
    /// rectangle: (fbo, the view as drawn).
    fn overlay_framebuffer(&self, view: GlView) -> Result<(GLuint, GlView), String> {
        let view = view.sanitised().ok_or("an unusable overlay view")?;
        let max = self.max_texture.max(1);
        let (w, h) = (i32::try_from(view.size[0]).unwrap_or(1).min(max), i32::try_from(view.size[1]).unwrap_or(1).min(max));
        let view = GlView { rect: view.rect, size: [w as u32, h as u32] };
        self.make_current()?;
        self.drain_errors("before an OpenGL overlay");
        let fbo = {
            let mut target = self.overlay_target.lock().unwrap_or_else(PoisonError::into_inner);
            match *target {
                Some((fbo, _, tw, th)) if (tw, th) == (w, h) => fbo,
                old => {
                    if let Some((fbo, tex, _, _)) = old {
                        self.delete_framebuffer(fbo, tex);
                    }
                    *target = None;
                    let (fbo, tex) = self.framebuffer(w, h, GL_RGBA8, GL_UNSIGNED_BYTE)?;
                    *target = Some((fbo, tex, w, h));
                    fbo
                }
            }
        };
        let [x1, y1, x2, y2] = view.rect;
        self.reset_state(fbo, w, h, [x1, x2, y1, y2]);
        check_errors(&self.api, "setting up an OpenGL overlay")?;
        Ok((fbo, view))
    }

    /// What the overlay drew into `fbo` (see [`Gl::draw_overlay`]).
    fn read_overlay(&self, (fbo, view): (GLuint, GlView)) -> Result<Option<(OverlayPixels, Vec<u8>)>, String> {
        self.make_current()?;
        self.drain_errors("the plug-in's OpenGL overlay");
        self.unwind_stacks();
        let [x1, y1, x2, y2] = view.rect;
        let (w, h) = (view.size[0] as i32, view.size[1] as i32);
        let (uw, uh) = (w as usize, h as usize);
        let mut rgba = vec![0u8; uw * uh * 4];
        // SAFETY: our framebuffer bound for reading, no pack buffer, tightly packed RGBA8 rows
        // into a host buffer of exactly `w × h × 4` bytes.
        unsafe {
            (self.api.bind_framebuffer)(GL_FRAMEBUFFER, fbo);
            (self.api.read_buffer)(GL_COLOR_ATTACHMENT0);
            self.reset_pixel_store();
            (self.api.bind_buffer)(GL_PIXEL_PACK_BUFFER, 0);
            (self.api.read_pixels)(0, 0, w, h, GL_RGBA, GL_UNSIGNED_BYTE, rgba.as_mut_ptr().cast());
            (self.api.bind_framebuffer)(GL_FRAMEBUFFER, 0);
        }
        check_errors(&self.api, "reading an OpenGL overlay back")?;
        let Some([bx1, by1, bx2, by2]) = opaque_bounds(&rgba, view.size[0], view.size[1]) else { return Ok(None) };
        let (cw, ch) = ((bx2 - bx1) as usize, (by2 - by1) as usize);
        let mut crop = Vec::with_capacity(cw * ch * 4);
        for y in by1 as usize..by2 as usize {
            let start = (y * uw + bx1 as usize) * 4;
            crop.extend_from_slice(rgba.get(start..start + cw * 4).unwrap_or_default());
        }
        let (sx, sy) = ((x2 - x1) / f64::from(w), (y2 - y1) / f64::from(h));
        let rect = [x1 + f64::from(bx1) * sx, y1 + f64::from(by1) * sy, x1 + f64::from(bx2) * sx, y1 + f64::from(by2) * sy];
        Ok(Some((OverlayPixels { rect, width: bx2 - bx1, height: by2 - by1 }, pack_rgba(&crop))))
    }
}

impl Drop for Gl {
    fn drop(&mut self) {
        if self.make_current().is_err() {
            return;
        }
        // SAFETY: everything below is ours; buffers borrow `self`, so none is alive any more.
        unsafe {
            (self.api.finish)();
            for (_, b) in self.pool.get_mut().unwrap_or_else(PoisonError::into_inner).drain(..) {
                (self.api.delete_buffers)(1, &b);
            }
            if let Some(delete) = self.api.delete_memory_objects {
                for (_, (m, _)) in self.imports.get_mut().unwrap_or_else(PoisonError::into_inner).drain() {
                    delete(1, &m);
                }
            }
        }
        if let Some((fbo, tex, _, _)) = self.overlay_target.get_mut().unwrap_or_else(PoisonError::into_inner).take() {
            self.delete_framebuffer(fbo, tex);
        }
    }
}

/// The framebuffer a GL render draws into.
#[derive(Clone, Copy)]
pub struct Target {
    fbo: GLuint,
    pub texture: GLuint,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    /// Ours; back to the pool on drop.
    Pool,
    /// A buffer on imported memory; deleted on drop (the memory object stays cached).
    Release,
}

/// A GL buffer object holding a picture.
pub struct GlBuffer<'a> {
    gl: &'a Gl,
    name: GLuint,
    pub len: usize,
    owner: Owner,
}

fn size_of(n: usize) -> Result<GLsizeiptr, String> {
    GLsizeiptr::try_from(n).map_err(|_| "copy too large".to_string())
}

impl GlBuffer<'_> {
    /// The buffer's name, which images carry as their data during a GL render.
    pub fn handle(&self) -> usize {
        self.name as usize
    }

    pub fn upload(&self, data: &[u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("upload larger than the buffer".into());
        }
        self.gl.make_current()?;
        // SAFETY: `data.len()` ≤ `len` bytes from a live slice into our buffer.
        unsafe {
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, self.name);
            (self.gl.api.buffer_sub_data)(GL_COPY_WRITE_BUFFER, 0, size_of(data.len())?, data.as_ptr().cast());
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, 0);
        }
        check_errors(&self.gl.api, "uploading to OpenGL")
    }

    pub fn download(&self, data: &mut [u8]) -> Result<(), String> {
        if data.len() > self.len {
            return Err("download larger than the buffer".into());
        }
        self.gl.make_current()?;
        // SAFETY: `data.len()` ≤ `len` bytes from our buffer into a live slice.
        unsafe {
            (self.gl.api.bind_buffer)(GL_COPY_READ_BUFFER, self.name);
            (self.gl.api.get_buffer_sub_data)(GL_COPY_READ_BUFFER, 0, size_of(data.len())?, data.as_mut_ptr().cast());
            (self.gl.api.bind_buffer)(GL_COPY_READ_BUFFER, 0);
        }
        check_errors(&self.gl.api, "reading from OpenGL")
    }

    /// Copies `n` bytes at `from` of `src` to `to` in this buffer (checked to lie inside both).
    fn copy_bytes(&self, src: &GlBuffer<'_>, from: usize, to: usize, n: usize) -> Result<(), String> {
        if n == 0 {
            return Ok(());
        }
        if from.checked_add(n).is_none_or(|e| e > src.len) || to.checked_add(n).is_none_or(|e| e > self.len) {
            return Err("an OpenGL copy outside its buffers".into());
        }
        let copy = self.gl.api.copy_buffer_sub_data.ok_or("this OpenGL lacks glCopyBufferSubData")?;
        // SAFETY: ranges checked to lie inside both buffers above.
        unsafe {
            (self.gl.api.bind_buffer)(GL_COPY_READ_BUFFER, src.name);
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, self.name);
            copy(GL_COPY_READ_BUFFER, GL_COPY_WRITE_BUFFER, size_of(from)?, size_of(to)?, size_of(n)?);
            (self.gl.api.bind_buffer)(GL_COPY_READ_BUFFER, 0);
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, 0);
        }
        Ok(())
    }

    pub fn copy_from(&self, other: &GlBuffer<'_>) -> Result<(), String> {
        if self.name == other.name {
            return Ok(());
        }
        self.gl.make_current()?;
        self.copy_bytes(other, 0, 0, self.len.min(other.len))?;
        check_errors(&self.gl.api, "copying in OpenGL")
    }

    /// Copies `rect` of `src` into this buffer, a row at a time.
    pub fn copy_rect_from(&self, src: &GlBuffer<'_>, rect: &crate::region::Rect2d) -> Result<(), String> {
        if !rect.fits(src.len, self.len) {
            return Err("2D copy outside its buffers".into());
        }
        self.gl.make_current()?;
        for r in 0..rect.rows {
            self.copy_bytes(src, rect.src_offset + r * rect.src_pitch, rect.dst_offset + r * rect.dst_pitch, rect.width)?;
        }
        check_errors(&self.gl.api, "copying in OpenGL")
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
        self.gl.make_current()?;
        let zeros = vec![0u8; width];
        // SAFETY: each row (checked to lie inside the buffer) from a live zeroed row.
        unsafe {
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, self.name);
            for r in 0..rows {
                (self.gl.api.buffer_sub_data)(GL_COPY_WRITE_BUFFER, size_of(offset + r * pitch)?, size_of(width)?, zeros.as_ptr().cast());
            }
            (self.gl.api.bind_buffer)(GL_COPY_WRITE_BUFFER, 0);
        }
        check_errors(&self.gl.api, "clearing in OpenGL")
    }
}

impl Drop for GlBuffer<'_> {
    fn drop(&mut self) {
        match self.owner {
            Owner::Release => {
                if self.gl.make_current().is_ok() {
                    // SAFETY: a buffer of ours on imported memory, deleted once.
                    unsafe { (self.gl.api.delete_buffers)(1, &self.name) };
                }
            }
            Owner::Pool => {
                let mut pool = self.gl.pool.lock().unwrap_or_else(PoisonError::into_inner);
                pool.push((self.len, self.name));
                // Keep a few frames' worth; free the oldest.
                while pool.len() > 8 {
                    let (_, old) = pool.remove(0);
                    if self.gl.make_current().is_ok() {
                        // SAFETY: a buffer of ours no longer referenced, deleted once.
                        unsafe { (self.gl.api.delete_buffers)(1, &old) };
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------ the OFX OpenGL render suite

/// A GL render in progress, for the suite (`kOfxOpenGLRenderSuite`): the context, the thread it
/// is current on, the render target, and the textures handed out (their property sets, the
/// texture, whether it is the target's).
struct Active {
    gl: *const Gl,
    thread: std::thread::ThreadId,
    target: Target,
    textures: Vec<(Box<PropertySet>, GLuint, bool)>,
}
// SAFETY: `gl` is only dereferenced on the render thread (checked) while `with_render` keeps it
// alive; the rest is plain data.
unsafe impl Send for Active {}

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);

/// Most textures one render holds at once (a plug-in loading more gets `kOfxStatErrMemory`).
const MAX_TEXTURES: usize = 64;

/// Runs `body` (the render actions) with the suite serving `target` and the clips' images from
/// `gl`. Textures the plug-in didn't free are deleted afterwards.
pub fn with_render<R>(gl: &Gl, target: &Target, body: impl FnOnce() -> R) -> R {
    *ACTIVE.lock().unwrap_or_else(PoisonError::into_inner) =
        Some(Active { gl: std::ptr::from_ref(gl), thread: std::thread::current().id(), target: *target, textures: Vec::new() });
    struct Reset<'a>(&'a Gl);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            let active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner).take();
            for (_, tex, output) in active.map(|a| a.textures).unwrap_or_default() {
                if !output {
                    self.0.delete_texture(tex);
                }
            }
        }
    }
    let _reset = Reset(gl);
    body()
}

use crate::depth::Components;
use crate::ffi::{OfxImageClipHandle, OfxImageEffectOpenGLRenderSuiteV1, OfxPropertySetHandle, OfxRectD, OfxStatus, OfxTime};
use crate::ffi::{kOfxStatErrBadHandle, kOfxStatErrMemory, kOfxStatFailed, kOfxStatOK, kOfxStatReplyDefault};
use crate::objects::Clip;
use crate::props::PropertySet;

unsafe extern "C" fn clip_load_texture(
    c: OfxImageClipHandle,
    time: OfxTime,
    format: *const c_char,
    _region: *const OfxRectD,
    out: *mut OfxPropertySetHandle,
) -> OfxStatus {
    crate::guard(|| {
        let Some(clip) = Clip::from_handle(c) else { return kOfxStatErrBadHandle };
        if out.is_null() {
            return kOfxStatFailed;
        }
        let output = clip.name == "Output";
        if !output {
            // a frame at a time the render didn't bring: from FilmCraft (temporal plug-ins)
            crate::suites::bring_frame(clip, time);
        }
        // SAFETY: OFX strings are NUL-terminated (or NULL: the host picks).
        let format = unsafe { crate::props::c_str(format) };
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(a) = active.as_mut() else { return kOfxStatFailed };
        if a.thread != std::thread::current().id() {
            log::debug!("clipLoadTexture from another thread than the render's: OpenGL isn't current there");
            return kOfxStatFailed;
        }
        if a.textures.len() >= MAX_TEXTURES {
            return kOfxStatErrMemory;
        }
        // SAFETY: set by `with_render`, which keeps the context alive while `ACTIVE` holds it.
        let gl = unsafe { &*a.gl };
        let Some(props) = clip.take_image(time) else { return kOfxStatFailed };
        let (tex, depth) = if output {
            gl.bind_target(&a.target);
            (a.target.texture, "OfxBitDepthFloat")
        } else {
            let Some(img) = clip.image_at(time) else { return kOfxStatFailed };
            match gl.image_texture(img.data as GLuint, img.bounds, img.row_bytes, img.comps == Components::Alpha, format) {
                Ok(t) => t,
                Err(e) => {
                    log::warn!("clipLoadTexture on {}: {e}", clip.name);
                    return kOfxStatErrMemory;
                }
            }
        };
        props.set_ptr("OfxImagePropData", std::ptr::null());
        props.set_int("OfxImageEffectPropOpenGLTextureIndex", tex as i32);
        props.set_int("OfxImageEffectPropOpenGLTextureTarget", GL_TEXTURE_2D as i32);
        props.set_str("OfxImageEffectPropPixelDepth", depth);
        // SAFETY: a non-null return location for one handle.
        unsafe { out.write(props.handle()) };
        a.textures.push((props, tex, output));
        kOfxStatOK
    })
}

unsafe extern "C" fn clip_free_texture(h: OfxPropertySetHandle) -> OfxStatus {
    crate::guard(|| {
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(a) = active.as_mut() else { return kOfxStatErrBadHandle };
        let Some(i) = a.textures.iter().position(|(p, _, _)| p.handle() == h) else { return kOfxStatErrBadHandle };
        // (from another thread an input's texture is deleted on the render thread when the render
        // ends: OpenGL isn't current here)
        let output = a.textures.get(i).is_some_and(|t| t.2);
        if output || a.thread == std::thread::current().id() {
            let (_, tex, output) = a.textures.swap_remove(i);
            if !output {
                // SAFETY: as in `clip_load_texture`.
                unsafe { &*a.gl }.delete_texture(tex);
            }
        }
        kOfxStatOK
    })
}

unsafe extern "C" fn flush_resources() -> OfxStatus {
    crate::guard(|| {
        let active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        match active.as_ref() {
            // SAFETY: as in `clip_load_texture`.
            Some(a) if a.thread == std::thread::current().id() && unsafe { &*a.gl }.flush() => kOfxStatOK,
            _ => kOfxStatReplyDefault,
        }
    })
}

/// `kOfxOpenGLRenderSuite` v1.
pub static SUITE: OfxImageEffectOpenGLRenderSuiteV1 =
    OfxImageEffectOpenGLRenderSuiteV1 { clipLoadTexture: clip_load_texture, clipFreeTexture: clip_free_texture, flushResources: flush_resources };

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

#[cfg(windows)]
mod platform {
    //! WGL: a legacy context on a hidden window (`wglCreateContext` gives the compatibility
    //! profile of the driver's newest version, which OFX plug-ins' fixed-function calls need).

    use std::ffi::{CString, c_char, c_void};

    use libloading::Library;
    use windows_sys::Win32::Foundation::{GetLastError, HWND};
    use windows_sys::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
    use windows_sys::Win32::Graphics::OpenGL::{
        ChoosePixelFormat, PFD_DOUBLEBUFFER, PFD_DRAW_TO_WINDOW, PFD_MAIN_PLANE, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA, PIXELFORMATDESCRIPTOR, SetPixelFormat,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CS_OWNDC, CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassExW, WNDCLASSEXW, WS_POPUP};

    type Hglrc = *mut c_void;

    pub struct Context {
        _library: Library,
        hwnd: HWND,
        hdc: HDC,
        hglrc: Hglrc,
        make_current: unsafe extern "system" fn(HDC, Hglrc) -> i32,
        get_current: unsafe extern "system" fn() -> Hglrc,
        delete: unsafe extern "system" fn(Hglrc) -> i32,
        get_proc: unsafe extern "system" fn(*const c_char) -> *const c_void,
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    impl Context {
        pub fn create() -> Result<Context, String> {
            // SAFETY: loading the system OpenGL dispatcher (it loads the driver on the first
            // context), as every OpenGL application does.
            let library = unsafe { Library::new("opengl32.dll") }.map_err(|e| format!("no OpenGL (opengl32.dll): {e}"))?;
            macro_rules! sym {
                ($name:literal) => {
                    // SAFETY: the WGL function has the signature wingdi.h declares, which the
                    // field type transcribes.
                    *unsafe { library.get(concat!($name, "\0").as_bytes()) }.map_err(|e| format!("opengl32.dll lacks {}: {e}", $name))?
                };
            }
            let create: unsafe extern "system" fn(HDC) -> Hglrc = sym!("wglCreateContext");
            let make_current = sym!("wglMakeCurrent");
            let get_current = sym!("wglGetCurrentContext");
            let delete = sym!("wglDeleteContext");
            let get_proc = sym!("wglGetProcAddress");
            let class = wide("OfxCoreGl");
            // SAFETY: the module handle of this executable.
            let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_OWNDC,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            // SAFETY: a fully initialised class description whose strings outlive the call (a
            // class already registered by an earlier context is fine: it is the same).
            unsafe { RegisterClassExW(&wc) };
            let title = wide("OFX OpenGL");
            // SAFETY: a hidden pop-up window of the class above, never shown.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    16,
                    16,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: plain call.
                return Err(format!("can't create the hidden OpenGL window (error {})", unsafe { GetLastError() }));
            }
            // SAFETY: the window's own device context (CS_OWNDC), released in `Drop`.
            let hdc = unsafe { GetDC(hwnd) };
            let fail = |what: String, hdc: HDC| {
                // SAFETY: our window and its DC, released once.
                unsafe {
                    if !hdc.is_null() {
                        ReleaseDC(hwnd, hdc);
                    }
                    DestroyWindow(hwnd);
                }
                Err(what)
            };
            if hdc.is_null() {
                return fail("no device context for the OpenGL window".into(), hdc);
            }
            let pfd = PIXELFORMATDESCRIPTOR {
                nSize: std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16,
                nVersion: 1,
                dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
                iPixelType: PFD_TYPE_RGBA,
                cColorBits: 32,
                cAlphaBits: 8,
                cDepthBits: 24,
                cStencilBits: 8,
                iLayerType: PFD_MAIN_PLANE as u8,
                // SAFETY: the rest of a plain C struct is zero.
                ..unsafe { std::mem::zeroed() }
            };
            // SAFETY: a valid DC and descriptor.
            let format = unsafe { ChoosePixelFormat(hdc, &pfd) };
            // SAFETY: as above, with the format the driver chose.
            if format == 0 || unsafe { SetPixelFormat(hdc, format, &pfd) } == 0 {
                return fail("no OpenGL pixel format for the hidden window (no OpenGL driver?)".into(), hdc);
            }
            // SAFETY: a DC with an OpenGL pixel format.
            let hglrc = unsafe { create(hdc) };
            if hglrc.is_null() {
                return fail("wglCreateContext failed (no OpenGL driver?)".into(), hdc);
            }
            let ctx = Context { _library: library, hwnd, hdc, hglrc, make_current, get_current, delete, get_proc };
            ctx.make_current()?;
            Ok(ctx)
        }

        pub fn make_current(&self) -> Result<(), String> {
            // SAFETY: plain query.
            if unsafe { (self.get_current)() } == self.hglrc {
                return Ok(());
            }
            // SAFETY: our DC and context, both alive.
            if unsafe { (self.make_current)(self.hdc, self.hglrc) } == 0 {
                // SAFETY: plain call.
                return Err(format!("wglMakeCurrent failed (error {})", unsafe { GetLastError() }));
            }
            Ok(())
        }

        /// An entry point: an extension one from `wglGetProcAddress`, else an OpenGL 1.1 one
        /// exported by `opengl32.dll`; null when neither has it.
        pub fn proc_address(&self, name: &str) -> *const c_void {
            let Ok(c) = CString::new(name) else { return std::ptr::null() };
            // SAFETY: a NUL-terminated name, with our context current (`create` made it so).
            let p = unsafe { (self.get_proc)(c.as_ptr()) };
            // (wglGetProcAddress answers 1, 2, 3 or -1 for some missing functions)
            if !matches!(p as isize, -1..=3) {
                return p;
            }
            // SAFETY: looking up an export by name; the caller transmutes it to its signature.
            unsafe { self._library.get::<*const c_void>(c.as_bytes_with_nul()) }.map_or(std::ptr::null(), |s| *s)
        }
    }

    impl Drop for Context {
        fn drop(&mut self) {
            // SAFETY: our context, DC and window, each released once; no context is current
            // afterwards.
            unsafe {
                if (self.get_current)() == self.hglrc {
                    (self.make_current)(std::ptr::null_mut(), std::ptr::null_mut());
                }
                (self.delete)(self.hglrc);
                ReleaseDC(self.hwnd, self.hdc);
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::ffi::c_void;

    pub struct Context;

    impl Context {
        pub fn create() -> Result<Context, String> {
            Err("OpenGL rendering isn't available on this OS yet".into())
        }
        pub fn make_current(&self) -> Result<(), String> {
            Err("no OpenGL".into())
        }
        pub fn proc_address(&self, _name: &str) -> *const c_void {
            std::ptr::null()
        }
    }
}
