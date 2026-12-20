#![cfg(target_os = "windows")]

use hbb_common::log;
use std::ffi::{c_void, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;
use winapi::shared::minwindef::HMODULE;
use winapi::um::libloaderapi::{GetProcAddress, LoadLibraryW};
use winapi::um::winuser::{
    GetForegroundWindow, GetKeyboardLayout, GetWindowThreadProcessId, MapVirtualKeyExW,
};

type InterceptionContext = *mut c_void;
type InterceptionDevice = i32;

const INTERCEPTION_MAX_KEYBOARD: i32 = 10;
const INTERCEPTION_KEY_DOWN: u16 = 0x00;
const INTERCEPTION_KEY_UP: u16 = 0x01;
const INTERCEPTION_KEY_E0: u16 = 0x02;
const INTERCEPTION_KEY_E1: u16 = 0x04;
const MAPVK_VK_TO_VSC_EX: u32 = 4;

// Matches InterceptionKeyStroke padded to sizeof(InterceptionStroke) == 20 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct InterceptionPaddedKeyStroke {
    code: u16,
    state: u16,
    information: u32,
    _pad: [u8; 12],
}

type FnCreateContext = unsafe extern "C" fn() -> InterceptionContext;
type FnDestroyContext = unsafe extern "C" fn(InterceptionContext);
type FnSend = unsafe extern "C" fn(
    InterceptionContext,
    InterceptionDevice,
    *const InterceptionPaddedKeyStroke,
    u32,
) -> i32;
type FnGetHardwareId =
    unsafe extern "C" fn(InterceptionContext, InterceptionDevice, *mut c_void, u32) -> u32;

struct InterceptionDriver {
    _module: HMODULE,
    context: InterceptionContext,
    keyboard_device: InterceptionDevice,
    send_fn: FnSend,
    destroy_fn: FnDestroyContext,
    get_hwid_fn: FnGetHardwareId,
}

// Serialized by Mutex<Option<InterceptionDriver>>.
unsafe impl Send for InterceptionDriver {}

impl Drop for InterceptionDriver {
    fn drop(&mut self) {
        if !self.context.is_null() {
            unsafe {
                (self.destroy_fn)(self.context);
            }
            self.context = std::ptr::null_mut();
        }
    }
}

fn load_library_wide(path: &std::ffi::OsStr) -> HMODULE {
    let mut wide: Vec<u16> = path.encode_wide().collect();
    wide.push(0);
    unsafe { LoadLibraryW(wide.as_ptr()) }
}

unsafe fn get_proc<T>(module: HMODULE, name: &str) -> Option<T> {
    let cname = CString::new(name).ok()?;
    let ptr = GetProcAddress(module, cname.as_ptr());
    if ptr.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&ptr))
    }
}

fn find_keyboard_device(
    context: InterceptionContext,
    get_hwid_fn: FnGetHardwareId,
) -> InterceptionDevice {
    let mut hwid_buf = [0u16; 256];
    for dev in 1..=INTERCEPTION_MAX_KEYBOARD {
        let len = unsafe {
            get_hwid_fn(
                context,
                dev,
                hwid_buf.as_mut_ptr() as *mut c_void,
                (hwid_buf.len() * 2) as u32,
            )
        };
        if len > 0 {
            return dev;
        }
    }
    1
}

impl InterceptionDriver {
    fn try_init() -> Option<Self> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("interception.dll"));
            }
        }
        candidates.push(PathBuf::from("interception.dll"));

        let mut module: HMODULE = std::ptr::null_mut();
        for cand in &candidates {
            let m = load_library_wide(cand.as_os_str());
            if !m.is_null() {
                module = m;
                log::info!("Loaded Interception DLL from {:?}", cand);
                break;
            }
        }
        if module.is_null() {
            log::debug!("Interception DLL not found; using standard SendInput");
            return None;
        }

        unsafe {
            let create_fn: FnCreateContext = get_proc(module, "interception_create_context")?;
            let destroy_fn: FnDestroyContext = get_proc(module, "interception_destroy_context")?;
            let send_fn: FnSend = get_proc(module, "interception_send")?;
            let get_hwid_fn: FnGetHardwareId = get_proc(module, "interception_get_hardware_id")?;

            let context = create_fn();
            if context.is_null() {
                log::info!(
                    "Interception DLL loaded, but kernel driver is not installed/running; falling back to SendInput"
                );
                return None;
            }

            let keyboard_device = find_keyboard_device(context, get_hwid_fn);
            log::info!(
                "Interception kernel keyboard driver active (using keyboard device {})",
                keyboard_device
            );

            Some(Self {
                _module: module,
                context,
                keyboard_device,
                send_fn,
                destroy_fn,
                get_hwid_fn,
            })
        }
    }

    fn send_scancode_inner(&mut self, scancode: u32, keydown: bool) -> bool {
        let code = (scancode & 0xFF) as u16;
        if code == 0 {
            return false;
        }
        let mut state: u16 = if keydown {
            INTERCEPTION_KEY_DOWN
        } else {
            INTERCEPTION_KEY_UP
        };
        let prefix = (scancode >> 8) & 0xFF;
        if prefix == 0xE0 {
            state |= INTERCEPTION_KEY_E0;
        } else if prefix == 0xE1 {
            state |= INTERCEPTION_KEY_E1;
        }

        let stroke = InterceptionPaddedKeyStroke {
            code,
            state,
            information: 0,
            _pad: [0u8; 12],
        };
        let sent = unsafe { (self.send_fn)(self.context, self.keyboard_device, &stroke, 1) };
        if sent > 0 {
            return true;
        }
        // Re-probe active keyboard device once (e.g. after USB keyboard hot-plug).
        let next_dev = find_keyboard_device(self.context, self.get_hwid_fn);
        if next_dev != self.keyboard_device {
            self.keyboard_device = next_dev;
            let retry = unsafe { (self.send_fn)(self.context, self.keyboard_device, &stroke, 1) };
            return retry > 0;
        }
        false
    }
}

lazy_static::lazy_static! {
    static ref INTERCEPTION: Mutex<Option<InterceptionDriver>> =
        Mutex::new(InterceptionDriver::try_init());
}

/// Inject a Windows PS/2 Set-1 hardware scan code (with optional 0xE0/0xE1 high byte)
/// via the Interception kernel driver. Returns `true` if sent, `false` to fall back to SendInput.
pub fn send_scancode(scancode: u32, keydown: bool) -> bool {
    let prefix = scancode >> 8;
    if scancode == 0 || (prefix != 0 && prefix != 0xE0 && prefix != 0xE1) {
        return false;
    }
    if let Ok(mut guard) = INTERCEPTION.lock() {
        if let Some(driver) = guard.as_mut() {
            return driver.send_scancode_inner(scancode, keydown);
        }
    }
    false
}

/// Convert a Win32 Virtual-Key code to an extended scan code and inject via Interception.
/// Returns `true` if sent, `false` to fall back to SendInput.
pub fn send_vk(vk: u32, keydown: bool) -> bool {
    if vk == 0 {
        return false;
    }
    let scancode = unsafe {
        let tid = GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut());
        let layout = GetKeyboardLayout(tid);
        MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC_EX, layout)
    };
    if scancode == 0 {
        return false;
    }
    send_scancode(scancode, keydown)
}
