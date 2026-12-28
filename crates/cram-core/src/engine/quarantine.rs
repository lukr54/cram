//! Passing a download's mark on from an archive to what is extracted from it.
//!
//! **macOS.** A browser marks what it downloads with the `com.apple.quarantine` extended attribute,
//! and Gatekeeper checks an app or script carrying it the first time it is opened. An extractor that
//! drops the mark hands the user unmarked executables from an archive that was marked, so Gatekeeper
//! never sees them.
//!
//! Measured on macOS 26.5.1 with a marked zip and tar: `unzip`, `ditto -x -k` and `bsdtar` each
//! copied the archive's value byte for byte onto every file and every directory they extracted,
//! the inside of an `.app` bundle included. Cram 1.3.2 marked none of them. This does what they do.
//!
//! **Windows.** The mark is an alternate data stream on the file, `Zone.Identifier`, holding the
//! zone the file came from (`ZoneId=3` is the Internet). Windows and Office decide from it how far
//! to trust a file: Office blocks the macros of a marked document, for one. Cram through 2.0.1
//! wrote no such stream, so what came out of a downloaded archive looked like a file made on this
//! machine (reported as GHSA-7234-4wfv-ppp6).
//!
//! Measured on Windows 11 build 26300 with a marked zip: Explorer's zip folder put a stream on
//! every file it extracted and on no directory. It wrote the archive's zone and a `ReferrerUrl`
//! naming the archive's own path, and carried over neither the `ReferrerUrl` nor the `HostUrl` the
//! archive had. This writes the zone and nothing else, on files only: the address a download came
//! from, and the folder it was saved in, are the user's own history, and extracted files get passed
//! on.
//!
//! Everything here is a no-op on other platforms, and when the archive carries no mark.

use std::path::Path;

/// The archive's mark, if it has one, to put on everything extracted from it. On macOS the
/// quarantine value as read; on Windows the `Zone.Identifier` stream to write.
#[derive(Default, Clone)]
pub struct Mark(Option<Vec<u8>>);

impl Mark {
    /// Read the mark of the archive at `path`. Absent, unreadable or on another platform: none.
    pub fn of(path: &Path) -> Self {
        Mark(imp::read(path))
    }

    /// Whether there is anything to apply.
    pub fn is_set(&self) -> bool {
        self.0.is_some()
    }

    /// Apply to a file we hold open at `path`. Best-effort, like the mtime: a volume that refuses
    /// extended attributes or named streams is not a reason to fail an extraction. macOS writes
    /// through the handle; Windows opens the stream by the file's name.
    pub fn apply_open(&self, file: &std::fs::File, path: &Path) {
        if let Some(v) = &self.0 {
            imp::write_open(file, path, v);
        }
    }

    /// Apply to a path, without following a symbolic link. Used for directories, which only macOS
    /// marks.
    pub fn apply_path(&self, path: &Path) {
        if let Some(v) = &self.0 {
            imp::write_path(path, v);
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    const NAME: &[u8] = b"com.apple.quarantine\0";

    fn cpath(p: &Path) -> Option<CString> {
        CString::new(p.as_os_str().as_bytes()).ok()
    }

    pub fn read(path: &Path) -> Option<Vec<u8>> {
        let p = cpath(path)?;
        // The value is a short `flags;time;agent;uuid` string; 4 KiB is far beyond any seen, and a
        // value that does not fit (ERANGE) is treated as absent rather than truncated.
        let mut buf = vec![0u8; 4096];
        // SAFETY: both strings are NUL-terminated and `buf` is valid for `buf.len()` bytes.
        let n = unsafe {
            libc::getxattr(
                p.as_ptr(),
                NAME.as_ptr().cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                0,
            )
        };
        if n < 0 {
            return None;
        }
        buf.truncate(n as usize);
        Some(buf)
    }

    pub fn write_open(file: &std::fs::File, _path: &Path, v: &[u8]) {
        // SAFETY: the descriptor is open for the life of `file`; `v` is valid for its length.
        unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                NAME.as_ptr().cast(),
                v.as_ptr().cast(),
                v.len(),
                0,
                0,
            );
        }
    }

    pub fn write_path(path: &Path, v: &[u8]) {
        let Some(p) = cpath(path) else { return };
        // SAFETY: as above.
        unsafe {
            libc::setxattr(
                p.as_ptr(),
                NAME.as_ptr().cast(),
                v.as_ptr().cast(),
                v.len(),
                0,
                libc::XATTR_NOFOLLOW,
            );
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;

    /// Open a link itself rather than what it names, so that a link swapped in at the path after
    /// the file was created gets the stream and its target does not.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    /// Far more than a zone line needs. A stream longer than this is read as far as here.
    const READ_CAP: u64 = 64 << 10;

    /// The Internet zone: what a browser writes on a download.
    const INTERNET: u8 = 3;

    /// The name of `path`'s `Zone.Identifier` stream. A bare one-letter name gets `.\` in front,
    /// because `a:Zone.Identifier` on its own names a file on drive A.
    pub(super) fn stream_of(path: &Path) -> OsString {
        let bare = path.parent().is_none_or(|d| d.as_os_str().is_empty());
        let mut s = OsString::new();
        if bare {
            s.push(".\\");
        }
        s.push(path.as_os_str());
        s.push(":Zone.Identifier");
        s
    }

    /// The zone a `Zone.Identifier` stream names, 0 to 4. A stream with no `ZoneId` line, or with a
    /// number that is not a zone, counts as the Internet: the archive was marked, and guessing a
    /// more trusted zone would drop the warning. NUL bytes are skipped so that a stream written as
    /// UTF-16 reads the same as one written as ANSI.
    pub(super) fn zone_of(raw: &[u8]) -> u8 {
        let text: Vec<u8> = raw.iter().copied().filter(|b| *b != 0).collect();
        String::from_utf8_lossy(&text)
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once('=')?;
                if !key.trim().eq_ignore_ascii_case("ZoneId") {
                    return None;
                }
                value.trim().parse::<u8>().ok()
            })
            .filter(|zone| *zone <= 4)
            .unwrap_or(INTERNET)
    }

    /// The stream to write for `zone`, in the form Windows writes it.
    pub(super) fn stream_for(zone: u8) -> Vec<u8> {
        format!("[ZoneTransfer]\r\nZoneId={zone}\r\n").into_bytes()
    }

    /// Any failure to open or read the stream is "no mark", whatever the error: a file system with
    /// no named streams has its own answer to the name, and none of them means the archive was
    /// downloaded.
    pub fn read(path: &Path) -> Option<Vec<u8>> {
        let mut raw = Vec::new();
        File::open(stream_of(path))
            .ok()?
            .take(READ_CAP)
            .read_to_end(&mut raw)
            .ok()?;
        Some(stream_for(zone_of(&raw)))
    }

    pub fn write_open(_file: &File, path: &Path, v: &[u8]) {
        let _ = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(stream_of(path))
            .and_then(|mut stream| stream.write_all(v));
    }

    pub fn write_path(_: &Path, _: &[u8]) {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_zone_is_read_whatever_surrounds_it() {
            let rows: [(&[u8], u8); 9] = [
                (b"[ZoneTransfer]\r\nZoneId=3\r\n", 3),
                (
                    b"[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://a/\r\nHostUrl=https://a/b.zip\r\n",
                    3,
                ),
                (b"[ZoneTransfer]\nzoneid = 4\n", 4),
                (b"[ZoneTransfer]\r\nZoneId=0\r\n", 0),
                (b"[ZoneTransfer]\r\nHostUrl=https://a/?ZoneId=1\r\nZoneId=2\r\n", 2),
                // Marked, but with nothing that says which zone: the Internet.
                (b"[ZoneTransfer]\r\n", 3),
                (b"", 3),
                (b"[ZoneTransfer]\r\nZoneId=9\r\n", 3),
                (b"[ZoneTransfer]\r\nZoneId=local\r\n", 3),
            ];
            for (raw, zone) in rows {
                assert_eq!(zone_of(raw), zone, "{:?}", String::from_utf8_lossy(raw));
            }
            let utf16: Vec<u8> = "\u{feff}[ZoneTransfer]\r\nZoneId=1\r\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            assert_eq!(zone_of(&utf16), 1, "UTF-16");
        }

        #[test]
        fn the_written_stream_reads_back_as_its_zone() {
            for zone in 0..=4 {
                assert_eq!(zone_of(&stream_for(zone)), zone);
            }
            assert_eq!(stream_for(3), b"[ZoneTransfer]\r\nZoneId=3\r\n");
        }

        fn scratch(tag: &str) -> std::path::PathBuf {
            let d = std::env::temp_dir().join(format!("cram-zone-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        #[test]
        fn a_mark_is_read_from_a_file_and_written_to_another() {
            let d = scratch("rw");
            let archive = d.join("archive.zip");
            std::fs::write(&archive, b"x").unwrap();
            assert_eq!(read(&archive), None, "no stream, no mark");
            std::fs::write(
                stream_of(&archive),
                b"[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://a/b.zip\r\n",
            )
            .unwrap();
            let mark = read(&archive).expect("the stream is there");
            assert_eq!(mark, b"[ZoneTransfer]\r\nZoneId=3\r\n");

            let out = d.join("out.bat");
            let f = File::create(&out).unwrap();
            write_open(&f, &out, &mark);
            drop(f);
            assert_eq!(std::fs::read(stream_of(&out)).unwrap(), mark);
            // Over a stream that was already there, and longer.
            std::fs::write(
                stream_of(&out),
                b"[ZoneTransfer]\r\nZoneId=1\r\nstale=yes\r\n",
            )
            .unwrap();
            write_open(&File::open(&out).unwrap(), &out, &mark);
            assert_eq!(std::fs::read(stream_of(&out)).unwrap(), mark);
            let _ = std::fs::remove_dir_all(&d);
        }

        /// A junction stands in for a link here because making one needs no privilege. Without the
        /// flag the same open goes through it, which the second half shows.
        #[test]
        fn a_link_at_the_path_gets_the_stream_and_its_target_does_not() {
            let d = scratch("link");
            let target = d.join("target");
            std::fs::create_dir(&target).unwrap();
            let link = d.join("link");
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(made.status.success(), "mklink /J: {made:?}");

            // The handle is unused on Windows; any open file will do.
            let any = File::create(d.join("any")).unwrap();
            write_open(&any, &link, &stream_for(3));
            assert!(
                std::fs::read(stream_of(&target)).is_err(),
                "the target was written through the link"
            );

            std::fs::write(stream_of(&link), stream_for(3)).unwrap();
            assert_eq!(
                std::fs::read(stream_of(&target)).unwrap(),
                stream_for(3),
                "control: a plain open does go through"
            );
            let _ = std::fs::remove_dir(&link);
            let _ = std::fs::remove_dir_all(&d);
        }

        #[test]
        fn a_bare_name_cannot_be_read_as_a_drive() {
            assert_eq!(stream_of(Path::new("a")), ".\\a:Zone.Identifier");
            assert_eq!(stream_of(Path::new("a.zip")), ".\\a.zip:Zone.Identifier");
            assert_eq!(stream_of(Path::new("out\\a")), "out\\a:Zone.Identifier");
            assert_eq!(
                stream_of(Path::new("C:\\out\\a")),
                "C:\\out\\a:Zone.Identifier"
            );
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    use std::path::Path;
    pub fn read(_: &Path) -> Option<Vec<u8>> {
        None
    }
    pub fn write_open(_: &std::fs::File, _: &Path, _: &[u8]) {}
    pub fn write_path(_: &Path, _: &[u8]) {}
}
