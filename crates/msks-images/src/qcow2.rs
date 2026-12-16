//! A small qcow2 reader/writer, replacing the `qemu-img` calls msks makes:
//! `info`, `create -b` (an empty overlay on a base), `resize` (grow only),
//! `rebase -u` (relabel the backing file) and `convert -O raw` (flatten a
//! chain into a sparse raw file). qcow2 v2 and v3, any cluster size, compressed
//! clusters (deflate and zstd). Refuses what it does not model: encryption,
//! internal snapshots, external data files, extended L2 entries.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const MAGIC: [u8; 4] = *b"QFI\xfb";
const EXT_BACKING_FORMAT: u32 = 0xE279_2ACA;
const OFLAG_ZERO: u64 = 1;
const OFLAG_COMPRESSED: u64 = 1 << 62;
const OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const INCOMPAT_DIRTY: u64 = 1;
const INCOMPAT_COMPRESSION: u64 = 1 << 3;
/// Backing chains deeper than this are refused (a loop or a mistake).
const MAX_DEPTH: usize = 16;

fn bad<T>(m: impl Into<String>) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, m.into()))
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}
fn be64(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes(b[o..o + 8].try_into().unwrap())
}

/// What `qemu-img info` reported, for the fields msks uses.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    /// `qcow2` or `raw`.
    pub format: &'static str,
    pub virtual_size: u64,
    pub backing_file: Option<String>,
    pub backing_format: Option<String>,
}

struct Header {
    version: u32,
    backing_off: u64,
    backing_len: u32,
    bits: u32,
    size: u64,
    crypt: u32,
    l1_size: u32,
    l1_off: u64,
    nb_snapshots: u32,
    incompat: u64,
    header_len: u32,
    comp_type: u8,
}

impl Header {
    fn parse(b: &[u8]) -> io::Result<Header> {
        if b.len() < 72 || b[..4] != MAGIC {
            return bad("not a qcow2 image");
        }
        let version = be32(b, 4);
        if version != 2 && version != 3 {
            return bad(format!("qcow2 version {version} is not supported"));
        }
        let mut h = Header {
            version,
            backing_off: be64(b, 8),
            backing_len: be32(b, 16),
            bits: be32(b, 20),
            size: be64(b, 24),
            crypt: be32(b, 32),
            l1_size: be32(b, 36),
            l1_off: be64(b, 40),
            nb_snapshots: be32(b, 60),
            incompat: 0,
            header_len: 72,
            comp_type: 0,
        };
        if version == 3 {
            if b.len() < 104 {
                return bad("truncated qcow2 header");
            }
            h.incompat = be64(b, 72);
            h.header_len = be32(b, 100);
            if h.header_len < 104 || h.header_len as usize > b.len() {
                return bad("bad qcow2 header length");
            }
            if h.header_len > 104 {
                h.comp_type = b[104];
            }
        }
        if !(9..=21).contains(&h.bits) {
            return bad(format!("qcow2 cluster size 2^{} is not supported", h.bits));
        }
        Ok(h)
    }

    /// Features this code does not model (the dirty bit is tolerated).
    fn check_supported(&self) -> io::Result<()> {
        if self.crypt != 0 {
            return bad("encrypted qcow2 images are not supported");
        }
        if self.nb_snapshots != 0 {
            return bad("qcow2 images with internal snapshots are not supported");
        }
        if self.incompat & !(INCOMPAT_DIRTY | INCOMPAT_COMPRESSION) != 0 {
            return bad(format!(
                "qcow2 incompatible features {:#x} are not supported",
                self.incompat
            ));
        }
        Ok(())
    }
}

/// The first cluster (at least 512 bytes) of a qcow2 file, or None for other data.
fn read_head(f: &File) -> io::Result<Option<(Vec<u8>, Header)>> {
    let mut b = vec![0u8; 512];
    let n = f.read_at(&mut b, 0)?;
    if n < 72 || b[..4] != MAGIC {
        return Ok(None);
    }
    b.truncate(n);
    let bits = be32(&b, 20);
    if !(9..=21).contains(&bits) {
        return bad(format!("qcow2 cluster size 2^{bits} is not supported"));
    }
    let want = 1usize << bits;
    if b.len() < want {
        let mut full = vec![0u8; want];
        let n = f.read_at(&mut full, 0)?;
        full.truncate(n);
        b = full;
    }
    let h = Header::parse(&b)?;
    Ok(Some((b, h)))
}

/// Header extensions after the fixed header: (type, raw bytes incl. padding).
fn extensions(b: &[u8], h: &Header) -> io::Result<Vec<(u32, Vec<u8>)>> {
    let mut o = h.header_len as usize;
    let mut v = vec![];
    while o + 8 <= b.len() {
        let t = be32(b, o);
        let l = be32(b, o + 4) as usize;
        if t == 0 {
            break;
        }
        let padded = l.div_ceil(8) * 8;
        if o + 8 + padded > b.len() {
            return bad("truncated qcow2 header extension");
        }
        v.push((t, b[o..o + 8 + padded].to_vec()));
        o += 8 + padded;
    }
    Ok(v)
}

/// Format and virtual size of an image (anything not qcow2 reads as raw).
pub fn info(path: &Path) -> io::Result<Info> {
    let f = File::open(path)?;
    let Some((b, h)) = read_head(&f)? else {
        return Ok(Info {
            format: "raw",
            virtual_size: f.metadata()?.len(),
            backing_file: None,
            backing_format: None,
        });
    };
    let mut backing_file = None;
    if h.backing_off != 0 && h.backing_len != 0 {
        if h.backing_len > 1023 {
            return bad("qcow2 backing file name is too long");
        }
        let mut n = vec![0u8; h.backing_len as usize];
        f.read_exact_at(&mut n, h.backing_off)?;
        backing_file = Some(String::from_utf8_lossy(&n).into_owned());
    }
    let mut backing_format = None;
    for (t, raw) in extensions(&b, &h)? {
        if t == EXT_BACKING_FORMAT {
            let l = be32(&raw, 4) as usize;
            backing_format = Some(String::from_utf8_lossy(&raw[8..8 + l]).into_owned());
        }
    }
    Ok(Info {
        format: "qcow2",
        virtual_size: h.size,
        backing_file,
        backing_format,
    })
}

fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_be_bytes());
}

/// Create an empty qcow2 v3 overlay of `size` bytes on top of `backing`
/// (stored as given; `backing_format` is `raw` or `qcow2`). 64 KiB clusters.
pub fn create_overlay(
    path: &Path,
    backing: &str,
    backing_format: &str,
    size: u64,
) -> io::Result<()> {
    const BITS: u32 = 16;
    let c: usize = 1 << BITS;
    let l2_entries = (c / 8) as u64;
    let l1_entries = size.div_ceil(c as u64 * l2_entries).max(1);
    let l1_clusters = (l1_entries * 8).div_ceil(c as u64) as usize;
    // clusters: header, refcount table, one refcount block, then L1
    let total = 3 + l1_clusters;
    if total > c / 2 {
        return bad("the virtual size is too large for a single refcount block");
    }
    let mut img = vec![0u8; total * c];
    let header_len = 112usize;
    put_header(&mut img, BITS, size, l1_entries as u32, 3 * c as u64, c as u64, 1);
    img[4..8].copy_from_slice(&3u32.to_be_bytes());
    // features: none; refcount_order 4 (16 bit); header length; compression deflate
    put32(&mut img, 96, 4);
    put32(&mut img, 100, header_len as u32);
    // extensions: backing format, then the end marker; then the backing name
    let mut o = header_len;
    let bf = backing_format.as_bytes();
    put32(&mut img, o, EXT_BACKING_FORMAT);
    put32(&mut img, o + 4, bf.len() as u32);
    img[o + 8..o + 8 + bf.len()].copy_from_slice(bf);
    o += 8 + bf.len().div_ceil(8) * 8 + 8; // + end marker (zeros)
    if backing.len() > 1023 || o + backing.len() > c {
        return bad("backing file name is too long");
    }
    img[o..o + backing.len()].copy_from_slice(backing.as_bytes());
    put64(&mut img, 8, o as u64);
    put32(&mut img, 16, backing.len() as u32);
    // refcount table: one entry, the block at cluster 2
    put64(&mut img, c, 2 * c as u64);
    // refcount block: every cluster in use once
    for i in 0..total {
        img[2 * c + i * 2..2 * c + i * 2 + 2].copy_from_slice(&1u16.to_be_bytes());
    }
    let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(&img)?;
    f.sync_all()
}

#[allow(clippy::too_many_arguments)]
fn put_header(
    b: &mut [u8],
    bits: u32,
    size: u64,
    l1_size: u32,
    l1_off: u64,
    rc_table_off: u64,
    rc_table_clusters: u32,
) {
    b[..4].copy_from_slice(&MAGIC);
    put32(b, 20, bits);
    put64(b, 24, size);
    put32(b, 36, l1_size);
    put64(b, 40, l1_off);
    put64(b, 48, rc_table_off);
    put32(b, 56, rc_table_clusters);
}

/// Grow an image's virtual size in place (the L1 table must have room).
pub fn grow(path: &Path, new_size: u64) -> io::Result<()> {
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let Some((_, h)) = read_head(&f)? else {
        return bad("not a qcow2 image");
    };
    h.check_supported()?;
    if new_size < h.size {
        return bad("shrinking a qcow2 image is not supported");
    }
    if new_size == h.size {
        return Ok(());
    }
    let c = 1u64 << h.bits;
    let need = new_size.div_ceil(c * (c / 8));
    if need > u64::from(h.l1_size) {
        let room = (u64::from(h.l1_size) * 8).div_ceil(c) * c / 8;
        if need > room {
            return bad("the image is too large to grow in place (its L1 table is full)");
        }
        // entries between the old size and the cluster end are free: zero them
        let zeros = vec![0u8; ((need - u64::from(h.l1_size)) * 8) as usize];
        f.write_all_at(&zeros, h.l1_off + u64::from(h.l1_size) * 8)?;
        f.write_all_at(&(need as u32).to_be_bytes(), 36)?;
    }
    f.write_all_at(&new_size.to_be_bytes(), 24)?;
    f.sync_all()
}

/// Point the overlay at another backing file without touching its data
/// (`qemu-img rebase -u`).
pub fn relabel_backing(path: &Path, backing: &str, backing_format: &str) -> io::Result<()> {
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let Some((mut b, h)) = read_head(&f)? else {
        return bad("not a qcow2 image");
    };
    h.check_supported()?;
    let c = b.len();
    let keep: Vec<u8> = extensions(&b, &h)?
        .into_iter()
        .filter(|(t, _)| *t != EXT_BACKING_FORMAT)
        .flat_map(|(_, r)| r)
        .collect();
    let mut o = h.header_len as usize;
    for x in b[o..].iter_mut() {
        *x = 0;
    }
    b[o..o + keep.len()].copy_from_slice(&keep);
    o += keep.len();
    let bf = backing_format.as_bytes();
    put32(&mut b, o, EXT_BACKING_FORMAT);
    put32(&mut b, o + 4, bf.len() as u32);
    let end = o + 8 + bf.len().div_ceil(8) * 8;
    if end + 8 + backing.len() > c || backing.len() > 1023 {
        return bad("the qcow2 header has no room for this backing file name");
    }
    b[o + 8..o + 8 + bf.len()].copy_from_slice(bf);
    let name_at = end + 8;
    b[name_at..name_at + backing.len()].copy_from_slice(backing.as_bytes());
    put64(&mut b, 8, name_at as u64);
    put32(&mut b, 16, backing.len() as u32);
    f.write_all_at(&b[..name_at + backing.len()], 0)?;
    f.sync_all()
}

// ---------------------------------------------------------------- reading

enum Image {
    Raw {
        f: File,
        len: u64,
    },
    Qcow2(Box<Qcow2>),
}

struct Qcow2 {
    f: File,
    bits: u32,
    size: u64,
    l1: Vec<u64>,
    v3: bool,
    zstd: bool,
    backing: Option<Image>,
    l2_cache: Option<(u64, Vec<u64>)>,
}

fn resolve(of: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        of.parent().unwrap_or(Path::new(".")).join(p)
    }
}

fn open_image(path: &Path, depth: usize, forced: Option<&str>) -> io::Result<Image> {
    if depth > MAX_DEPTH {
        return bad("backing file chain is too deep");
    }
    let f = File::open(path)?;
    let head = if forced == Some("raw") {
        None
    } else {
        read_head(&f)?
    };
    let Some((b, h)) = head else {
        let len = f.metadata()?.len();
        return Ok(Image::Raw { f, len });
    };
    h.check_supported()?;
    let inf = info(path)?;
    let _ = b;
    let backing = match &inf.backing_file {
        Some(n) => Some(open_image(
            &resolve(path, n),
            depth + 1,
            inf.backing_format.as_deref(),
        )?),
        None => None,
    };
    let c = 1usize << h.bits;
    let mut raw = vec![0u8; h.l1_size as usize * 8];
    f.read_exact_at(&mut raw, h.l1_off)?;
    let l1 = raw.as_chunks::<8>().0.iter().map(|x| u64::from_be_bytes(*x)).collect();
    let _ = c;
    Ok(Image::Qcow2(Box::new(Qcow2 {
        f,
        bits: h.bits,
        size: h.size,
        l1,
        v3: h.version == 3,
        zstd: h.comp_type == 1,
        backing,
        l2_cache: None,
    })))
}

impl Image {
    fn size(&self) -> u64 {
        match self {
            Image::Raw { len, .. } => *len,
            Image::Qcow2(q) => q.size,
        }
    }

    /// Read `buf.len()` bytes at `off`; anything past the end reads as zeros.
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Image::Raw { f, len } => {
                buf.fill(0);
                if off < *len {
                    let n = buf.len().min((*len - off) as usize);
                    f.read_exact_at(&mut buf[..n], off)?;
                }
                Ok(())
            }
            Image::Qcow2(q) => q.read_at(off, buf),
        }
    }
}

impl Qcow2 {
    fn read_at(&mut self, mut off: u64, buf: &mut [u8]) -> io::Result<()> {
        let c = 1u64 << self.bits;
        let mut done = 0;
        while done < buf.len() {
            let in_cluster = off % c;
            let n = ((c - in_cluster) as usize).min(buf.len() - done);
            let out = &mut buf[done..done + n];
            if off >= self.size {
                out.fill(0);
            } else {
                self.read_in_cluster(off - in_cluster, in_cluster, out)?;
            }
            off += n as u64;
            done += n;
        }
        Ok(())
    }

    fn l2_entry(&mut self, cluster_off: u64) -> io::Result<u64> {
        let c = 1u64 << self.bits;
        let l2_entries = c / 8;
        let idx = cluster_off / c;
        let l1_idx = (idx / l2_entries) as usize;
        let Some(&l1e) = self.l1.get(l1_idx) else {
            return Ok(0);
        };
        let l2_off = l1e & OFFSET_MASK;
        if l2_off == 0 {
            return Ok(0);
        }
        if self.l2_cache.as_ref().is_none_or(|(o, _)| *o != l2_off) {
            let mut raw = vec![0u8; c as usize];
            self.f.read_exact_at(&mut raw, l2_off)?;
            let t = raw.as_chunks::<8>().0.iter().map(|x| u64::from_be_bytes(*x)).collect();
            self.l2_cache = Some((l2_off, t));
        }
        let (_, t) = self.l2_cache.as_ref().unwrap();
        Ok(t[(idx % l2_entries) as usize])
    }

    fn read_in_cluster(&mut self, cluster_off: u64, within: u64, out: &mut [u8]) -> io::Result<()> {
        let e = self.l2_entry(cluster_off)?;
        let c = 1usize << self.bits;
        if e & OFLAG_COMPRESSED != 0 {
            let x = 62 - (self.bits - 8);
            let coff = e & ((1u64 << x) - 1);
            let nsect = ((e >> x) & ((1u64 << (self.bits - 8)) - 1)) + 1;
            let csize = (nsect * 512 - (coff & 511)) as usize;
            let mut comp = vec![0u8; csize];
            let flen = self.f.metadata()?.len();
            let avail = flen.saturating_sub(coff).min(csize as u64) as usize;
            self.f.read_exact_at(&mut comp[..avail], coff)?;
            let mut plain = vec![0u8; c];
            let mut got = 0;
            let mut dec: Box<dyn Read> = if self.zstd {
                Box::new(
                    ruzstd::decoding::StreamingDecoder::new(&comp[..])
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
                )
            } else {
                Box::new(flate2::read::DeflateDecoder::new(&comp[..]))
            };
            while got < c {
                let n = dec.read(&mut plain[got..])?;
                if n == 0 {
                    break;
                }
                got += n;
            }
            if got < c {
                return bad("a compressed qcow2 cluster is shorter than a cluster");
            }
            out.copy_from_slice(&plain[within as usize..within as usize + out.len()]);
            return Ok(());
        }
        if self.v3 && e & OFLAG_ZERO != 0 {
            out.fill(0);
            return Ok(());
        }
        let host = e & OFFSET_MASK;
        if host == 0 {
            return match &mut self.backing {
                Some(b) => b.read_at(cluster_off + within, out),
                None => {
                    out.fill(0);
                    Ok(())
                }
            };
        }
        self.f.read_exact_at(out, host + within)
    }
}

/// Flatten `src` (with its backing chain) into a sparse raw file at `dst`
/// (`qemu-img convert -O raw -S 4k`). `dst` is created or truncated.
pub fn convert_to_raw(src: &Path, dst: &Path) -> io::Result<()> {
    let mut img = open_image(src, 0, None)?;
    let size = img.size();
    let mut out = File::create(dst)?;
    out.set_len(size)?;
    const CHUNK: usize = 1 << 20;
    let mut buf = vec![0u8; CHUNK];
    let mut off = 0u64;
    while off < size {
        let n = CHUNK.min((size - off) as usize);
        img.read_at(off, &mut buf[..n])?;
        for (i, blk) in buf[..n].chunks(4096).enumerate() {
            if blk.iter().any(|&b| b != 0) {
                out.write_all_at(blk, off + (i * 4096) as u64)?;
            }
        }
        off += n as u64;
    }
    out.flush()?;
    out.seek(SeekFrom::Start(0))?;
    out.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn have_qemu() -> bool {
        Command::new("qemu-img").arg("--version").output().is_ok()
            && Command::new("qemu-io").arg("--version").output().is_ok()
    }

    fn run(cmd: &mut Command) -> String {
        let o = cmd.output().unwrap();
        assert!(
            o.status.success(),
            "{:?}: {}",
            cmd,
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn qinfo(p: &Path) -> serde_json::Value {
        serde_json::from_str(&run(Command::new("qemu-img").args(["info", "--output=json"]).arg(p)))
            .unwrap()
    }

    fn sha(p: &Path) -> String {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        io::copy(&mut File::open(p).unwrap(), &mut h).unwrap();
        format!("{:x}", h.finalize())
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        // compressible but not constant
        (0..n).map(|i| ((i / 7) as u8).wrapping_mul(3).wrapping_add(seed)).collect()
    }

    #[test]
    fn overlay_is_valid_for_qemu_and_flattens_like_qemu() {
        if !have_qemu() {
            eprintln!("qemu-img missing; skipped");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("base.raw");
        std::fs::write(&base, pattern(3 << 20, 1)).unwrap();
        let ov = d.path().join("ov.qcow2");
        create_overlay(&ov, base.to_str().unwrap(), "raw", 8 << 20).unwrap();
        run(Command::new("qemu-img").arg("check").arg(&ov));
        let q = qinfo(&ov);
        assert_eq!(q["virtual-size"], 8 << 20);
        assert_eq!(q["format"], "qcow2");
        assert_eq!(q["backing-filename"], base.to_str().unwrap());
        assert_eq!(q["format-specific"]["data"]["compat"], "1.1");
        let i = info(&ov).unwrap();
        assert_eq!(i.virtual_size, 8 << 20);
        assert_eq!(i.backing_file.as_deref(), base.to_str());
        assert_eq!(i.backing_format.as_deref(), Some("raw"));
        // qemu writes into the overlay; we flatten; both must agree
        run(Command::new("qemu-io").args(["-f", "qcow2", "-c", "write -P 0x5a 1000000 300000", "-c", "write -z 5000000 70000"]).arg(&ov));
        run(Command::new("qemu-img").arg("check").arg(&ov));
        let (a, b) = (d.path().join("a.raw"), d.path().join("b.raw"));
        convert_to_raw(&ov, &a).unwrap();
        run(Command::new("qemu-img").args(["convert", "-f", "qcow2", "-O", "raw"]).arg(&ov).arg(&b));
        assert_eq!(sha(&a), sha(&b));
        assert_eq!(std::fs::metadata(&a).unwrap().len(), 8 << 20);
        // grow, then check and flatten again
        grow(&ov, 40 << 20).unwrap();
        run(Command::new("qemu-img").arg("check").arg(&ov));
        assert_eq!(qinfo(&ov)["virtual-size"], 40 << 20);
        convert_to_raw(&ov, &a).unwrap();
        run(Command::new("qemu-img").args(["convert", "-f", "qcow2", "-O", "raw"]).arg(&ov).arg(&b));
        assert_eq!(sha(&a), sha(&b));
        // relabel onto a copy of the base
        let base2 = d.path().join("sub");
        std::fs::create_dir(&base2).unwrap();
        let base2 = base2.join("base2.raw");
        std::fs::copy(&base, &base2).unwrap();
        relabel_backing(&ov, base2.to_str().unwrap(), "raw").unwrap();
        run(Command::new("qemu-img").arg("check").arg(&ov));
        assert_eq!(qinfo(&ov)["backing-filename"], base2.to_str().unwrap());
        convert_to_raw(&ov, &a).unwrap();
        assert_eq!(sha(&a), sha(&b));
        assert!(grow(&ov, 1 << 20).is_err());
    }

    #[test]
    fn reads_what_qemu_made_compressed_and_chained() {
        if !have_qemu() {
            eprintln!("qemu-img missing; skipped");
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let raw = d.path().join("r.raw");
        std::fs::write(&raw, pattern(2 << 20, 9)).unwrap();
        // deflate-compressed qcow2 (the default), then a qcow2 layer on top of it
        let c1 = d.path().join("c1.qcow2");
        run(Command::new("qemu-img").args(["convert", "-c", "-O", "qcow2"]).arg(&raw).arg(&c1));
        let top = d.path().join("top.qcow2");
        run(Command::new("qemu-img").args(["create", "-f", "qcow2", "-F", "qcow2", "-b"]).arg(&c1).arg(&top).arg("3M"));
        run(Command::new("qemu-io").args(["-f", "qcow2", "-c", "write -P 0x11 70000 20000"]).arg(&top));
        let (a, b) = (d.path().join("a.raw"), d.path().join("b.raw"));
        convert_to_raw(&top, &a).unwrap();
        run(Command::new("qemu-img").args(["convert", "-f", "qcow2", "-O", "raw"]).arg(&top).arg(&b));
        assert_eq!(sha(&a), sha(&b));
        // zstd compression, when this qemu has it
        let z = d.path().join("z.qcow2");
        let o = Command::new("qemu-img")
            .args(["convert", "-c", "-O", "qcow2", "-o", "compression_type=zstd"])
            .arg(&raw)
            .arg(&z)
            .output()
            .unwrap();
        if o.status.success() {
            convert_to_raw(&z, &a).unwrap();
            assert_eq!(sha(&a), sha(&raw));
        }
        // a plain raw file passes through
        assert_eq!(info(&raw).unwrap().format, "raw");
        convert_to_raw(&raw, &a).unwrap();
        assert_eq!(sha(&a), sha(&raw));
    }

    #[test]
    fn big_virtual_sizes_are_valid() {
        if !have_qemu() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        let ov = d.path().join("big.qcow2");
        let size = 3u64 << 40; // 3 TiB: the L1 table fills most of a cluster
        let base = d.path().join("b.raw");
        std::fs::write(&base, b"x").unwrap();
        create_overlay(&ov, base.to_str().unwrap(), "raw", size).unwrap();
        run(Command::new("qemu-img").arg("check").arg(&ov));
        assert_eq!(qinfo(&ov)["virtual-size"], size);
        grow(&ov, 4 << 40).unwrap();
        assert!(grow(&ov, 5 << 40).is_err());
    }

    #[test]
    fn refuses_what_it_does_not_model() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x");
        let mut junk = b"QFI\xfb\0\0\0\x09".to_vec();
        junk.resize(512, 0);
        std::fs::write(&p, junk).unwrap();
        assert!(info(&p).is_err());
        let ov = d.path().join("o.qcow2");
        create_overlay(&ov, "/nope", "raw", 1 << 20).unwrap();
        // snapshots flagged
        let f = OpenOptions::new().write(true).open(&ov).unwrap();
        f.write_all_at(&1u32.to_be_bytes(), 60).unwrap();
        assert!(grow(&ov, 2 << 20).is_err());
        assert!(convert_to_raw(&ov, &d.path().join("o.raw")).is_err());
    }
}
