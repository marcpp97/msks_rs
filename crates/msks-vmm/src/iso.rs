//! A minimal ISO 9660 writer for the cloud-init seed disk: a flat root
//! directory of small files, with Joliet (UTF-16 names) and Rock Ridge (POSIX
//! names) so the guest sees `user-data` and `meta-data` as typed. Replaces
//! `mkisofs`. Not a general mastering tool: no subdirectories, no El Torito.

use std::io::Write;
use std::path::Path;

const SECTOR: usize = 2048;
/// Sectors 0-15 are the system area; the descriptors start at 16.
const PVD: usize = 16;
const SVD: usize = 17;
const END: usize = 18;
const PATH_L: usize = 19;
const PATH_M: usize = 20;
const JPATH_L: usize = 21;
const JPATH_M: usize = 22;
const ROOT: usize = 23;
const JROOT: usize = 24;
const DATA: usize = 25;

fn both32(v: u32) -> [u8; 8] {
    let mut b = [0u8; 8];
    b[..4].copy_from_slice(&v.to_le_bytes());
    b[4..].copy_from_slice(&v.to_be_bytes());
    b
}

fn both16(v: u16) -> [u8; 4] {
    let mut b = [0u8; 4];
    b[..2].copy_from_slice(&v.to_le_bytes());
    b[2..].copy_from_slice(&v.to_be_bytes());
    b
}

/// Days since 1970-01-01 to (year, month, day).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

struct Stamp {
    y: i64,
    mo: u32,
    d: u32,
    h: u32,
    mi: u32,
    s: u32,
}

impl Stamp {
    fn now() -> Stamp {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let (y, mo, d) = civil(t.div_euclid(86_400));
        let r = t.rem_euclid(86_400) as u32;
        Stamp {
            y,
            mo,
            d,
            h: r / 3600,
            mi: r % 3600 / 60,
            s: r % 60,
        }
    }

    /// The 7-byte form of directory records (UTC).
    fn short(&self) -> [u8; 7] {
        [
            (self.y - 1900).clamp(0, 255) as u8,
            self.mo as u8,
            self.d as u8,
            self.h as u8,
            self.mi as u8,
            self.s as u8,
            0,
        ]
    }

    /// The 17-byte decimal form of volume descriptors (UTC).
    fn long(&self) -> [u8; 17] {
        let s = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}00",
            self.y, self.mo, self.d, self.h, self.mi, self.s
        );
        let mut b = [0u8; 17];
        b[..16].copy_from_slice(s.as_bytes());
        b
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Flavor {
    Plain,
    Joliet,
}

/// One directory record. `id` is the on-disk identifier, `sys` the Rock Ridge
/// system-use bytes (empty for Joliet).
fn record(extent: u32, size: u32, dir: bool, id: &[u8], sys: &[u8], at: &Stamp) -> Vec<u8> {
    let mut len = 33 + id.len();
    if len % 2 == 1 {
        len += 1; // padding after the identifier
    }
    len += sys.len();
    let mut r = vec![0u8; len];
    r[0] = len as u8;
    r[2..10].copy_from_slice(&both32(extent));
    r[10..18].copy_from_slice(&both32(size));
    r[18..25].copy_from_slice(&at.short());
    r[25] = if dir { 2 } else { 0 };
    r[28..32].copy_from_slice(&both16(1));
    r[32] = id.len() as u8;
    r[33..33 + id.len()].copy_from_slice(id);
    let sys_at = len - sys.len();
    r[sys_at..].copy_from_slice(sys);
    r
}

fn rr_px(mode: u32, links: u32) -> Vec<u8> {
    let mut v = vec![b'P', b'X', 36, 1];
    v.extend_from_slice(&both32(mode));
    v.extend_from_slice(&both32(links));
    v.extend_from_slice(&both32(0));
    v.extend_from_slice(&both32(0));
    v
}

fn rr_nm(name: &str) -> Vec<u8> {
    let mut v = vec![b'N', b'M', (5 + name.len()) as u8, 1, 0];
    v.extend_from_slice(name.as_bytes());
    v
}

/// The 8.3-ish ISO name of a file: upper case, `[A-Z0-9_]`, `;1` version.
fn iso_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| match c.to_ascii_uppercase() {
            c @ ('A'..='Z' | '0'..='9' | '_') => c,
            '.' => '.',
            _ => '_',
        })
        .collect();
    if !s.contains('.') {
        s.push('.');
    }
    s.push_str(";1");
    s
}

fn utf16be(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

fn padded(s: &[u8], n: usize, fill: u8) -> Vec<u8> {
    let mut v = s.to_vec();
    v.truncate(n);
    v.resize(n, fill);
    v
}

/// One root directory (`flavor` picks names) as a sector-multiple blob.
fn root_dir(
    flavor: Flavor,
    self_extent: u32,
    files: &[(String, u32, u32)], // (name, extent, size), in write order
    at: &Stamp,
) -> Vec<u8> {
    let sp: Vec<u8> = vec![b'S', b'P', 7, 1, 0xBE, 0xEF, 0];
    let (dot_sys, dotdot_sys) = match flavor {
        Flavor::Plain => (
            [sp, rr_px(0o40755, 2)].concat(),
            rr_px(0o40755, 2),
        ),
        Flavor::Joliet => (vec![], vec![]),
    };
    let mut recs: Vec<(Vec<u8>, Vec<u8>)> = files
        .iter()
        .map(|(n, e, s)| {
            let (id, sys) = match flavor {
                Flavor::Plain => (
                    iso_name(n).into_bytes(),
                    [rr_px(0o100644, 1), rr_nm(n)].concat(),
                ),
                Flavor::Joliet => (utf16be(n), vec![]),
            };
            (id.clone(), record(*e, *s, false, &id, &sys, at))
        })
        .collect();
    recs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = vec![];
    // the directory's own size is one sector (a handful of files always fit)
    all.extend(record(self_extent, SECTOR as u32, true, &[0], &dot_sys, at));
    all.extend(record(
        self_extent,
        SECTOR as u32,
        true,
        &[1],
        &dotdot_sys,
        at,
    ));
    for (_, r) in recs {
        all.extend(r);
    }
    assert!(all.len() <= SECTOR, "seed directory outgrew one sector");
    all.resize(SECTOR, 0);
    all
}

fn path_table(extent: u32, big: bool) -> Vec<u8> {
    let mut v = vec![1u8, 0]; // id length, extended attribute length
    if big {
        v.extend_from_slice(&extent.to_be_bytes());
        v.extend_from_slice(&1u16.to_be_bytes());
    } else {
        v.extend_from_slice(&extent.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes());
    }
    v.push(0); // root identifier
    v.push(0); // pad
    v
}

#[allow(clippy::too_many_arguments)]
fn descriptor(
    kind: u8,
    joliet: bool,
    volid: &str,
    total: u32,
    path_len: u32,
    l: usize,
    m: usize,
    root_rec: &[u8],
    at: &Stamp,
) -> Vec<u8> {
    let mut d = vec![0u8; SECTOR];
    d[0] = kind;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    let text = |s: &str, n: usize| -> Vec<u8> {
        if joliet {
            let mut v = utf16be(s);
            v.truncate(n);
            while v.len() < n {
                v.extend_from_slice(&[0, 0x20]);
            }
            v
        } else {
            padded(s.as_bytes(), n, b' ')
        }
    };
    d[8..40].copy_from_slice(&text("", 32));
    d[40..72].copy_from_slice(&text(volid, 32));
    d[80..88].copy_from_slice(&both32(total));
    if joliet {
        d[88..91].copy_from_slice(b"%/E");
    }
    d[120..124].copy_from_slice(&both16(1));
    d[124..128].copy_from_slice(&both16(1));
    d[128..132].copy_from_slice(&both16(SECTOR as u16));
    d[132..140].copy_from_slice(&both32(path_len));
    d[140..144].copy_from_slice(&(l as u32).to_le_bytes());
    d[148..152].copy_from_slice(&(m as u32).to_be_bytes());
    d[156..190].copy_from_slice(&root_rec[..34]);
    for (off, n) in [(190, 128), (318, 128), (446, 128), (574, 128)] {
        d[off..off + n].copy_from_slice(&text("", n));
    }
    for off in [702, 739, 776] {
        d[off..off + 37].copy_from_slice(&padded(b"", 37, b' '));
    }
    d[813..830].copy_from_slice(&at.long());
    d[830..847].copy_from_slice(&at.long());
    d[847..864].copy_from_slice(b"0000000000000000\0");
    d[864..881].copy_from_slice(b"0000000000000000\0");
    d[881] = 1;
    d
}

/// Never smaller than this many sectors (300 KiB, as mkisofs pads).
const MIN_SECTORS: usize = 150;

/// Build the image in memory: `files` are `(name, contents)` in the root.
pub fn build(volid: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let at = Stamp::now();
    let mut extents = vec![];
    let mut next = DATA;
    for (n, c) in files {
        extents.push((n.to_string(), next as u32, c.len() as u32));
        next += c.len().div_ceil(SECTOR).max(1);
    }
    // Probers read a fixed window from the start of the disk: busybox's
    // volume_id (findfs/blkid in the Alpine guests) reads 0x11000 bytes and
    // sees no label on a shorter device. mkisofs pads to 150 sectors too.
    next = next.max(MIN_SECTORS);
    let total = next as u32;
    let root = root_dir(Flavor::Plain, ROOT as u32, &extents, &at);
    let jroot = root_dir(Flavor::Joliet, JROOT as u32, &extents, &at);
    let proot = record(ROOT as u32, SECTOR as u32, true, &[0], &[], &at);
    let jproot = record(JROOT as u32, SECTOR as u32, true, &[0], &[], &at);
    let mut img = vec![0u8; next * SECTOR];
    let mut put = |sector: usize, b: &[u8]| {
        img[sector * SECTOR..sector * SECTOR + b.len()].copy_from_slice(b);
    };
    put(
        PVD,
        &descriptor(1, false, volid, total, 10, PATH_L, PATH_M, &proot, &at),
    );
    put(
        SVD,
        &descriptor(2, true, volid, total, 10, JPATH_L, JPATH_M, &jproot, &at),
    );
    let mut term = vec![0u8; SECTOR];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
    put(END, &term);
    put(PATH_L, &path_table(ROOT as u32, false));
    put(PATH_M, &path_table(ROOT as u32, true));
    put(JPATH_L, &path_table(JROOT as u32, false));
    put(JPATH_M, &path_table(JROOT as u32, true));
    put(ROOT, &root);
    put(JROOT, &jroot);
    for ((_, e, _), (_, c)) in extents.iter().zip(files) {
        put(*e as usize, c);
    }
    img
}

/// Write the image to `path` (created, truncated).
pub fn write(path: &Path, volid: &str, files: &[(&str, &[u8])]) -> std::io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(&build(volid, files))?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_images_are_padded_so_busybox_volume_id_sees_the_label() {
        // busybox reads 0x11000 bytes from the device start and gives up on a
        // shorter one; the seed disk is tiny, so the image must be padded.
        let img = build("cidata", &[("user-data", b"x"), ("meta-data", b"y")]);
        assert!(img.len() >= 0x11000 + 0x1000, "{}", img.len());
        assert_eq!(img.len() % SECTOR, 0);
        let vs = u32::from_le_bytes(img[PVD * SECTOR + 80..PVD * SECTOR + 84].try_into().unwrap());
        assert_eq!(vs as usize * SECTOR, img.len());
    }

    #[test]
    fn layout_is_well_formed() {
        let img = build("cidata", &[("user-data", b"#cloud-config\n"), ("meta-data", b"x: 1\n")]);
        assert_eq!(img.len() % SECTOR, 0);
        assert_eq!(&img[16 * SECTOR + 1..16 * SECTOR + 6], b"CD001");
        assert_eq!(img[16 * SECTOR], 1);
        assert_eq!(img[17 * SECTOR], 2);
        assert_eq!(img[18 * SECTOR], 255);
        assert_eq!(&img[16 * SECTOR + 40..16 * SECTOR + 46], b"cidata");
        // volume size (LE half) matches the length
        let sz = u32::from_le_bytes(img[16 * SECTOR + 80..16 * SECTOR + 84].try_into().unwrap());
        assert_eq!(sz as usize * SECTOR, img.len());
        // file data is where the directory says
        let root = &img[ROOT * SECTOR..(ROOT + 1) * SECTOR];
        let mut off = 0;
        let mut seen = vec![];
        while root[off] != 0 {
            let l = root[off] as usize;
            let idl = root[off + 32] as usize;
            let id = &root[off + 33..off + 33 + idl];
            if idl > 1 {
                let ext = u32::from_le_bytes(root[off + 2..off + 6].try_into().unwrap()) as usize;
                let size = u32::from_le_bytes(root[off + 10..off + 14].try_into().unwrap()) as usize;
                seen.push((String::from_utf8_lossy(id).to_string(), img[ext * SECTOR..ext * SECTOR + size].to_vec()));
            }
            off += l;
        }
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, "META_DATA.;1");
        assert_eq!(seen[1].0, "USER_DATA.;1");
        assert_eq!(seen[1].1, b"#cloud-config\n");
    }

    /// For `scripts/iso-ref-test.sh`: writes a sample image to `$MSKS_ISO_OUT`.
    #[test]
    #[ignore]
    fn write_sample() {
        let Ok(out) = std::env::var("MSKS_ISO_OUT") else {
            return;
        };
        write(
            std::path::Path::new(&out),
            "cidata",
            &[("user-data", b"#cloud-config\nusers: []\n"), ("meta-data", b"instance-id: abc\n")],
        )
        .unwrap();
    }

    #[test]
    fn dates_convert() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_723), (2024, 1, 1));
    }
}
