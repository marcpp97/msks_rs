//! `msks cp`: a tar stream built and unpacked by msks itself on both sides
//! (like `docker cp`; no `tar`, `rsync` or `ssh` anywhere). The host streams a
//! tar to `msks-guestd --tar-put DST`, or reads one from `--tar-get SRC`.
//!
//! Naming follows `cp -r`/`rsync`: the source's basename is the top entry;
//! a source ending in `/` (contents mode) has no top entry. On the way in:
//! an existing directory, a destination ending in `/` and contents mode put
//! the entries inside it; otherwise the single top entry is renamed to the
//! destination (its parent must exist).

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

fn other(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

/// Write `src` as a tar stream. `contents`: a directory's entries without the
/// directory itself. `follow`: store what symlinks point at, not the links.
pub fn pack<W: Write>(src: &Path, contents: bool, follow: bool, w: W) -> io::Result<()> {
    let mut b = tar::Builder::new(w);
    b.follow_symlinks(follow);
    let meta = if follow { std::fs::metadata(src)? } else { std::fs::symlink_metadata(src)? };
    if contents {
        if !meta.is_dir() {
            return Err(other(format!("{}: a trailing / needs a directory", src.display())));
        }
        for e in std::fs::read_dir(src)? {
            let e = e?;
            add(&mut b, &e.path(), Path::new(&e.file_name()), follow)?;
        }
    } else {
        let name = src
            .file_name()
            .ok_or_else(|| other(format!("{}: no file name (use a trailing / for contents)", src.display())))?;
        add(&mut b, src, Path::new(name), follow)?;
    }
    b.finish()
}

fn add<W: Write>(b: &mut tar::Builder<W>, path: &Path, name: &Path, follow: bool) -> io::Result<()> {
    let m = if follow { std::fs::metadata(path)? } else { std::fs::symlink_metadata(path)? };
    if m.is_dir() {
        b.append_dir_all(name, path)
    } else {
        b.append_path_with_name(path, name)
    }
}

/// Unpack a tar stream for destination `dst` (rules in the module doc).
/// Every entry goes through `unpack_in`, which refuses `..`, absolute paths and
/// writing through a symlink that leaves the target: a guest cannot plant
/// files outside what the host named.
pub fn unpack<R: Read>(dst: &Path, dst_has_slash: bool, contents: bool, r: R) -> io::Result<()> {
    let mut ar = tar::Archive::new(r);
    ar.set_preserve_permissions(true);
    if contents || dst_has_slash || dst.is_dir() {
        std::fs::create_dir_all(dst)?;
        return extract(&mut ar, dst);
    }
    // Rename the single top entry to `dst`: unpack beside it, then move.
    let parent = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Err(other(format!("{}: no such directory", parent.display())));
    }
    let stage = parent.join(format!(".msks-cp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage);
    std::fs::create_dir(&stage)?;
    let res = (|| {
        extract(&mut ar, &stage)?;
        let mut it = std::fs::read_dir(&stage)?;
        let top = it.next().ok_or_else(|| other("nothing to copy"))??;
        if it.next().is_some() {
            return Err(other("more than one top entry"));
        }
        if dst.symlink_metadata().is_ok() {
            std::fs::remove_file(dst)?;
        }
        std::fs::rename(top.path(), dst)
    })();
    let _ = std::fs::remove_dir_all(&stage);
    res
}

fn extract<R: Read>(ar: &mut tar::Archive<R>, base: &Path) -> io::Result<()> {
    for e in ar.entries()? {
        let mut e = e?;
        let name = e.path()?.into_owned();
        if !e.unpack_in(base)? {
            return Err(other(format!("refused unsafe path in the archive: {}", name.display())));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("d/sub")).unwrap();
        fs::write(root.join("d/a.txt"), "A").unwrap();
        fs::write(root.join("d/sub/b.txt"), "B").unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("d/link")).unwrap();
    }

    fn roundtrip(src: &Path, contents: bool, follow: bool, dst: &Path, slash: bool) -> io::Result<()> {
        let mut buf = Vec::new();
        pack(src, contents, follow, &mut buf)?;
        unpack(dst, slash, contents, &buf[..])
    }

    #[test]
    fn a_directory_lands_inside_an_existing_directory_and_keeps_links() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path());
        fs::create_dir(t.path().join("out")).unwrap();
        roundtrip(&t.path().join("d"), false, false, &t.path().join("out"), false).unwrap();
        assert_eq!(fs::read_to_string(t.path().join("out/d/sub/b.txt")).unwrap(), "B");
        assert_eq!(fs::read_link(t.path().join("out/d/link")).unwrap(), Path::new("a.txt"));
    }

    #[test]
    fn contents_mode_has_no_top_entry_and_follow_stores_targets() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path());
        roundtrip(&t.path().join("d"), true, true, &t.path().join("new/"), true).unwrap();
        assert_eq!(fs::read_to_string(t.path().join("new/a.txt")).unwrap(), "A");
        assert!(!fs::symlink_metadata(t.path().join("new/link")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(t.path().join("new/link")).unwrap(), "A");
    }

    #[test]
    fn a_file_is_renamed_to_a_new_name_and_replaces_an_old_file() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path());
        let dst = t.path().join("copy.txt");
        roundtrip(&t.path().join("d/a.txt"), false, false, &dst, false).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "A");
        fs::write(t.path().join("d/a.txt"), "A2").unwrap();
        roundtrip(&t.path().join("d/a.txt"), false, false, &dst, false).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "A2");
        // The staging directory is gone.
        assert!(fs::read_dir(t.path()).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().starts_with(".msks-cp")));
    }

    #[test]
    fn a_missing_parent_is_an_error_and_a_hostile_archive_is_refused() {
        let t = tempfile::tempdir().unwrap();
        tree(t.path());
        assert!(roundtrip(&t.path().join("d/a.txt"), false, false, &t.path().join("nope/x"), false).is_err());
        // An entry that climbs out of the destination.
        let mut raw = Vec::new();
        {
            let mut b = tar::Builder::new(&mut raw);
            let mut h = tar::Header::new_gnu();
            h.set_size(1);
            h.set_mode(0o644);
            h.set_cksum();
            // `set_path` refuses `..`, so write the name bytes directly.
            h.as_old_mut().name[..8].copy_from_slice(b"../evil\0");
            h.set_cksum();
            b.append(&h, &b"x"[..]).unwrap();
            b.finish().unwrap();
        }
        let out = t.path().join("out");
        fs::create_dir(&out).unwrap();
        assert!(unpack(&out, true, true, &raw[..]).is_err());
        assert!(!t.path().join("evil").exists());
    }
}
