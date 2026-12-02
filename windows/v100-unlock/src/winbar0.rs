//! BAR0 through the `v100bar0.sys` kernel helper: the real hardware backend on Windows.
//!
//! Windows has no `resource0`. This module finds every Tesla V100 with the
//! Configuration Manager (its PCI location and the 16 MiB BAR0 window Windows
//! assigned it), hands each BAR0 address to the helper, and then reads and
//! writes single 32-bit registers through `DeviceIoControl`.
//!
//! The helper does not trust the address: it maps it only after checking that
//! it is not RAM, that `PMC_BOOT_0` reads as a GV100, and that the GPU's own
//! copy of its PCI config space names a V100 and this same BAR0. It also
//! enforces the same limits as [`crate::bar0::Regs`] and more: the only
//! register anyone can write is `HBMPLL_COEFF_MC`, and only with the card's
//! current coefficient with NDIV in 60..=82 at stock dividers.
//!
//! The wire layout must match `windows/v100bar0/v100bar0_ioctl.h`.

use std::ffi::c_void;
use std::sync::Arc;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Free_Log_Conf_Handle, CM_Free_Res_Des_Handle, CM_Get_DevNode_Registry_PropertyW,
    CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Get_First_Log_Conf,
    CM_Get_Next_Res_Des, CM_Get_Res_Des_Data, CM_Get_Res_Des_Data_Size, CM_Locate_DevNodeW,
    ALLOC_LOG_CONF, CM_DRP_ADDRESS, CM_DRP_BUSNUMBER, CM_GETIDLIST_FILTER_ENUMERATOR,
    CM_GETIDLIST_FILTER_PRESENT, CM_LOCATE_DEVNODE_NORMAL, CR_SUCCESS, ResType_Mem,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_SHARING_VIOLATION,
    GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;

use crate::bar0::{Access, Bar0};
use crate::card::model_for;
use crate::error::Error;
use crate::regs::{BAR0_SIZE, NO_READ};

/// `\\.\V100Bar0`
const DEVICE_PATH: &str = r"\\.\V100Bar0";

/// Wire protocol version; the helper refuses any other.
pub const PROTOCOL_VERSION: u32 = 2;
/// The most cards the helper holds.
pub const MAX_CARDS: usize = 8;

const fn ctl_code(function: u32) -> u32 {
    // CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_ANY_ACCESS).
    // Opening the device at all requires an elevated Administrator token.
    (0x22 << 16) | (function << 2)
}

pub const IOCTL_V100BAR0_ADD: u32 = ctl_code(0x900);
pub const IOCTL_V100BAR0_LIST: u32 = ctl_code(0x901);
pub const IOCTL_V100BAR0_READ32: u32 = ctl_code(0x902);
pub const IOCTL_V100BAR0_WRITE32: u32 = ctl_code(0x903);

/// A Tesla V100 as Windows' Configuration Manager sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Found {
    pub bus: u32,
    pub device: u32,
    pub function: u32,
    pub device_id: u16,
    pub bar0: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct CardEntry {
    pub bus: u32,
    pub device: u32,
    pub function: u32,
    pub device_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct ListReply {
    version: u32,
    count: u32,
    cards: [CardEntry; MAX_CARDS],
}

#[repr(C)]
struct AddRequest {
    version: u32,
    bus: u32,
    device: u32,
    function: u32,
    bar0_low: u32,
    bar0_high: u32,
}

#[repr(C)]
#[derive(Default)]
struct AddReply {
    version: u32,
    index: u32,
}

#[repr(C)]
struct ReadRequest {
    version: u32,
    index: u32,
    offset: u32,
}

#[repr(C)]
struct WriteRequest {
    version: u32,
    index: u32,
    offset: u32,
    value: u32,
}

/// The device ID in a PCI instance ID such as `PCI\VEN_10DE&DEV_1DB6&SUBSYS_...`,
/// if it is an NVIDIA device.
pub fn nvidia_device_id(instance_id: &str) -> Option<u16> {
    let upper = instance_id.to_ascii_uppercase();
    let rest = upper.strip_prefix(r"PCI\VEN_10DE&DEV_")?;
    u16::from_str_radix(rest.get(..4)?, 16).ok()
}

/// The 16 MiB memory window among a device's assigned memory ranges (base,
/// inclusive end). On a Tesla V100 that is BAR0; BAR1 is 32 GiB or more and
/// BAR3 is 32 MiB, so exactly one range has this size.
pub fn pick_bar0(ranges: &[(u64, u64)]) -> Option<u64> {
    let mut hits = ranges
        .iter()
        .filter(|&&(base, end)| end >= base && end - base + 1 == BAR0_SIZE as u64)
        .map(|&(base, _)| base);
    let first = hits.next()?;
    hits.next().is_none().then_some(first)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn property_u32(devinst: u32, property: u32) -> Option<u32> {
    let mut value = 0u32;
    let mut len = 4u32;
    // SAFETY: `value` is a 4-byte buffer and `len` says so.
    let rc = unsafe {
        CM_Get_DevNode_Registry_PropertyW(
            devinst,
            property,
            std::ptr::null_mut(),
            (&mut value as *mut u32).cast(),
            &mut len,
            0,
        )
    };
    (rc == CR_SUCCESS && len == 4).then_some(value)
}

/// The memory ranges Windows assigned to a device node, as (base, inclusive end).
fn memory_ranges(devinst: u32) -> Vec<(u64, u64)> {
    let mut ranges = Vec::new();
    let mut log_conf = 0usize;
    // SAFETY: plain out-parameter calls on a live devnode; every handle we get
    // is freed below.
    unsafe {
        if CM_Get_First_Log_Conf(&mut log_conf, devinst, ALLOC_LOG_CONF) != CR_SUCCESS {
            return ranges;
        }
        let mut prev = log_conf;
        loop {
            let mut res_des = 0usize;
            if CM_Get_Next_Res_Des(&mut res_des, prev, ResType_Mem, std::ptr::null_mut(), 0)
                != CR_SUCCESS
            {
                break;
            }
            let mut size = 0u32;
            if CM_Get_Res_Des_Data_Size(&mut size, res_des, 0) == CR_SUCCESS && size >= 24 {
                let mut data = vec![0u8; size as usize];
                if CM_Get_Res_Des_Data(res_des, data.as_mut_ptr().cast(), size, 0) == CR_SUCCESS {
                    // MEM_DES: MD_Count u32, MD_Type u32, MD_Alloc_Base u64, MD_Alloc_End u64, ...
                    let base = u64::from_le_bytes(data[8..16].try_into().unwrap());
                    let end = u64::from_le_bytes(data[16..24].try_into().unwrap());
                    ranges.push((base, end));
                }
            }
            if prev != log_conf {
                CM_Free_Res_Des_Handle(prev);
            }
            prev = res_des;
        }
        if prev != log_conf {
            CM_Free_Res_Des_Handle(prev);
        }
        CM_Free_Log_Conf_Handle(log_conf);
    }
    ranges
}

/// Every present Tesla V100 Windows knows about, with its BAR0, in PCI order.
pub fn discover() -> Result<Vec<Found>, Error> {
    let filter = wide("PCI");
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    // SAFETY: `filter` is NUL-terminated; `len` is an out-parameter.
    if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, filter.as_ptr(), flags) } != CR_SUCCESS {
        return Err(Error::Io("cannot list PCI devices (CM_Get_Device_ID_List_Size)".into()));
    }
    let mut list = vec![0u16; len as usize + 1];
    // SAFETY: `list` holds `len` UTF-16 units as the size call asked for.
    if unsafe { CM_Get_Device_ID_ListW(filter.as_ptr(), list.as_mut_ptr(), len, flags) }
        != CR_SUCCESS
    {
        return Err(Error::Io("cannot list PCI devices (CM_Get_Device_ID_List)".into()));
    }
    let mut found = Vec::new();
    for raw in list.split(|&c| c == 0).filter(|s| !s.is_empty()) {
        let id = String::from_utf16_lossy(raw);
        let Some(device_id) = nvidia_device_id(&id).filter(|&d| model_for(d).is_some()) else {
            continue;
        };
        let instance = wide(&id);
        let mut devinst = 0u32;
        // SAFETY: `instance` is NUL-terminated; `devinst` is an out-parameter.
        if unsafe { CM_Locate_DevNodeW(&mut devinst, instance.as_ptr(), CM_LOCATE_DEVNODE_NORMAL) }
            != CR_SUCCESS
        {
            continue;
        }
        let (Some(bus), Some(address)) = (
            property_u32(devinst, CM_DRP_BUSNUMBER),
            property_u32(devinst, CM_DRP_ADDRESS),
        ) else {
            continue;
        };
        let Some(bar0) = pick_bar0(&memory_ranges(devinst)) else {
            continue;
        };
        found.push(Found {
            bus,
            device: address >> 16,
            function: address & 0xFFFF,
            device_id,
            bar0,
        });
    }
    found.sort_by_key(|f| (f.bus, f.device, f.function));
    Ok(found)
}

/// An open handle to the helper. Closed when the last [`WinBar0`] is dropped.
pub struct Device {
    handle: HANDLE,
}

// SAFETY: a Windows file handle may be used from any thread; every request is
// a self-contained synchronous DeviceIoControl, and the helper serialises them.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: closes the handle this struct owns, once.
        unsafe { CloseHandle(self.handle) };
    }
}

impl Device {
    pub fn open() -> Result<Arc<Device>, Error> {
        let path = wide(DEVICE_PATH);
        // SAFETY: `path` is a NUL-terminated UTF-16 string that outlives the call.
        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            // SAFETY: no preconditions.
            let code = unsafe { GetLastError() };
            let why = match code {
                ERROR_FILE_NOT_FOUND => {
                    "the v100bar0 helper is not running: run install.ps1 as Administrator \
                     (needs test signing on), or `sc.exe start v100bar0`"
                        .to_string()
                }
                ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION => {
                    "cannot open the v100bar0 helper: run from an elevated (Administrator) \
                     prompt, and make sure no other v100-unlock is running"
                        .to_string()
                }
                other => format!("cannot open {DEVICE_PATH}: Windows error {other}"),
            };
            return Err(Error::Io(why));
        }
        Ok(Arc::new(Device { handle }))
    }

    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<u32, u32> {
        let mut returned = 0u32;
        // SAFETY: both buffers are valid for their stated lengths for the
        // duration of this synchronous call.
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                code,
                input.as_ptr() as *const c_void,
                input.len() as u32,
                output.as_mut_ptr() as *mut c_void,
                output.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            // SAFETY: no preconditions.
            Err(unsafe { GetLastError() })
        } else {
            Ok(returned)
        }
    }

    /// Hand a card's BAR0 to the helper, which maps it after its own checks.
    /// Returns the helper's index for the card. Adding a card twice is fine.
    pub fn add(&self, card: &Found) -> Result<u32, Error> {
        let req = AddRequest {
            version: PROTOCOL_VERSION,
            bus: card.bus,
            device: card.device,
            function: card.function,
            bar0_low: card.bar0 as u32,
            bar0_high: (card.bar0 >> 32) as u32,
        };
        let mut reply = AddReply::default();
        let got = self
            .ioctl(IOCTL_V100BAR0_ADD, as_bytes(&req), as_bytes_mut(&mut reply))
            .map_err(|e| {
                Error::Io(format!(
                    "the v100bar0 helper refused the card at {:02x}:{:02x}.{:x} \
                     (BAR0 0x{:X}): Windows error {e}",
                    card.bus, card.device, card.function, card.bar0
                ))
            })?;
        if got as usize != std::mem::size_of::<AddReply>() || reply.version != PROTOCOL_VERSION {
            return Err(protocol_mismatch(reply.version));
        }
        Ok(reply.index)
    }

    /// Every card the helper has mapped, by helper index.
    pub fn list(&self) -> Result<Vec<CardEntry>, Error> {
        let mut reply = ListReply::default();
        let version = PROTOCOL_VERSION.to_le_bytes();
        let got = self
            .ioctl(IOCTL_V100BAR0_LIST, &version, as_bytes_mut(&mut reply))
            .map_err(|e| Error::Io(format!("v100bar0 list failed: Windows error {e}")))?;
        if got as usize != std::mem::size_of::<ListReply>() || reply.version != PROTOCOL_VERSION {
            return Err(protocol_mismatch(reply.version));
        }
        let count = (reply.count as usize).min(MAX_CARDS);
        Ok(reply.cards[..count].to_vec())
    }

    fn read32(&self, index: u32, offset: u32) -> Result<u32, u32> {
        let req = ReadRequest {
            version: PROTOCOL_VERSION,
            index,
            offset,
        };
        let mut value = [0u8; 4];
        match self.ioctl(IOCTL_V100BAR0_READ32, as_bytes(&req), &mut value)? {
            4 => Ok(u32::from_le_bytes(value)),
            _ => Err(0),
        }
    }

    fn write32(&self, index: u32, offset: u32, value: u32) -> Result<(), u32> {
        let req = WriteRequest {
            version: PROTOCOL_VERSION,
            index,
            offset,
            value,
        };
        self.ioctl(IOCTL_V100BAR0_WRITE32, as_bytes(&req), &mut [])
            .map(|_| ())
    }
}

fn protocol_mismatch(theirs: u32) -> Error {
    Error::Io(format!(
        "the v100bar0 helper speaks protocol {theirs}; this v100-unlock needs \
         {PROTOCOL_VERSION}: install the matching v100bar0.sys"
    ))
}

fn as_bytes<T>(value: &T) -> &[u8] {
    // SAFETY: only used on the #[repr(C)] all-u32 wire structs above.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), std::mem::size_of::<T>()) }
}

fn as_bytes_mut<T>(value: &mut T) -> &mut [u8] {
    // SAFETY: only used on the #[repr(C)] all-u32 wire structs above, for
    // which every bit pattern is valid.
    unsafe {
        std::slice::from_raw_parts_mut((value as *mut T).cast::<u8>(), std::mem::size_of::<T>())
    }
}

/// One card's registers, through the helper.
pub struct WinBar0 {
    device: Arc<Device>,
    index: u32,
    access: Access,
}

impl WinBar0 {
    pub fn new(device: Arc<Device>, index: u32, access: Access) -> Self {
        Self {
            device,
            index,
            access,
        }
    }
}

impl Bar0 for WinBar0 {
    fn read32(&self, off: u32) -> u32 {
        assert!(
            (off as usize) < BAR0_SIZE && !NO_READ.contains(&off),
            "read of 0x{off:06X} must be refused before it reaches the backend"
        );
        // A failed request reads as all-ones: the same "BAR not answering"
        // value the Linux backend would see, which every caller already treats
        // as a bus error and refuses to act on.
        self.device.read32(self.index, off).unwrap_or(u32::MAX)
    }

    fn write32(&self, off: u32, val: u32) {
        assert!(
            self.access == Access::ReadWrite,
            "writes only reach here through a writable Regs"
        );
        if let Err(code) = self.device.write32(self.index, off, val) {
            // The helper refused or failed the write, so the card is unchanged.
            // The caller's readback then sees the old coefficient and rolls back.
            eprintln!("v100bar0 refused write of 0x{val:08X} to 0x{off:06X}: Windows error {code}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_device_id_from_a_pci_instance_id() {
        assert_eq!(
            nvidia_device_id(r"PCI\VEN_10DE&DEV_1DB6&SUBSYS_124A10DE&REV_A1\4&1234&0&0008"),
            Some(0x1db6)
        );
        assert_eq!(nvidia_device_id(r"pci\ven_10de&dev_1db6&subsys_0"), Some(0x1db6));
        assert_eq!(nvidia_device_id(r"PCI\VEN_8086&DEV_1DB6"), None);
        assert_eq!(nvidia_device_id(r"PCI\VEN_10DE&DEV_1D"), None);
    }

    #[test]
    fn bar0_is_the_only_16_mib_window() {
        let mib = 1u64 << 20;
        let bar0 = (0xF000_0000, 0xF000_0000 + 16 * mib - 1);
        let bar1 = (0x40_0000_0000, 0x40_0000_0000 + (32u64 << 30) - 1);
        let bar3 = (0xF100_0000, 0xF100_0000 + 32 * mib - 1);
        assert_eq!(pick_bar0(&[bar1, bar0, bar3]), Some(0xF000_0000));
        assert_eq!(pick_bar0(&[bar1, bar3]), None);
        assert_eq!(pick_bar0(&[bar0, bar0]), None, "ambiguous: refuse");
        assert_eq!(pick_bar0(&[(5, 4)]), None);
    }

    #[test]
    fn the_wire_layout_matches_the_helper_header() {
        assert_eq!(std::mem::size_of::<AddRequest>(), 24);
        assert_eq!(std::mem::size_of::<AddReply>(), 8);
        assert_eq!(std::mem::size_of::<ListReply>(), 8 + 16 * MAX_CARDS);
        assert_eq!(std::mem::size_of::<ReadRequest>(), 12);
        assert_eq!(std::mem::size_of::<WriteRequest>(), 16);
        assert_eq!(IOCTL_V100BAR0_ADD, 0x0022_2400);
        assert_eq!(IOCTL_V100BAR0_WRITE32, 0x0022_240C);
    }
}
