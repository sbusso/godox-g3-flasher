use std::collections::HashSet;
use std::ffi::CString;

use hidapi::{HidApi, HidDevice};
use serde::{Deserialize, Serialize};

use crate::error::{G3Error, Result};

/// Standard Godox G3 USB HID IAP Vendor ID (STMicroelectronics / Artery bootloader).
pub const G3_VID: u16 = 0x0483;

/// Standard Godox G3 USB HID IAP Product ID.
pub const G3_PID: u16 = 0x572B;

/// Metadata for a discovered Godox G3 USB HID device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub manufacturer: String,
    pub product: String,
    pub serial_number: String,
    pub release_number: u16,
    pub interface_number: i32,
}

impl HidDeviceInfo {
    pub fn vid_pid_hex(&self) -> String {
        format!("{:04X}:{:04X}", self.vendor_id, self.product_id)
    }
}

/// Abstract HID report transport (implemented by `HidApiTransport` and unit-test mocks).
pub trait HidTransport {
    /// Write a 65-byte HID output report (leading `0x00` Report ID + 64-byte payload).
    fn write_report(&mut self, data: &[u8]) -> Result<usize>;

    /// Read an incoming HID report with timeout in milliseconds.
    /// Returns an empty `Vec` on timeout.
    fn read_report(&mut self, timeout_ms: i32) -> Result<Vec<u8>>;
}

/// Determine whether a USB HID descriptor belongs to a Godox G3 IAP bootloader device.
///
/// Matches devices reporting `"Godox_IAP"` as product string, `"Godox"` as manufacturer,
/// or the standard Godox G3 IAP VID/PID (`0x0483:0x572B`).
pub fn is_godox_iap_device(vid: u16, pid: u16, manufacturer: &str, product: &str) -> bool {
    let prod_low = product.to_ascii_lowercase();
    let mfg_low = manufacturer.to_ascii_lowercase();

    prod_low.contains("godox_iap")
        || mfg_low.contains("godox")
        || (vid == G3_VID && pid == G3_PID)
}

/// Enumerate all connected Godox G3 HID IAP devices using native `hidapi`.
pub fn discover_devices() -> Result<Vec<HidDeviceInfo>> {
    let api = HidApi::new().map_err(|e| G3Error::Transport(format!("Failed to initialize HID API: {e}")))?;

    let mut seen_paths = HashSet::new();
    let mut devices = Vec::new();

    for info in api.device_list() {
        let vid = info.vendor_id();
        let pid = info.product_id();
        let manufacturer = info.manufacturer_string().unwrap_or("").trim().to_string();
        let product = info.product_string().unwrap_or("").trim().to_string();

        if !is_godox_iap_device(vid, pid, &manufacturer, &product) {
            continue;
        }

        let path = info.path().to_string_lossy().into_owned();
        if !seen_paths.insert(path.clone()) {
            continue;
        }

        let serial_number = info.serial_number().unwrap_or("").trim().to_string();

        devices.push(HidDeviceInfo {
            path,
            vendor_id: vid,
            product_id: pid,
            manufacturer,
            product,
            serial_number,
            release_number: info.release_number(),
            interface_number: info.interface_number(),
        });
    }

    Ok(devices)
}

/// Native `hidapi` transport backed by macOS IOKit (zero Rosetta / zero libusb needed).
pub struct HidApiTransport {
    device: HidDevice,
}

impl HidApiTransport {
    /// Open a specific Godox G3 HID device by its OS path string.
    pub fn open_path(path: &str) -> Result<Self> {
        let api = HidApi::new()
            .map_err(|e| G3Error::Transport(format!("Failed to initialize HID API: {e}")))?;
        let c_path = CString::new(path)
            .map_err(|e| G3Error::Transport(format!("Invalid HID device path: {e}")))?;
        let device = api.open_path(&c_path).map_err(|e| {
            G3Error::Transport(format!(
                "Failed to open HID device (close other Godox apps or grant Input Monitoring if required): {e}"
            ))
        })?;
        Ok(Self { device })
    }

    /// Discover and open the first connected Godox G3 HID device.
    pub fn open_first() -> Result<(HidDeviceInfo, Self)> {
        let devices = discover_devices()?;
        let dev = devices.into_iter().next().ok_or(G3Error::NoDevice)?;
        let transport = Self::open_path(&dev.path)?;
        Ok((dev, transport))
    }
}

impl HidTransport for HidApiTransport {
    fn write_report(&mut self, data: &[u8]) -> Result<usize> {
        let written = self
            .device
            .write(data)
            .map_err(|e| G3Error::Transport(format!("HID write failed: {e}")))?;

        // On macOS IOKit hidapi, when Report ID 0x00 is prepended to a 64B report,
        // hid_write normally returns 65 (or 64 if the backend excludes the Report ID byte).
        let ok = written == data.len()
            || (data.first() == Some(&0x00) && written + 1 == data.len());
        if !ok {
            return Err(G3Error::Transport(format!(
                "HID short write: sent {written}/{} bytes",
                data.len()
            )));
        }
        Ok(written)
    }

    fn read_report(&mut self, timeout_ms: i32) -> Result<Vec<u8>> {
        let mut buf = [0u8; 65];
        let n = self
            .device
            .read_timeout(&mut buf, timeout_ms)
            .map_err(|e| G3Error::Transport(format!("HID read failed: {e}")))?;
        Ok(buf[..n].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_godox_iap_filters() {
        assert!(is_godox_iap_device(0x0483, 0x572B, "STMicroelectronics", "HID IAP Interface"));
        assert!(is_godox_iap_device(0x1234, 0x5678, "Godox", "Custom HID"));
        assert!(is_godox_iap_device(0x1234, 0x5678, "", "Godox_IAP"));
        assert!(!is_godox_iap_device(0x05AC, 0x024F, "Apple Inc.", "Apple Internal Keyboard"));
    }
}
