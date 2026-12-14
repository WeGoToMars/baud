//! Consoles: a WebMKS ticket, and the certificate its host may present.

use baud_core::{ConsoleEndpoint, Consoles, Error, ObjectRef, Result, Trust};
use secrecy::SecretString;
use url::Url;

use crate::client::{Client, Login};
use crate::convert::{self, ServiceContent, ctx};
use crate::vim::{self, MoRef, ObjSpec, PropSpec};
use crate::{VsphereProvider, first_prop, vm_moref, xml};

#[async_trait::async_trait]
impl Consoles for VsphereProvider {
    /// `AcquireTicket("webmks")`. The console is served by the ESXi host running the VM, which
    /// the desktop must be able to reach on its port (443), and is pinned to the certificate
    /// thumbprint the ticket names (see `console_tls`); on standalone ESXi it is the endpoint we
    /// connected to. The ticket is single-use and short-lived.
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint> {
        let i = &self.inner;
        let t = webmks_ticket(&i.client, &vm_moref(vm)?).await?;
        endpoint(&t, &i.endpoint, i.platform.vcenter, &i.trust)
    }
}

/// Opens VM `moid`'s console with the one-time clone ticket of a `vmrc://` link for `host`, as
/// the ESXi Host Client and the vSphere Client hand out. It signs in with
/// `SessionManager.CloneSession`, reads the VM's name and takes a WebMKS ticket as
/// [`Consoles::open`] does. It always signs out afterwards, even when the caller stops waiting.
/// `tls` says how to trust `host`, and the console's server too when that is the same host. If
/// the server refuses the ticket because it was used or has expired, the error says to launch
/// the link again. So does a session that ends, because a clone ticket can't sign in twice.
pub async fn console_from_clone_ticket(
    host: &str,
    port: Option<u16>,
    ticket: &SecretString,
    tls: Trust,
    moid: &str,
) -> Result<(ConsoleEndpoint, String)> {
    let invalid = |message: &str| Error::Invalid {
        message: message.into(),
        ctx: ctx("console link"),
    };
    let port = port.map(|p| format!(":{p}")).unwrap_or_default();
    let at = Url::parse(&format!("https://{host}{port}/"))
        .map_err(|_| invalid("The link's server address isn't valid."))?;
    let client = Client::new(&at, &tls, Login::CloneTicket(ticket.clone()))?;
    let vm = MoRef::new("VirtualMachine", moid);
    // A task of its own: dropping this future doesn't skip the logout.
    let opened = tokio::spawn(async move {
        let opened = async {
            let sc = client.service_content().await;
            let sc = sc.map_err(|e| e.at_sign_in("vCenter or ESXi"))?;
            client.login().await?;
            let name = vm_name(&client, &sc, &vm).await?;
            let t = webmks_ticket(&client, &vm).await?;
            Ok((endpoint(&t, &at, sc.about.is_vcenter(), &tls)?, name))
        };
        let opened = opened.await;
        baud_net::warn_cleanup(client.logout().await, "logout");
        opened
    });
    match opened.await.unwrap_or(Err(Error::Cancelled)) {
        Err(Error::Auth(_)) => Err(invalid(baud_core::vmrc::ONCE)),
        opened => opened,
    }
}

async fn webmks_ticket(client: &Client, vm: &MoRef) -> Result<convert::MksTicket> {
    let ticket = vim::acquire_ticket(vm, "webmks");
    let resp = client.call(&ticket, "console ticket").await?;
    convert::mks_ticket(&resp).ok_or_else(|| Error::Protocol("unreadable console ticket".into()))
}

async fn vm_name(client: &Client, sc: &ServiceContent, vm: &MoRef) -> Result<String> {
    let props = PropSpec {
        kind: "VirtualMachine",
        paths: &["name"],
    };
    let spec = vim::filter_spec(&[props], &[ObjSpec::One(vm)]);
    let read = vim::retrieve_properties(&sc.property_collector, &spec, None);
    let resp = client.call(&read, "get vm").await?;
    let name = first_prop(&resp, "name")
        .flatten()
        .map(|n| xml::entity_name(&n.text));
    name.ok_or(Error::NotFound { ctx: ctx("get vm") })
}

/// The console a WebMKS ticket opens, taken on a connection to `api` that trusts it as `trust`.
fn endpoint(
    t: &convert::MksTicket,
    api: &Url,
    vcenter: bool,
    trust: &Trust,
) -> Result<ConsoleEndpoint> {
    let url = convert::webmks_url(t, api, vcenter)
        .ok_or_else(|| Error::Protocol("console ticket names an unusable host".into()))?;
    let host = Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let tls = console_tls(t, &host, api.host_str().unwrap_or_default(), trust);
    Ok(ConsoleEndpoint::VmwareMks {
        url: SecretString::from(url),
        tls,
    })
}

/// Chooses TLS verification for the console connection:
/// - Pin the ticket's SHA-256 thumbprint when present.
/// - On the same host as the API endpoint, reuse the connection's trust (e.g. standalone ESXi 8.0.3,
///   which omits SHA-256).
/// - On a different host without SHA-256 (e.g. vCenter 9.1, which sends only SHA-1 and re-signs
///   hosts with its own CA), pin the ticket's SHA-1 `sslThumbprint`.
/// - Otherwise fall back to the OS trust store.
fn console_tls(
    t: &convert::MksTicket,
    console_host: &str,
    endpoint_host: &str,
    trust: &Trust,
) -> Trust {
    let sha256 = t
        .cert_thumbprints
        .iter()
        .filter(|(alg, _)| {
            alg.eq_ignore_ascii_case("sha256") || alg.eq_ignore_ascii_case("sha-256")
        })
        .find_map(|(_, fp)| baud_net::normalize_fingerprint(fp));
    let bare = |h: &str| h.trim_matches(['[', ']']).to_ascii_lowercase();
    let sha1 = t.ssl_thumbprint.as_deref().filter(|fp| {
        let hex: Vec<char> = fp.chars().filter(|c| *c != ':').collect();
        hex.len() == 40 && hex.iter().all(char::is_ascii_hexdigit)
    });
    match (sha256, sha1) {
        (Some(fp), _) => Trust::PinSha256(fp),
        _ if bare(console_host) == bare(endpoint_host) => {
            trust.for_host(console_host, endpoint_host)
        }
        (None, Some(fp)) => Trust::PinSha1(fp.to_owned()),
        (None, None) => Trust::WebPki,
    }
}

#[cfg(test)]
mod tests {
    use secrecy::ExposeSecret;

    use super::*;
    use crate::convert::MksTicket;

    fn ticket(host: Option<&str>, thumbprints: &[(&str, &str)]) -> MksTicket {
        MksTicket {
            ticket: "t".into(),
            host: host.map(str::to_owned),
            port: None,
            url: None,
            cert_thumbprints: thumbprints
                .iter()
                .map(|(a, f)| ((*a).to_owned(), (*f).to_owned()))
                .collect(),
            ssl_thumbprint: None,
        }
    }

    const ESX_SHA1: &str = "8F:36:55:86:B5:6F:9C:68:D1:77:47:29:D7:A7:3A:D6:CC:35:D6:B9";

    /// vCenter 9.1's ticket: `host` by IP, `url` naming the host's own `localhost.localdomain`,
    /// and only a SHA-1 `sslThumbprint`.
    #[test]
    fn vcenter_91_ticket_goes_to_the_host_pinned_by_sha1() {
        let mut t = ticket(Some("172.18.3.78"), &[]);
        t.port = Some(443);
        t.url = Some("wss://localhost.localdomain:443/ticket/t".into());
        t.ssl_thumbprint = Some(ESX_SHA1.into());
        let vc: Url = "https://vc.lab/".parse().unwrap();
        let ep = endpoint(&t, &vc, true, &Trust::PinSha256("ab".repeat(32))).unwrap();
        let ConsoleEndpoint::VmwareMks { url, tls } = ep else {
            panic!("not a WebMKS console");
        };
        assert_eq!(url.expose_secret(), "wss://172.18.3.78/ticket/t");
        assert_eq!(tls, Trust::PinSha1(ESX_SHA1.into()));
        // Without `host`, the URL is all there is.
        t.host = None;
        let url = convert::webmks_url(&t, &vc, true).unwrap();
        assert_eq!(url, "wss://localhost.localdomain:443/ticket/t");
        // A malformed SHA-1 isn't pinned.
        t.ssl_thumbprint = Some("12:34".into());
        assert_eq!(
            console_tls(&t, "esx2.lab", "vc.lab", &Trust::WebPki),
            Trust::WebPki
        );
        // On the host we connected to, the connection's own trust wins over the SHA-1.
        t.ssl_thumbprint = Some(ESX_SHA1.into());
        let pin = Trust::PinSha256("cd".repeat(32));
        assert_eq!(console_tls(&t, "esx1.lab", "esx1.lab", &pin), pin);
    }

    const ESX_SHA256: &str = "01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF";

    #[test]
    fn console_trust_is_scoped_to_the_console_host() {
        let esx = ticket(None, &[("sha256", ESX_SHA256)]);
        let expected = Trust::PinSha256(ESX_SHA256.to_ascii_lowercase().replace(':', ""));
        let pin = Trust::PinSha256("ab".repeat(32));
        // The ticket's pin for its host, whatever vCenter's trust: never vCenter's pin.
        for vcenter in [&Trust::WebPki, &pin] {
            assert_eq!(console_tls(&esx, "esx1.lab", "vc.lab", vcenter), expected);
        }
        let sha1_only = ticket(None, &[("sha1", "AA:BB")]);
        // Standalone ESXi: the console is the host we pinned.
        assert_eq!(console_tls(&sha1_only, "ESX1.lab", "esx1.lab", &pin), pin);
        // Another host: never reuse vCenter's pin for it.
        assert_eq!(
            console_tls(&sha1_only, "esx2.lab", "vc.lab", &pin),
            Trust::WebPki
        );
        assert_eq!(
            console_tls(&sha1_only, "esx2.lab", "vc.lab", &Trust::WebPki),
            Trust::WebPki
        );
        // A malformed SHA-256 entry is ignored, not pinned.
        let bad = ticket(None, &[("sha256", "12:34")]);
        assert_eq!(
            console_tls(&bad, "esx2.lab", "vc.lab", &Trust::WebPki),
            Trust::WebPki
        );
        assert_eq!(console_tls(&bad, "[fd00::5]", "fd00::5", &pin), pin);
    }
}
