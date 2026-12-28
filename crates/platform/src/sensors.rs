//! Hardware telemetry reader for the Smooth shell:
//! - CPU temperature (°C, overall core/package — never hotspot) & package power (W):
//!   read lock-free from Shared Memory (`smooth --telemetry` via PawnIO) or directly
//!   via PawnIO when running elevated. Zero HTTP, zero JSON, zero WMI, never times out.
//! - GPU enumeration & VRAM via DXGI + direct NVIDIA telemetry via `nvml.dll`.
use crate::pawnio::CpuReader;
use crate::stats::Gpu;
use crate::telemetry::{self, CpuSample};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::*;

/// Snapshot of overall core/package temperature (°C, never hotspot), power (W), and GPUs.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub cpu_temp: Option<f32>,
    pub cpu_power: Option<f32>,
    pub gpus: Vec<Gpu>,
}

/// Grace window to retain the last valid CPU reading across momentary gaps under heavy load.
const GRACE: Duration = Duration::from_secs(10);

pub struct Sensors {
    nvml: Option<Nvml>,
    direct_cpu: Option<CpuReader>,
    shm: telemetry::Reader,
    last_cpu: Option<(CpuSample, Instant)>,
}

impl Default for Sensors {
    fn default() -> Self {
        // If Smooth itself is elevated, direct PawnIO succeeds immediately; otherwise use Shared Memory.
        let direct_cpu = CpuReader::open();
        Self { nvml: Nvml::load(), direct_cpu, shm: telemetry::Reader::default(), last_cpu: None }
    }
}

impl Sensors {
    pub fn read(&mut self) -> Reading {
        let mut gpus = enumerate_gpus();
        if let Some(nv) = &self.nvml {
            nv.fill(&mut gpus);
        }

        let live = if let Some(cpu) = &mut self.direct_cpu {
            Some(cpu.sample())
        } else {
            self.shm.read()
        };

        let sample = merge_with_grace(&mut self.last_cpu, live, Instant::now());
        Reading { cpu_temp: sample.temp, cpu_power: sample.power, gpus }
    }
}

/// Keep the last known valid temperature/power briefly across transient gaps,
/// so the bar never flickers or drops °C/W during 100% CPU spikes.
fn merge_with_grace(cache: &mut Option<(CpuSample, Instant)>, live: Option<CpuSample>, now: Instant) -> CpuSample {
    match live {
        Some(s) if s.temp.is_some() || s.power.is_some() => {
            let merged = match cache {
                Some((prev, at)) if now.duration_since(*at) <= GRACE => CpuSample {
                    temp: s.temp.or(prev.temp),
                    power: s.power.or(prev.power),
                },
                _ => s,
            };
            *cache = Some((merged, now));
            merged
        }
        _ => match cache {
            Some((prev, at)) if now.duration_since(*at) <= GRACE => *prev,
            _ => {
                *cache = None;
                CpuSample::default()
            }
        },
    }
}

/// Enumerate physical GPUs via DXGI, excluding software adapters.
fn enumerate_gpus() -> Vec<Gpu> {
    let mut out = vec![];
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else { return out };
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                continue;
            }
            let name = crate::util::text(&desc.Description);
            if name.is_empty() {
                continue;
            }
            let vram_total = desc.DedicatedVideoMemory as u64;
            let mut vram_used = 0u64;
            if let Ok(a3) = adapter.cast::<IDXGIAdapter3>() {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                if a3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info).is_ok() {
                    vram_used = info.CurrentUsage;
                }
            }
            let discrete = desc.VendorId == 0x10DE || vram_total >= (1u64 << 30);
            let id = format!("{:04x}:{:04x}:{:08x}", desc.VendorId, desc.DeviceId, desc.AdapterLuid.LowPart);
            if !out.iter().any(|g: &Gpu| g.id == id) {
                out.push(Gpu { id, name, discrete, load: None, temp: None, power: None, vram_used, vram_total });
            }
        }
    }
    out.sort_by_key(|g| !g.discrete);
    out
}

// ---------------------------------------------------------------------------
// NVIDIA NVML (dynamic load of nvml.dll — direct GPU telemetry without admin)
// ---------------------------------------------------------------------------

#[repr(C)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}
#[repr(C)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

type FnInit = unsafe extern "C" fn() -> c_int;
type FnShutdown = unsafe extern "C" fn() -> c_int;
type FnCount = unsafe extern "C" fn(*mut c_uint) -> c_int;
type FnHandle = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
type FnName = unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int;
type FnTemp = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type FnPower = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;
type FnUtil = unsafe extern "C" fn(*mut c_void, *mut NvmlUtilization) -> c_int;
type FnMem = unsafe extern "C" fn(*mut c_void, *mut NvmlMemory) -> c_int;

struct Nvml {
    lib: HMODULE,
    shutdown: FnShutdown,
    count: FnCount,
    handle: FnHandle,
    name: FnName,
    temp: FnTemp,
    power: FnPower,
    util: FnUtil,
    mem: FnMem,
}

unsafe impl Send for Nvml {}

impl Nvml {
    fn load() -> Option<Self> {
        unsafe {
            let lib = LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let Some(p) = GetProcAddress(lib, PCSTR(concat!($name, "\0").as_ptr())) else {
                        let _ = FreeLibrary(lib);
                        return None;
                    };
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(p)
                }};
            }
            let init = sym!("nvmlInit_v2", FnInit);
            let shutdown = sym!("nvmlShutdown", FnShutdown);
            let count = sym!("nvmlDeviceGetCount_v2", FnCount);
            let handle = sym!("nvmlDeviceGetHandleByIndex_v2", FnHandle);
            let name = sym!("nvmlDeviceGetName", FnName);
            let temp = sym!("nvmlDeviceGetTemperature", FnTemp);
            let power = sym!("nvmlDeviceGetPowerUsage", FnPower);
            let util = sym!("nvmlDeviceGetUtilizationRates", FnUtil);
            let mem = sym!("nvmlDeviceGetMemoryInfo", FnMem);
            if init() != 0 {
                let _ = FreeLibrary(lib);
                return None;
            }
            Some(Self { lib, shutdown, count, handle, name, temp, power, util, mem })
        }
    }

    fn fill(&self, gpus: &mut [Gpu]) {
        unsafe {
            let mut n = 0u32;
            if (self.count)(&mut n) != 0 {
                return;
            }
            for i in 0..n {
                let mut dev = std::ptr::null_mut();
                if (self.handle)(i, &mut dev) != 0 || dev.is_null() {
                    continue;
                }
                let mut buf = [0u8; 128];
                let dev_name = if (self.name)(dev, buf.as_mut_ptr() as *mut c_char, buf.len() as u32) == 0 {
                    CStr::from_bytes_until_nul(&buf).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
                } else {
                    String::new()
                };
                let idx = match_gpu_index(gpus, &dev_name).or_else(|| gpus.iter().position(|g| g.name.to_lowercase().contains("nvidia")));
                let Some(gpu) = idx.and_then(|k| gpus.get_mut(k)) else { continue };

                // NVML_TEMPERATURE_GPU = 0 (overall GPU core die temperature, not hotspot).
                let mut t = 0u32;
                if (self.temp)(dev, 0, &mut t) == 0 && (1..=130).contains(&t) {
                    gpu.temp = Some(t as f32);
                }
                let mut mw = 0u32;
                if (self.power)(dev, &mut mw) == 0 && mw > 0 && mw < 2_000_000 {
                    gpu.power = Some(mw as f32 / 1000.0);
                }
                let mut u = NvmlUtilization { gpu: 0, memory: 0 };
                if (self.util)(dev, &mut u) == 0 && u.gpu <= 100 {
                    gpu.load = Some(u.gpu as f32 / 100.0);
                }
                let mut m = NvmlMemory { total: 0, free: 0, used: 0 };
                if (self.mem)(dev, &mut m) == 0 && m.total > 0 {
                    gpu.vram_used = m.used;
                    gpu.vram_total = m.total;
                }
            }
        }
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.shutdown)();
            let _ = FreeLibrary(self.lib);
        }
    }
}

fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| t.len() >= 2 && !matches!(*t, "tm" | "gpu" | "laptop" | "graphics" | "series" | "edition" | "processor"))
        .map(String::from)
        .collect()
}

fn match_gpu_index(gpus: &[Gpu], name: &str) -> Option<usize> {
    let s_tok = tokens(name);
    let mut best: Option<(usize, usize)> = None;
    for (idx, g) in gpus.iter().enumerate() {
        let g_tok = tokens(&g.name);
        let hits = g_tok.iter().filter(|t| s_tok.contains(t)).count();
        if (hits >= 2 || (hits == 1 && g_tok.len() == 1)) && best.is_none_or(|(_, b)| hits > b) {
            best = Some((idx, hits));
        }
    }
    best.map(|(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grace_cache_preserves_readings_during_brief_gaps() {
        let t0 = Instant::now();
        let mut cache = None;
        let s1 = merge_with_grace(&mut cache, Some(CpuSample { temp: Some(62.0), power: Some(35.0) }), t0);
        assert_eq!(s1, CpuSample { temp: Some(62.0), power: Some(35.0) });

        // Transient None 3 seconds later -> keep last known good.
        let s2 = merge_with_grace(&mut cache, None, t0 + Duration::from_secs(3));
        assert_eq!(s2, CpuSample { temp: Some(62.0), power: Some(35.0) });

        // Partial sample (temp only) -> keep cached power within grace window.
        let s3 = merge_with_grace(&mut cache, Some(CpuSample { temp: Some(65.0), power: None }), t0 + Duration::from_secs(4));
        assert_eq!(s3, CpuSample { temp: Some(65.0), power: Some(35.0) });

        // After grace window expires -> drop stale readings cleanly.
        let s4 = merge_with_grace(&mut cache, None, t0 + Duration::from_secs(20));
        assert_eq!(s4, CpuSample::default());
    }
}
