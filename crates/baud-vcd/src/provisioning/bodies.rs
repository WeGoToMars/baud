//! The XML request bodies of uploads and new vApps.

use baud_image::xml::escape;
use serde_json::Value;

use super::list;
use crate::facet::{text, uint};

/// The `Media` that starts an ISO upload.
pub(crate) fn media_xml(name: &str, size: u64) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Media xmlns="http://www.vmware.com/vcloud/v1.5" name="{}" size="{size}" imageType="iso">
  <Description>Uploaded with baud</Description>
</Media>"#,
        escape(name)
    )
}

/// The `UploadVAppTemplateParams` that starts a template upload; VCD isn't sent a manifest.
pub(crate) fn upload_template_xml(name: &str, description: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<UploadVAppTemplateParams xmlns="http://www.vmware.com/vcloud/v1.5" name="{}" manifestRequired="false">
  <Description>{}</Description>
</UploadVAppTemplateParams>"#,
        escape(name),
        escape(description)
    )
}

/// One network adapter a template VM has: its index and model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Nic {
    pub index: u64,
    pub adapter: Option<String>,
}

/// The adapters in a (template) VM's `NetworkConnectionSection`, by index.
pub(crate) fn nics(vm: &Value) -> Vec<Nic> {
    let section = list(vm, "/section")
        .iter()
        .find(|s| text(s, "_type") == Some("NetworkConnectionSectionType"));
    let mut out: Vec<Nic> = section
        .map(|s| list(s, "/networkConnection"))
        .unwrap_or_default()
        .iter()
        .filter_map(|c| {
            Some(Nic {
                index: uint(c, "networkConnectionIndex")?,
                adapter: text(c, "networkAdapterType").map(str::to_owned),
            })
        })
        .collect();
    out.sort_by_key(|n| n.index);
    out
}

/// The vApp network bridged to the chosen org network, named after it.
fn network_config_xml(network: Option<&(String, String)>) -> String {
    let Some((name, href)) = network else {
        return String::new();
    };
    format!(
        r#"  <InstantiationParams>
    <NetworkConfigSection>
      <ovf:Info>The VM's network</ovf:Info>
      <NetworkConfig networkName="{}">
        <Configuration>
          <ParentNetwork href="{}"/>
          <FenceMode>bridged</FenceMode>
        </Configuration>
      </NetworkConfig>
    </NetworkConfigSection>
  </InstantiationParams>
"#,
        escape(name),
        escape(href)
    )
}

/// The first adapter on `network` with DHCP, the others on none (an appliance's extra NICs
/// would point at networks this vApp doesn't have).
fn connections_xml(network: Option<&str>, nics: &[Nic], indent: &str) -> String {
    let Some(first) = nics.first() else {
        return String::new();
    };
    let mut out = format!(
        "{indent}<NetworkConnectionSection>\n{indent}  <ovf:Info>The VM's network adapters</ovf:Info>\n"
    );
    out += &format!(
        "{indent}  <PrimaryNetworkConnectionIndex>{}</PrimaryNetworkConnectionIndex>\n",
        first.index
    );
    for (i, nic) in nics.iter().enumerate() {
        let on = network.filter(|_| i == 0);
        let (net, connected, mode) = match on {
            Some(n) => (escape(n), true, "DHCP"),
            None => ("none".into(), false, "NONE"),
        };
        out += &format!("{indent}  <NetworkConnection network=\"{net}\">\n");
        out += &format!(
            "{indent}    <NetworkConnectionIndex>{}</NetworkConnectionIndex>\n",
            nic.index
        );
        out += &format!("{indent}    <IsConnected>{connected}</IsConnected>\n");
        out += &format!("{indent}    <IpAddressAllocationMode>{mode}</IpAddressAllocationMode>\n");
        if let Some(a) = &nic.adapter {
            out += &format!(
                "{indent}    <NetworkAdapterType>{}</NetworkAdapterType>\n",
                escape(a)
            );
        }
        out += &format!("{indent}  </NetworkConnection>\n");
    }
    out + &format!("{indent}</NetworkConnectionSection>\n")
}

/// A blank VM: CPUs, memory, one thin disk and an empty CD drive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlankVm<'a> {
    pub name: &'a str,
    pub os: &'a str,
    pub cpus: u32,
    pub memory_mib: u64,
    pub disk_mib: u64,
    /// The disk's controller, as VCD's `adapterType` code.
    pub adapter: &'a str,
    pub hardware: &'a str,
    /// Storage policy href; `None` is the VDC's default.
    pub storage: Option<&'a str>,
}

/// A VM made from a template's VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourcedVm<'a> {
    pub name: &'a str,
    /// The template's VM.
    pub vm: &'a str,
    pub nics: &'a [Nic],
    pub storage: Option<&'a str>,
}

/// The VM a recompose adds to a vApp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NewItem<'a> {
    Blank(BlankVm<'a>),
    Sourced(SourcedVm<'a>),
}

fn storage_xml(storage: Option<&str>) -> String {
    storage
        .map(|h| format!("    <StorageProfile href=\"{}\"/>\n", escape(h)))
        .unwrap_or_default()
}

/// A blank VM's `CreateItem`: one thin disk, an empty CD drive on IDE 1:0, and a VMXNET3
/// adapter on the vApp network `network` when there is one. The XML `VmSpecSection` has no
/// firmware (only its JSON form does), so that is set afterwards.
fn create_item_xml(b: &BlankVm<'_>, network: Option<&str>) -> String {
    let nic = Nic {
        index: 0,
        adapter: Some("VMXNET3".into()),
    };
    let connections = network
        .map(|n| connections_xml(Some(n), std::slice::from_ref(&nic), "    "))
        .unwrap_or_default();
    format!(
        r#"  <CreateItem name="{name}">
{connections}    <VmSpecSection Modified="true">
      <ovf:Info>Virtual hardware</ovf:Info>
      <OsType>{os}</OsType>
      <NumCpus>{cpus}</NumCpus>
      <NumCoresPerSocket>1</NumCoresPerSocket>
      <MemoryResourceMb>
        <Configured>{memory}</Configured>
      </MemoryResourceMb>
      <MediaSection>
        <MediaSettings>
          <MediaType>ISO</MediaType>
          <MediaState>DISCONNECTED</MediaState>
          <UnitNumber>0</UnitNumber>
          <BusNumber>1</BusNumber>
          <AdapterType>1</AdapterType>
        </MediaSettings>
      </MediaSection>
      <DiskSection>
        <DiskSettings>
          <SizeMb>{disk}</SizeMb>
          <UnitNumber>0</UnitNumber>
          <BusNumber>0</BusNumber>
          <AdapterType>{adapter}</AdapterType>
          <ThinProvisioned>true</ThinProvisioned>
          <overrideVmDefault>false</overrideVmDefault>
        </DiskSettings>
      </DiskSection>
      <HardwareVersion>{hw}</HardwareVersion>
    </VmSpecSection>
{storage}  </CreateItem>
"#,
        name = escape(b.name),
        os = escape(b.os),
        cpus = b.cpus,
        memory = b.memory_mib,
        disk = b.disk_mib,
        adapter = b.adapter,
        hw = escape(b.hardware),
        storage = storage_xml(b.storage),
    )
}

/// A template VM's `SourcedItem`: named `name`, its first adapter on the vApp network
/// `network` and the rest on none, on the storage policy; then the EULAs accepted.
fn sourced_item_xml(s: &SourcedVm<'_>, network: Option<&str>) -> String {
    let connections = connections_xml(network, s.nics, "      ");
    let params = if connections.is_empty() {
        String::new()
    } else {
        format!("    <InstantiationParams>\n{connections}    </InstantiationParams>\n")
    };
    format!(
        r#"  <SourcedItem>
    <Source href="{vm}"/>
    <VmGeneralParams>
      <Name>{name}</Name>
    </VmGeneralParams>
{params}{storage}  </SourcedItem>
  <AllEULAsAccepted>true</AllEULAsAccepted>
"#,
        vm = escape(s.vm),
        name = escape(s.name),
        storage = storage_xml(s.storage),
    )
}

/// The `ComposeVAppParams` for a new vApp, named after the VM, holding only that VM, on the
/// org network `org` (name and href) bridged in under its own name.
pub(crate) fn compose_xml(b: &BlankVm<'_>, org: Option<&(String, String)>) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<ComposeVAppParams xmlns="http://www.vmware.com/vcloud/v1.5" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" name="{name}" deploy="false" powerOn="false">
  <Description>Created with baud</Description>
{network}{item}</ComposeVAppParams>"#,
        name = escape(b.name),
        network = network_config_xml(org),
        item = create_item_xml(b, org.map(|(n, _)| n.as_str())),
    )
}

/// The `InstantiateVAppTemplateParams` that turns the template `template` into a new vApp
/// named after the VM, on the org network `org` as [`compose_xml`] does.
pub(crate) fn instantiate_xml(
    template: &str,
    s: &SourcedVm<'_>,
    org: Option<&(String, String)>,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<InstantiateVAppTemplateParams xmlns="http://www.vmware.com/vcloud/v1.5" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" name="{name}" deploy="false" powerOn="false">
  <Description>Created with baud</Description>
{network}  <Source href="{template}"/>
{item}</InstantiateVAppTemplateParams>"#,
        name = escape(s.name),
        network = network_config_xml(org),
        template = escape(template),
        item = sourced_item_xml(s, org.map(|(n, _)| n.as_str())),
    )
}

/// The `RecomposeVAppParams` that adds one VM to a vApp, its adapter on the vApp's network
/// `network`. No name, description or sections of the vApp's own: those would change it.
pub(crate) fn recompose_xml(item: &NewItem<'_>, network: Option<&str>) -> String {
    let item = match item {
        NewItem::Blank(b) => create_item_xml(b, network),
        NewItem::Sourced(s) => sourced_item_xml(s, network),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<RecomposeVAppParams xmlns="http://www.vmware.com/vcloud/v1.5" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1">
{item}</RecomposeVAppParams>"#
    )
}
