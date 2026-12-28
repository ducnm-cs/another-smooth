//! Pure-Rust CPU temperature (°C, overall core/package — never hotspot) and package power (W)
//! reader talking directly to the signed PawnIO kernel driver via `PawnIOLib.dll`.
//! Supports AMD Zen (Family 17h / 19h / 1Ah) and Intel Core (Family 6).
use crate::telemetry::CpuSample;
use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::time::Instant;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::*;

// Official signed PawnIO bytecode modules (MPL-2.0, from LibreHardwareMonitor / PawnIO.Modules).
const AMD_FAMILY17_BIN: &[u8] = include_bytes!("../res/pawnio/AMDFamily17.bin");
const INTEL_MSR_BIN: &[u8] = include_bytes!("../res/pawnio/IntelMSR.bin");

// AMD Zen registers (Family 17h / 19h / 1Ah).
const AMD_SMN_THM_TCON_CUR_TMP: u32 = 0x0005_9800;
const AMD_THM_TCON_TEMP_RANGE_SEL: u32 = 0x0008_0000;
const AMD_MSR_PWR_UNIT: u32 = 0xC001_0299;
const AMD_MSR_PKG_ENERGY: u32 = 0xC001_029B;

// Intel Core registers (Family 6).
const INTEL_MSR_TEMP_TARGET: u32 = 0x01A2;
const INTEL_MSR_PKG_THERM_STATUS: u32 = 0x01B1;
const INTEL_MSR_CORE_THERM_STATUS: u32 = 0x019C;
const INTEL_MSR_RAPL_POWER_UNIT: u32 = 0x0606;
const INTEL_MSR_PKG_ENERGY_STATUS: u32 = 0x0611;

type FnOpen = unsafe extern "system" fn(*mut HANDLE) -> i32;
type FnLoad = unsafe extern "system" fn(HANDLE, *const u8, usize) -> i32;
type FnExecute = unsafe extern "system" fn(HANDLE, *const c_char, *const u64, usize, *mut u64, usize, *mut usize) -> i32;
type FnClose = unsafe extern "system" fn(HANDLE) -> i32;

struct PawnLib {
    lib: HMODULE,
    open: FnOpen,
    load: FnLoad,
    execute: FnExecute,
    close: FnClose,
}

unsafe impl Send for PawnLib {}

impl PawnLib {
    fn load() -> Option<Self> {
        let lib = load_pawnio_dll()?;
        unsafe {
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let Some(p) = GetProcAddress(lib, PCSTR(concat!($name, "\0").as_ptr())) else {
                        let _ = FreeLibrary(lib);
                        return None;
                    };
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(p)
                }};
            }
            let open = sym!("pawnio_open", FnOpen);
            let load = sym!("pawnio_load", FnLoad);
            let execute = sym!("pawnio_execute", FnExecute);
            let close = sym!("pawnio_close", FnClose);
            Some(Self { lib, open, load, execute, close })
        }
    }

    fn open_module(&self, blob: &[u8]) -> Option<HANDLE> {
        unsafe {
            let mut h = HANDLE::default();
            if (self.open)(&mut h) < 0 || h.is_invalid() || h.0.is_null() {
                return None;
            }
            if (self.load)(h, blob.as_ptr(), blob.len()) < 0 {
                let _ = (self.close)(h);
                return None;
            }
            Some(h)
        }
    }

    fn exec_u64(&self, h: HANDLE, name: &CStr, input: u64) -> Option<u64> {
        let mut out = 0u64;
        let mut ret = 0usize;
        let hr = unsafe { (self.execute)(h, name.as_ptr(), &input, 1, &mut out, 1, &mut ret) };
        (hr >= 0 && ret >= 1).then_some(out)
    }
}

impl Drop for PawnLib {
    fn drop(&mut self) {
        unsafe {
            let _ = FreeLibrary(self.lib);
        }
    }
}

fn load_pawnio_dll() -> Option<HMODULE> {
    let mut candidates: Vec<PathBuf> = vec![];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("PawnIOLib.dll"));
        }
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(pf).join(r"PawnIO\PawnIOLib.dll"));
    }
    candidates.push(PathBuf::from(r"C:\Program Files\PawnIO\PawnIOLib.dll"));

    for p in candidates {
        if p.is_file() {
            let wide = HSTRING::from(p.as_os_str());
            if let Ok(m) = unsafe { LoadLibraryExW(&wide, None, LOAD_WITH_ALTERED_SEARCH_PATH) } {
                return Some(m);
            }
        }
    }
    unsafe { LoadLibraryExW(w!("PawnIOLib.dll"), None, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS).ok() }
}

/// Returns true if `PawnIOLib.dll` is installed on this computer.
pub fn installed() -> bool {
    PawnLib::load().is_some()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Arch {
    AmdZen { tctl_offset: i32 },
    Intel { tj_max: f32 },
}

pub struct CpuReader {
    lib: PawnLib,
    handle: HANDLE,
    arch: Arch,
    energy_unit: f64,
    last_energy: Option<(u32, Instant)>,
    last_power: Option<f32>,
}

unsafe impl Send for CpuReader {}

impl CpuReader {
    /// Open PawnIO and initialize the CPU telemetry module. Requires administrator privileges.
    pub fn open() -> Option<Self> {
        let info = cpu_info()?;
        let lib = PawnLib::load()?;
        match info.vendor {
            Vendor::Amd if matches!(info.family, 0x17 | 0x19 | 0x1A) => {
                let handle = lib.open_module(AMD_FAMILY17_BIN)?;
                let unit_raw = lib.exec_u64(handle, c"ioctl_read_msr", AMD_MSR_PWR_UNIT as u64).unwrap_or(0);
                let energy_unit = rapl_energy_unit(unit_raw);
                let tctl_offset = amd_tctl_offset(&info.brand);
                Some(Self {
                    lib,
                    handle,
                    arch: Arch::AmdZen { tctl_offset },
                    energy_unit,
                    last_energy: None,
                    last_power: None,
                })
            }
            Vendor::Intel if info.family == 6 => {
                let handle = lib.open_module(INTEL_MSR_BIN)?;
                let unit_raw = lib.exec_u64(handle, c"ioctl_read_msr", INTEL_MSR_RAPL_POWER_UNIT as u64).unwrap_or(0);
                let energy_unit = rapl_energy_unit(unit_raw);
                let target_raw = lib.exec_u64(handle, c"ioctl_read_msr", INTEL_MSR_TEMP_TARGET as u64).unwrap_or(0);
                let tj = ((target_raw >> 16) & 0xFF) as u32;
                let tj_max = if (60..=125).contains(&tj) { tj as f32 } else { 100.0 };
                Some(Self {
                    lib,
                    handle,
                    arch: Arch::Intel { tj_max },
                    energy_unit,
                    last_energy: None,
                    last_power: None,
                })
            }
            _ => None,
        }
    }

    pub fn sample(&mut self) -> CpuSample {
        let temp = self.read_temp();
        let power = self.read_power();
        CpuSample { temp, power }
    }

    fn read_temp(&self) -> Option<f32> {
        match self.arch {
            Arch::AmdZen { tctl_offset } => {
                let raw = self.lib.exec_u64(self.handle, c"ioctl_read_smn", AMD_SMN_THM_TCON_CUR_TMP as u64)? as u32;
                let t = decode_amd_tctl(raw, tctl_offset);
                (1.0..=130.0).contains(&t).then_some(t)
            }
            Arch::Intel { tj_max } => {
                let raw = self
                    .lib
                    .exec_u64(self.handle, c"ioctl_read_msr", INTEL_MSR_PKG_THERM_STATUS as u64)
                    .filter(|v| (v & (1 << 31)) != 0)
                    .or_else(|| self.lib.exec_u64(self.handle, c"ioctl_read_msr", INTEL_MSR_CORE_THERM_STATUS as u64).filter(|v| (v & (1 << 31)) != 0))?;
                let t = decode_intel_temp(raw, tj_max);
                (1.0..=130.0).contains(&t).then_some(t)
            }
        }
    }

    fn read_power(&mut self) -> Option<f32> {
        if self.energy_unit <= 0.0 {
            return None;
        }
        let msr = match self.arch {
            Arch::AmdZen { .. } => AMD_MSR_PKG_ENERGY,
            Arch::Intel { .. } => INTEL_MSR_PKG_ENERGY_STATUS,
        };
        let raw = (self.lib.exec_u64(self.handle, c"ioctl_read_msr", msr as u64)? & 0xFFFF_FFFF) as u32;
        let now = Instant::now();
        if let Some((prev, at)) = self.last_energy {
            let dt = now.duration_since(at).as_secs_f64();
            if dt >= 0.15 {
                let delta = raw.wrapping_sub(prev) as f64;
                let watts = (delta * self.energy_unit / dt) as f32;
                self.last_energy = Some((raw, now));
                if watts.is_finite() && (0.0..=600.0).contains(&watts) {
                    self.last_power = Some(watts);
                }
            }
        } else {
            self.last_energy = Some((raw, now));
        }
        self.last_power
    }
}

impl Drop for CpuReader {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.lib.close)(self.handle);
        }
    }
}

/// Decode AMD Family 17h/19h/1Ah `THM_TCON_CUR_TMP` (SMN 0x59800) to °C.
fn decode_amd_tctl(reg: u32, tctl_offset: i32) -> f32 {
    let mut temp = ((reg >> 21) & 0x7FF) as f32 * 0.125;
    if (reg & AMD_THM_TCON_TEMP_RANGE_SEL) != 0 {
        temp -= 49.0;
    }
    temp - tctl_offset as f32
}

/// Decode Intel `IA32_PACKAGE_THERM_STATUS` / `IA32_THERM_STATUS` to °C.
fn decode_intel_temp(msr: u64, tj_max: f32) -> f32 {
    let readout = ((msr >> 16) & 0x7F) as f32;
    tj_max - readout
}

/// Energy unit in Joules per tick from `MSR_RAPL_POWER_UNIT` / `AMD_MSR_PWR_UNIT` bits [12:8].
fn rapl_energy_unit(msr: u64) -> f64 {
    let esu = ((msr >> 8) & 0x1F) as i32;
    if esu == 0 {
        0.0
    } else {
        0.5_f64.powi(esu)
    }
}

/// Legacy Zen 1 / Zen+ X-series chips reported a fixed Tctl offset above Tdie; Zen 2/3/4/5 (including Ryzen 7000) have 0.
fn amd_tctl_offset(brand: &str) -> i32 {
    if brand.contains("1600X") || brand.contains("1700X") || brand.contains("1800X") {
        20
    } else if brand.contains("2700X") || brand.contains("2600X") {
        10
    } else if brand.contains("Threadripper 19") || brand.contains("Threadripper 29") {
        27
    } else {
        0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Vendor {
    Amd,
    Intel,
}

struct CpuInfo {
    vendor: Vendor,
    family: u32,
    brand: String,
}

#[cfg(target_arch = "x86_64")]
fn cpu_info() -> Option<CpuInfo> {
    use core::arch::x86_64::__cpuid;
    let leaf0 = __cpuid(0);
    let mut vbytes = [0u8; 12];
    vbytes[0..4].copy_from_slice(&leaf0.ebx.to_le_bytes());
    vbytes[4..8].copy_from_slice(&leaf0.edx.to_le_bytes());
    vbytes[8..12].copy_from_slice(&leaf0.ecx.to_le_bytes());
    let vendor = match &vbytes {
        b"AuthenticAMD" => Vendor::Amd,
        b"GenuineIntel" => Vendor::Intel,
        _ => return None,
    };
    let leaf1 = __cpuid(1);
    let base_family = (leaf1.eax >> 8) & 0xF;
    let ext_family = (leaf1.eax >> 20) & 0xFF;
    let family = if base_family == 0xF { base_family + ext_family } else { base_family };

    let mut brand_bytes = [0u8; 48];
    let ext_max = __cpuid(0x8000_0000).eax;
    if ext_max >= 0x8000_0004 {
        for (idx, leaf) in [0x8000_0002u32, 0x8000_0003, 0x8000_0004].into_iter().enumerate() {
            let r = __cpuid(leaf);
            let off = idx * 16;
            brand_bytes[off..off + 4].copy_from_slice(&r.eax.to_le_bytes());
            brand_bytes[off + 4..off + 8].copy_from_slice(&r.ebx.to_le_bytes());
            brand_bytes[off + 8..off + 12].copy_from_slice(&r.ecx.to_le_bytes());
            brand_bytes[off + 12..off + 16].copy_from_slice(&r.edx.to_le_bytes());
        }
    }
    let end = brand_bytes.iter().position(|&b| b == 0).unwrap_or(brand_bytes.len());
    let brand = String::from_utf8_lossy(&brand_bytes[..end]).trim().to_string();
    Some(CpuInfo { vendor, family, brand })
}

#[cfg(not(target_arch = "x86_64"))]
fn cpu_info() -> Option<CpuInfo> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_amd_tctl_normal_and_range_offset() {
        // 50.0°C = 400 * 0.125 -> 400 << 21
        assert_eq!(decode_amd_tctl(400 << 21, 0), 50.0);
        // With range bit (bit 19): (800 * 0.125) - 49.0 = 51.0°C
        assert_eq!(decode_amd_tctl((800 << 21) | AMD_THM_TCON_TEMP_RANGE_SEL, 0), 51.0);
        // Legacy 2700X offset
        assert_eq!(decode_amd_tctl(480 << 21, 10), 50.0);
    }

    #[test]
    fn decodes_intel_temp_and_rapl_unit() {
        // TjMax 100, digital readout 38 -> 62°C
        assert_eq!(decode_intel_temp((1u64 << 31) | (38u64 << 16), 100.0), 62.0);
        // ESU = 16 -> 2^-16 Joules = 15.258789 µJ
        let u = rapl_energy_unit(16u64 << 8);
        assert!((u - (1.0 / 65536.0)).abs() < 1e-12);
    }
}
