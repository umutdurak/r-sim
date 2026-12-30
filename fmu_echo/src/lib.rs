//! A model with one input and one output, for the test of the named-signal ABI (REQ-FMU-SIGNALS).
//!
//! The model gives `echo = value + 1`, so a test that feeds it the output of another model can tell
//! whether a value moved along a dependency: an echo of one is a value that never arrived.

use std::sync::Mutex;

static VALUE: Mutex<f64> = Mutex::new(0.0);

fn value(buffer: *mut u8, length: usize, names: &str) -> usize {
    let needed = names.len();
    if !buffer.is_null() {
        let bytes = names.as_bytes();
        let count = needed.min(length);
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, count) };
    }
    needed
}

fn name<'a>(name: *const std::os::raw::c_char) -> Option<&'a str> {
    if name.is_null() {
        return None;
    }
    unsafe { std::ffi::CStr::from_ptr(name).to_str().ok() }
}

#[no_mangle]
pub extern "C" fn fmu_inputs(buffer: *mut u8, length: usize) -> usize {
    value(buffer, length, "value")
}

#[no_mangle]
pub extern "C" fn fmu_outputs(buffer: *mut u8, length: usize) -> usize {
    value(buffer, length, "echo")
}

#[no_mangle]
pub extern "C" fn fmu_set_input(name_ptr: *const std::os::raw::c_char, input: f64) {
    if name(name_ptr) == Some("value") {
        *VALUE.lock().expect("the lock of the model") = input;
    }
}

#[no_mangle]
pub extern "C" fn fmu_get_output(name_ptr: *const std::os::raw::c_char) -> f64 {
    if name(name_ptr) == Some("echo") {
        return *VALUE.lock().expect("the lock of the model") + 1.0;
    }
    f64::NAN
}

#[no_mangle]
pub extern "C" fn fmu_step(_step: f64) {}
