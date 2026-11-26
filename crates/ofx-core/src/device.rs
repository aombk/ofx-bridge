//! The GPU API a render uses, behind one interface: CUDA device pointers, OpenCL buffers or
//! OpenGL buffer objects (turned into textures when the plug-in loads them). The OFX side
//! ([`crate::host`]) is the same for all; only the memory and the in-args differ.

use ofx_protocol::{GpuApi, GpuHandle};

use crate::cuda::{Cuda, DeviceBuffer};
use crate::gl::{Gl, GlBuffer};
use crate::opencl::{ClBuffer, OpenCl};

#[derive(Clone, Copy)]
pub enum Gpu<'a> {
    Cuda(&'a Cuda),
    OpenCl(&'a OpenCl),
    OpenGl(&'a Gl),
}

/// Device memory of any API, given back (pooled or released) on drop.
pub enum Buffer<'a> {
    Cuda(DeviceBuffer<'a>),
    OpenCl(ClBuffer<'a>),
    OpenGl(GlBuffer<'a>),
}

impl<'a> Gpu<'a> {
    pub fn api(self) -> GpuApi {
        match self {
            Gpu::Cuda(_) => GpuApi::Cuda,
            Gpu::OpenCl(_) => GpuApi::OpenCl,
            Gpu::OpenGl(_) => GpuApi::OpenGl,
        }
    }

    /// Called on the request thread before anything else (CUDA's context is per thread).
    pub fn make_current(self) -> Result<(), String> {
        match self {
            Gpu::Cuda(c) => c.make_current(),
            Gpu::OpenCl(_) => Ok(()),
            Gpu::OpenGl(g) => g.make_current(),
        }
    }

    pub fn alloc(self, bytes: usize) -> Result<Buffer<'a>, String> {
        match self {
            Gpu::Cuda(c) => c.alloc(bytes).map(Buffer::Cuda),
            Gpu::OpenCl(c) => c.alloc(bytes).map(Buffer::OpenCl),
            Gpu::OpenGl(c) => c.alloc(bytes).map(Buffer::OpenGl),
        }
    }

    /// FilmCraft's exported allocation `g`, `bytes` long from its offset.
    pub fn import(self, g: &GpuHandle, bytes: u64) -> Result<Buffer<'a>, String> {
        match self {
            Gpu::Cuda(c) => c.import_cached(g.id, cuda_handle_kind(g.kind), g.handle, g.size, g.dedicated, g.offset, bytes).map(Buffer::Cuda),
            Gpu::OpenCl(c) => c.import_cached(g.id, g.kind, g.handle, g.size, g.offset, bytes).map(Buffer::OpenCl),
            Gpu::OpenGl(c) => c.import_cached(g.id, g.kind, g.handle, g.size, g.dedicated, g.offset, bytes).map(Buffer::OpenGl),
        }
    }

    /// Before the plug-in runs: imported OpenCL buffers are acquired.
    pub fn begin(self, buffers: &[Buffer<'_>]) -> Result<(), String> {
        match self {
            Gpu::Cuda(_) | Gpu::OpenGl(_) => Ok(()),
            Gpu::OpenCl(c) => c.acquire(&cl_buffers(buffers)),
        }
    }

    /// After the plug-in ran: imported OpenCL buffers are released, and all queued work
    /// finishes (FilmCraft reads the output once the reply arrives).
    pub fn end(self, buffers: &[Buffer<'_>]) -> Result<(), String> {
        match self {
            Gpu::Cuda(c) => c.synchronize(),
            Gpu::OpenGl(c) => c.finish(),
            Gpu::OpenCl(c) => {
                let released = c.release(&cl_buffers(buffers));
                c.finish()?;
                released
            }
        }
    }
}

fn cl_buffers<'b, 'a>(buffers: &'b [Buffer<'a>]) -> Vec<&'b ClBuffer<'a>> {
    buffers
        .iter()
        .filter_map(|b| match b {
            Buffer::OpenCl(c) => Some(c),
            Buffer::Cuda(_) | Buffer::OpenGl(_) => None,
        })
        .collect()
}

impl Buffer<'_> {
    /// What OFX's `kOfxImagePropData` carries: a CUDA device pointer or a `cl_mem`; for OpenGL
    /// the buffer object's name, which `clipLoadTexture` makes a texture from.
    pub fn image_data(&self) -> usize {
        match self {
            Buffer::Cuda(b) => b.ptr as usize,
            Buffer::OpenCl(b) => b.handle(),
            Buffer::OpenGl(b) => b.handle(),
        }
    }

    /// The OpenGL buffer, on an OpenGL render.
    pub fn gl(&self) -> Option<&GlBuffer<'_>> {
        match self {
            Buffer::OpenGl(b) => Some(b),
            _ => None,
        }
    }

    pub fn upload(&self, data: &[u8]) -> Result<(), String> {
        match self {
            Buffer::Cuda(b) => b.upload(data),
            Buffer::OpenCl(b) => b.upload(data),
            Buffer::OpenGl(b) => b.upload(data),
        }
    }

    pub fn download(&self, data: &mut [u8]) -> Result<(), String> {
        match self {
            Buffer::Cuda(b) => b.download(data),
            Buffer::OpenCl(b) => b.download(data),
            Buffer::OpenGl(b) => b.download(data),
        }
    }

    /// Copies `rect` of `src` into this buffer.
    pub fn copy_rect_from(&self, src: &Buffer<'_>, rect: &crate::region::Rect2d) -> Result<(), String> {
        match (self, src) {
            (Buffer::Cuda(a), Buffer::Cuda(b)) => a.copy_rect_from(b, rect),
            (Buffer::OpenCl(a), Buffer::OpenCl(b)) => a.copy_rect_from(b, rect),
            (Buffer::OpenGl(a), Buffer::OpenGl(b)) => a.copy_rect_from(b, rect),
            _ => Err("buffers of different GPU APIs".into()),
        }
    }

    /// Zeroes the pixels of a float RGBA picture in this buffer (rows `row` bytes apart,
    /// covering `bounds`) outside `window`, as [`crate::region::clear_outside`] does in host
    /// memory.
    pub fn clear_outside(&self, row: usize, bounds: [i32; 4], window: [i32; 4]) -> Result<(), String> {
        for r in crate::region::outside(bounds, window) {
            let (offset, width) = (r.row.saturating_mul(row).saturating_add(r.col.saturating_mul(16)), r.cols.saturating_mul(16));
            match self {
                Buffer::Cuda(b) => b.clear_rect(offset, row, width, r.rows)?,
                Buffer::OpenCl(b) => b.clear_rect(offset, row, width, r.rows)?,
                Buffer::OpenGl(b) => b.clear_rect(offset, row, width, r.rows)?,
            }
        }
        Ok(())
    }

    pub fn copy_from(&self, other: &Buffer<'_>) -> Result<(), String> {
        match (self, other) {
            (Buffer::Cuda(a), Buffer::Cuda(b)) => a.copy_from(b),
            (Buffer::OpenCl(a), Buffer::OpenCl(b)) => a.copy_from(b),
            (Buffer::OpenGl(a), Buffer::OpenGl(b)) => a.copy_from(b),
            _ => Err("buffers of different GPU APIs".into()),
        }
    }
}

fn cuda_handle_kind(k: ofx_protocol::GpuHandleKind) -> std::ffi::c_uint {
    use ofx_protocol::GpuHandleKind as K;
    match k {
        K::D3d12Resource => crate::cuda::HANDLE_D3D12_RESOURCE,
        K::VulkanOpaqueWin32 => crate::cuda::HANDLE_OPAQUE_WIN32,
        K::VulkanOpaqueFd => crate::cuda::HANDLE_OPAQUE_FD,
    }
}
