#[no_mangle]
pub extern "C" fn do_step(current_time: f64) -> f64 {
    // Simple FMU-like behavior: output is current_time + 1.0
    current_time + 1.0
}

// The named-signal ABI of the framework (REQ-FMU-SIGNALS): the same model, with one output that
// follows the time of the simulation, so a test can watch a value move along a dependency.
use std::sync::Mutex;

static TIME: Mutex<f64> = Mutex::new(0.0);

fn value(buffer: *mut u8, length: usize, names: &str) -> usize {
    let needed = names.len();
    if !buffer.is_null() {
        let count = needed.min(length);
        unsafe { std::ptr::copy_nonoverlapping(names.as_ptr(), buffer, count) };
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
pub extern "C" fn fmu_inputs(_buffer: *mut u8, _length: usize) -> usize {
    0
}

#[no_mangle]
pub extern "C" fn fmu_outputs(buffer: *mut u8, length: usize) -> usize {
    value(buffer, length, "value")
}

#[no_mangle]
pub extern "C" fn fmu_set_input(_name: *const std::os::raw::c_char, _value: f64) {}

#[no_mangle]
pub extern "C" fn fmu_get_output(name_ptr: *const std::os::raw::c_char) -> f64 {
    if name(name_ptr) == Some("value") {
        return *TIME.lock().expect("the lock of the model");
    }
    f64::NAN
}

#[no_mangle]
pub extern "C" fn fmu_step(step: f64) {
    *TIME.lock().expect("the lock of the model") += step;
}
