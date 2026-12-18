//! Files macOS asks the app to open (double-click a `.rdp` in Finder, drop on the Dock icon).
//! winit does not forward the Apple event, so `application:openFiles:` is added to its
//! application delegate class at startup and the paths are queued here.
use std::{path::PathBuf, sync::Mutex};

static QUEUE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn take() -> Vec<PathBuf> {
    std::mem::take(&mut *QUEUE.lock().unwrap())
}

#[cfg(target_os = "macos")]
pub fn install() {
    use objc2::{
        runtime::{AnyClass, AnyObject, Sel},
        sel,
    };
    use objc2_foundation::{NSArray, NSString};

    unsafe extern "C" {
        fn class_addMethod(
            cls: *const AnyClass,
            name: Sel,
            imp: unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
            types: *const std::ffi::c_char,
        ) -> bool;
    }
    unsafe extern "C" fn open_files(
        _: *mut AnyObject,
        _: Sel,
        _app: *mut AnyObject,
        files: *mut AnyObject,
    ) {
        if files.is_null() {
            return;
        }
        let files = unsafe { &*(files as *const NSArray<NSString>) };
        let mut queue = QUEUE.lock().unwrap();
        // Bounded: a hostile open request cannot grow this without limit.
        for file in files.iter().take(16) {
            if queue.len() < 16 {
                queue.push(PathBuf::from(file.to_string()));
            }
        }
    }
    // The delegate class only exists once winit has built its event loop, which happens inside
    // `run_native`, and macOS delivers the open-files event during launch, before the app
    // creator runs. So wait for the class on a helper thread and patch it as soon as it appears.
    std::thread::spawn(move || {
        for _ in 0..20_000 {
            if let Some(class) = AnyClass::get(c"WinitApplicationDelegate") {
                // Returns false (harmlessly) if the class already implements the method.
                unsafe {
                    class_addMethod(
                        class,
                        sel!(application:openFiles:),
                        open_files,
                        c"v@:@@".as_ptr(),
                    )
                };
                return;
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn install() {}
