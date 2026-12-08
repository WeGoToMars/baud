# Proxmox VE

Requires **Proxmox VE 8.x** (`8.4+` with `import` storage for disk image and OVA imports).

| Area | Supported |
|---|---|
| **Auth & TLS** | API token (`token_id`) or password (`user@realm`) via OS keychain or `secret_file` / `password_file`; OS trust store or SHA-256 `fingerprint` pin |
| **Inventory** | QEMU VMs and LXC containers, grouped by pool |
| **Power** | QEMU: on, off, shut down, reboot, reset, suspend, resume. LXC: on, off, shut down, reboot |
| **Snapshots** | Take, revert, delete |
| **Console** | VNC (`vncwebsocket`) for QEMU VMs and LXC containers |
| **Boot** | View QEMU firmware, edit boot order |
| **Hardware** | QEMU: edit CPUs, memory and OS type with the VM off; grow disks while the VM runs or is off. No hardware virtualization setting: a guest gets it from the CPU type `host` |
| **Networking** | View NICs and cloud-init / container IP settings |
| **Provisioning** | Blank VM, ISO upload (`iso` storage), disk image & OVA import (`8.4+` with `import` storage; OVA needs directory `images` storage and uncompressed disks); delete VM/container |
| **Monitoring & notes** | Usage (current, hour, day), QEMU guest agent status/IPs, task history, Activity (with cancel), Markdown description notes |
