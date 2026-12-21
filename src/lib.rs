//! Battery levels of wireless devices on the Windows taskbar.
//!
//! The shared core: the device model/HID layer and Win32 platform services.
#![cfg(windows)]

pub mod device;
pub mod platform;

pub use device::DeviceStatus;
pub use platform::logging;
