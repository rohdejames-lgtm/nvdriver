//! CUDA (driver API) and NVML, loaded at run time from NVIDIA's driver
//! (nvcuda.dll, nvml.dll): no CUDA toolkit is needed. The kernels are PTX
//! written here and compiled by the driver.
//!
//! * `bench`: memory bandwidth (device-to-device copies), FP16 tensor-core
//!   throughput (WMMA 16x16x16, FP32 accumulate) and FP32 FMA throughput.
//! * `load`: the optimizer's sustained AI-style load. It alternates
//!   - writing a fresh pattern over most of the card's memory (every HBM2
//!     stack, bank and partition, not one small buffer),
//!   - reading it all back and checking every word on the GPU (the read
//!     pass is also the bandwidth number: LLM token generation is a
//!     read-only stream over the weights), and
//!   - tensor-core matrix work whose every result has an exact expected
//!     value.
//!
//!   A wrong bit fails the trial even when ECC stays quiet, and ECC sees
//!   the whole memory being exercised.

use std::ffi::{c_char, c_void, CStr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

type Ptr = *mut c_void;

macro_rules! sym {
    ($lib:expr, $name:literal) => {{
        let f = unsafe { GetProcAddress($lib, concat!($name, "\0").as_ptr()) };
        match f {
            // SAFETY: the field type is the documented C signature of $name.
            #[allow(clippy::missing_transmute_annotations)]
            Some(f) => unsafe { std::mem::transmute(f) },
            None => return Err(format!("{} is missing from the NVIDIA driver", $name)),
        }
    }};
}

fn load_library(names: &[&str]) -> Option<*mut c_void> {
    names.iter().find_map(|name| {
        let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let h = unsafe { LoadLibraryW(w.as_ptr()) };
        (!h.is_null()).then_some(h)
    })
}

/// A symbol that older drivers may not have.
fn optional<T: Copy>(lib: *mut c_void, name: &str) -> Option<T> {
    let c = format!("{name}\0");
    let f = unsafe { GetProcAddress(lib, c.as_ptr()) }?;
    assert_eq!(std::mem::size_of::<T>(), std::mem::size_of_val(&f));
    // SAFETY: T is the documented C signature of `name`, a function pointer.
    Some(unsafe { std::mem::transmute_copy(&f) })
}

fn c_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ===========================================================================
// CUDA driver API
// ===========================================================================

pub struct Cuda {
    init: unsafe extern "C" fn(u32) -> i32,
    device_get_count: unsafe extern "C" fn(*mut i32) -> i32,
    device_get: unsafe extern "C" fn(*mut i32, i32) -> i32,
    device_get_name: unsafe extern "C" fn(*mut c_char, i32, i32) -> i32,
    device_get_attribute: unsafe extern "C" fn(*mut i32, i32, i32) -> i32,
    device_get_pci_bus_id: unsafe extern "C" fn(*mut c_char, i32, i32) -> i32,
    ctx_create: unsafe extern "C" fn(*mut Ptr, u32, i32) -> i32,
    ctx_destroy: unsafe extern "C" fn(Ptr) -> i32,
    module_load_data_ex: unsafe extern "C" fn(*mut Ptr, *const c_void, u32, *mut i32, *mut Ptr) -> i32,
    module_get_function: unsafe extern "C" fn(*mut Ptr, Ptr, *const c_char) -> i32,
    module_unload: unsafe extern "C" fn(Ptr) -> i32,
    mem_alloc: unsafe extern "C" fn(*mut u64, usize) -> i32,
    mem_get_info: unsafe extern "C" fn(*mut usize, *mut usize) -> i32,
    mem_free: unsafe extern "C" fn(u64) -> i32,
    memcpy_htod: unsafe extern "C" fn(u64, *const c_void, usize) -> i32,
    memcpy_dtoh: unsafe extern "C" fn(*mut c_void, u64, usize) -> i32,
    memcpy_dtod: unsafe extern "C" fn(u64, u64, usize) -> i32,
    launch_kernel: unsafe extern "C" fn(Ptr, u32, u32, u32, u32, u32, u32, u32, Ptr, *mut Ptr, *mut Ptr) -> i32,
    ctx_synchronize: unsafe extern "C" fn() -> i32,
    event_create: unsafe extern "C" fn(*mut Ptr, u32) -> i32,
    event_record: unsafe extern "C" fn(Ptr, Ptr) -> i32,
    event_synchronize: unsafe extern "C" fn(Ptr) -> i32,
    event_elapsed_time: unsafe extern "C" fn(*mut f32, Ptr, Ptr) -> i32,
    event_destroy: unsafe extern "C" fn(Ptr) -> i32,
    get_error_string: unsafe extern "C" fn(i32, *mut *const c_char) -> i32,
}

/// A CUDA device that is a Tesla V100.
#[derive(Clone, Debug)]
pub struct Device {
    pub ordinal: i32,
    pub name: String,
    /// "0000:31:00.0"
    pub bus_id: String,
    pub sms: u32,
}

const ATTR_MULTIPROCESSOR_COUNT: i32 = 16;
const JIT_ERROR_LOG_BUFFER: i32 = 5;
const JIT_ERROR_LOG_BUFFER_SIZE_BYTES: i32 = 6;

impl Cuda {
    pub fn load() -> Result<Cuda, String> {
        let lib = load_library(&["nvcuda.dll"]).ok_or("nvcuda.dll not found: is NVIDIA's driver installed?")?;
        let cuda = Cuda {
            init: sym!(lib, "cuInit"),
            device_get_count: sym!(lib, "cuDeviceGetCount"),
            device_get: sym!(lib, "cuDeviceGet"),
            device_get_name: sym!(lib, "cuDeviceGetName"),
            device_get_attribute: sym!(lib, "cuDeviceGetAttribute"),
            device_get_pci_bus_id: sym!(lib, "cuDeviceGetPCIBusId"),
            ctx_create: sym!(lib, "cuCtxCreate_v2"),
            ctx_destroy: sym!(lib, "cuCtxDestroy_v2"),
            module_load_data_ex: sym!(lib, "cuModuleLoadDataEx"),
            module_get_function: sym!(lib, "cuModuleGetFunction"),
            module_unload: sym!(lib, "cuModuleUnload"),
            mem_alloc: sym!(lib, "cuMemAlloc_v2"),
            mem_get_info: sym!(lib, "cuMemGetInfo_v2"),
            mem_free: sym!(lib, "cuMemFree_v2"),
            memcpy_htod: sym!(lib, "cuMemcpyHtoD_v2"),
            memcpy_dtoh: sym!(lib, "cuMemcpyDtoH_v2"),
            memcpy_dtod: sym!(lib, "cuMemcpyDtoD_v2"),
            launch_kernel: sym!(lib, "cuLaunchKernel"),
            ctx_synchronize: sym!(lib, "cuCtxSynchronize"),
            event_create: sym!(lib, "cuEventCreate"),
            event_record: sym!(lib, "cuEventRecord"),
            event_synchronize: sym!(lib, "cuEventSynchronize"),
            event_elapsed_time: sym!(lib, "cuEventElapsedTime"),
            event_destroy: sym!(lib, "cuEventDestroy_v2"),
            get_error_string: sym!(lib, "cuGetErrorString"),
        };
        cuda.check(unsafe { (cuda.init)(0) }, "cuInit")?;
        Ok(cuda)
    }

    fn check(&self, code: i32, what: &str) -> Result<(), String> {
        if code == 0 {
            return Ok(());
        }
        let mut text: *const c_char = std::ptr::null();
        unsafe { (self.get_error_string)(code, &mut text) };
        let text = if text.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(text) }.to_string_lossy().into_owned()
        };
        Err(format!("{what} failed: CUDA error {code} {text}"))
    }

    /// Every Tesla V100 CUDA can see.
    pub fn v100s(&self) -> Result<Vec<Device>, String> {
        let mut count = 0;
        self.check(unsafe { (self.device_get_count)(&mut count) }, "cuDeviceGetCount")?;
        let mut out = Vec::new();
        for ordinal in 0..count {
            let mut dev = 0;
            self.check(unsafe { (self.device_get)(&mut dev, ordinal) }, "cuDeviceGet")?;
            let mut name = [0 as c_char; 128];
            self.check(unsafe { (self.device_get_name)(name.as_mut_ptr(), 128, dev) }, "cuDeviceGetName")?;
            let name = c_string(&name);
            if !name.contains("V100") {
                continue;
            }
            let mut bus = [0 as c_char; 32];
            self.check(unsafe { (self.device_get_pci_bus_id)(bus.as_mut_ptr(), 32, dev) }, "cuDeviceGetPCIBusId")?;
            let mut sms = 0;
            self.check(
                unsafe { (self.device_get_attribute)(&mut sms, ATTR_MULTIPROCESSOR_COUNT, dev) },
                "cuDeviceGetAttribute",
            )?;
            out.push(Device { ordinal: dev, name, bus_id: c_string(&bus), sms: sms.max(1) as u32 });
        }
        Ok(out)
    }
}

/// Numbers the load threads publish for the live display (f64 bits).
#[derive(Default)]
pub struct Live {
    pub bandwidth: AtomicU64,
    pub tensor: AtomicU64,
    pub fp32: AtomicU64,
}

impl Live {
    pub fn put(slot: &AtomicU64, value: f64) {
        slot.store(value.to_bits(), Ordering::Relaxed);
    }
    pub fn get(slot: &AtomicU64) -> f64 {
        f64::from_bits(slot.load(Ordering::Relaxed))
    }
}

/// A context with the kernels loaded and some device buffers.
struct Ctx<'a> {
    cuda: &'a Cuda,
    ctx: Ptr,
    module: Ptr,
    mma: Ptr,
    fma: Ptr,
    fill: Ptr,
    check: Ptr,
    ev: [Ptr; 2],
    buffers: Vec<u64>,
}

impl<'a> Ctx<'a> {
    fn new(cuda: &'a Cuda, dev: &Device) -> Result<Ctx<'a>, String> {
        let mut ctx = std::ptr::null_mut();
        cuda.check(unsafe { (cuda.ctx_create)(&mut ctx, 0, dev.ordinal) }, "cuCtxCreate")?;
        let null = std::ptr::null_mut();
        let mut me = Ctx { cuda, ctx, module: null, mma: null, fma: null, fill: null, check: null, ev: [null; 2], buffers: Vec::new() };
        let ptx = format!("{}\0", ptx());
        let mut log = vec![0u8; 4096];
        let mut options = [JIT_ERROR_LOG_BUFFER, JIT_ERROR_LOG_BUFFER_SIZE_BYTES];
        let mut values = [log.as_mut_ptr() as Ptr, log.len() as Ptr];
        let r = unsafe {
            (cuda.module_load_data_ex)(&mut me.module, ptx.as_ptr() as *const c_void, 2, options.as_mut_ptr(), values.as_mut_ptr())
        };
        if r != 0 {
            let detail = String::from_utf8_lossy(&log).trim_end_matches('\0').trim().to_string();
            return Err(format!("{} {detail}", cuda.check(r, "PTX compile").unwrap_err()));
        }
        cuda.check(unsafe { (cuda.module_get_function)(&mut me.mma, me.module, c"mma_loop".as_ptr()) }, "mma_loop")?;
        cuda.check(unsafe { (cuda.module_get_function)(&mut me.fma, me.module, c"fma_loop".as_ptr()) }, "fma_loop")?;
        cuda.check(unsafe { (cuda.module_get_function)(&mut me.fill, me.module, c"mem_fill".as_ptr()) }, "mem_fill")?;
        cuda.check(unsafe { (cuda.module_get_function)(&mut me.check, me.module, c"mem_check".as_ptr()) }, "mem_check")?;
        for e in me.ev.iter_mut() {
            cuda.check(unsafe { (cuda.event_create)(e, 0) }, "cuEventCreate")?;
        }
        Ok(me)
    }

    /// Free device memory, bytes.
    fn free_bytes(&self) -> Result<usize, String> {
        let (mut free, mut total) = (0usize, 0usize);
        self.cuda.check(unsafe { (self.cuda.mem_get_info)(&mut free, &mut total) }, "cuMemGetInfo")?;
        Ok(free)
    }

    fn alloc(&mut self, bytes: usize) -> Result<u64, String> {
        let mut p = 0u64;
        self.cuda.check(unsafe { (self.cuda.mem_alloc)(&mut p, bytes) }, "cuMemAlloc")?;
        self.buffers.push(p);
        Ok(p)
    }

    /// Runs `work` between two events and returns the GPU time in ms.
    fn timed(&self, work: impl FnOnce() -> Result<(), String>) -> Result<f64, String> {
        let c = self.cuda;
        c.check(unsafe { (c.event_record)(self.ev[0], std::ptr::null_mut()) }, "cuEventRecord")?;
        work()?;
        c.check(unsafe { (c.event_record)(self.ev[1], std::ptr::null_mut()) }, "cuEventRecord")?;
        c.check(unsafe { (c.event_synchronize)(self.ev[1]) }, "cuEventSynchronize")?;
        let mut ms = 0f32;
        c.check(unsafe { (c.event_elapsed_time)(&mut ms, self.ev[0], self.ev[1]) }, "cuEventElapsedTime")?;
        Ok((ms as f64).max(1e-3))
    }

    fn copies(&self, dst: u64, src: u64, bytes: usize, count: u32) -> Result<(), String> {
        for _ in 0..count {
            self.cuda.check(unsafe { (self.cuda.memcpy_dtod)(dst, src, bytes) }, "cuMemcpyDtoD")?;
        }
        Ok(())
    }

    fn launch(&self, f: Ptr, grid: u32, args: &mut [Ptr]) -> Result<(), String> {
        let c = self.cuda;
        c.check(
            unsafe { (c.launch_kernel)(f, grid, 1, 1, 256, 1, 1, 0, std::ptr::null_mut(), args.as_mut_ptr(), std::ptr::null_mut()) },
            "cuLaunchKernel",
        )
    }

    fn to_host(&self, dst: &mut [u32], src: u64) -> Result<(), String> {
        let c = self.cuda;
        c.check(unsafe { (c.memcpy_dtoh)(dst.as_mut_ptr() as *mut c_void, src, dst.len() * 4) }, "cuMemcpyDtoH")
    }

    fn to_device(&self, dst: u64, src: &[u32]) -> Result<(), String> {
        let c = self.cuda;
        c.check(unsafe { (c.memcpy_htod)(dst, src.as_ptr() as *const c_void, src.len() * 4) }, "cuMemcpyHtoD")
    }
}

impl Drop for Ctx<'_> {
    fn drop(&mut self) {
        let c = self.cuda;
        unsafe {
            (c.ctx_synchronize)();
            for &b in &self.buffers {
                (c.mem_free)(b);
            }
            for &e in &self.ev {
                if !e.is_null() {
                    (c.event_destroy)(e);
                }
            }
            if !self.module.is_null() {
                (c.module_unload)(self.module);
            }
            (c.ctx_destroy)(self.ctx);
        }
    }
}

/// The two kernels.
///
/// `mma_loop(a, out, iters)`: every warp loads one 16x16 FP16 tile of 0.25s
/// as A and B and runs `iters` x 4 tensor-core MMAs into four independent
/// FP32 accumulators, then stores their sum. Each MMA adds 16 x 0.25 x 0.25
/// = 1.0 to every element, so every stored value must be exactly 4 x iters.
///
/// `fma_loop(out, iters)`: 8 independent FMA chains x 4 per iteration.
pub fn ptx() -> String {
    let regs = |p: &str| (0..8).map(|i| format!("%{p}{i}")).collect::<Vec<_>>().join(",");
    let (a, b) = (regs("a"), regs("b"));
    let mut s = String::from(
        ".version 7.0\n.target sm_70\n.address_size 64\n\n\
         .visible .entry mma_loop(.param .u64 p_a, .param .u64 p_out, .param .u32 p_iters)\n{\n\
         .reg .pred %p;\n.reg .b32 %r<8>;\n.reg .b64 %rd<8>;\n\
         .reg .f16x2 %a<8>;\n.reg .f16x2 %b<8>;\n\
         .reg .f32 %c<8>;\n.reg .f32 %d<8>;\n.reg .f32 %e<8>;\n.reg .f32 %g<8>;\n\
         ld.param.u64 %rd0, [p_a];\nld.param.u64 %rd1, [p_out];\nld.param.u32 %r0, [p_iters];\n\
         cvta.to.global.u64 %rd0, %rd0;\ncvta.to.global.u64 %rd1, %rd1;\n",
    );
    s += &format!("wmma.load.a.sync.aligned.row.m16n16k16.global.f16 {{{a}}}, [%rd0], 16;\n");
    s += &format!("wmma.load.b.sync.aligned.col.m16n16k16.global.f16 {{{b}}}, [%rd0], 16;\n");
    for acc in ["c", "d", "e", "g"] {
        for i in 0..8 {
            s += &format!("mov.f32 %{acc}{i}, 0f00000000;\n");
        }
    }
    s += "mov.u32 %r1, 0;\nMMA_LOOP:\n";
    for acc in ["c", "d", "e", "g"] {
        let r = regs(acc);
        s += &format!("wmma.mma.sync.aligned.row.col.m16n16k16.f32.f32 {{{r}}}, {{{a}}}, {{{b}}}, {{{r}}};\n");
    }
    s += "add.u32 %r1, %r1, 1;\nsetp.lt.u32 %p, %r1, %r0;\n@%p bra MMA_LOOP;\n";
    for i in 0..8 {
        s += &format!("add.f32 %c{i}, %c{i}, %d{i};\nadd.f32 %c{i}, %c{i}, %e{i};\nadd.f32 %c{i}, %c{i}, %g{i};\n");
    }
    s += "mov.u32 %r2, %ctaid.x;\nmov.u32 %r3, %ntid.x;\nmov.u32 %r4, %tid.x;\n\
          mad.lo.u32 %r5, %r2, %r3, %r4;\nshr.u32 %r5, %r5, 5;\n\
          mul.wide.u32 %rd2, %r5, 1024;\nadd.u64 %rd3, %rd1, %rd2;\n";
    s += &format!("wmma.store.d.sync.aligned.row.m16n16k16.global.f32 [%rd3], {{{}}}, 16;\nret;\n}}\n\n", regs("c"));

    let hex = |v: f32| format!("0f{:08X}", v.to_bits());
    s += ".visible .entry fma_loop(.param .u64 p_out, .param .u32 p_iters)\n{\n\
          .reg .pred %p;\n.reg .b32 %r<8>;\n.reg .b64 %rd<4>;\n.reg .f32 %f<12>;\n\
          ld.param.u64 %rd0, [p_out];\nld.param.u32 %r0, [p_iters];\ncvta.to.global.u64 %rd0, %rd0;\n\
          mov.u32 %r2, %ctaid.x;\nmov.u32 %r3, %ntid.x;\nmov.u32 %r4, %tid.x;\nmad.lo.u32 %r5, %r2, %r3, %r4;\n\
          cvt.rn.f32.u32 %f8, %r5;\n";
    s += &format!("mul.f32 %f8, %f8, {};\nmov.f32 %f9, {};\n", hex(1e-7), hex(0.999_99));
    for i in 0..8 {
        s += &format!("add.f32 %f{i}, %f8, {};\n", hex(1.0 + i as f32));
    }
    s += "mov.u32 %r1, 0;\nFMA_LOOP:\n";
    for _ in 0..4 {
        for i in 0..8 {
            s += &format!("fma.rn.f32 %f{i}, %f{i}, %f9, %f8;\n");
        }
    }
    s += "add.u32 %r1, %r1, 1;\nsetp.lt.u32 %p, %r1, %r0;\n@%p bra FMA_LOOP;\n";
    for i in 1..8 {
        s += &format!("add.f32 %f0, %f0, %f{i};\n");
    }
    s += "mul.wide.u32 %rd1, %r5, 4;\nadd.u64 %rd2, %rd0, %rd1;\nst.global.f32 [%rd2], %f0;\nret;\n}\n\n";
    s += &memory_ptx();
    s
}

/// `mem_fill(buf, n4, seed)` writes word k of `buf` (n4 x 16 bytes) as
/// `(k * 0x9E3779B1) ^ seed`; `mem_check(buf, n4, seed, errs)` reads it all
/// back and adds the number of words that differ to `*errs`. Both stride
/// over the buffer with 16-byte vector accesses.
fn memory_ptx() -> String {
    // the index and the four expected words of vector %rd2 into %r6..%r9
    let expect = "cvt.u32.u64 %r5, %rd2;\nshl.b32 %r5, %r5, 2;\n\
        mul.lo.u32 %r6, %r5, 0x9E3779B1;\nxor.b32 %r6, %r6, %r0;\n\
        add.u32 %r7, %r5, 1;\nmul.lo.u32 %r7, %r7, 0x9E3779B1;\nxor.b32 %r7, %r7, %r0;\n\
        add.u32 %r8, %r5, 2;\nmul.lo.u32 %r8, %r8, 0x9E3779B1;\nxor.b32 %r8, %r8, %r0;\n\
        add.u32 %r9, %r5, 3;\nmul.lo.u32 %r9, %r9, 0x9E3779B1;\nxor.b32 %r9, %r9, %r0;\n\
        shl.b64 %rd5, %rd2, 4;\nadd.u64 %rd6, %rd0, %rd5;\n";
    // thread index %rd2 and grid stride %rd4
    let index = "mov.u32 %r1, %ctaid.x;\nmov.u32 %r2, %ntid.x;\nmov.u32 %r3, %tid.x;\nmov.u32 %r4, %nctaid.x;\n\
        mul.wide.u32 %rd2, %r1, %r2;\ncvt.u64.u32 %rd3, %r3;\nadd.u64 %rd2, %rd2, %rd3;\n\
        mul.wide.u32 %rd4, %r4, %r2;\n";
    let mut s = String::new();
    s += ".visible .entry mem_fill(.param .u64 p_buf, .param .u64 p_n4, .param .u32 p_seed)\n{\n\
          .reg .pred %p;\n.reg .b32 %r<20>;\n.reg .b64 %rd<12>;\n\
          ld.param.u64 %rd0, [p_buf];\nld.param.u64 %rd1, [p_n4];\nld.param.u32 %r0, [p_seed];\n\
          cvta.to.global.u64 %rd0, %rd0;\n";
    s += index;
    s += "FILL_LOOP:\nsetp.ge.u64 %p, %rd2, %rd1;\n@%p bra FILL_END;\n";
    s += expect;
    s += "st.global.v4.u32 [%rd6], {%r6, %r7, %r8, %r9};\nadd.u64 %rd2, %rd2, %rd4;\nbra FILL_LOOP;\nFILL_END:\nret;\n}\n\n";

    s += ".visible .entry mem_check(.param .u64 p_buf, .param .u64 p_n4, .param .u32 p_seed, .param .u64 p_errs)\n{\n\
          .reg .pred %p;\n.reg .b32 %r<20>;\n.reg .b64 %rd<12>;\n\
          ld.param.u64 %rd0, [p_buf];\nld.param.u64 %rd1, [p_n4];\nld.param.u32 %r0, [p_seed];\n\
          cvta.to.global.u64 %rd0, %rd0;\nmov.u32 %r10, 0;\n";
    s += index;
    s += "CHECK_LOOP:\nsetp.ge.u64 %p, %rd2, %rd1;\n@%p bra CHECK_END;\n";
    s += expect;
    s += "ld.global.cs.v4.u32 {%r11, %r12, %r13, %r14}, [%rd6];\n";
    for (got, want) in [(11, 6), (12, 7), (13, 8), (14, 9)] {
        s += &format!("setp.ne.u32 %p, %r{got}, %r{want};\nselp.u32 %r15, 1, 0, %p;\nadd.u32 %r10, %r10, %r15;\n");
    }
    s += "add.u64 %rd2, %rd2, %rd4;\nbra CHECK_LOOP;\nCHECK_END:\n\
          setp.eq.u32 %p, %r10, 0;\n@%p bra CHECK_DONE;\n\
          ld.param.u64 %rd7, [p_errs];\ncvta.to.global.u64 %rd7, %rd7;\natom.global.add.u32 %r16, [%rd7], %r10;\n\
          CHECK_DONE:\nret;\n}\n";
    s
}

const COPY_BYTES: usize = 128 << 20;
const MMA_FLOPS: f64 = 2.0 * 16.0 * 16.0 * 16.0;

/// Kernel launch shapes and calibrated sizes for one card.
struct Kernels<'a> {
    ctx: Ctx<'a>,
    src: u64,
    dst: u64,
    tile: u64,
    mma_out: u64,
    fma_out: u64,
    mma_grid: u32,
    fma_grid: u32,
    /// The memory-test buffer: most of the card's free memory (load only).
    big: u64,
    big_n4: u64,
    errs: u64,
    mem_grid: u32,
}

impl<'a> Kernels<'a> {
    fn new(cuda: &'a Cuda, dev: &Device) -> Result<Kernels<'a>, String> {
        let mut ctx = Ctx::new(cuda, dev)?;
        let (mma_grid, fma_grid) = (dev.sms * 4, dev.sms * 8);
        let src = ctx.alloc(COPY_BYTES)?;
        let dst = ctx.alloc(COPY_BYTES)?;
        let tile = ctx.alloc(512)?;
        let mma_out = ctx.alloc(mma_grid as usize * 8 * 1024)?;
        let fma_out = ctx.alloc(fma_grid as usize * 256 * 4)?;
        ctx.to_device(tile, &[0x3400_3400u32; 128])?; // 0.25 in FP16, twice per word
        let errs = ctx.alloc(4)?;
        Ok(Kernels { ctx, src, dst, tile, mma_out, fma_out, mma_grid, fma_grid, big: 0, big_n4: 0, errs, mem_grid: dev.sms * 8 })
    }

    /// Takes `share` of the free memory for the memory test (at least
    /// 256 MB); tries smaller if the driver refuses.
    fn take_memory(&mut self, share: f64) -> Result<u64, String> {
        let free = self.ctx.free_bytes()? as f64;
        let mut bytes = ((free * share) as u64 / (1 << 20)) << 20;
        loop {
            if bytes < 256 << 20 {
                return Err(format!("only {:.0} MB of GPU memory is free for the memory test", free / 1e6));
            }
            let mut p = 0u64;
            if unsafe { (self.ctx.cuda.mem_alloc)(&mut p, bytes as usize) } == 0 {
                self.ctx.buffers.push(p);
                self.big = p;
                self.big_n4 = bytes / 16;
                return Ok(bytes);
            }
            bytes = (bytes * 3 / 4 / (1 << 20)) << 20;
        }
    }

    /// Writes the pattern for `seed` over the test buffer; GB/s.
    fn fill(&self, seed: u32) -> Result<f64, String> {
        let (mut b, mut n, mut sd) = (self.big, self.big_n4, seed);
        let mut args = [&mut b as *mut u64 as Ptr, &mut n as *mut u64 as Ptr, &mut sd as *mut u32 as Ptr];
        let ms = self.ctx.timed(|| self.ctx.launch(self.ctx.fill, self.mem_grid, &mut args))?;
        Ok(self.big_n4 as f64 * 16.0 / (ms * 1e-3) / 1e9)
    }

    /// Reads the test buffer back and checks every word against `seed`;
    /// (read GB/s, words that were wrong).
    fn check(&self, seed: u32) -> Result<(f64, u32), String> {
        self.ctx.to_device(self.errs, &[0])?;
        let (mut b, mut n, mut sd, mut e) = (self.big, self.big_n4, seed, self.errs);
        let mut args = [
            &mut b as *mut u64 as Ptr,
            &mut n as *mut u64 as Ptr,
            &mut sd as *mut u32 as Ptr,
            &mut e as *mut u64 as Ptr,
        ];
        let ms = self.ctx.timed(|| self.ctx.launch(self.ctx.check, self.mem_grid, &mut args))?;
        let mut wrong = [0u32];
        self.ctx.to_host(&mut wrong, self.errs)?;
        Ok((self.big_n4 as f64 * 16.0 / (ms * 1e-3) / 1e9, wrong[0]))
    }

    /// GB/s for `count` copies (each reads and writes COPY_BYTES).
    fn bandwidth(&self, count: u32) -> Result<f64, String> {
        let ms = self.ctx.timed(|| self.ctx.copies(self.dst, self.src, COPY_BYTES, count))?;
        Ok(2.0 * COPY_BYTES as f64 * count as f64 / (ms * 1e-3) / 1e9)
    }

    fn mma(&self, iters: u32) -> Result<f64, String> {
        let (mut a, mut out, mut n) = (self.tile, self.mma_out, iters);
        let mut args = [&mut a as *mut u64 as Ptr, &mut out as *mut u64 as Ptr, &mut n as *mut u32 as Ptr];
        let ms = self.ctx.timed(|| self.ctx.launch(self.ctx.mma, self.mma_grid, &mut args))?;
        let warps = self.mma_grid as f64 * 8.0;
        Ok(warps * iters as f64 * 4.0 * MMA_FLOPS / (ms * 1e-3) / 1e12)
    }

    /// Every warp's first tile must hold exactly 4 x iters.
    fn mma_correct(&self, iters: u32) -> Result<bool, String> {
        let mut tile = vec![0u32; 256];
        let want = (4.0 * iters as f32).to_bits();
        for warp in [0usize, (self.mma_grid as usize * 8) / 2, self.mma_grid as usize * 8 - 1] {
            self.ctx.to_host(&mut tile, self.mma_out + warp as u64 * 1024)?;
            if tile.iter().any(|&v| v != want) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn fma(&self, iters: u32) -> Result<f64, String> {
        let (mut out, mut n) = (self.fma_out, iters);
        let mut args = [&mut out as *mut u64 as Ptr, &mut n as *mut u32 as Ptr];
        let ms = self.ctx.timed(|| self.ctx.launch(self.ctx.fma, self.fma_grid, &mut args))?;
        let threads = self.fma_grid as f64 * 256.0;
        Ok(threads * iters as f64 * 32.0 * 2.0 / (ms * 1e-3) / 1e12)
    }

    /// Iterations for about `target_ms` of `run`, from a short test run.
    fn calibrate(&self, run: impl Fn(&Self, u32) -> Result<f64, String>, work_per_iter: f64, target_ms: f64) -> Result<u32, String> {
        let probe = 256u32;
        let rate = run(self, probe)?; // in units of 1e12 work per s
        let per_ms = rate * 1e9 / work_per_iter; // iterations per ms
        Ok(((per_ms * target_ms) as u32).clamp(probe, 4_000_000))
    }
}

/// Before/after benchmark of one card.
#[derive(Clone, Copy, Debug, Default)]
pub struct BenchOut {
    pub bandwidth_gbs: f64,
    pub tensor_tflops: f64,
    pub fp32_tflops: f64,
}

pub fn bench(cuda: &Cuda, dev: &Device, live: &Live, stop: &AtomicBool) -> Result<BenchOut, String> {
    let k = Kernels::new(cuda, dev)?;
    let mut out = BenchOut::default();
    let halt = || if stop.load(Ordering::Relaxed) { Err("stopped".to_string()) } else { Ok(()) };

    k.bandwidth(8)?; // warm up
    for _ in 0..12 {
        halt()?;
        out.bandwidth_gbs = out.bandwidth_gbs.max(k.bandwidth(48)?);
        Live::put(&live.bandwidth, out.bandwidth_gbs);
    }

    let mma_work = k.mma_grid as f64 * 8.0 * 4.0 * MMA_FLOPS;
    let iters = k.calibrate(|k, n| k.mma(n), mma_work, 250.0)?;
    for _ in 0..8 {
        halt()?;
        out.tensor_tflops = out.tensor_tflops.max(k.mma(iters)?);
        Live::put(&live.tensor, out.tensor_tflops);
    }
    if !k.mma_correct(iters)? {
        return Err("tensor-core results were wrong (a core clock problem)".into());
    }

    let fma_work = k.fma_grid as f64 * 256.0 * 64.0;
    let iters = k.calibrate(|k, n| k.fma(n), fma_work, 250.0)?;
    for _ in 0..6 {
        halt()?;
        out.fp32_tflops = out.fp32_tflops.max(k.fma(iters)?);
        Live::put(&live.fp32, out.fp32_tflops);
    }
    Ok(out)
}

/// The optimizer's sustained load on one card.
#[derive(Clone, Debug, Default)]
pub struct LoadOut {
    pub bandwidth_gbs: f64,
    pub tensor_tflops: f64,
    /// Every memory word and every tensor result checked out.
    pub verified: bool,
    pub problem: String,
    /// Memory covered by the test, GB.
    pub tested_gb: f64,
    /// Full write + read passes over it.
    pub passes: u32,
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}


/// Share of the free memory the optimizer's memory test covers.
const TEST_SHARE: f64 = 0.80;

/// The load. `tensor_share` is the share of each round spent on tensor
/// math (the rest is the memory write + read pass), so the heat and power
/// match the work the optimizer tunes for: LLM decode is mostly memory
/// reads, training mostly tensor math.
pub fn load(cuda: &Cuda, dev: &Device, live: &Live, stop: &AtomicBool, tensor_share: f64) -> Result<LoadOut, String> {
    let mut k = Kernels::new(cuda, dev)?;
    let bytes = k.take_memory(TEST_SHARE)?;
    // time one memory pass to size the tensor part of a round
    k.fill(0)?; // warm up
    let t0 = Instant::now();
    k.fill(0)?;
    k.check(0)?;
    let memory_ms = (t0.elapsed().as_secs_f64() * 1e3).max(5.0);
    let share = tensor_share.clamp(0.1, 0.9);
    let tensor_ms = (memory_ms * share / (1.0 - share)).clamp(10.0, 600.0);
    let mma_work = k.mma_grid as f64 * 8.0 * 4.0 * MMA_FLOPS;
    let iters = k.calibrate(|k, n| k.mma(n), mma_work, tensor_ms)?;

    let start = Instant::now();
    let (mut bw, mut tc) = (Vec::new(), Vec::new());
    let mut out = LoadOut { verified: true, tested_gb: bytes as f64 / 1e9, ..LoadOut::default() };
    let mut pass = 0u32;
    while !stop.load(Ordering::Relaxed) {
        // a new pattern every pass, and its inverse every other pass, so
        // every bit is written both ways
        let seed = pass.wrapping_mul(0x85EB_CA6B) ^ if pass % 2 == 1 { 0xFFFF_FFFF } else { 0 };
        pass += 1;
        k.fill(seed)?;
        let (b, wrong) = k.check(seed)?;
        let t = k.mma(iters)?;
        Live::put(&live.bandwidth, b);
        Live::put(&live.tensor, t);
        out.passes = pass;
        if wrong > 0 {
            out.verified = false;
            out.problem = format!("{wrong} memory word{} read back wrong (pass {pass})", if wrong == 1 { "" } else { "s" });
            break;
        }
        if start.elapsed().as_secs_f64() > 2.0 {
            bw.push(b);
            tc.push(t);
        }
        if !k.mma_correct(iters)? {
            out.verified = false;
            out.problem = "tensor-core results were wrong".into();
            break;
        }
    }
    out.bandwidth_gbs = median(bw);
    out.tensor_tflops = median(tc);
    Ok(out)
}

// ===========================================================================
// NVML
// ===========================================================================

pub struct Nvml {
    get_handle: unsafe extern "C" fn(*const c_char, *mut Ptr) -> i32,
    temperature: unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32,
    power_usage: unsafe extern "C" fn(Ptr, *mut u32) -> i32,
    clock_info: unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32,
    power_constraints: unsafe extern "C" fn(Ptr, *mut u32, *mut u32) -> i32,
    power_default: unsafe extern "C" fn(Ptr, *mut u32) -> i32,
    power_limit: unsafe extern "C" fn(Ptr, *mut u32) -> i32,
    set_power_limit: unsafe extern "C" fn(Ptr, u32) -> i32,
    supported_clocks: unsafe extern "C" fn(Ptr, u32, *mut u32, *mut u32) -> i32,
    default_app_clock: unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32,
    set_app_clocks: unsafe extern "C" fn(Ptr, u32, u32) -> i32,
    reset_app_clocks: unsafe extern "C" fn(Ptr) -> i32,
    app_clock: Option<unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32>,
    ecc_total: unsafe extern "C" fn(Ptr, u32, u32, *mut u64) -> i32,
    retired_pending: unsafe extern "C" fn(Ptr, *mut u32) -> i32,
    error_string: unsafe extern "C" fn(i32) -> *const c_char,
    field_values: Option<unsafe extern "C" fn(Ptr, i32, *mut FieldValue) -> i32>,
    temp_threshold: Option<unsafe extern "C" fn(Ptr, u32, *mut u32) -> i32>,
    throttle_reasons: Option<unsafe extern "C" fn(Ptr, *mut u64) -> i32>,
}

/// nvmlFieldValue_t
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FieldValue {
    field_id: u32,
    scope_id: u32,
    timestamp: i64,
    latency_usec: i64,
    value_type: u32,
    ret: i32,
    value: u64,
}

/// NVML_FI_DEV_MEMORY_TEMP: the HBM2 temperature.
const FI_DEV_MEMORY_TEMP: u32 = 82;
/// NVML_TEMPERATURE_THRESHOLD_MEM_MAX
const THRESHOLD_MEM_MAX: u32 = 2;
/// NVML_TEMPERATURE_THRESHOLD_SLOWDOWN
const THRESHOLD_SLOWDOWN: u32 = 1;
const THRESHOLD_SHUTDOWN: u32 = 0;
const THRESHOLD_GPU_MAX: u32 = 3;

/// nvmlDeviceGetTemperatureThreshold results.
#[derive(Clone, Copy, Debug, Default)]
pub struct TempLimits {
    pub shutdown: Option<u32>,
    pub slowdown: Option<u32>,
    pub mem_max: Option<u32>,
    pub gpu_max: Option<u32>,
}

/// A device handle (NVML's pointer, kept as an integer so it can be shared).
pub type Handle = usize;

#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub temp_c: u32,
    /// HBM2 temperature, when the driver reports it.
    pub mem_temp_c: Option<u32>,
    pub power_w: f64,
    pub core_mhz: u32,
    /// nvmlClocksThrottleReasons bits at this moment (0 if not reported).
    pub throttle: u64,
}

/// nvmlClocksThrottleReasonSwPowerCap: held at the power limit (normal).
pub const THROTTLE_POWER_CAP: u64 = 0x4;
/// HwSlowdown, SwThermalSlowdown, HwThermalSlowdown, HwPowerBrakeSlowdown:
/// the card is protecting itself, which a tuned setting must never cause.
pub const THROTTLE_PROTECT: u64 = 0x8 | 0x20 | 0x40 | 0x80;

/// The protective throttle reasons in `bits`, in words.
pub fn throttle_text(bits: u64) -> String {
    let names = [(0x8, "hardware slowdown"), (0x20, "thermal slowdown"), (0x40, "hardware thermal slowdown"), (0x80, "power brake")];
    names.iter().filter(|(b, _)| bits & b != 0).map(|(_, n)| *n).collect::<Vec<_>>().join(", ")
}

const CLOCK_GRAPHICS: u32 = 0;
const CLOCK_MEM: u32 = 2;

impl Nvml {
    pub fn load() -> Result<Nvml, String> {
        let lib = load_library(&["nvml.dll", "C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll"])
            .ok_or("nvml.dll not found")?;
        let init: unsafe extern "C" fn() -> i32 = sym!(lib, "nvmlInit_v2");
        let nvml = Nvml {
            get_handle: sym!(lib, "nvmlDeviceGetHandleByPciBusId_v2"),
            temperature: sym!(lib, "nvmlDeviceGetTemperature"),
            power_usage: sym!(lib, "nvmlDeviceGetPowerUsage"),
            clock_info: sym!(lib, "nvmlDeviceGetClockInfo"),
            power_constraints: sym!(lib, "nvmlDeviceGetPowerManagementLimitConstraints"),
            power_default: sym!(lib, "nvmlDeviceGetPowerManagementDefaultLimit"),
            power_limit: sym!(lib, "nvmlDeviceGetPowerManagementLimit"),
            set_power_limit: sym!(lib, "nvmlDeviceSetPowerManagementLimit"),
            supported_clocks: sym!(lib, "nvmlDeviceGetSupportedGraphicsClocks"),
            default_app_clock: sym!(lib, "nvmlDeviceGetDefaultApplicationsClock"),
            set_app_clocks: sym!(lib, "nvmlDeviceSetApplicationsClocks"),
            reset_app_clocks: sym!(lib, "nvmlDeviceResetApplicationsClocks"),
            app_clock: optional(lib, "nvmlDeviceGetApplicationsClock"),
            ecc_total: sym!(lib, "nvmlDeviceGetTotalEccErrors"),
            retired_pending: sym!(lib, "nvmlDeviceGetRetiredPagesPendingStatus"),
            error_string: sym!(lib, "nvmlErrorString"),
            field_values: optional(lib, "nvmlDeviceGetFieldValues"),
            temp_threshold: optional(lib, "nvmlDeviceGetTemperatureThreshold"),
            throttle_reasons: optional(lib, "nvmlDeviceGetCurrentClocksThrottleReasons"),
        };
        let r = unsafe { init() };
        if r != 0 {
            return Err(format!("nvmlInit failed: {}", nvml.error(r)));
        }
        Ok(nvml)
    }

    fn error(&self, code: i32) -> String {
        let p = unsafe { (self.error_string)(code) };
        if p.is_null() {
            format!("NVML error {code}")
        } else {
            format!("NVML error {code} {}", unsafe { CStr::from_ptr(p) }.to_string_lossy())
        }
    }

    fn ok(&self, code: i32, what: &str) -> Result<(), String> {
        if code == 0 {
            Ok(())
        } else {
            Err(format!("{what}: {}", self.error(code)))
        }
    }

    pub fn handle(&self, bus_id: &str) -> Result<Handle, String> {
        let id = format!("{bus_id}\0");
        let mut h = std::ptr::null_mut();
        self.ok(unsafe { (self.get_handle)(id.as_ptr() as *const c_char, &mut h) }, "nvmlDeviceGetHandleByPciBusId")?;
        Ok(h as Handle)
    }

    pub fn sample(&self, h: Handle) -> Option<Sample> {
        let d = h as Ptr;
        let (mut t, mut p, mut c) = (0u32, 0u32, 0u32);
        unsafe {
            if (self.temperature)(d, 0, &mut t) != 0 {
                return None;
            }
            (self.power_usage)(d, &mut p);
            (self.clock_info)(d, CLOCK_GRAPHICS, &mut c);
        }
        let mut reasons = 0u64;
        if let Some(f) = self.throttle_reasons {
            if unsafe { f(d, &mut reasons) } != 0 {
                reasons = 0;
            }
        }
        Some(Sample { temp_c: t, mem_temp_c: self.mem_temp(h), power_w: p as f64 / 1000.0, core_mhz: c, throttle: reasons })
    }

    /// The HBM2 temperature, °C, if this driver and card report it.
    pub fn mem_temp(&self, h: Handle) -> Option<u32> {
        let f = self.field_values?;
        let mut v = FieldValue { field_id: FI_DEV_MEMORY_TEMP, ..FieldValue::default() };
        if unsafe { f(h as Ptr, 1, &mut v) } != 0 || v.ret != 0 {
            return None;
        }
        let c = match v.value_type {
            0 => f64::from_bits(v.value) as i64,
            1 => (v.value as u32) as i64,
            5 => (v.value as u32 as i32) as i64,
            _ => v.value as i64,
        };
        // 0 or absurd values mean "not reported"
        (1..=150).contains(&c).then_some(c as u32)
    }

    /// (HBM maximum, GPU slowdown) temperatures from the card's own limits.
    /// NVIDIA's own temperature limits for the card, °C, each when reported.
    pub fn temp_limits(&self, h: Handle) -> TempLimits {
        let Some(f) = self.temp_threshold else { return TempLimits::default() };
        let read = |kind: u32| {
            let mut t = 0u32;
            (unsafe { f(h as Ptr, kind, &mut t) } == 0 && t > 0 && t < 200).then_some(t)
        };
        TempLimits {
            shutdown: read(THRESHOLD_SHUTDOWN),
            slowdown: read(THRESHOLD_SLOWDOWN),
            mem_max: read(THRESHOLD_MEM_MAX),
            gpu_max: read(THRESHOLD_GPU_MAX),
        }
    }

    /// Volatile (this boot) corrected and uncorrected ECC counts, and
    /// whether a page retirement is pending.
    pub fn ecc(&self, h: Handle) -> Option<(u64, u64, bool)> {
        let d = h as Ptr;
        let (mut corrected, mut uncorrected, mut pending) = (0u64, 0u64, 0u32);
        unsafe {
            if (self.ecc_total)(d, 0, 0, &mut corrected) != 0 || (self.ecc_total)(d, 1, 0, &mut uncorrected) != 0 {
                return None;
            }
            (self.retired_pending)(d, &mut pending);
        }
        Some((corrected, uncorrected, pending != 0))
    }

    /// (min, max, default, current) power limit in W.
    pub fn power_limits(&self, h: Handle) -> Option<(u32, u32, u32, u32)> {
        let d = h as Ptr;
        let (mut lo, mut hi, mut def, mut cur) = (0u32, 0u32, 0u32, 0u32);
        unsafe {
            if (self.power_constraints)(d, &mut lo, &mut hi) != 0 || (self.power_default)(d, &mut def) != 0 {
                return None;
            }
            (self.power_limit)(d, &mut cur);
        }
        Some((lo / 1000, hi / 1000, def / 1000, cur / 1000))
    }

    pub fn set_power(&self, h: Handle, watts: u32) -> Result<(), String> {
        self.ok(unsafe { (self.set_power_limit)(h as Ptr, watts * 1000) }, "set power limit")
    }

    /// (default application core clock, every supported core clock), MHz.
    pub fn core_clocks(&self, h: Handle) -> Option<(u32, Vec<u32>)> {
        let d = h as Ptr;
        let (mut def, mut mem) = (0u32, 0u32);
        unsafe {
            if (self.default_app_clock)(d, CLOCK_GRAPHICS, &mut def) != 0 || (self.default_app_clock)(d, CLOCK_MEM, &mut mem) != 0 {
                return None;
            }
        }
        let mut count = 256u32;
        let mut clocks = vec![0u32; 256];
        if unsafe { (self.supported_clocks)(d, mem, &mut count, clocks.as_mut_ptr()) } != 0 {
            return None;
        }
        clocks.truncate(count as usize);
        Some((def, clocks))
    }

    pub fn set_core(&self, h: Handle, mhz: u32) -> Result<(), String> {
        let d = h as Ptr;
        let mut mem = 0u32;
        unsafe { (self.default_app_clock)(d, CLOCK_MEM, &mut mem) };
        self.ok(unsafe { (self.set_app_clocks)(d, mem, mhz) }, "set application clocks")
    }

    /// The core application clock set now, MHz.
    pub fn core_now(&self, h: Handle) -> Option<u32> {
        let f = self.app_clock?;
        let mut mhz = 0u32;
        (unsafe { f(h as Ptr, CLOCK_GRAPHICS, &mut mhz) } == 0 && mhz > 0).then_some(mhz)
    }

    pub fn reset_core(&self, h: Handle) -> Result<(), String> {
        self.ok(unsafe { (self.reset_app_clocks)(h as Ptr) }, "reset application clocks")
    }
}
