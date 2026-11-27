# Proposal: GPU frames for EffectCraft's external effect helpers (protocol v2)

Status: a proposal for EffectCraft, written from `effectcraft-helper-ofx` (this repository). Nothing
here is implemented in EffectCraft.

## Where the time goes today (protocol v1)

Protocol v1 moves every frame through the **frame exchange file**: premultiplied RGBA `f32`, rows
top to bottom, offsets chosen by EffectCraft. For a GPU plug-in a 1080p frame (33 MB) makes this
trip:

1. EffectCraft's compositor (GPU, when GPU Acceleration is on) → its CPU memory → `write` into the
   exchange file.
2. The helper's worker (mapped file, since `fe504ec`): flip rows into OFX order in a pinned staging
   region → DMA upload to the GPU.
3. The plug-in renders on the GPU.
4. DMA download into the staging region → flip rows back into the mapped file.
5. EffectCraft `read`s the file → its CPU memory → upload to its compositor.

Measured at 1080p through `effectcraft-cli` (RTX 4060 Ti, PCIe 4.0 × 8), per frame as the
helper's router sees it, after the helper-side work in this repository:

| Plug-in | Router round trip | of which: flip in | upload | plug-in (incl. GPU work) + download | flip out |
|---|---|---|---|---|---|
| ia pixelCam, Preview 16 samples | ≈ 26 ms (was 123) | ≈ 5 | ≈ 5.5 | ≈ 10 | ≈ 5 |
| ia pixelCam, Render 256 samples | ≈ 79 ms (was 162) | ≈ 4 | ≈ 5.5 | ≈ 63 | ≈ 4 |
| ia glitch (Block, VHS, Time on) | ≈ 33 ms (was 166) | ≈ 10 (temporal: other frames too) | ≈ 8 | ≈ 9 | ≈ 6 |
| ia lineGen, defaults | ≈ 29 ms (was 96) | ≈ 5 | ≈ 6 | ≈ 11 | ≈ 4 |

What is left on the helper's side (≈ 20 ms of a fast plug-in's frame) is two CPU copies and two
PCIe copies. EffectCraft's own side (steps 1 and 5: a GPU readback, a 33 MB file write, a 33 MB
file read, an upload) is not in these numbers and is of the same order. None of it is needed when
the frame already is on the GPU: with GPU Acceleration on, EffectCraft composites on the GPU
(wgpu: Vulkan or DX12 on Windows, Vulkan on Linux, Metal on macOS).

## What true zero-copy needs

The frame has to stay in GPU memory that both processes can reach. Every API the plug-ins use can
import memory another process exported:

| Exporter (EffectCraft, wgpu backend) | Handle | CUDA import | OpenCL | OpenGL |
|---|---|---|---|---|
| Vulkan (`VK_KHR_external_memory_win32` / `_fd`) | `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32_BIT` (NT handle) / `OPAQUE_FD_BIT` | `cuImportExternalMemory` (`CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_WIN32` / `_FD`) + `cuExternalMemoryGetMappedBuffer` | `cl_khr_external_memory_win32` / `_opaque_fd` | `GL_EXT_memory_object_win32` / `_fd` |
| DX12 | NT handle of a shared committed `ID3D12Resource` (`CreateSharedHandle`) | `CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE` | `cl_khr_external_memory_win32` (D3D12 resource) | `GL_EXT_memory_object_win32` (`GL_HANDLE_TYPE_D3D12_RESOURCE_EXT`) |

This repository already does the importing side: FilmCraft's own OFX host (`filmcraft-ofx-host`,
on the same `ofx-core`) takes FilmCraft's exported Vulkan / DX12 buffers as
`ImageMemory::Gpu(GpuHandle { id, kind, handle, size, offset, dedicated })`
(`crates/ofx-protocol`), imports each allocation once (`ofx-core/src/cuda.rs`
`import_cached`, OpenCL and OpenGL likewise), and renders the plug-in straight from and into
it (≈ 0.5 ms per 1080p frame of overhead instead of ≈ 20 ms). So the helper side of v2 is mostly
written; EffectCraft would need the exporting side and the protocol.

### Protocol v2 (sketch)

Backwards compatible: v1 stays, and a helper and EffectCraft agree on v2 in `hello`.

```json
→ {"op":"hello","version":2,"frames":"<path>","gpu":{"backend":"vulkan","adapter_luid":"…","handle_types":["opaque_win32"]}}
← {"op":"hello","version":2,"name":"OpenFX","gpu":{"accepts":["opaque_win32","d3d12_resource"]}}
```

- `adapter_luid` (Windows) / device UUID: the helper only imports from the same adapter (CUDA
  `cuDeviceGetLuid`, Vulkan `VkPhysicalDeviceIDProperties`). Different adapter → v1 path.
- An image ref may then be a **GPU image ref** instead of an offset in the exchange file:

```json
{"gpu":{"id":17,"kind":"vulkan_opaque_win32","handle":1234,"size":67108864,"offset":0,"dedicated":true},
 "width":1920,"height":1080,"row_bytes":30720,"format":"rgba32f","origin":[0,0],"scale":1}
```

  `id` names the allocation across requests so the helper imports it once (EffectCraft keeps a
  small pool of frame buffers and reuses them); `handle` is duplicated into the helper's process
  by EffectCraft (`DuplicateHandle`; on Linux the fd travels over a Unix socket with
  `SCM_RIGHTS`, since a pipe can't carry it). The same ref works for `render.frame`, `input_at`
  and `layer_input` answers.
- **Synchronisation**: EffectCraft exports a timeline semaphore / D3D12 fence with the buffer
  pool (`VK_KHR_external_semaphore_win32`, `cuImportExternalSemaphore`). A render request
  carries `wait_value`; the helper waits for it before the plug-in reads, signals `done_value`
  when the output is written, and `done` carries that value, so neither side blocks the CPU on
  the GPU.
- **Layout**: rows top to bottom as today; the helper flips on the device (one small kernel) or
  EffectCraft offers a bottom-up flag. Formats: `rgba32f` (and `rgba16f` later, halving the
  bytes).
- **Fallback**: a frame EffectCraft has only on the CPU (software rendering, a CPU effect above)
  still comes through the exchange file; the helper answers either kind.

### What EffectCraft would implement

1. wgpu: allocate exportable buffers for frames handed to helpers (wgpu-hal's Vulkan / DX12
   escape hatches: `VkExportMemoryAllocateInfo`, `D3D12_HEAP_FLAG_SHARED`), a pool of a few per
   size, and an exportable timeline semaphore / fence.
2. The helper host (`crates/helper-host`): negotiate v2 in `hello`, duplicate handles into the
   helper, send GPU image refs, signal / wait the semaphore around each request.
3. The plug-in API (`PluginFrame`): a GPU variant, or the helper host converting between the
   compositor's texture and the exported buffer (a copy on the GPU: ≈ 0.1 ms at 1080p).

The helper (this repository) would add: the v2 `hello`, GPU image refs → `ImageMemory::Gpu`
(already handled by `ofx-core`), semaphore import and wait/signal, and the device-side row flip.

## What the helper does meanwhile (v1, this repository)

- Maps the exchange file and renders in place (no read and write-back of each frame).
- Stages the frame's OFX copy and the output in a shared memory region of its own that stays the
  same every frame and is **pinned** for CUDA (`cuMemHostRegister`), so uploads and downloads are
  DMA; device buffers are pooled across frames (`ofx-core`'s CUDA buffer pool).
- Not done, and why: copies are synchronous (the next frame is never known ahead in v1, so there
  is nothing to prefetch or overlap with); OpenCL uploads still copy from the staging region
  (`clEnqueueWriteBuffer`; `CL_MEM_USE_HOST_PTR` on a region that moves between sizes wasn't worth
  the risk); plug-ins that don't take float pictures render on the CPU (the bit-depth conversion
  isn't moved to the GPU: none of the GPU plug-ins checked needs it).
