//! Minimal C-ABI wrapper around `spec-ai-sdk` for P/Invoke consumers.

use std::ffi::{CStr, CString, c_char};
use std::ptr;
use std::sync::Arc;

use crate::{SessionConfig, SessionHandle, open_session, sdk_version};

/// Opaque handle to an embedded spec-ai session exposed across the C ABI.
#[derive(Debug)]
pub struct SpecAiSessionHandle {
    inner: Arc<SessionHandle>,
}

/// Returns the SDK version as a newly allocated NUL-terminated UTF-8 string.
///
/// # Safety
///
/// The returned string must be freed with [`spec_ai_sdk_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_version() -> *mut c_char {
    into_c_char(&sdk_version())
}

/// Opens a session and returns an opaque handle, or `NULL` on failure.
///
/// # Safety
///
/// - `config_path` and `project_dir` may be `NULL`, or must point to valid
///   NUL-terminated UTF-8 C strings. `NULL` selects the default for that field.
/// - `out_error` may be `NULL`, or must point to valid writable memory for a `*mut c_char`.
///   Any non-`NULL` string written to `*out_error` must be freed with [`spec_ai_sdk_string_free`].
/// - Non-`NULL` handles returned by this function must be freed with [`spec_ai_sdk_session_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_open_session(
    config_path: *const c_char,
    project_dir: *const c_char,
    out_error: *mut *mut c_char,
) -> *mut SpecAiSessionHandle {
    // SAFETY: Caller guarantees `out_error` is either NULL or writable.
    unsafe { clear_error(out_error) };

    let config = match unsafe { build_config_from_c(config_path, project_dir) } {
        Ok(cfg) => cfg,
        Err(reason) => {
            // SAFETY: Caller guarantees `out_error` is either NULL or writable.
            unsafe { write_error(out_error, &reason) };
            return ptr::null_mut();
        },
    };

    match open_session(config) {
        Ok(handle) => Box::into_raw(Box::new(SpecAiSessionHandle { inner: handle })),
        Err(err) => {
            // SAFETY: Caller guarantees `out_error` is either NULL or writable.
            unsafe { write_error(out_error, &err.to_string()) };
            ptr::null_mut()
        },
    }
}

/// Runs one instruction and returns the assistant response as a newly allocated string.
///
/// # Safety
///
/// - `handle` must be a live pointer returned by [`spec_ai_sdk_open_session`], or `NULL`.
/// - `instruction` must be a valid NUL-terminated UTF-8 C string when `handle` is non-`NULL`.
/// - `out_error` may be `NULL`, or must point to valid writable memory for a `*mut c_char`.
///   Any non-`NULL` string written to `*out_error` must be freed with [`spec_ai_sdk_string_free`].
/// - Non-`NULL` returned strings must be freed with [`spec_ai_sdk_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_session_prompt(
    handle: *const SpecAiSessionHandle,
    instruction: *const c_char,
    out_error: *mut *mut c_char,
) -> *mut c_char {
    // SAFETY: Caller guarantees `out_error` is either NULL or writable.
    unsafe { clear_error(out_error) };

    if handle.is_null() {
        // SAFETY: Caller guarantees `out_error` is either NULL or writable.
        unsafe { write_error(out_error, "session handle must not be null") };
        return ptr::null_mut();
    }
    if instruction.is_null() {
        // SAFETY: Caller guarantees `out_error` is either NULL or writable.
        unsafe { write_error(out_error, "instruction must not be null") };
        return ptr::null_mut();
    }

    // SAFETY: Caller guarantees `instruction` is a valid NUL-terminated C string.
    let instruction = match unsafe { CStr::from_ptr(instruction) }.to_str() {
        Ok(text) => text.to_owned(),
        Err(err) => {
            // SAFETY: Caller guarantees `out_error` is either NULL or writable.
            unsafe { write_error(out_error, &format!("instruction is not valid UTF-8: {err}")) };
            return ptr::null_mut();
        },
    };

    // SAFETY: Caller guarantees `handle` is a live `SpecAiSessionHandle` pointer.
    let session = unsafe { &*handle };
    match session.inner.prompt(instruction) {
        Ok(result) => into_c_char(&result.response),
        Err(err) => {
            // SAFETY: Caller guarantees `out_error` is either NULL or writable.
            unsafe { write_error(out_error, &err.to_string()) };
            ptr::null_mut()
        },
    }
}

/// Closes the session idempotently. Returns `0` on success, `-1` on error.
///
/// # Safety
///
/// - `handle` must be a pointer returned by [`spec_ai_sdk_open_session`], or `NULL`.
/// - `out_error` may be `NULL`, or must point to valid writable memory for a `*mut c_char`.
///   Any non-`NULL` string written to `*out_error` must be freed with [`spec_ai_sdk_string_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_session_close(
    handle: *const SpecAiSessionHandle,
    out_error: *mut *mut c_char,
) -> i32 {
    // SAFETY: Caller guarantees `out_error` is either NULL or writable.
    unsafe { clear_error(out_error) };

    if handle.is_null() {
        // SAFETY: Caller guarantees `out_error` is either NULL or writable.
        unsafe { write_error(out_error, "session handle must not be null") };
        return -1;
    }

    // SAFETY: Caller guarantees `handle` is a live `SpecAiSessionHandle` pointer.
    let session = unsafe { &*handle };
    match session.inner.close() {
        Ok(()) => 0,
        Err(err) => {
            // SAFETY: Caller guarantees `out_error` is either NULL or writable.
            unsafe { write_error(out_error, &err.to_string()) };
            -1
        },
    }
}

/// Frees a session handle previously returned by [`spec_ai_sdk_open_session`].
///
/// # Safety
///
/// `handle` must be `NULL` or a pointer returned by [`spec_ai_sdk_open_session`] that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_session_free(handle: *mut SpecAiSessionHandle) {
    if !handle.is_null() {
        // SAFETY: Caller guarantees `handle` was allocated by `Box::into_raw` and is freed once.
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

/// Frees a string previously returned by a `spec_ai_sdk_*` function.
///
/// # Safety
///
/// `ptr` must be `NULL` or a string pointer returned by a `spec_ai_sdk_*` function that has not
/// already been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn spec_ai_sdk_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        // SAFETY: Caller guarantees `ptr` was allocated by `CString::into_raw` and is freed once.
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

unsafe fn build_config_from_c(
    config_path: *const c_char,
    project_dir: *const c_char,
) -> Result<SessionConfig, String> {
    Ok(SessionConfig {
        config_path: unsafe { c_str_to_option_string(config_path, "config_path")? },
        project_dir: unsafe { c_str_to_option_string(project_dir, "project_dir")? },
    })
}

unsafe fn c_str_to_option_string(
    ptr: *const c_char,
    field: &str,
) -> Result<Option<String>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: Caller guarantees non-NULL pointers are valid NUL-terminated C strings.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    let text = cstr
        .to_str()
        .map_err(|err| format!("{field} is not valid UTF-8: {err}"))?;
    Ok(Some(text.to_owned()))
}

unsafe fn clear_error(out_error: *mut *mut c_char) {
    if !out_error.is_null() {
        // SAFETY: Caller guarantees `out_error` is writable.
        unsafe { *out_error = ptr::null_mut() };
    }
}

unsafe fn write_error(out_error: *mut *mut c_char, message: &str) {
    if !out_error.is_null() {
        // SAFETY: Caller guarantees `out_error` is writable.
        unsafe { *out_error = into_c_char(message) };
    }
}

fn into_c_char(value: &str) -> *mut c_char {
    let sanitized = value.replace('\0', "");
    CString::new(sanitized)
        .expect("NUL bytes stripped")
        .into_raw()
}
