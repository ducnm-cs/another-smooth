//! Lock-free Shared Memory IPC (seqlock) between the elevated CPU telemetry helper
//! (`smooth --telemetry`) and the non-admin Smooth shell. Reads take < 0.01 ms and
//! never block or time out even under 100% CPU load.
use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::*;
use windows::Win32::System::SystemInformation::GetTickCount64;

const MAGIC: u32 = 0x534D_544C; // "SMTL"
const VERSION: u32 = 1;
const GLOBAL_NAME: PCWSTR = w!("Global\\SmoothTelemetryV1");
const LOCAL_NAME: PCWSTR = w!("Local\\SmoothTelemetryV1");
/// Maximum age before a snapshot is considered stale (helper stopped).
const STALE_MS: u64 = 12_000;

/// Fixed 64-byte seqlock layout mapped directly into shared RAM.
#[repr(C)]
struct Slot {
    magic: AtomicU32,
    version: AtomicU32,
    /// Odd while the writer is updating; even when the snapshot is consistent.
    seq: AtomicU64,
    /// `GetTickCount64()` timestamp of the last valid sample.
    updated_ms: AtomicU64,
    /// Overall CPU core/package temperature in °C (f32 bits; NaN = unavailable).
    cpu_temp_bits: AtomicU32,
    /// Overall CPU package power in Watts (f32 bits; NaN = unavailable).
    cpu_power_bits: AtomicU32,
    /// PID of the active telemetry helper.
    pid: AtomicU32,
    reserved: [AtomicU32; 7],
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CpuSample {
    pub temp: Option<f32>,
    pub power: Option<f32>,
}

/// Owned writer side (used by `smooth --telemetry`).
pub struct Writer {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for Writer {}

impl Writer {
    pub fn create() -> Result<Self> {
        unsafe {
            // Admin & SYSTEM: full access; Authenticated/Everyone: read-only so non-admin Smooth can read it.
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let sddl = w!("D:(A;;GA;;;BA)(A;;GA;;;SY)(A;;GR;;;WD)");
            let has_sd = ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &mut sd, None).is_ok();
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: FALSE,
            };
            let sa_ptr = has_sd.then_some(&sa as *const _);

            let handle = CreateFileMappingW(INVALID_HANDLE_VALUE, sa_ptr, PAGE_READWRITE, 0, size_of::<Slot>() as u32, GLOBAL_NAME)
                .or_else(|_| CreateFileMappingW(INVALID_HANDLE_VALUE, sa_ptr, PAGE_READWRITE, 0, size_of::<Slot>() as u32, LOCAL_NAME));

            if has_sd && !sd.0.is_null() {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            let handle = handle?;
            let view = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, size_of::<Slot>());
            if view.Value.is_null() {
                let err = Error::from_thread();
                let _ = CloseHandle(handle);
                return Err(err);
            }
            let slot = &*(view.Value as *const Slot);
            slot.magic.store(MAGIC, Ordering::Relaxed);
            slot.version.store(VERSION, Ordering::Relaxed);
            slot.seq.store(0, Ordering::Relaxed);
            slot.updated_ms.store(0, Ordering::Relaxed);
            slot.cpu_temp_bits.store(f32::NAN.to_bits(), Ordering::Relaxed);
            slot.cpu_power_bits.store(f32::NAN.to_bits(), Ordering::Relaxed);
            slot.pid.store(std::process::id(), Ordering::Release);
            Ok(Self { handle, view })
        }
    }

    pub fn publish(&self, sample: CpuSample) {
        let now = unsafe { GetTickCount64() };
        let slot = unsafe { &*(self.view.Value as *const Slot) };
        let s = slot.seq.load(Ordering::Relaxed);
        // Ensure odd sequence during write.
        let writing = (s & !1).wrapping_add(1);
        slot.seq.store(writing, Ordering::Release);
        fence(Ordering::Release);
        slot.updated_ms.store(now, Ordering::Relaxed);
        slot.cpu_temp_bits.store(sample.temp.unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
        slot.cpu_power_bits.store(sample.power.unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
        slot.pid.store(std::process::id(), Ordering::Relaxed);
        fence(Ordering::Release);
        slot.seq.store(writing.wrapping_add(1), Ordering::Release);
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Non-admin reader side (used inside `smooth.exe` stats thread).
#[derive(Default)]
pub struct Reader {
    mapping: Option<Mapped>,
    retry: Option<Instant>,
}

struct Mapped {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

unsafe impl Send for Mapped {}

impl Drop for Mapped {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

impl Reader {
    fn ensure(&mut self) -> Option<&Slot> {
        if self.mapping.is_none() {
            if self.retry.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                return None;
            }
            self.mapping = open_mapping();
            if self.mapping.is_none() {
                self.retry = Some(Instant::now());
                return None;
            }
        }
        let m = self.mapping.as_ref()?;
        Some(unsafe { &*(m.view.Value as *const Slot) })
    }

    /// Lock-free read of the latest CPU temperature & power. Returns `None` if helper is absent or stale.
    pub fn read(&mut self) -> Option<CpuSample> {
        let slot = self.ensure()?;
        if slot.magic.load(Ordering::Acquire) != MAGIC || slot.version.load(Ordering::Acquire) != VERSION {
            return None;
        }
        // Up to 4 seqlock retries (writer holds the lock for < 1 µs once per second).
        for _ in 0..4 {
            let s1 = slot.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let updated_ms = slot.updated_ms.load(Ordering::Relaxed);
            let temp = f32::from_bits(slot.cpu_temp_bits.load(Ordering::Relaxed));
            let power = f32::from_bits(slot.cpu_power_bits.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            let s2 = slot.seq.load(Ordering::Acquire);
            if s1 != s2 {
                continue;
            }
            if updated_ms == 0 {
                return None;
            }
            let now = unsafe { GetTickCount64() };
            if now.saturating_sub(updated_ms) > STALE_MS {
                // Drop stale handle so a newly restarted helper is picked up cleanly.
                self.mapping = None;
                self.retry = Some(Instant::now());
                return None;
            }
            return Some(CpuSample {
                temp: temp.is_finite().then_some(temp),
                power: power.is_finite().then_some(power),
            });
        }
        None
    }
}

fn open_mapping() -> Option<Mapped> {
    unsafe {
        let handle = OpenFileMappingW(FILE_MAP_READ.0, false, GLOBAL_NAME)
            .or_else(|_| OpenFileMappingW(FILE_MAP_READ.0, false, LOCAL_NAME))
            .ok()?;
        let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, size_of::<Slot>());
        if view.Value.is_null() {
            let _ = CloseHandle(handle);
            return None;
        }
        Some(Mapped { handle, view })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_fits_one_cache_line() {
        assert_eq!(size_of::<Slot>(), 64);
    }

    #[test]
    fn writer_and_reader_round_trip() {
        let w = Writer::create().unwrap();
        w.publish(CpuSample { temp: Some(58.5), power: Some(24.2) });
        let mut r = Reader::default();
        assert_eq!(r.read(), Some(CpuSample { temp: Some(58.5), power: Some(24.2) }));
        w.publish(CpuSample { temp: Some(61.0), power: None });
        assert_eq!(r.read(), Some(CpuSample { temp: Some(61.0), power: None }));
    }
}
