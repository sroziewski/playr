//! `playr::audio_out::AudioOut::open` in a process where Windows can no longer open the default
//! output device through cpal (cpal issue #1402): cpal resolves the default endpoint on
//! thread-pool threads and leaves them in a single-threaded COM apartment; with any thread of
//! the process in the multithreaded apartment, activating the auto-rerouting default device
//! then fails with RPC_E_CHANGED_MODE for the rest of the process. The concrete endpoint behind
//! it still opens, and playr must fall back to it.
//!
//! The breakage is process-wide and cannot be undone, so this file holds a single test and
//! runs in its own process. It needs a real audio output device and plays at volume zero.

#![cfg(windows)]

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait};
use playr::audio_out::{AudioOut, AudioShared};
use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows_sys::Win32::System::Threading::{PTP_CALLBACK_INSTANCE, TrySubmitThreadpoolCallback};

/// Thread-pool callbacks that each resolve the default endpoint, enough for the pool to use
/// many of its threads (the recipe from the cpal issue).
const POOL_CALLBACKS: usize = 64;
/// RPC_E_CHANGED_MODE, 0x80010106, as cpal prints it. The text before it is the system's
/// message in the system's language, so only this and cpal's own prefix are compared.
const CHANGED_MODE: &str = "(os error -2147417850)";
const DEFAULT_PATH_PREFIX: &str = "Failed to get audio client: ";

static DONE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn resolve_default_endpoint(_: PTP_CALLBACK_INSTANCE, _: *mut c_void) {
    if let Some(device) = cpal::default_host().default_output_device() {
        let _ = device.id();
    }
    thread::sleep(Duration::from_millis(200));
    DONE.fetch_add(1, Ordering::SeqCst);
}

/// Puts one thread into the multithreaded apartment for the rest of the process, as libraries
/// commonly do.
fn join_the_mta_on_a_parked_thread() {
    let (ready, mta_up) = mpsc::channel();
    thread::spawn(move || {
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        ready.send(hr).unwrap();
        loop {
            thread::park();
        }
    });
    assert_eq!(mta_up.recv().unwrap(), 0, "CoInitializeEx(MTA) on a new thread is S_OK");
}

/// Leaves cpal's endpoint lookups on pool threads in single-threaded apartments, as its
/// endpoint-notification callbacks do.
fn resolve_the_default_endpoint_on_pool_threads() {
    for i in 0..POOL_CALLBACKS {
        let submitted = unsafe { TrySubmitThreadpoolCallback(Some(resolve_default_endpoint), std::ptr::null_mut(), std::ptr::null()) };
        assert_ne!(submitted, 0, "thread-pool callback {i} was not submitted");
    }
    let deadline = Instant::now() + Duration::from_secs(60);
    while DONE.load(Ordering::SeqCst) < POOL_CALLBACKS {
        assert!(Instant::now() < deadline, "only {} of {POOL_CALLBACKS} pool callbacks finished", DONE.load(Ordering::SeqCst));
        thread::sleep(Duration::from_millis(20));
    }
}

/// What opening cpal's default output device says on a thread of its own.
fn default_device_config_on_a_new_thread() -> Result<(), String> {
    thread::spawn(|| {
        let device = cpal::default_host().default_output_device().ok_or("cpal reports no default output device")?;
        device.default_output_config().map(|_| ()).map_err(|e| e.to_string())
    })
    .join()
    .unwrap()
}

#[test]
fn open_plays_through_the_concrete_default_endpoint_when_the_default_device_cannot_be_activated() {
    join_the_mta_on_a_parked_thread();
    assert_eq!(
        default_device_config_on_a_new_thread(),
        Ok(()),
        "this test needs a working default audio output device before the breakage is set up"
    );

    resolve_the_default_endpoint_on_pool_threads();

    let broken = default_device_config_on_a_new_thread().expect_err(
        "the cpal #1402 breakage did not take on this machine: the default device still opens, so this test cannot show the fallback",
    );
    assert!(
        broken.starts_with(DEFAULT_PATH_PREFIX) && broken.ends_with(CHANGED_MODE),
        "the default device failed, but not with RPC_E_CHANGED_MODE: {broken}"
    );

    let (opened, played, source_format, device_error) = thread::spawn(|| {
        let shared = Arc::new(AudioShared::default());
        shared.set_volume(0.0);
        let mut out = match AudioOut::open(shared.clone(), 44100, 2) {
            Ok(out) => out,
            Err(e) => return (Err(e), 0.0, (0, 0), false),
        };
        let tone: Vec<f32> = (0..44100).flat_map(|i| {
            let s = (i as f32 * 0.0627).sin() * 0.5;
            [s, -s]
        })
        .collect();
        out.write(&tone);
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.played_secs() < 0.25 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        (Ok(()), shared.played_secs(), out.source_format(), shared.take_device_error())
    })
    .join()
    .unwrap();

    assert_eq!(opened, Ok(()), "AudioOut::open after the default device broke");
    assert_eq!(source_format, (44100, 2));
    assert!(played >= 0.25, "the device consumed only {played} s of the 1 s queued within 5 s");
    assert!(!device_error, "the stream reported a device error while playing");
    assert_eq!(
        default_device_config_on_a_new_thread().map_err(|e| e.ends_with(CHANGED_MODE)),
        Err(true),
        "the default device is still broken afterwards, so the sound above came through the fallback"
    );
}
