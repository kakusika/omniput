//! The virtual pen driver (`drivers/windows-vpen`): installing and removing it,
//! and feeding it.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::HumanInterfaceDevice::*;
use windows_sys::Win32::Devices::Properties::{DEVPKEY_Device_DriverInfPath, DEVPROPTYPE};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, RECT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
use windows_sys::Win32::UI::Controls::POINTER_DEVICE_INFO;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::Pointer::{GetPointerDeviceRects, GetPointerDevices};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows_sys::core::GUID;

use crate::vpen_report::{PenArea, REPORT_LEN};

const HARDWARE_ID: &str = "root\\OmniputVirtualPen";
/// Common name of every certificate `package.ps1` makes.
const CERTIFICATE_NAME: &str = "omniput virtual pen";
const PRODUCT_NAME: &str = "omniput virtual pen";
const VID_PID: (u16, u16) = (0xFEED, 0x7065);
const FEED_USAGE_PAGE: u16 = 0xFF00;
const HID_CLASS: GUID = GUID::from_u128(0x745a17a0_74d3_11d0_b6fe_00a0c90f57da);
const STORES: [&str; 2] = ["Root", "TrustedPublisher"];

type Result<T> = std::result::Result<T, String>;

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

fn check(what: &str, ok: i32) -> Result<()> {
    if ok != 0 {
        return Ok(());
    }
    // SAFETY: no preconditions.
    let code = unsafe { GetLastError() };
    let text = std::io::Error::from_raw_os_error(code as i32);
    Err(format!("{what}: {text} (0x{code:08X})"))
}

fn certutil(args: &[&OsStr]) -> Result<()> {
    let status = Command::new("certutil")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("certutil: {e}"))?
        .status;
    if status.success() {
        Ok(())
    } else {
        Err(format!("certutil {args:?}: {status}"))
    }
}

struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        // SAFETY: the set was created by this process and is dropped once.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn empty_device_info() -> SP_DEVINFO_DATA {
    // SAFETY: plain data for which zero is valid.
    let mut info: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
    info
}

/// Makes this process see real pixels, as the daemon reports displays.
pub fn use_real_pixels() {
    // SAFETY: no preconditions.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Installs the driver package in `dir`, replacing any earlier one. Needs
/// administrator rights.
pub fn install(dir: &Path) -> Result<()> {
    remove();
    let certificate = dir.join("vpen.cer");
    for store in STORES {
        certutil(&[
            "-f".as_ref(),
            "-addstore".as_ref(),
            store.as_ref(),
            certificate.as_os_str(),
        ])?;
    }
    let inf = wide(dir.join("vpen.inf"));
    let result = add_package(&inf)
        .and_then(|package| create_device(&inf).inspect_err(|_| delete_package(&package)));
    if result.is_err() {
        remove();
    }
    result
}

/// Removes the device, its driver package and its certificates. Does nothing
/// if there are none.
pub fn remove() {
    // SAFETY: valid class GUID; the set is released on drop.
    let set = DeviceSet(unsafe { SetupDiGetClassDevsW(&HID_CLASS, null(), null_mut(), 0) });
    let mut packages = Vec::new();
    for index in 0.. {
        let mut info = empty_device_info();
        // SAFETY: `info` is initialised with its size.
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut info) } == 0 {
            break;
        }
        let mut id = [0u16; 256];
        // SAFETY: the buffer is passed with its size in bytes.
        unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set.0,
                &info,
                SPDRP_HARDWAREID,
                null_mut(),
                id.as_mut_ptr().cast(),
                size_of_val(&id) as u32,
                null_mut(),
            );
        }
        if !from_wide(&id).eq_ignore_ascii_case(HARDWARE_ID) {
            continue;
        }
        let mut package = [0u16; 260];
        let mut kind: DEVPROPTYPE = 0;
        // SAFETY: as above.
        unsafe {
            SetupDiGetDevicePropertyW(
                set.0,
                &info,
                &DEVPKEY_Device_DriverInfPath,
                &mut kind,
                package.as_mut_ptr().cast(),
                size_of_val(&package) as u32,
                null_mut(),
                0,
            );
        }
        packages.push(from_wide(&package));
        // SAFETY: `info` belongs to `set`.
        unsafe { SetupDiCallClassInstaller(DIF_REMOVE, set.0, &info) };
    }
    packages.retain(|p| !p.is_empty());
    packages.sort();
    packages.dedup();
    for package in packages {
        delete_package(&package);
    }
    for store in STORES {
        // Fails when there is none, which is fine.
        let _ = certutil(&[
            "-delstore".as_ref(),
            store.as_ref(),
            CERTIFICATE_NAME.as_ref(),
        ]);
    }
}

/// Copies the package into the driver store and returns its name there.
fn add_package(inf: &[u16]) -> Result<String> {
    let mut stored = [0u16; 260];
    let mut file_name = null_mut();
    // SAFETY: NUL-terminated input, output buffer passed with its length.
    check("adding the driver package", unsafe {
        SetupCopyOEMInfW(
            inf.as_ptr(),
            null(),
            SPOST_NONE,
            0,
            stored.as_mut_ptr(),
            stored.len() as u32,
            null_mut(),
            &mut file_name,
        )
    })?;
    let path = from_wide(&stored);
    Ok(path.rsplit('\\').next().unwrap_or_default().to_string())
}

fn delete_package(name: &str) {
    // SAFETY: NUL-terminated input.
    unsafe { SetupUninstallOEMInfW(wide(name).as_ptr(), SUOI_FORCEDELETE, null()) };
}

fn create_device(inf: &[u16]) -> Result<()> {
    // SAFETY: valid class GUID; the set is released on drop.
    let set = DeviceSet(unsafe { SetupDiCreateDeviceInfoList(&HID_CLASS, null_mut()) });
    let mut info = empty_device_info();
    // SAFETY: NUL-terminated strings that outlive the calls, `info` belongs to
    // `set`, and the ID list is passed with its size in bytes.
    unsafe {
        check(
            "creating the device",
            SetupDiCreateDeviceInfoW(
                set.0,
                wide("HIDClass").as_ptr(),
                &HID_CLASS,
                null(),
                null_mut(),
                DICD_GENERATE_ID,
                &mut info,
            ),
        )?;
        let mut ids = wide(HARDWARE_ID);
        ids.push(0);
        check(
            "naming the device",
            SetupDiSetDeviceRegistryPropertyW(
                set.0,
                &mut info,
                SPDRP_HARDWAREID,
                ids.as_ptr().cast(),
                size_of_val(&ids[..]) as u32,
            ),
        )?;
        check(
            "registering the device",
            SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, &info),
        )?;
        let mut restart_needed = 0;
        check(
            "starting the driver",
            UpdateDriverForPlugAndPlayDevicesW(
                null_mut(),
                wide(HARDWARE_ID).as_ptr(),
                inf.as_ptr(),
                INSTALLFLAG_FORCE,
                &mut restart_needed,
            ),
        )
    }
}

/// Open connection to the driver.
pub struct Feed(HANDLE);

// SAFETY: a file handle may be used from any thread.
unsafe impl Send for Feed {}

impl Drop for Feed {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        unsafe { CloseHandle(self.0) };
    }
}

impl Feed {
    /// `None` if the driver is not installed.
    pub fn open() -> Option<Self> {
        // SAFETY: plain data for which zero is valid.
        let mut hid: GUID = unsafe { std::mem::zeroed() };
        // SAFETY: valid output pointer; the set is released on drop.
        let set = DeviceSet(unsafe {
            HidD_GetHidGuid(&mut hid);
            SetupDiGetClassDevsW(
                &hid,
                null(),
                null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        });
        (0..)
            .map_while(|index| interface_path(&set, &hid, index))
            .flatten()
            .find_map(|path| Self::open_path(&path))
    }

    fn open_path(path: &[u16]) -> Option<Self> {
        let open = |access| {
            // SAFETY: `path` is NUL-terminated.
            let handle = unsafe {
                CreateFileW(
                    path.as_ptr(),
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    null(),
                    OPEN_EXISTING,
                    0,
                    null_mut(),
                )
            };
            (handle != INVALID_HANDLE_VALUE).then_some(Self(handle))
        };
        // Windows holds pens and keyboards itself; asking needs no access.
        let device = open(0)?;
        // SAFETY: plain data for which zero is valid, sizes set as documented,
        // and the parsed data is freed right after its only use.
        let is_feed = unsafe {
            let mut attributes: HIDD_ATTRIBUTES = std::mem::zeroed();
            attributes.Size = size_of::<HIDD_ATTRIBUTES>() as u32;
            HidD_GetAttributes(device.0, &mut attributes);
            let mut caps: HIDP_CAPS = std::mem::zeroed();
            let mut parsed = Default::default();
            if HidD_GetPreparsedData(device.0, &mut parsed) != 0 {
                HidP_GetCaps(parsed, &mut caps);
                HidD_FreePreparsedData(parsed);
            }
            (attributes.VendorID, attributes.ProductID) == VID_PID
                && caps.UsagePage == FEED_USAGE_PAGE
        };
        if is_feed {
            open(GENERIC_READ | GENERIC_WRITE)
        } else {
            None
        }
    }

    pub fn write(&self, report: &[u8; REPORT_LEN]) -> std::io::Result<()> {
        let mut written = 0;
        // SAFETY: the buffer is passed with its length.
        let ok = unsafe {
            WriteFile(
                self.0,
                report.as_ptr(),
                REPORT_LEN as u32,
                &mut written,
                null_mut(),
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

/// Path of the `index`th interface: `None` past the end, `Some(None)` if it
/// cannot be read.
fn interface_path(set: &DeviceSet, class: &GUID, index: u32) -> Option<Option<Vec<u16>>> {
    #[repr(C, align(8))]
    struct Buffer([u16; 1024]);

    // SAFETY: plain data for which zero is valid, sizes set as documented. The
    // detail structure lies at the start of an aligned buffer passed with its
    // size, and is only read through raw pointers.
    unsafe {
        let mut interface: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
        interface.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        if SetupDiEnumDeviceInterfaces(set.0, null(), class, index, &mut interface) == 0 {
            return None;
        }
        let mut buffer = Buffer([0; 1024]);
        let detail: *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W = (&raw mut buffer).cast();
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        let ok = SetupDiGetDeviceInterfaceDetailW(
            set.0,
            &interface,
            detail,
            size_of::<Buffer>() as u32,
            null_mut(),
            null_mut(),
        );
        // The path follows the 4-byte size field.
        Some((ok != 0).then(|| {
            let mut path: Vec<u16> = buffer.0[2..]
                .iter()
                .copied()
                .take_while(|&c| c != 0)
                .collect();
            path.push(0);
            path
        }))
    }
}

/// The part of the desktop Windows maps the virtual pen to.
pub fn mapped_area() -> PenArea {
    let area = |r: RECT| PenArea {
        left: r.left.into(),
        top: r.top.into(),
        width: (r.right - r.left).into(),
        height: (r.bottom - r.top).into(),
    };
    // SAFETY: the first call only counts; the second gets that many zeroed
    // entries, for which zero is valid.
    unsafe {
        let mut count = 0;
        GetPointerDevices(&mut count, null_mut());
        let mut devices: Vec<POINTER_DEVICE_INFO> =
            (0..count).map(|_| std::mem::zeroed()).collect();
        if count > 0 {
            GetPointerDevices(&mut count, devices.as_mut_ptr());
        }
        for device in &devices {
            let (mut surface, mut display): (RECT, RECT) = std::mem::zeroed();
            if from_wide(&device.productString) == PRODUCT_NAME
                && GetPointerDeviceRects(device.device, &mut surface, &mut display) != 0
                && display.right > display.left
                && display.bottom > display.top
            {
                return area(display);
            }
        }
        area(RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        })
    }
}
