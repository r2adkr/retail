//! Java's calling convention, as little of it as the app needs: text goes both
//! ways as UTF-8 byte arrays, and two static methods of `Native` are called.

use std::ffi::{CStr, c_void};
use std::io;
use std::os::fd::RawFd;
use std::ptr::null_mut;

use jni_sys::{JNI_OK, JNI_VERSION_1_6, JNIEnv, JavaVM, jbyteArray, jclass, jmethodID, jvalue};

/// The bytes of a Java array; empty for null
///
/// # Safety
/// `env` and `array` as Java handed them to a native method
pub unsafe fn text(env: *mut JNIEnv, array: jbyteArray) -> String {
    if array.is_null() {
        return String::new();
    }
    // SAFETY: a live environment and array; the region is the whole array
    let bytes = unsafe {
        let len = ((**env).v1_6.GetArrayLength)(env, array);
        let mut bytes = vec![0u8; len.max(0) as usize];
        ((**env).v1_6.GetByteArrayRegion)(env, array, 0, len, bytes.as_mut_ptr().cast());
        bytes
    };
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A Java array holding `text` (null when out of memory, with Java's exception)
///
/// # Safety
/// `env` belongs to this thread
pub unsafe fn array(env: *mut JNIEnv, text: &str) -> jbyteArray {
    // SAFETY: a live environment; the region is as long as the new array
    unsafe {
        let array = ((**env).v1_6.NewByteArray)(env, text.len() as i32);
        if !array.is_null() {
            ((**env).v1_6.SetByteArrayRegion)(
                env,
                array,
                0,
                text.len() as i32,
                text.as_ptr().cast(),
            );
        }
        array
    }
}

/// `Native`'s static methods, callable from any thread
pub struct Java {
    vm: *mut JavaVM,
    class: jclass,
    open: jmethodID,
    protect: jmethodID,
}

// SAFETY: the VM, a global reference and method ids are valid on every thread
unsafe impl Send for Java {}
unsafe impl Sync for Java {}

impl Java {
    /// # Safety
    /// `env` and `class` as Java handed them to a static native method
    pub unsafe fn new(env: *mut JNIEnv, class: jclass) -> Option<Java> {
        // SAFETY: a live environment and class, terminated names
        unsafe {
            let mut vm = null_mut();
            if ((**env).v1_6.GetJavaVM)(env, &mut vm) != JNI_OK {
                return None;
            }
            let class = ((**env).v1_6.NewGlobalRef)(env, class);
            let method = |name: &CStr, signature: &CStr| {
                ((**env).v1_6.GetStaticMethodID)(env, class, name.as_ptr(), signature.as_ptr())
            };
            let open = method(c"open", c"([B)I");
            let protect = method(c"protect", c"(I)Z");
            (!class.is_null() && !open.is_null() && !protect.is_null()).then_some(Java {
                vm,
                class,
                open,
                protect,
            })
        }
    }

    /// Runs `f` with this thread's environment. Our own threads are attached
    /// for the call only: one that ended attached would stop the app.
    fn with<T>(&self, f: impl FnOnce(*mut JNIEnv) -> T) -> io::Result<T> {
        let mut env: *mut c_void = null_mut();
        // SAFETY: the VM lives as long as the process, and `env` is used on
        // this thread only
        unsafe {
            let attached = ((**self.vm).v1_2.GetEnv)(self.vm, &mut env, JNI_VERSION_1_6) == JNI_OK;
            if !attached
                && ((**self.vm).v1_1.AttachCurrentThread)(self.vm, &mut env, null_mut()) != JNI_OK
            {
                return Err(io::Error::other("no Java environment"));
            }
            let env: *mut JNIEnv = env.cast();
            let r = f(env);
            if ((**env).v1_6.ExceptionCheck)(env) {
                ((**env).v1_6.ExceptionDescribe)(env);
                ((**env).v1_6.ExceptionClear)(env);
            }
            if !attached {
                ((**self.vm).v1_1.DetachCurrentThread)(self.vm);
            }
            Ok(r)
        }
    }

    /// The tunnel's descriptor, or a negative number
    pub fn open(&self, wanted: &str) -> io::Result<RawFd> {
        // SAFETY: the method takes one byte array and returns an int
        self.with(|env| unsafe {
            let wanted = array(env, wanted);
            if wanted.is_null() {
                return -1;
            }
            let args = [jvalue { l: wanted }];
            let fd = ((**env).v1_6.CallStaticIntMethodA)(env, self.class, self.open, args.as_ptr());
            let failed = ((**env).v1_6.ExceptionCheck)(env);
            // A thread that stays attached would keep it
            ((**env).v1_6.DeleteLocalRef)(env, wanted);
            if failed { -1 } else { fd }
        })
    }

    pub fn protect(&self, socket: RawFd) -> bool {
        // SAFETY: the method takes an int and returns a boolean
        self.with(|env| unsafe {
            let args = [jvalue { i: socket }];
            let ok = ((**env).v1_6.CallStaticBooleanMethodA)(
                env,
                self.class,
                self.protect,
                args.as_ptr(),
            );
            ok && !((**env).v1_6.ExceptionCheck)(env)
        })
        .unwrap_or(false)
    }
}
