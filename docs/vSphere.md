# vSphere

Requires **vSphere 7.0+** (vCenter Server or standalone ESXi via VIM SOAP). Free-licensed ESXi hosts are read-only (listing and consoles only).

| Area | Supported |
|---|---|
| **Auth & TLS** | User credentials via OS keychain or `password_file`; OS trust store or SHA-256 `fingerprint` pin |
| **Inventory** | VMs, grouped by vApp where present |
| **Power** | On, off, shut down, reboot, reset, suspend, resume |
| **Snapshots** | Take, revert, delete |
| **Console** | WebMKS |
| **Hardware** | Edit CPUs, memory, disks (grow); guest OS type and hardware virtualization (for nested hypervisors such as ESXi), both with the VM off |
| **Networking** | View NICs and guest-reported addresses |
| **Provisioning** | Blank VM, ISO upload to datastore, disk image, OVF/OVA (choose size and set properties, including on standalone ESXi); delete VM |
| **Monitoring & notes** | Usage, VMware Tools status/install, task history, Activity (with cancel), Markdown annotations |
