//! A small Metal layer: the device, one queue, the kernels compiled from source at load, shared
//! buffers, and a compute pass that encodes dispatches and runs them as one command buffer.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder, MTLCommandQueue, MTLComputeCommandEncoder,
    MTLComputePipelineState, MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLResourceOptions, MTLSize,
};

use crate::Error;

const SOURCE: &str = include_str!("kernels.metal");

const KERNELS: &[&str] = &[
    "gemm_tile_f",
    "gemm_pipe_f",
    "gemm_sk_h1",
    "gemm_sk_h3",
    "gemm_sk_f1",
    "gemm_sk_f6",
    "layernorm",
    "encode_norm",
    "decode_gather",
    "rope_cache_q8",
    "rope_split",
    "attn_ring_q8",
    "attn_ring_lanes",
    "flash_attn",
    "band_attn",
    "conv_silu",
    "selective_scan",
];

pub(crate) struct Gpu {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipes: HashMap<&'static str, Retained<ProtocolObject<dyn MTLComputePipelineState>>>,
    /// With LIGHTAIR_ISOLATE_PROFILE set: every dispatch runs alone and its GPU time is added
    /// up by kernel (slow; for finding what costs what).
    profile: Option<Mutex<HashMap<String, (f64, usize)>>>,
}

type Cb = Retained<ProtocolObject<dyn MTLCommandBuffer>>;
type Enc = Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>;

// Metal devices, queues, pipelines and buffers are thread-safe; encoders are made per pass.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    pub(crate) fn new() -> Result<Gpu, Error> {
        let device = MTLCreateSystemDefaultDevice().ok_or(Error::NoGpu)?;
        let queue = device.newCommandQueue().ok_or(Error::NoGpu)?;
        let library = device
            .newLibraryWithSource_options_error(&NSString::from_str(SOURCE), None)
            .map_err(|e| Error::Gpu(format!("kernels didn't compile: {}", e.localizedDescription())))?;
        let mut pipes = HashMap::new();
        for &name in KERNELS {
            let f = library
                .newFunctionWithName(&NSString::from_str(name))
                .ok_or_else(|| Error::Gpu(format!("kernel {name} is missing")))?;
            let pipe = device
                .newComputePipelineStateWithFunction_error(&f)
                .map_err(|e| Error::Gpu(format!("kernel {name}: {}", e.localizedDescription())))?;
            pipes.insert(name, pipe);
        }
        let profile = std::env::var_os("LIGHTAIR_ISOLATE_PROFILE").map(|_| Mutex::new(HashMap::new()));
        Ok(Gpu { device, queue, pipes, profile })
    }

    /// A zeroed buffer of `bytes` (at least 16), shared with the CPU.
    pub(crate) fn buffer(&self, bytes: usize) -> Result<Buf, Error> {
        let len = bytes.max(16);
        let raw = self
            .device
            .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)
            .ok_or_else(|| Error::Gpu(format!("couldn't allocate {len} bytes")))?;
        Ok(Buf { raw, len })
    }

    /// A buffer of `bytes` set to zero (scratch that may be read past what was written).
    pub(crate) fn zeroed(&self, bytes: usize) -> Result<Buf, Error> {
        let b = self.buffer(bytes)?;
        unsafe { std::ptr::write_bytes(b.ptr(), 0, b.len) };
        Ok(b)
    }

    pub(crate) fn upload<T: Copy>(&self, data: &[T]) -> Result<Buf, Error> {
        let b = self.buffer(std::mem::size_of_val(data))?;
        b.write(0, data);
        Ok(b)
    }

    fn begin(&self) -> Result<(Cb, Enc), Error> {
        let cb = self.queue.commandBuffer().ok_or_else(|| Error::Gpu("no command buffer".into()))?;
        // the serial encoder: each dispatch sees the ones before (measured faster for this chain of
        // dependent dispatches than a concurrent encoder with a barrier after each)
        let enc = cb.computeCommandEncoder().ok_or_else(|| Error::Gpu("no compute encoder".into()))?;
        Ok((cb, enc))
    }

    fn finish(&self, cb: &Cb, enc: &Enc, what: &str) -> Result<(), Error> {
        enc.endEncoding();
        cb.commit();
        cb.waitUntilCompleted();
        if cb.status() == MTLCommandBufferStatus::Error {
            let why = cb.error().map(|e| e.localizedDescription().to_string()).unwrap_or_default();
            return Err(Error::Gpu(format!("the GPU failed: {why}")));
        }
        if let Some(p) = &self.profile {
            let ms = (cb.GPUEndTime() - cb.GPUStartTime()) * 1000.0;
            let mut p = p.lock().unwrap();
            let e = p.entry(what.to_string()).or_insert((0.0, 0));
            e.0 += ms;
            e.1 += 1;
        }
        Ok(())
    }

    /// Encodes the dispatches `f` makes and runs them, waiting for the GPU.
    pub(crate) fn run(&self, f: impl FnOnce(&Pass)) -> Result<(), Error> {
        let pass = Pass { cur: RefCell::new(self.begin()?), gpu: self, name: Cell::new("") };
        f(&pass);
        let (cb, enc) = pass.cur.into_inner();
        self.finish(&cb, &enc, "(the rest of a pass)")
    }

    /// The GPU time by kernel since the last call, when profiling.
    pub(crate) fn profile_report(&self) -> Option<String> {
        let p = self.profile.as_ref()?;
        let mut p = p.lock().unwrap();
        let mut rows: Vec<_> = p.drain().collect();
        rows.sort_by(|a, b| b.1.0.partial_cmp(&a.1.0).unwrap());
        let total: f64 = rows.iter().map(|r| r.1.0).sum();
        let mut out = format!("GPU time by kernel (total {total:.1} ms):\n");
        for (name, (ms, n)) in rows {
            out += &format!(
                "  {name:<28} {ms:9.2} ms  {:5.1}%  {n:7} dispatches  {:.4} ms each\n",
                ms / total * 100.0,
                ms / n as f64
            );
        }
        Some(out)
    }
}

pub(crate) struct Buf {
    raw: Retained<ProtocolObject<dyn MTLBuffer>>,
    pub(crate) len: usize,
}

unsafe impl Send for Buf {}
unsafe impl Sync for Buf {}

impl Buf {
    fn ptr(&self) -> *mut u8 {
        self.raw.contents().as_ptr().cast()
    }

    /// Copies `data` in at byte `offset` (the GPU must not be using the buffer).
    pub(crate) fn write<T: Copy>(&self, offset: usize, data: &[T]) {
        let bytes = std::mem::size_of_val(data);
        assert!(offset + bytes <= self.len, "write past the buffer's end");
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().cast::<u8>(), self.ptr().add(offset), bytes) };
    }

    /// Copies `out.len()` values out from byte `offset`.
    pub(crate) fn read<T: Copy>(&self, offset: usize, out: &mut [T]) {
        let bytes = std::mem::size_of_val(out);
        assert!(offset + bytes <= self.len, "read past the buffer's end");
        unsafe { std::ptr::copy_nonoverlapping(self.ptr().add(offset), out.as_mut_ptr().cast::<u8>(), bytes) };
    }
}

/// One compute pass: dispatches run in order, each seeing the ones before.
pub(crate) struct Pass<'a> {
    cur: RefCell<(Cb, Enc)>,
    gpu: &'a Gpu,
    name: Cell<&'static str>,
}

impl Pass<'_> {
    pub(crate) fn kernel(&self, name: &'static str) -> &Self {
        let pipe = self.gpu.pipes.get(name).unwrap_or_else(|| panic!("no kernel {name}"));
        self.cur.borrow().1.setComputePipelineState(pipe);
        self.name.set(name);
        self
    }

    /// Binds `buf` at `index`, starting `offset` bytes in.
    pub(crate) fn buf(&self, index: usize, buf: &Buf, offset: usize) -> &Self {
        unsafe { self.cur.borrow().1.setBuffer_offset_atIndex(Some(&buf.raw), offset, index) };
        self
    }

    /// Passes a small value (a parameter struct) at `index`.
    pub(crate) fn val<T: Copy>(&self, index: usize, v: &T) -> &Self {
        let ptr = NonNull::from(v).cast::<c_void>();
        unsafe { self.cur.borrow().1.setBytes_length_atIndex(ptr, std::mem::size_of::<T>(), index) };
        self
    }

    pub(crate) fn groups(&self, groups: [usize; 3], threads: [usize; 3]) {
        let size = |v: [usize; 3]| MTLSize { width: v[0], height: v[1], depth: v[2] };
        self.cur.borrow().1.dispatchThreadgroups_threadsPerThreadgroup(size(groups), size(threads));
        if self.gpu.profile.is_some() {
            let next = self.gpu.begin().expect("a command buffer");
            let (cb, enc) = self.cur.replace(next);
            self.gpu.finish(&cb, &enc, self.name.get()).expect("the GPU ran");
        }
    }
}
