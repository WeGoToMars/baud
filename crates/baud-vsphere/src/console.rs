//! Consoles: a WebMKS ticket, and the certificate its host may present.

use baud_core::{ConsoleEndpoint, Consoles, Error, ObjectRef, Result, Trust};
use secrecy::SecretString;
use url::Url;

use crate::{VsphereProvider, convert, vim, vm_moref};

#[async_trait::async_trait]
impl Consoles for VsphereProvider {
    /// `AcquireTicket("webmks")`. The console is served by the ESXi host running the VM, which
    /// the desktop must be able to reach on its port (443), and is pinned to the certificate
    /// thumbprint the ticket names (see `console_tls`); on standalone ESXi it is the endpoint we
    /// connected to. The ticket is single-use and short-lived.
    async fn open(&self, vm: &ObjectRef) -> Result<ConsoleEndpoint> {
        let m = vm_moref(vm)?;
        let resp = self
            .inner
            .client
            .call(&vim::acquire_ticket(&m, "webmks"), "console ticket")
            .await?;
        let t = convert::mks_ticket(&resp)
            .ok_or_else(|| Error::Protocol("unreadable console ticket".into()))?;
        let endpoint_host = self.inner.endpoint.host_str().unwrap_or_default();
        let url = convert::webmks_url(&t, &self.inner.endpoint, self.inner.platform.vcenter)
            .ok_or_else(|| Error::Protocol("console ticket names an unusable host".into()))?;
        let host = Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        let tls = console_tls(&t, &host, endpoint_host, &self.inner.trust);
        Ok(ConsoleEndpoint::VmwareMks {
            url: SecretString::from(url),
            tls,
        })
    }
}

/// Which certificate the console host may present. vCenter runs the VM's console on the ESXi
/// host, whose (usually self-signed) certificate differs from vCenter's; the ticket names its
/// SHA-256 thumbprint, and since the ticket came over the trusted API connection, pinning that
/// thumbprint trusts no more than the connection does. Without one (servers before vSphere 6.7
/// send only the SHA-1 `sslThumbprint`; standalone ESXi 8.0.3 sends no list) the console gets
/// the connection's own trust when it is on the host we connected to, and what the OS trusts
/// otherwise.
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
    match sha256 {
        Some(fp) => Trust::PinSha256(fp),
        None => trust.for_host(console_host, endpoint_host),
    }
}

#[cfg(test)]
mod tests {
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
        }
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
