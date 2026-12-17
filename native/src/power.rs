use crate::serve::emit_line;
use crate::snapshot::{now_ms, SCHEMA};
use std::ffi::c_void;
use std::sync::{mpsc, OnceLock};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows::Win32::System::Power::{
    PowerRegisterSuspendResumeNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND,
};

static EVENTS: OnceLock<mpsc::Sender<&'static str>> = OnceLock::new();

unsafe extern "system" fn notify(_: *const c_void, event: u32, _: *const c_void) -> u32 {
    let state = match event {
        PBT_APMSUSPEND => "suspend",
        PBT_APMRESUMEAUTOMATIC => "resume",
        _ => return 0,
    };
    if let Some(tx) = EVENTS.get() {
        let _ = tx.send(state);
    }
    0
}

pub(crate) fn subscribe() {
    let (tx, rx) = mpsc::channel();
    EVENTS.set(tx).expect("single power subscription");
    let mut params = DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
        Callback: Some(notify),
        Context: std::ptr::null_mut(),
    };
    let mut registration = std::ptr::null_mut();
    // Windows copies the callback and context. Both remain valid until process exit.
    let status = unsafe {
        PowerRegisterSuspendResumeNotification(
            DEVICE_NOTIFY_CALLBACK,
            HANDLE(std::ptr::addr_of_mut!(params).cast()),
            &mut registration,
        )
    };
    if status != ERROR_SUCCESS {
        eprintln!("power notification registration failed: {status:?}");
        return;
    }
    std::thread::spawn(move || {
        for state in rx {
            let event = serde_json::json!({"schema": SCHEMA, "type": state, "ts": now_ms()});
            if !emit_line(&event.to_string()) {
                break;
            }
        }
    });
}
