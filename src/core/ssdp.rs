//! The SSDP `NOTIFY` a Bambu printer broadcasts on the LAN.
//!
//! The printer announces itself every few seconds to UDP port 2021 (observed
//! from source port 1900 on the A1 mini), which is how Bambu Studio lists
//! printers without knowing their address. The datagram is HTTP-like text; see
//! `tests/fixtures/ssdp-notify-n1.txt`. Its `USN` is the serial and its
//! `Location` is the bare IP, so a profile whose DHCP lease moved can be found
//! again by serial.
//!
//! Nothing in it is authenticated: anyone on the LAN can claim any serial. An
//! announcement is a hint about where to look, and the access code still gates
//! every real connection.

use super::model::Model;

/// `NT` for a Bambu printer: `urn:bambulab-com:device:3dprinter:1`.
const NT_PREFIX: &str = "urn:bambulab-com:device:3dprinter";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    /// `Location`; the printer sends the bare IP, not a URL.
    pub ip: String,
    /// `USN`.
    pub serial: String,
    /// `DevModel.bambu.com`, e.g. `N1`.
    pub model_code: Option<String>,
    pub name: Option<String>,
    /// `DevConnect.bambu.com`: `lan` or `cloud`.
    pub connect: Option<String>,
    /// `DevBind.bambu.com`: `free` or `occupied`.
    pub bind: Option<String>,
    pub firmware: Option<String>,
    /// `DevSignal.bambu.com`, in dBm.
    pub signal_dbm: Option<i32>,
}

impl Announcement {
    pub fn model(&self) -> Option<Model> {
        self.model_code.as_deref().map(Model::from_device_code)
    }
}

/// `None` for anything that is not a Bambu printer's `NOTIFY`, or one missing
/// the address or serial.
pub fn parse_notify(datagram: &[u8]) -> Option<Announcement> {
    let text = std::str::from_utf8(datagram).ok()?;
    // Lines end in CRLF except, on the A1 mini, the USN line (bare LF).
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let (start, headers) = lines.split_first()?;
    if !start.trim().eq_ignore_ascii_case("NOTIFY * HTTP/1.1") {
        return None;
    }
    let header = |name: &str| -> Option<String> {
        headers
            .iter()
            .filter_map(|l| l.split_once(':'))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let nt = header("NT")?;
    if !nt.to_ascii_lowercase().starts_with(NT_PREFIX) {
        return None;
    }
    Some(Announcement {
        ip: header("Location")?,
        serial: header("USN")?,
        model_code: header("DevModel.bambu.com"),
        name: header("DevName.bambu.com"),
        connect: header("DevConnect.bambu.com"),
        bind: header("DevBind.bambu.com"),
        firmware: header("DevVersion.bambu.com"),
        signal_dbm: header("DevSignal.bambu.com").and_then(|s| s.parse().ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/ssdp-notify-n1.txt");

    #[test]
    fn the_captured_a1_mini_announcement_parses() {
        let a = parse_notify(FIXTURE).unwrap();
        assert_eq!(a.ip, "192.0.2.10");
        assert_eq!(a.serial, "030ABC000000000");
        assert_eq!(a.model_code.as_deref(), Some("N1"));
        assert_eq!(a.model(), Some(Model::A1Mini));
        assert_eq!(a.name.as_deref(), Some("3DP-030-000"));
        assert_eq!(a.connect.as_deref(), Some("lan"));
        assert_eq!(a.bind.as_deref(), Some("free"));
        assert_eq!(a.firmware.as_deref(), Some("01.07.02.00"));
        assert_eq!(a.signal_dbm, Some(-50));
    }

    #[test]
    fn header_names_are_case_insensitive() {
        let a = parse_notify(
            b"notify * http/1.1\r\nlocation: 192.0.2.1\r\nnt: URN:BAMBULAB-COM:DEVICE:3DPRINTER:1\r\nusn: X\r\n\r\n",
        )
        .unwrap();
        assert_eq!((a.ip.as_str(), a.serial.as_str()), ("192.0.2.1", "X"));
        assert_eq!(a.model(), None);
    }

    #[test]
    fn other_ssdp_traffic_is_ignored() {
        // A router's own announcement on the same multicast group.
        assert_eq!(
            parse_notify(
                b"NOTIFY * HTTP/1.1\r\nLocation: http://192.0.2.1:5000/desc.xml\r\nNT: upnp:rootdevice\r\nUSN: uuid:1\r\n\r\n"
            ),
            None
        );
        assert_eq!(
            parse_notify(b"M-SEARCH * HTTP/1.1\r\nNT: urn:bambulab-com:device:3dprinter:1\r\n"),
            None
        );
        assert_eq!(parse_notify(&[0xff, 0xfe]), None);
    }

    #[test]
    fn an_announcement_without_address_or_serial_is_dropped() {
        let nt = "NT: urn:bambulab-com:device:3dprinter:1\r\n";
        let no_ip = format!("NOTIFY * HTTP/1.1\r\n{nt}USN: X\r\n\r\n");
        let no_serial = format!("NOTIFY * HTTP/1.1\r\n{nt}Location: 192.0.2.1\r\nUSN: \r\n\r\n");
        assert_eq!(parse_notify(no_ip.as_bytes()), None);
        assert_eq!(parse_notify(no_serial.as_bytes()), None);
    }
}
