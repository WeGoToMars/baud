# VMware Cloud Director

Requires **VCD 10.6+** (API 39.1).

| Area | Supported |
|---|---|
| **Auth & TLS** | Org + user credentials (OS keychain or `password_file`); optional `vdc` scope filter; OS trust store or SHA-256 `fingerprint` pin |
| **Inventory** | VMs (`Mine` / `Everyone's`), grouped by vApp |
| **Power** | On, off, shut down, reboot, reset, suspend, resume |
| **Snapshots** | Take, revert, delete |
| **Console** | MKS via console proxy; guest display resize (with VMware Tools) |
| **Hardware** | Edit CPUs, memory, disks (grow, add), video memory; guest OS type and hardware virtualization (for nested hypervisors such as ESXi), both with the VM off |
| **CD/DVD** | Insert/eject catalog ISOs, upload ISOs to catalog |
| **Boot** | View firmware, Secure Boot, boot delay, boot into setup |
| **Networking** | View, add, edit, remove NICs |
| **Provisioning** | Blank VM, ISO, disk image, OVF/OVA (new or existing vApp); delete VM (last VM deletes its vApp). VCD always makes an appliance at its default size, so baud rewrites the descriptor for the chosen size before upload. Properties are set with `PUT …/productSections` |
| **vApps & leases** | Power (plus discard suspended state), rename, Markdown description, lease renewal/limits, change owner, group snapshot, delete |
| **Monitoring & notes** | Usage, VMware Tools status/install, guest thumbnails, task history, Activity (with cancel), Markdown notes |
