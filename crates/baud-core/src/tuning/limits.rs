//! Caps on what baud reads from files and servers, so a broken or hostile one can't make it
//! allocate without end.

/// The largest OVF descriptor, or other small OVA record, baud reads; real ones are tens of
/// kilobytes.
pub const OVF_DESCRIPTOR_BYTES: u64 = 1 << 20;
/// The deepest OVF nesting baud reads; real descriptors are under 12 levels deep.
pub const OVF_DEPTH: usize = 64;
/// The largest VMDK descriptor file baud reads; real ones are under a kilobyte.
pub const VMDK_DESCRIPTOR_BYTES: u64 = 64 << 10;
/// The longest vSphere reply held in memory; longer ones are refused.
pub const VSPHERE_REPLY_BYTES: usize = 64 << 20;
/// The deepest vSphere reply nesting read: snapshot and delta-disk chains nest, but not this
/// far.
pub const VSPHERE_XML_DEPTH: usize = 256;
/// The largest Cloud Director thumbnail side decoded (it sends 64×48): the buffer is allocated
/// from the header before any pixel is read, so a short reply could otherwise ask for
/// gigabytes.
pub const THUMBNAIL_SIDE: u32 = 4096;
