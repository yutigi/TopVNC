//! TopVNC's own microphone driver, `drivers/windows-microphone`: whether it is
//! installed, and playing the viewers' microphones into it.
//! See `specs/031-virtual-microphone/spec.md`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use topvnc::{HostAudio, MICROPHONE_BLOCK_SAMPLES};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CR_SUCCESS,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::core::GUID;

// The same as in drivers/windows-microphone/src/interface.h.
const INTERFACE: GUID = GUID::from_u128(0x15b6a9d4_3c0e_4b57_9a41_7e2d5c81f06b);
const VERSION_PROPERTY: u32 = 0;
const SAMPLES_PROPERTY: u32 = 1;
const VERSION: u32 = 1;

const IOCTL_KS_PROPERTY: u32 = 0x002f_0003;
const KSPROPERTY_TYPE_GET: u32 = 1;
const KSPROPERTY_TYPE_SET: u32 = 2;

const BLOCK_TIME: Duration = Duration::from_millis(10);
/// The driver starts with 20 ms, so a later block than that is not made up for:
/// it would only add delay.
const LATEST: Duration = Duration::from_millis(20);

/// `KSPROPERTY` from ks.h.
#[repr(C)]
struct Property {
    set: GUID,
    id: u32,
    flags: u32,
}

/// The driver's device path, ending in NUL, if the driver is installed.
fn path() -> Option<Vec<u16>> {
    let mut length = 0;
    // SAFETY: the GUID and length outlive the call, and no device is named.
    let result = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut length,
            &INTERFACE,
            std::ptr::null(),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if result != CR_SUCCESS || length <= 1 {
        return None;
    }
    let mut list = vec![0u16; length as usize];
    // SAFETY: `list` holds the `length` characters passed with it.
    let result = unsafe {
        CM_Get_Device_Interface_ListW(
            &INTERFACE,
            std::ptr::null(),
            list.as_mut_ptr(),
            length,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if result != CR_SUCCESS {
        return None;
    }
    first(&list)
}

/// The first string of a list of them, with its NUL.
fn first(list: &[u16]) -> Option<Vec<u16>> {
    let end = list.iter().position(|&c| c == 0)?;
    (end > 0).then(|| list[..=end].to_vec())
}

pub fn installed() -> bool {
    path().is_some()
}

struct Driver(HANDLE);

// SAFETY: a file handle may be used and closed on any thread.
unsafe impl Send for Driver {}

impl Drop for Driver {
    fn drop(&mut self) {
        // SAFETY: this owns the handle.
        unsafe { CloseHandle(self.0) };
    }
}

impl Driver {
    fn open() -> Result<Self, String> {
        let path = path().ok_or("the TopVNC microphone driver is not installed")?;
        // SAFETY: `path` ends in NUL and outlives the call.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let driver = Self(handle);
        let mut version = [0; 4];
        driver
            .property(VERSION_PROPERTY, KSPROPERTY_TYPE_GET, &mut version)
            .map_err(|error| error.to_string())?;
        match u32::from_ne_bytes(version) {
            VERSION => Ok(driver),
            other => Err(format!(
                "the TopVNC microphone driver has version {other}, not {VERSION}"
            )),
        }
    }

    fn property(&self, id: u32, flags: u32, data: &mut [u8]) -> std::io::Result<()> {
        let property = Property {
            set: INTERFACE,
            id,
            flags,
        };
        let mut returned = 0;
        // SAFETY: both buffers outlive this synchronous call, with their sizes.
        let done = unsafe {
            DeviceIoControl(
                self.0,
                IOCTL_KS_PROPERTY,
                (&raw const property).cast(),
                size_of::<Property>() as u32,
                data.as_mut_ptr().cast(),
                data.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if done == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn write(&self, samples: &[i16; MICROPHONE_BLOCK_SAMPLES]) -> std::io::Result<()> {
        let mut bytes = [0; 2 * MICROPHONE_BLOCK_SAMPLES];
        for (bytes, sample) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
            *bytes = sample.to_le_bytes();
        }
        self.property(SAMPLES_PROPERTY, KSPROPERTY_TYPE_SET, &mut bytes)
    }
}

/// When the block after the one due at `due` is due.
fn next(due: Instant, now: Instant) -> Instant {
    let next = due + BLOCK_TIME;
    if now > next + LATEST { now } else { next }
}

/// Plays the viewers' microphones into the driver until dropped.
pub struct Feed {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Feed {
    pub fn start(audio: &HostAudio) -> Result<Self, String> {
        let driver = Driver::open()?;
        let audio = audio.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("virtual microphone".into())
            .spawn(move || {
                let mut samples = [0; MICROPHONE_BLOCK_SAMPLES];
                let mut due = Instant::now();
                while !stopped.load(Ordering::Acquire) {
                    audio.mix_microphones(&mut samples);
                    // The driver was removed or updated: `works` reports it.
                    if driver.write(&samples).is_err() {
                        return;
                    }
                    let now = Instant::now();
                    due = next(due, now);
                    std::thread::sleep(due.saturating_duration_since(now));
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    pub fn works(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_device_is_taken_from_a_list() {
        assert_eq!(first(&[]), None);
        assert_eq!(first(&[0]), None);
        assert_eq!(first(&[0, 0]), None);
        assert_eq!(first(&[65, 66]), None);
        assert_eq!(first(&[65, 66, 0, 67, 0, 0]), Some(vec![65, 66, 0]));
    }

    #[test]
    fn blocks_keep_their_pace_but_do_not_pile_up() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        assert_eq!(next(start, ms(1)), ms(10));
        // A little late: catch up.
        assert_eq!(next(start, ms(25)), ms(10));
        // Too late: go on from now.
        assert_eq!(next(start, ms(31)), ms(31));
    }

    #[test]
    fn the_driver_agrees_on_the_interface() {
        let header = include_str!("../drivers/windows-microphone/src/interface.h");
        assert!(header.contains("{15B6A9D4-3C0E-4B57-9A41-7E2D5C81F06B}"));
        assert!(header.contains(
            "0x15b6a9d4, 0x3c0e, 0x4b57, 0x9a, 0x41, 0x7e, 0x2d, 0x5c, 0x81, 0xf0, 0x6b"
        ));
        for (name, value) in [
            ("TOPVNC_PROPERTY_VERSION", VERSION_PROPERTY),
            ("TOPVNC_PROPERTY_SAMPLES", SAMPLES_PROPERTY),
            ("TOPVNC_MICROPHONE_VERSION", VERSION),
        ] {
            let definition = format!("#define {name} {value}");
            assert!(header.lines().any(|line| line == definition), "{name}");
        }
        let limit = header
            .lines()
            .find_map(|line| line.strip_prefix("#define TOPVNC_MAX_WRITE_FRAMES "))
            .unwrap();
        assert!(MICROPHONE_BLOCK_SAMPLES <= limit.parse().unwrap());
    }

    /// A tone written to the driver is recorded from the microphone it adds.
    #[test]
    #[ignore = "requires the TopVNC microphone driver; run it on a test computer"]
    fn what_is_written_is_recorded() {
        use crate::audio_device;
        use cpal::traits::HostTrait;
        use std::sync::atomic::AtomicUsize;

        let driver = Driver::open().unwrap();
        let device = cpal::default_host()
            .input_devices()
            .unwrap()
            .find(|device| device.to_string().contains("TopVNC"))
            .expect("Windows does not list the microphone");
        let heard = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&heard);
        let recording = audio_device::capture::<MICROPHONE_BLOCK_SAMPLES>(
            &device,
            move |samples| {
                let loud = samples.iter().filter(|s| s.unsigned_abs() > 4_000).count();
                counter.fetch_add(loud, Ordering::Relaxed);
            },
            |error| eprintln!("{error}"),
        )
        .unwrap();
        let mut frame = 0usize;
        let mut due = Instant::now();
        for _ in 0..200 {
            let samples = std::array::from_fn(|at| {
                let at = (frame + at) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
                (at.sin() * 10_000.0) as i16
            });
            frame += MICROPHONE_BLOCK_SAMPLES;
            driver.write(&samples).unwrap();
            due = next(due, Instant::now());
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        drop(recording);
        // About 74 % of a sine is above 40 % of its peak, over 2 s.
        let heard = heard.load(Ordering::Relaxed);
        println!("{heard} loud samples from {device}");
        assert!(heard > 48_000, "only {heard} loud samples were recorded");
    }
}
