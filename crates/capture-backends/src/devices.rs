// SPDX-License-Identifier: GPL-3.0-only
//! The USB serial ports the system lists, as the devices a setting can name.
//! Reading the port table opens no port.

use std::io;

use focusforge_capture::{CaptureError, ErrorKind};

use crate::{DeviceList, FoundDevice, OpenError};

/// A USB serial port as the system's port table describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsbPort {
    pub name: String,
    pub vid: u16,
    pub pid: u16,
    pub product: Option<String>,
    pub manufacturer: Option<String>,
}

impl UsbPort {
    /// `vid:pid` in lowercase hex, then the product and manufacturer the
    /// system gave.
    fn detail(&self) -> String {
        let ids = format!("{:04x}:{:04x}", self.vid, self.pid);
        [Some(ids), self.product.clone(), self.manufacturer.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

pub(crate) fn usb_ports() -> Result<Vec<UsbPort>, CaptureError> {
    let ports = serialport::available_ports().map_err(|e| {
        CaptureError::new(
            ErrorKind::NotConnected,
            format!("cannot list the serial ports: {e}"),
        )
    })?;
    Ok(usb_of(ports))
}

fn usb_of(ports: Vec<serialport::SerialPortInfo>) -> Vec<UsbPort> {
    ports
        .into_iter()
        .filter_map(|p| match p.port_type {
            serialport::SerialPortType::UsbPort(usb) => Some(UsbPort {
                name: p.port_name,
                vid: usb.vid,
                pid: usb.pid,
                product: usb.product,
                manufacturer: usb.manufacturer,
            }),
            _ => None,
        })
        .collect()
}

/// A failed write to a serial rail's controller.
pub(crate) fn link_error(error: io::Error) -> CaptureError {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => CaptureError::new(
            ErrorKind::Timeout,
            format!("the controller link did not take the command in time: {error}"),
        ),
        _ => lost_link(&error.to_string()),
    }
}

/// A serial rail's controller that is gone.
pub(crate) fn lost_link(detail: &str) -> CaptureError {
    CaptureError::new(
        ErrorKind::NotConnected,
        format!("the controller link was lost: {detail}"),
    )
}

/// The text a refusal carries, without its setting key or error kind.
pub(crate) fn reason(error: &OpenError) -> String {
    match error {
        OpenError::Settings { detail, .. } => detail.clone(),
        OpenError::Device(e) => e.detail.clone(),
        other => other.to_string(),
    }
}

/// Every port of `ports`. With a `pick`, the port it chooses is marked
/// automatic, or the reason it chooses none is stated; without one, nothing
/// is marked and no reason is given.
#[allow(clippy::type_complexity)] // one use of the picker signature, spelled where it is read
pub(crate) fn usb_listing(
    ports: &[UsbPort],
    pick: Option<fn(&[UsbPort]) -> Result<String, OpenError>>,
) -> DeviceList {
    let (chosen, why) = match pick.map(|pick| pick(ports)) {
        None => (None, None),
        Some(Ok(name)) => (Some(name), None),
        Some(Err(error)) => (None, Some(reason(&error))),
    };
    DeviceList {
        devices: ports
            .iter()
            .map(|p| FoundDevice {
                value: p.name.clone(),
                detail: p.detail(),
                automatic: chosen.as_deref() == Some(p.name.as_str()),
            })
            .collect(),
        reason: why,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(
        name: &str,
        (vid, pid): (u16, u16),
        product: Option<&str>,
        manufacturer: Option<&str>,
    ) -> UsbPort {
        UsbPort {
            name: name.to_string(),
            vid,
            pid,
            product: product.map(str::to_string),
            manufacturer: manufacturer.map(str::to_string),
        }
    }

    fn ft232r(name: &str) -> UsbPort {
        port(
            name,
            (0x0403, 0x6001),
            Some("FT232R USB UART"),
            Some("FTDI"),
        )
    }

    fn ch340(name: &str) -> UsbPort {
        port(name, (0x1a86, 0x7523), Some("USB Serial"), None)
    }

    fn marked(list: &DeviceList) -> Vec<&str> {
        list.devices
            .iter()
            .filter(|d| d.automatic)
            .map(|d| d.value.as_str())
            .collect()
    }

    fn values(list: &DeviceList) -> Vec<&str> {
        list.devices.iter().map(|d| d.value.as_str()).collect()
    }

    #[test]
    fn a_usb_port_shows_its_ids_in_lowercase_hex_then_the_strings_it_has() {
        let all = port(
            "/dev/ttyUSB0",
            (0x0403, 0x6001),
            Some("FT232R USB UART"),
            Some("FTDI"),
        );
        let product = port("/dev/ttyUSB1", (0x1a86, 0x7523), Some("USB Serial"), None);
        let maker = port("COM4", (0x2341, 0x0043), None, Some("Arduino LLC"));
        let bare = port("COM5", (0x0A0B, 0x00FF), None, None);
        let list = usb_listing(&[all, product, maker, bare], None);
        let details: Vec<_> = list.devices.iter().map(|d| d.detail.as_str()).collect();
        assert_eq!(
            details,
            [
                "0403:6001 · FT232R USB UART · FTDI",
                "1a86:7523 · USB Serial",
                "2341:0043 · Arduino LLC",
                "0a0b:00ff",
            ]
        );
    }

    #[test]
    fn only_the_usb_ports_of_the_systems_table_are_kept() {
        let usb = |vid, pid| {
            serialport::SerialPortType::UsbPort(serialport::UsbPortInfo {
                vid,
                pid,
                serial_number: Some("A1".to_string()),
                manufacturer: Some("FTDI".to_string()),
                product: None,
            })
        };
        let info = |name: &str, port_type| serialport::SerialPortInfo {
            port_name: name.to_string(),
            port_type,
        };
        let kept = usb_of(vec![
            info("/dev/ttyS0", serialport::SerialPortType::PciPort),
            info("/dev/rfcomm0", serialport::SerialPortType::BluetoothPort),
            info("/dev/ttyUSB0", usb(0x0403, 0x6001)),
            info("/dev/ttyX", serialport::SerialPortType::Unknown),
        ]);
        assert_eq!(
            kept,
            [UsbPort {
                name: "/dev/ttyUSB0".to_string(),
                vid: 0x0403,
                pid: 0x6001,
                product: None,
                manufacturer: Some("FTDI".to_string()),
            }]
        );
        assert!(usb_of(Vec::new()).is_empty());
    }

    #[test]
    fn with_no_pick_every_port_is_listed_and_none_is_marked_or_explained() {
        for ports in [
            vec![],
            vec![ft232r("/dev/ttyUSB0")],
            vec![ft232r("/dev/ttyUSB0"), ft232r("/dev/ttyUSB1")],
            vec![ch340("/dev/ttyUSB0"), ft232r("/dev/ttyUSB1")],
        ] {
            let list = usb_listing(&ports, None);
            let names: Vec<_> = ports.iter().map(|p| p.name.as_str()).collect();
            assert_eq!(values(&list), names);
            assert!(marked(&list).is_empty());
            assert_eq!(list.reason, None);
        }
    }

    #[cfg(feature = "wemacro")]
    mod picked_like_the_wemacro_rail {
        use super::*;
        use crate::OpenError;
        use crate::wemacro::pick_port;

        fn listed(ports: &[UsbPort]) -> DeviceList {
            usb_listing(ports, Some(pick_port))
        }

        /// The mark and the reason `pick_port` itself gives over `ports`.
        fn agrees_with_pick_port(ports: &[UsbPort]) {
            let list = listed(ports);
            assert_eq!(list.devices.len(), ports.len());
            match pick_port(ports) {
                Ok(name) => {
                    assert_eq!(marked(&list), [name.as_str()]);
                    assert_eq!(list.reason, None);
                }
                Err(OpenError::Settings { detail, .. }) => {
                    assert!(marked(&list).is_empty());
                    assert_eq!(list.reason, Some(detail));
                }
                Err(OpenError::Device(e)) => {
                    assert!(marked(&list).is_empty());
                    assert_eq!(list.reason, Some(e.detail));
                }
                Err(other) => panic!("{other}"),
            }
        }

        #[test]
        fn one_ft232r_is_the_automatic_choice() {
            let list = listed(&[ft232r("/dev/ttyUSB0")]);
            assert_eq!(marked(&list), ["/dev/ttyUSB0"]);
            assert_eq!(list.reason, None);
        }

        #[test]
        fn no_port_at_all_gives_pick_ports_no_controller_reason() {
            let list = listed(&[]);
            assert!(list.devices.is_empty());
            let reason = list.reason.as_deref().expect("a reason");
            assert!(
                reason.starts_with("no WeMacro controller found on USB; "),
                "{reason}"
            );
        }

        #[test]
        fn two_ft232r_mark_neither_and_name_both_in_the_reason() {
            let list = listed(&[ft232r("/dev/ttyUSB0"), ft232r("/dev/ttyUSB1")]);
            assert!(marked(&list).is_empty());
            let reason = list.reason.as_deref().expect("a reason");
            assert!(
                reason.starts_with("several controllers found ("),
                "{reason}"
            );
            assert!(
                reason.contains("/dev/ttyUSB0") && reason.contains("/dev/ttyUSB1"),
                "{reason}"
            );
        }

        #[test]
        fn a_ch340_is_listed_but_never_marked() {
            let list = listed(&[ch340("/dev/ttyUSB0")]);
            assert_eq!(values(&list), ["/dev/ttyUSB0"]);
            assert!(marked(&list).is_empty());
            assert!(
                list.reason
                    .as_deref()
                    .is_some_and(|r| r.starts_with("no WeMacro controller found on USB")),
                "{:?}",
                list.reason
            );
            let list = listed(&[ch340("/dev/ttyUSB0"), ft232r("/dev/ttyUSB1")]);
            assert_eq!(values(&list), ["/dev/ttyUSB0", "/dev/ttyUSB1"]);
            assert_eq!(marked(&list), ["/dev/ttyUSB1"]);
        }

        #[test]
        fn a_port_without_strings_is_still_the_automatic_choice() {
            let bare = port("COM3", (0x0403, 0x6001), None, None);
            let list = listed(&[bare]);
            assert_eq!(marked(&list), ["COM3"]);
            assert_eq!(list.devices[0].detail, "0403:6001");
        }

        #[test]
        fn mark_and_reason_follow_pick_port_over_every_set() {
            for ports in [
                vec![],
                vec![ft232r("a")],
                vec![ft232r("a"), ft232r("b")],
                vec![ft232r("a"), ft232r("b"), ft232r("c")],
                vec![ch340("a")],
                vec![ch340("a"), ft232r("b")],
                vec![ch340("a"), ch340("b")],
                vec![port("a", (0x0403, 0x6001), None, None), ch340("b")],
            ] {
                agrees_with_pick_port(&ports);
            }
        }
    }
}
