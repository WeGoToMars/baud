//! Walking a tar archive's headers (ustar, GNU long names, pax), so OVA members can be read
//! and streamed in place without extracting them.

use baud_core::Result;
use baud_core::tuning::OVF_DESCRIPTOR_BYTES;

use crate::util::Src;

/// One regular file in the archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Member {
    pub name: String,
    /// Where its data starts in the archive.
    pub offset: u64,
    pub size: u64,
}

/// Whether a 512-byte block is a tar header: a ustar magic, or at least a right checksum.
pub(crate) fn is_header(b: &[u8]) -> bool {
    b.len() >= 512 && (&b[257..262] == b"ustar" || checksum_ok(b)) && b[0] != 0
}

fn checksum_ok(b: &[u8]) -> bool {
    let Some(stored) = octal(&b[148..156]) else {
        return false;
    };
    let sum: u64 = b[..512]
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            if (148..156).contains(&i) {
                32
            } else {
                c as u64
            }
        })
        .sum();
    sum == stored
}

/// A numeric field: octal text, or base-256 when the top bit of the first byte is set. None
/// when it doesn't fit 64 bits.
fn octal(f: &[u8]) -> Option<u64> {
    if f[0] & 0x80 != 0 {
        return f[1..].iter().try_fold((f[0] & 0x7f) as u64, |n, &b| {
            (n >> 56 == 0).then_some((n << 8) | b as u64)
        });
    }
    let s = std::str::from_utf8(f)
        .ok()?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if s.is_empty() {
        Some(0)
    } else {
        u64::from_str_radix(s, 8).ok()
    }
}

fn text(f: &[u8]) -> String {
    let end = f.iter().position(|&b| b == 0).unwrap_or(f.len());
    String::from_utf8_lossy(&f[..end]).into_owned()
}

/// The `path` and `size` records of a pax extended header.
fn pax(data: &[u8]) -> (Option<String>, Option<u64>) {
    let (mut path, mut size) = (None, None);
    let mut rest = data;
    while let Some(sp) = rest.iter().position(|&b| b == b' ') {
        let Some(len) = std::str::from_utf8(&rest[..sp])
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
        else {
            break;
        };
        if len <= sp || len > rest.len() {
            break;
        }
        let record = String::from_utf8_lossy(&rest[sp + 1..len]);
        if let Some((k, v)) = record.trim_end_matches('\n').split_once('=') {
            match k {
                "path" => path = Some(v.to_owned()),
                "size" => size = v.parse().ok(),
                _ => {}
            }
        }
        rest = &rest[len..];
    }
    (path, size)
}

/// Lists the archive's regular files, in order.
pub(crate) fn members(src: &Src) -> Result<Vec<Member>> {
    let mut out = Vec::new();
    let mut at = 0u64;
    let (mut long_name, mut pax_path, mut pax_size) = (None::<String>, None::<String>, None::<u64>);
    while at + 512 <= src.len {
        let h = src.read_vec(at, 512)?;
        if h.iter().all(|&b| b == 0) {
            break;
        }
        if !checksum_ok(&h) {
            return Err(src.bad(format!("the tar header at byte {at} is invalid")));
        }
        let mut size = octal(&h[124..136])
            .ok_or_else(|| src.bad(format!("the tar header at byte {at} has a bad size")))?;
        let data = at + 512;
        let small = |what: &str| -> Result<Vec<u8>> {
            if size > OVF_DESCRIPTOR_BYTES {
                return Err(src.bad(format!("its {what} record is too large")));
            }
            src.read_vec(data, size as usize)
        };
        match h[156] {
            b'L' => long_name = Some(text(&small("long name")?)),
            b'x' => (pax_path, pax_size) = pax(&small("pax")?),
            b'0' | 0 | b'7' => {
                size = pax_size.take().unwrap_or(size);
                let name = match (pax_path.take(), long_name.take()) {
                    (Some(p), _) | (None, Some(p)) => p,
                    (None, None) => {
                        let (name, prefix) = (text(&h[..100]), text(&h[345..500]));
                        if &h[257..263] == b"ustar\0" && !prefix.is_empty() {
                            format!("{prefix}/{name}")
                        } else {
                            name
                        }
                    }
                };
                out.push(Member {
                    name,
                    offset: data,
                    size,
                });
            }
            _ => (long_name, pax_path, pax_size) = (None, None, None),
        }
        // The entry's data must be in the file; the last one may lack its padding.
        let next = size
            .checked_next_multiple_of(512)
            .and_then(|padded| data.checked_add(padded))
            .filter(|_| size <= src.len - data)
            .ok_or_else(|| src.truncated())?;
        at = next;
    }
    Ok(out)
}

/// A member's name as an OVF `href` would give it.
pub(crate) fn plain(name: &str) -> &str {
    name.strip_prefix("./").unwrap_or(name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Appends one tar entry (header and padded data).
    pub(crate) fn entry(tar: &mut Vec<u8>, name: &str, kind: u8, data: &[u8]) {
        let mut h = [0u8; 512];
        let n = name.len().min(100);
        h[..n].copy_from_slice(&name.as_bytes()[..n]);
        h[100..108].copy_from_slice(b"0000644\0");
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = kind;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        seal(&mut h);
        tar.extend_from_slice(&h);
        tar.extend_from_slice(data);
        tar.resize(tar.len().next_multiple_of(512), 0);
    }

    /// Writes a header's checksum.
    fn seal(h: &mut [u8]) {
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    }

    /// A tar of `files`, using GNU long-name entries for names over 100 bytes.
    pub(crate) fn build(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (name, data) in files {
            if name.len() > 100 {
                let mut long = name.as_bytes().to_vec();
                long.push(0);
                entry(&mut tar, "././@LongLink", b'L', &long);
            }
            entry(&mut tar, name, b'0', data);
        }
        tar.extend_from_slice(&[0; 1024]);
        tar
    }

    #[test]
    fn lists_members_with_long_and_pax_names() {
        let long = format!("{}.vmdk", "a".repeat(120));
        let mut tar = build(&[("./x.ovf", b"<Envelope/>"), (&long, &[7; 700])]);
        tar.truncate(tar.len() - 1024);
        let record = "path=pax-named-file.vmdk\n";
        let pax = format!("{} {record}", record.len() + 3);
        assert_eq!(pax.len(), record.len() + 3);
        entry(&mut tar, "PaxHeaders/x", b'x', pax.as_bytes());
        entry(&mut tar, "short", b'0', b"abc");
        tar.extend_from_slice(&[0; 1024]);
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), &tar).unwrap();
        let m = members(&Src::open(f.path()).unwrap()).unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(
            (plain(&m[0].name), m[0].offset, m[0].size),
            ("x.ovf", 512, 11)
        );
        assert_eq!((m[1].name.as_str(), m[1].size), (long.as_str(), 700));
        assert_eq!(&tar[m[1].offset as usize..][..700], &[7; 700]);
        assert_eq!((m[2].name.as_str(), m[2].size), ("pax-named-file.vmdk", 3));
        assert_eq!(&tar[m[2].offset as usize..][..3], b"abc");
    }

    /// Sizes that overflow, don't fit 64 bits or run past the end are refused, instead
    /// of wrapping the next header's offset back (a panic in debug builds, an endless loop that
    /// eats memory in release).
    #[test]
    fn hostile_sizes_are_refused() {
        let base256 = |high: u32, low: u64| {
            let mut f = [0u8; 12];
            f[..4].copy_from_slice(&(0x8000_0000 | high).to_be_bytes());
            f[4..].copy_from_slice(&low.to_be_bytes());
            f
        };
        let with_size = |kind: u8, size: [u8; 12]| {
            let mut tar = Vec::new();
            entry(&mut tar, "x", kind, b"abc");
            tar[124..136].copy_from_slice(&size);
            seal(&mut tar[..512]);
            tar.extend_from_slice(&[0; 1024]);
            tar
        };
        let mut pax = Vec::new();
        let record = format!("size={}\n", u64::MAX - 100);
        let record = format!("{} {record}", record.len() + 3);
        entry(&mut pax, "PaxHeaders/x", b'x', record.as_bytes());
        entry(&mut pax, "x", b'0', b"abc");
        pax.extend_from_slice(&[0; 1024]);
        for (what, tar) in [
            ("overflows", with_size(b'5', base256(0, u64::MAX - 511))),
            ("is over 64 bits", with_size(b'0', base256(1, 3))),
            ("is in a pax record and overflows", pax),
            ("runs past the end", with_size(b'5', *b"00000100000\0")),
        ] {
            let f = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(f.path(), &tar).unwrap();
            let m = members(&Src::open(f.path()).unwrap());
            assert!(m.is_err(), "a size that {what} gave {m:?}");
        }
    }
}
