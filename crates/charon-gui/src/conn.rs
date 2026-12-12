//! An endpoint's address as a person fills it in: a connection type and that type's two fields, in place of
//! `udpin:0.0.0.0:14551` typed by hand.

/// One connection type: its name in the list, the address kind it writes, and its two fields with their hints.
pub struct Kind {
    pub name: &'static str,
    pub scheme: &'static str,
    pub fields: [&'static str; 2],
    pub hints: [&'static str; 2],
}

const SERIAL: &str = if cfg!(windows) { "COM5" } else { "/dev/ttyUSB0" };

pub const KINDS: [Kind; 5] = [
    Kind {
        name: "UDP, listen",
        scheme: "udpin",
        fields: ["Port", "Listen on"],
        hints: ["14551", "0.0.0.0, every address"],
    },
    Kind { name: "UDP, send to", scheme: "udpout", fields: ["Host", "Port"], hints: ["127.0.0.1", "14550"] },
    Kind {
        name: "TCP server",
        scheme: "tcpin",
        fields: ["Port", "Listen on"],
        hints: ["5760", "0.0.0.0, every address"],
    },
    Kind { name: "TCP client", scheme: "tcp", fields: ["Host", "Port"], hints: ["192.168.1.5", "5760"] },
    Kind { name: "Serial port", scheme: "serial", fields: ["Port", "Baud"], hints: [SERIAL, "57600"] },
];

/// The address the fields stand for, once the ones that have no default are filled in. Whether it is a good
/// address is the service's to say.
pub fn address(kind: usize, a: &str, b: &str) -> Option<String> {
    let (a, b) = (a.trim(), b.trim());
    let k = KINDS.get(kind)?;
    let or = |text: &str, default: &str| (if text.is_empty() { default } else { text }).to_string();
    // an IPv6 address goes in brackets
    let host = |h: &str| if h.contains(':') && !h.starts_with('[') { format!("[{h}]") } else { h.to_string() };
    match k.scheme {
        "udpin" | "tcpin" if !a.is_empty() => Some(format!("{}:{}:{a}", k.scheme, host(&or(b, "0.0.0.0")))),
        "udpout" | "tcp" if !a.is_empty() && !b.is_empty() => Some(format!("{}:{}:{b}", k.scheme, host(a))),
        "serial" if !a.is_empty() => Some(format!("serial:{a}:{}", or(b, "57600"))),
        _ => None,
    }
}

/// The type and fields of an address (one that was heard, say). Anything unknown lands in the first type's
/// first field, for the person to sort out.
pub fn split(link: &str) -> (usize, String, String) {
    let link = link.trim();
    let Some((scheme, rest)) = link.split_once(':') else { return (0, link.to_string(), String::new()) };
    let scheme = if scheme == "udp" { "udpin" } else { scheme };
    let Some(kind) = KINDS.iter().position(|k| k.scheme == scheme) else {
        return (0, link.to_string(), String::new());
    };
    let (first, last) = rest.rsplit_once(':').unwrap_or((rest, ""));
    let bare = first.trim_start_matches('[').trim_end_matches(']').to_string();
    match scheme {
        // port first; the address only when it isn't "every address"
        "udpin" | "tcpin" => (kind, last.to_string(), if bare == "0.0.0.0" { String::new() } else { bare }),
        "serial" if last.parse::<u32>().is_ok() => (kind, first.to_string(), last.to_string()),
        "serial" => (kind, rest.to_string(), String::new()),
        _ => (kind, bare, last.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use charon::addr::Addr;

    #[test]
    fn every_type_writes_an_address_the_router_reads() {
        for (kind, a, b, want) in [
            (0, "14551", "", "udpin:0.0.0.0:14551"),
            (0, " 14551 ", "127.0.0.1", "udpin:127.0.0.1:14551"),
            (1, "127.0.0.1", "14550", "udpout:127.0.0.1:14550"),
            (1, "::1", "14550", "udpout:[::1]:14550"),
            (2, "5760", "", "tcpin:0.0.0.0:5760"),
            (3, "192.168.1.5", "5760", "tcp:192.168.1.5:5760"),
            (4, "COM5", "", "serial:COM5:57600"),
            (4, "/dev/ttyUSB0", "921600", "serial:/dev/ttyUSB0:921600"),
        ] {
            let got = address(kind, a, b).unwrap();
            assert_eq!(got, want);
            got.parse::<Addr>().unwrap_or_else(|e| panic!("{got}: {e}"));
            // and back into the same fields, defaults left empty
            let (k, x, y) = split(&got);
            assert_eq!(address(k, &x, &y).unwrap(), want);
        }
    }

    #[test]
    fn fields_with_no_default_must_be_filled() {
        assert_eq!(address(0, "", "127.0.0.1"), None);
        assert_eq!(address(1, "127.0.0.1", ""), None);
        assert_eq!(address(1, "", "14550"), None);
        assert_eq!(address(3, "host", " "), None);
        assert_eq!(address(4, "", "57600"), None);
        assert_eq!(address(9, "a", "b"), None);
    }

    #[test]
    fn heard_addresses_fill_the_fields() {
        assert_eq!(split("udpin:0.0.0.0:14551"), (0, "14551".into(), String::new()));
        assert_eq!(split("udp:10.0.0.2:14550"), (0, "14550".into(), "10.0.0.2".into()));
        assert_eq!(split("serial:COM7:57600"), (4, "COM7".into(), "57600".into()));
        assert_eq!(split("serial:COM7"), (4, "COM7".into(), String::new()));
        assert_eq!(split("tcp:[::1]:5760"), (3, "::1".into(), "5760".into()));
        assert_eq!(split("what is this"), (0, "what is this".into(), String::new()));
    }
}
