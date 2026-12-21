use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::path::Path;
use std::ptr::{null, null_mut};

type Handle = *mut c_void;
type DevInst = u32;

const INVALID_HANDLE: Handle = -1isize as Handle;
const DRIVE_REMOVABLE: u32 = 2;
const FILE_DEVICE_DISK: u32 = 7;
const BUS_TYPE_USB: u32 = 7;
const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002d_1080;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002d_1400;
const ERROR_NO_MORE_ITEMS: i32 = 259;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const ERROR_MORE_DATA: i32 = 234;
const DIGCF_PRESENT: u32 = 2;
const DIGCF_DEVICEINTERFACE: u32 = 0x10;
const CM_DRP_CAPABILITIES: u32 = 0x10;
const CM_DEVCAP_REMOVABLE: u32 = 4;
const CR_SUCCESS: u32 = 0;

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const GUID_DEVINTERFACE_DISK: Guid = Guid(
    0x53f56307,
    0xb6bf,
    0x11d0,
    [0x94, 0xf2, 0x00, 0xa0, 0xc9, 0x1e, 0xfb, 0x8b],
);

#[repr(C)]
struct InterfaceData {
    size: u32,
    class: Guid,
    flags: u32,
    reserved: usize,
}

#[repr(C)]
struct DeviceData {
    size: u32,
    class: Guid,
    instance: DevInst,
    reserved: usize,
}

#[repr(C, align(8))]
#[derive(Default)]
struct DiskExtent {
    disk: u32,
    start: i64,
    length: i64,
}

#[repr(C)]
#[derive(Default)]
struct VolumeDiskExtents {
    count: u32,
    extent: DiskExtent,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn CreateFileW(
        path: *const u16,
        access: u32,
        share: u32,
        security: Handle,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn CloseHandle(handle: Handle) -> i32;
    fn DeviceIoControl(
        device: Handle,
        control: u32,
        input: *const c_void,
        input_size: u32,
        output: *mut c_void,
        output_size: u32,
        returned: *mut u32,
        overlapped: Handle,
    ) -> i32;
}

#[link(name = "setupapi")]
unsafe extern "system" {
    fn SetupDiGetClassDevsW(
        class: *const Guid,
        enumerator: *const u16,
        owner: Handle,
        flags: u32,
    ) -> Handle;
    fn SetupDiDestroyDeviceInfoList(set: Handle) -> i32;
    fn SetupDiEnumDeviceInterfaces(
        set: Handle,
        device: *const DeviceData,
        class: *const Guid,
        index: u32,
        interface: *mut InterfaceData,
    ) -> i32;
    fn SetupDiGetDeviceInterfaceDetailW(
        set: Handle,
        interface: *mut InterfaceData,
        detail: *mut c_void,
        detail_size: u32,
        required: *mut u32,
        device: *mut DeviceData,
    ) -> i32;
}

#[link(name = "cfgmgr32")]
unsafe extern "system" {
    fn CM_Get_Parent(parent: *mut DevInst, child: DevInst, flags: u32) -> u32;
    fn CM_Get_Device_IDW(instance: DevInst, id: *mut u16, len: u32, flags: u32) -> u32;
    fn CM_Get_DevNode_Registry_PropertyW(
        instance: DevInst,
        property: u32,
        data_type: *mut u32,
        buffer: *mut c_void,
        size: *mut u32,
        flags: u32,
    ) -> u32;
    fn CM_Request_Device_EjectW(
        instance: DevInst,
        veto_type: *mut i32,
        veto_name: *mut u16,
        len: u32,
        flags: u32,
    ) -> u32;
}

struct DeviceHandle(Handle);

impl DeviceHandle {
    fn open(path: *const u16) -> io::Result<Self> {
        // Zero desired access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        // OPEN_EXISTING. These handles are used only for metadata queries.
        let handle = unsafe { CreateFileW(path, 0, 7, null_mut(), 3, 0, null_mut()) };
        if handle == INVALID_HANDLE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    // The output type must allow any bit pattern and match the requested IOCTL.
    unsafe fn query<T>(&self, control: u32, input: &[u32], output: &mut [T]) -> io::Result<u32> {
        let mut returned = 0;
        let result = unsafe {
            DeviceIoControl(
                self.0,
                control,
                input.as_ptr().cast(),
                std::mem::size_of_val(input) as u32,
                output.as_mut_ptr().cast(),
                std::mem::size_of_val(output) as u32,
                &mut returned,
                null_mut(),
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(returned)
    }
}

impl Drop for DeviceHandle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

struct DiskInterfaces(Handle);

impl DiskInterfaces {
    fn present() -> io::Result<Self> {
        let set = unsafe {
            SetupDiGetClassDevsW(
                &GUID_DEVINTERFACE_DISK,
                null(),
                null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        };
        if set == INVALID_HANDLE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(set))
    }

    fn find(&self, disk_number: u32) -> Result<DevInst, String> {
        for index in 0..=u32::MAX {
            let mut interface = InterfaceData {
                size: size_of::<InterfaceData>() as u32,
                class: Guid(0, 0, 0, [0; 8]),
                flags: 0,
                reserved: 0,
            };
            if unsafe {
                SetupDiEnumDeviceInterfaces(
                    self.0,
                    null(),
                    &GUID_DEVINTERFACE_DISK,
                    index,
                    &mut interface,
                )
            } == 0
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_ITEMS) {
                    return Err(
                        "Could not identify the removable disk's Plug and Play device".into(),
                    );
                }
                return Err(format!("Enumerate disk interfaces: {error}"));
            }
            let Ok((path, instance)) = self.detail(&mut interface) else {
                continue;
            };
            let Ok(disk) = DeviceHandle::open(path[1..].as_ptr().cast()) else {
                continue;
            };
            // STORAGE_DEVICE_NUMBER is three DWORDs: type, disk number, partition number.
            let mut number = [0u32; 3];
            if !matches!(
                unsafe { disk.query(IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], &mut number) },
                Ok(12)
            ) || number[..2] != [FILE_DEVICE_DISK, disk_number]
            {
                continue;
            }
            // STORAGE_PROPERTY_QUERY with StorageDeviceProperty and PropertyStandardQuery.
            // BusType is a DWORD at byte offset 28 in STORAGE_DEVICE_DESCRIPTOR.
            let query = [0u32; 3];
            let mut header = [0u32; 2];
            let size = unsafe { disk.query(IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut header) }
                .map_err(|error| format!("Read disk descriptor size: {error}"))?;
            if size < 8 || header[1] < 32 || header[1] > (1 << 20) {
                return Err("Windows returned an incomplete disk descriptor".into());
            }
            let words = (header[1] as usize).div_ceil(4);
            let mut descriptor = Vec::new();
            descriptor
                .try_reserve_exact(words)
                .map_err(|error| format!("Allocate disk descriptor: {error}"))?;
            descriptor.resize(words, 0u32);
            let size = unsafe { disk.query(IOCTL_STORAGE_QUERY_PROPERTY, &query, &mut descriptor) }
                .map_err(|error| format!("Read disk bus type: {error}"))?;
            if size < 32 || descriptor[7] != BUS_TYPE_USB {
                return Err("Safe ejection requires a removable USB disk".into());
            }
            return removable_usb_device(instance);
        }
        Err("Could not identify the removable disk's Plug and Play device".into())
    }

    fn detail(&self, interface: &mut InterfaceData) -> io::Result<(Vec<u32>, DevInst)> {
        let mut required = 0;
        let result = unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                interface,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            )
        };
        let error = io::Error::last_os_error();
        if result != 0 || error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(error);
        }
        if required < 6 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Missing disk interface path",
            ));
        }
        // DevicePath starts at byte 4. The native Unicode header's cbSize includes
        // padding on 64-bit Windows and is packed on 32-bit Windows.
        let mut detail = vec![0u32; (required as usize).div_ceil(4)];
        detail[0] = if cfg!(target_pointer_width = "64") {
            8
        } else {
            6
        };
        let mut device = DeviceData {
            size: size_of::<DeviceData>() as u32,
            class: Guid(0, 0, 0, [0; 8]),
            instance: 0,
            reserved: 0,
        };
        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(
                self.0,
                interface,
                detail.as_mut_ptr().cast(),
                required,
                null_mut(),
                &mut device,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // Supply independent trailing NUL storage even if the queried data was malformed.
        detail.push(0);
        Ok((detail, device.instance))
    }
}

impl Drop for DiskInterfaces {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn drive_letter(root: &Path) -> Result<char, String> {
    let root = root.to_str().unwrap_or_default();
    match root.as_bytes() {
        [letter, b':', b'\\' | b'/'] if letter.is_ascii_alphabetic() => {
            Ok(char::from(letter.to_ascii_uppercase()))
        }
        _ => Err("Safe ejection requires a drive-letter root, such as E:\\".into()),
    }
}

fn is_physical_usb_device(id: &str) -> bool {
    id.split_once('\\')
        .and_then(|(bus, tail)| tail.split_once('\\').map(|(device, _)| (bus, device)))
        .is_some_and(|(bus, device)| {
            bus == "USB"
                && device.starts_with("VID_")
                && device.contains("&PID_")
                && !device.contains("&MI_")
        })
}

fn removable_usb_device(mut instance: DevInst) -> Result<DevInst, String> {
    for _ in 0..64 {
        // MAX_DEVICE_ID_LEN includes the terminator.
        let mut id = [0u16; 200];
        let status = unsafe { CM_Get_Device_IDW(instance, id.as_mut_ptr(), id.len() as u32, 0) };
        if status != CR_SUCCESS {
            return Err(format!(
                "Read Plug and Play device ID: CONFIGRET {status:#x}"
            ));
        }
        let id = String::from_utf16_lossy(id.split(|&unit| unit == 0).next().unwrap())
            .to_ascii_uppercase();
        if is_physical_usb_device(&id) {
            let mut caps = 0u32;
            let mut size = size_of::<u32>() as u32;
            let status = unsafe {
                CM_Get_DevNode_Registry_PropertyW(
                    instance,
                    CM_DRP_CAPABILITIES,
                    null_mut(),
                    std::ptr::from_mut(&mut caps).cast(),
                    &mut size,
                    0,
                )
            };
            if status != CR_SUCCESS {
                return Err(format!(
                    "Read USB removal capabilities: CONFIGRET {status:#x}"
                ));
            }
            if size != size_of::<u32>() as u32 || caps & CM_DEVCAP_REMOVABLE == 0 {
                return Err("Windows does not mark this USB device as removable".into());
            }
            // Stop at the first physical USB device. Its parent could be a shared hub.
            return Ok(instance);
        }
        let mut parent = 0;
        if unsafe { CM_Get_Parent(&mut parent, instance, 0) } != CR_SUCCESS {
            return Err("Could not identify the physical USB device for safe ejection".into());
        }
        instance = parent;
    }
    Err("Could not identify the physical USB device for safe ejection".into())
}

fn lookup_device(letter: char) -> Result<DevInst, String> {
    let root: Vec<_> = format!("{letter}:\\").encode_utf16().chain([0]).collect();
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_REMOVABLE {
        return Err("Windows does not report this drive as removable".into());
    }

    let path: Vec<_> = format!(r"\\.\{letter}:")
        .encode_utf16()
        .chain([0])
        .collect();
    let volume = DeviceHandle::open(path.as_ptr())
        .map_err(|error| format!("Open {letter}: for safe-eject identification: {error}"))?;
    let mut extents = VolumeDiskExtents::default();
    match unsafe {
        volume.query(
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            &[],
            std::slice::from_mut(&mut extents),
        )
    } {
        Ok(size) if size as usize >= size_of::<VolumeDiskExtents>() && extents.count == 1 => {}
        Err(error) if error.raw_os_error() != Some(ERROR_MORE_DATA) => {
            return Err(format!("Identify physical disk for {letter}: {error}"));
        }
        _ => return Err("Safe ejection requires a volume with a single disk extent".into()),
    }
    DiskInterfaces::present()
        .map_err(|error| format!("Find present disk interfaces: {error}"))?
        .find(extents.extent.disk)
}

/// Request Plug and Play safe removal for a removable USB drive-letter root.
pub fn eject(root: &Path) -> Result<(), String> {
    let letter = drive_letter(root)?;
    let instance = lookup_device(letter)?;
    // The discovery handles have closed before asking Plug and Play to remove the device.
    let mut veto = 0;
    let mut name = [0u16; 260];
    let status = unsafe {
        CM_Request_Device_EjectW(instance, &mut veto, name.as_mut_ptr(), name.len() as u32, 0)
    };
    if status == CR_SUCCESS {
        return Ok(());
    }
    let detail = String::from_utf16_lossy(name.split(|&unit| unit == 0).next().unwrap());
    let reason = match veto {
        1 | 8 | 10 => "the device does not support this operation",
        2 | 5 => "the device is still in use",
        3 => "an application vetoed removal",
        4 => "a Windows service vetoed removal",
        6 => "a device vetoed removal",
        7 | 11 => "a driver vetoed removal",
        9 => "insufficient power",
        12 => "insufficient privileges",
        13 => "the device was already removed",
        _ => "Windows declined safe removal",
    };
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({detail})")
    };
    Err(format!(
        "Could not safely eject {letter}: {reason}{detail}. CONFIGRET {status:#x}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_accepts_drive_letter_roots() {
        assert_eq!(drive_letter(Path::new(r"e:\")), Ok('E'));
        assert_eq!(drive_letter(Path::new("Z:/")), Ok('Z'));
        for path in [
            "E:",
            "E:relative",
            r"E:\folder",
            r"\\server\share",
            r"\\.\E:",
            "1:/",
        ] {
            assert!(drive_letter(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn recognizes_physical_usb_device_ids() {
        assert!(is_physical_usb_device(r"USB\VID_1234&PID_ABCD\1234"));
        assert!(!is_physical_usb_device(r"USB\VID_1234&PID_ABCD&MI_00\1234"));
        assert!(!is_physical_usb_device(r"USB\ROOT_HUB30\1234"));
        assert!(!is_physical_usb_device(r"USBSTOR\DISK&VEN_USB\1234"));
    }
}
