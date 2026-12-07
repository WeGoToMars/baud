//! `vmrc://` links, read the way VMRC (VMware Remote Console) reads them. Cloud Director's
//! "Launch VM Remote Console" and the ESXi Host Client's "Launch remote console" hand these links
//! to the app that handles the scheme. A link can hold a console ticket, which is a credential:
//! never log, show or store one.

use secrecy::{ExposeSecret, SecretString};

/// What a used or expired link says: its ticket can't be used again.
pub const ONCE: &str = "This link works once. Launch it again from the portal.";

/// What a `vmrc://` link asks for. `host` and `port` are the link's own: the host in lower case,
/// an IPv6 address in brackets (as `Url::host_str` gives it), the port only when the link names
/// one. `sha1` is the server certificate's SHA-1 thumbprint the link gives, as uppercase
/// colon-separated hex.
#[derive(Clone, Debug)]
pub enum Link {
    /// A ready console URL (Cloud Director's portal, or any tool).
    Websocket {
        url: SecretString,
        host: String,
        port: Option<u16>,
        sha1: Option<String>,
    },
    /// A vSphere clone ticket for `host` and the VM to open (ESXi Host Client, vSphere Client).
    Clone {
        host: String,
        port: Option<u16>,
        ticket: SecretString,
        sha1: Option<String>,
        moid: String,
    },
    /// `vmrc://user@host`: a host to add, nothing to open. `user` is empty when the link names
    /// none (`vmrc://host`, or a `user:password` VMware Remote Console drops).
    User {
        user: String,
        host: String,
        port: Option<u16>,
    },
}

/// Why a link can't be opened, in words for people.
#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    /// A link VMware Remote Console opens but baud can't.
    #[error("{0}")]
    Unsupported(String),
    /// Not a link VMware Remote Console would open either.
    #[error("{0}")]
    Malformed(String),
}

/// Reads a `vmrc://` link. The scheme must be exactly `vmrc://` and the host is required. The
/// user part is `clone:<ticket>`, `mks:<ticket>` or a user name; any other `user:password` is
/// dropped, as VMware Remote Console drops it. Only the query keys `moid`, `path`, `mksticket`,
/// `websocket` and `thumbprint` count. A repeated key overwrites the earlier one, and other keys
/// are ignored. The host, the user part and each value are percent-decoded, and `+` stays `+`.
/// The link is malformed if a thumbprint isn't valid, if its two thumbprints differ
/// (`thumbprint=` and a clone ticket's `tp-`), or if the user name has a `:` in it.
pub fn parse(link: &str) -> Result<Link, LinkError> {
    let unsupported = |why: &str| LinkError::Unsupported(why.into());
    let malformed = |why: &str| LinkError::Malformed(why.into());
    let rest =
        (link.strip_prefix("vmrc://")).ok_or_else(|| malformed("This isn't a vmrc:// link."))?;
    if matches!(rest, "settings" | "settings/") {
        return Err(unsupported(
            "This link opens VMware Remote Console's settings, which baud doesn't have.",
        ));
    }
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let (userinfo, host) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let (host, port) = host_port(&decode(host)?)?;

    let (mut moid, mut path, mut mksticket, mut websocket, mut thumbprint) = Default::default();
    let query = rest.split_once('?').map_or("", |(_, q)| q);
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let slot: &mut String = match key {
            "moid" => &mut moid,
            "path" => &mut path,
            "mksticket" => &mut mksticket,
            "websocket" => &mut websocket,
            "thumbprint" => &mut thumbprint,
            _ => continue,
        };
        *slot = decode(value)?;
    }

    if !websocket.is_empty() {
        if !websocket.starts_with("wss://") {
            return Err(malformed("The link doesn't hold a secure console address."));
        }
        let url = SecretString::from(websocket);
        let sha1 = sha1(&thumbprint)?;
        return Ok(Link::Websocket {
            url,
            host,
            port,
            sha1,
        });
    }
    let (mut user, mut ticket, mut mks) = (String::new(), None, !mksticket.is_empty());
    match userinfo.map(|u| u.split_once(':').ok_or(u)) {
        Some(Err(name)) => user = decode(name)?,
        Some(Ok(("clone", t))) => ticket = Some(SecretString::from(decode(t)?)),
        Some(Ok(("mks", _))) => mks = true,
        // VMware Remote Console drops any other user and password.
        _ => {}
    }
    // A `:` only an escape hid: what follows it could be a password or a ticket.
    if user.contains(':') {
        return Err(malformed("The link's user name isn't valid."));
    }
    if mks {
        return Err(unsupported(
            "baud can't open this kind of link. Only VMware Remote Console can.",
        ));
    }
    if moid.is_empty() && !path.is_empty() {
        return Err(unsupported("baud can't open a VM named by its file path."));
    }
    let Some(ticket) = ticket else {
        return Ok(Link::User { user, host, port });
    };
    if moid.is_empty() {
        return Err(unsupported("This link doesn't say which VM to open."));
    }
    // `cst-…--tp-8A-82-…--`: the ticket names the host's certificate.
    let tp = (ticket.expose_secret().split("--")).find_map(|part| part.strip_prefix("tp-"));
    let sha1 = match (sha1(&thumbprint)?, sha1(tp.unwrap_or_default())?) {
        (Some(a), Some(b)) if a != b => {
            return Err(malformed("The link's certificate thumbprints don't match."));
        }
        (a, b) => a.or(b),
    };
    Ok(Link::Clone {
        host,
        port,
        ticket,
        sha1,
        moid,
    })
}

/// `host`, `host:port` or `[v6]:port`; more than one colon needs the brackets.
fn host_port(s: &str) -> Result<(String, Option<u16>), LinkError> {
    let (host, port) = match s.rfind(':') {
        Some(i) if !s[i..].contains(']') => (&s[..i], &s[i + 1..]),
        _ => (s, ""),
    };
    if host.is_empty() {
        return Err(LinkError::Malformed(
            "The link doesn't name a server.".into(),
        ));
    }
    let bracketed = host.starts_with('[') && host.ends_with(']');
    let bad = |c: char| c.is_whitespace() || c.is_control() || "/?#@\\".contains(c);
    let port = match port {
        "" => Some(None),
        p => p.parse().ok().filter(|&p| p != 0).map(Some),
    };
    match port {
        Some(port) if !host.contains(bad) && (bracketed || !host.contains(':')) => {
            Ok((host.to_ascii_lowercase(), port))
        }
        _ => Err(LinkError::Malformed(
            "The link's server address isn't valid.".into(),
        )),
    }
}

/// Plain percent-decoding: never form decoding, so `+` stays `+`.
fn decode(s: &str) -> Result<String, LinkError> {
    let text = percent_encoding::percent_decode_str(s).decode_utf8();
    let text = text.map_err(|_| LinkError::Malformed("The link isn't valid text.".into()));
    Ok(text?.into_owned())
}

/// `5b:a4:…`, `5B-A4-…` or `5ba4…` as `5B:A4:…`; `None` when empty, malformed unless it is 20
/// bytes of hex.
fn sha1(s: &str) -> Result<Option<String>, LinkError> {
    if s.is_empty() {
        return Ok(None);
    }
    let hex: String = s.chars().filter(|c| !matches!(c, ':' | '-')).collect();
    if hex.len() != 40 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let why = "The link's certificate thumbprint isn't valid.";
        return Err(LinkError::Malformed(why.into()));
    }
    let pairs: Vec<&str> = (0..40).step_by(2).map(|i| &hex[i..i + 2]).collect();
    Ok(Some(pairs.join(":").to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cloud Director 10.6's portal, tickets and host replaced: the host carries its port
    /// percent-encoded, and `websocket=` is encoded only in part. A `+` in it stays a `+`.
    #[test]
    fn a_cloud_director_link_is_a_ready_console() {
        let tp = "5B%3AA4%3A00%3A11%3A22%3A33%3A44%3A55%3A66%3A77%3A88%3A99%3AAA%3ABB%3ACC%3ADD%3AEE%3AFF%3A12%3A69";
        let link = format!(
            "vmrc://vcd.example.com%3A443/?thumbprint={tp}&path=\
             &websocket=wss://vcd.example.com%3A443/443;%2Fcst-0f1e+2d3c--{tp}--"
        );
        let Ok(Link::Websocket {
            url,
            host,
            port,
            sha1,
        }) = parse(&link)
        else {
            panic!("not a console: {:?}", parse(&link));
        };
        let sha1 = sha1.unwrap();
        assert_eq!(
            sha1,
            "5B:A4:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:12:69"
        );
        let want = format!("wss://vcd.example.com:443/443;/cst-0f1e+2d3c--{sha1}--");
        assert_eq!(url.expose_secret(), want);
        assert_eq!((host.as_str(), port), ("vcd.example.com", Some(443)));
    }

    /// The ESXi 8.0.3 Host Client's link, ticket replaced: no port, and the ticket names the
    /// host's certificate (`tp-…`). Neither shows in `Debug`.
    #[test]
    fn an_esxi_link_is_a_clone_ticket_for_a_vm() {
        let ticket = "cst-52f04673-0000-1111-2222-333344445555--tp-8A-82-A7-00-11-22-33-44-55-66-77-88-99-AA-BB-CC-DD-01-7B-EA--";
        let link = parse(&format!("vmrc://clone:{ticket}@127.0.0.1/?moid=1&moid=67")).unwrap();
        let shown = format!("{link:?}");
        assert!(!shown.contains("cst-") && !shown.contains("tp-"), "{shown}");
        let Link::Clone {
            host,
            port,
            ticket: t,
            sha1,
            moid,
        } = link
        else {
            panic!("not a clone ticket: {shown}");
        };
        assert_eq!(t.expose_secret(), ticket);
        assert_eq!(
            (host.as_str(), port, moid.as_str()),
            ("127.0.0.1", None, "67")
        );
        let want = "8A:82:A7:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:01:7B:EA";
        assert_eq!(sha1.as_deref(), Some(want));
        // The same thumbprint in the query, written another way, agrees with it.
        let tp = want.to_ascii_lowercase();
        let agreed = parse(&format!(
            "vmrc://clone:{ticket}@127.0.0.1/?moid=67&thumbprint={tp}"
        ));
        assert!(matches!(agreed, Ok(Link::Clone { sha1: Some(s), .. }) if s == want));
    }

    /// A user name is a host to add; any other `user:password` is dropped, as VMRC drops it.
    #[test]
    fn a_user_link_names_a_host_to_add() {
        for (link, want_user, want_host, want_port) in [
            ("vmrc://root@ESX.lab:8443", "root", "esx.lab", Some(8443)),
            ("vmrc://ad%5Cme@esx.lab/?moid=67", "ad\\me", "esx.lab", None),
            (
                "vmrc://root:secret@[fd00::5]:443/",
                "",
                "[fd00::5]",
                Some(443),
            ),
            ("vmrc://[fd00::5]?httpproxy=p:3128", "", "[fd00::5]", None),
        ] {
            let Ok(Link::User { user, host, port }) = parse(link) else {
                panic!("{link}: {:?}", parse(link));
            };
            assert_eq!(
                (user.as_str(), host.as_str(), port),
                (want_user, want_host, want_port),
                "{link}"
            );
        }
    }

    /// Kinds of link VMRC opens that baud can't, and text that isn't a link VMRC would open.
    #[test]
    fn links_baud_cant_open_say_so() {
        for link in [
            "vmrc://mks:abc@esx.lab/?moid=67",
            "vmrc://esx.lab/?moid=67&mksticket=abc",
            "vmrc://root@esx.lab/?path=%5Bds1%5D%20vm/vm.vmx",
            "vmrc://clone:cst-1@esx.lab/",
            "vmrc://settings",
        ] {
            assert!(
                matches!(parse(link), Err(LinkError::Unsupported(_))),
                "{link}"
            );
        }
        for link in [
            "https://esx.lab/",
            "VMRC://esx.lab/",
            "vmrc:///?moid=67",
            "vmrc://clone:cst-1@/?moid=67",
            "vmrc://esx.lab:0/",
            "vmrc://esx.lab:65536/",
            "vmrc://fd00::5/",
            "vmrc://esx%2Flab/",
            "vmrc://esx%FF.lab/",
            "vmrc://vcd.lab/?websocket=https://vcd.lab/443;cst-1",
            // A thumbprint that isn't one, or two that differ, pins nothing.
            "vmrc://vcd.lab/?thumbprint=12:34&websocket=wss://vcd.lab/443;cst-1",
            "vmrc://clone:cst-1--tp-12-34--@esx.lab/?moid=67",
            "vmrc://clone:cst-1@esx.lab/?moid=67&thumbprint=zz",
            "vmrc://clone:cst-1--tp-0000000000000000000000000000000000000000--@esx.lab/?moid=67\
             &thumbprint=1111111111111111111111111111111111111111",
            // An escaped `:`: no user name, and nothing after it shown as one.
            "vmrc://root%3Asecret@esx.lab/",
            "vmrc://clone%3Acst-1@esx.lab/?moid=67",
        ] {
            let Err(LinkError::Malformed(why)) = parse(link) else {
                panic!("{link}: {:?}", parse(link));
            };
            assert!(!why.contains("secret") && !why.contains("cst-"), "{why}");
        }
    }
}
