//! Windows: the zone of a downloaded archive reaches every file extracted from it, in every format
//! and on both engine paths, and an archive without a mark leaves nothing behind. See
//! `engine::quarantine`.
#![cfg(windows)]

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cram_core::engine;
use cram_core::format::{Codec, Format};
use cram_core::progress::NullSink;
use cram_core::secret::NoPassword;
use cram_core::writer::CreateOptions;
use cram_core::ExtractOptions;

/// What a browser leaves on a download: the zone, and where it came from.
const DOWNLOADED: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://example.com/q.zip\r\n";
/// What every extracted file should carry: the zone and nothing else.
const ZONE_3: &[u8] = b"[ZoneTransfer]\r\nZoneId=3\r\n";

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cram-zone-{}-{}", std::process::id(), tag));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn stream(p: &Path) -> OsString {
    let mut s = p.as_os_str().to_os_string();
    s.push(":Zone.Identifier");
    s
}

/// The stream at `p`, or `None`. Works on a directory too, which `the_reader_sees_a_directory_mark`
/// holds it to.
fn mark_of(p: &Path) -> Option<Vec<u8>> {
    fs::read(stream(p)).ok()
}

fn set_mark(p: &Path, value: &[u8]) {
    fs::write(stream(p), value).unwrap();
    assert_eq!(
        mark_of(p).as_deref(),
        Some(value),
        "the fixture must carry the mark"
    );
}

/// A small file (batched on the tar path), a 5 MiB one (over tar's 4 MiB batch limit, so streamed),
/// and a script two directories down.
fn make_archive(dir: &Path, fmt: Format, name: &str) -> PathBuf {
    let data = dir.join("data");
    fs::create_dir_all(data.join("tools/bin")).unwrap();
    fs::write(data.join("a.txt"), b"alpha ".repeat(100)).unwrap();
    fs::write(
        data.join("big.bin"),
        (0..5u32 << 20)
            .map(|i| (i * 7 + i / 251) as u8)
            .collect::<Vec<_>>(),
    )
    .unwrap();
    fs::write(data.join("tools/bin/run.bat"), b"@echo x\r\n").unwrap();
    let archive = dir.join(name);
    engine::create::create(&archive, fmt, &[data], CreateOptions::default(), &NullSink)
        .expect("create");
    archive
}

/// Every path under `root`, `root` itself excluded.
fn walk(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p.clone());
            }
            out.push(p);
        }
    }
    out.sort();
    out
}

fn formats() -> [(Format, &'static str); 4] {
    [
        (Format::zip(), "q.zip"),
        (Format::sevenz(), "q.7z"),
        (Format::cram(Codec::None), "q.cram"),
        (Format::tar(Codec::None), "q.tar"),
    ]
}

fn extract(archive: &Path, out: &Path) -> u64 {
    engine::extract(
        archive,
        out,
        Arc::new(NoPassword),
        ExtractOptions::default(),
        &NullSink,
    )
    .unwrap()
    .extracted
}

/// The assertions below say "no directory is marked". That only means something if a marked
/// directory would be seen.
#[test]
fn the_reader_sees_a_directory_mark() {
    let dir = scratch("reader");
    assert_eq!(mark_of(&dir), None);
    set_mark(&dir, ZONE_3);
}

#[test]
fn a_marked_archive_marks_every_file_and_no_directory() {
    for (fmt, name) in formats() {
        let dir = scratch(&format!("all-{name}"));
        let archive = make_archive(&dir, fmt, name);
        set_mark(&archive, DOWNLOADED);
        let out = dir.join("out");
        assert_eq!(extract(&archive, &out), 3, "{name}: three files");
        let paths = walk(&out);
        // data, data/tools, data/tools/bin, and three files.
        assert_eq!(paths.len(), 6, "{name}: {paths:?}");
        for p in &paths {
            let want = (!p.is_dir()).then_some(ZONE_3);
            assert_eq!(mark_of(p).as_deref(), want, "{name}: {}", p.display());
        }
    }
}

#[test]
fn an_unmarked_archive_marks_nothing() {
    for (fmt, name) in formats() {
        let dir = scratch(&format!("none-{name}"));
        let archive = make_archive(&dir, fmt, name);
        assert_eq!(mark_of(&archive), None);
        let out = dir.join("out");
        assert_eq!(extract(&archive, &out), 3, "{name}: three files");
        let paths = walk(&out);
        assert_eq!(paths.len(), 6, "{name}: {paths:?}");
        for p in &paths {
            assert_eq!(mark_of(p), None, "{name}: {}", p.display());
        }
    }
}

/// The zone is the archive's own, not always the Internet's.
#[test]
fn the_archive_s_zone_is_the_one_written() {
    for (fmt, name) in formats() {
        let dir = scratch(&format!("zone4-{name}"));
        let archive = make_archive(&dir, fmt, name);
        set_mark(&archive, b"[ZoneTransfer]\r\nZoneId=4\r\n");
        let out = dir.join("out");
        extract(&archive, &out);
        assert_eq!(
            mark_of(&out.join("data/tools/bin/run.bat")).as_deref(),
            Some(&b"[ZoneTransfer]\r\nZoneId=4\r\n"[..]),
            "{name}"
        );
    }
}

/// A file the user already had gets the archive's content and so its zone, in place of whatever
/// stream it carried. A file of theirs the archive does not name is left as it was.
#[test]
fn an_overwritten_file_takes_the_archive_s_zone() {
    for (fmt, name) in formats() {
        let dir = scratch(&format!("over-{name}"));
        let archive = make_archive(&dir, fmt, name);
        set_mark(&archive, DOWNLOADED);
        let out = dir.join("out");
        fs::create_dir_all(out.join("data")).unwrap();
        fs::write(out.join("data/a.txt"), b"the user's").unwrap();
        set_mark(
            &out.join("data/a.txt"),
            b"[ZoneTransfer]\r\nZoneId=1\r\nReferrerUrl=https://intranet.example/somewhere\r\n",
        );
        fs::write(out.join("data/theirs.txt"), b"not in the archive").unwrap();
        extract(&archive, &out);
        assert_eq!(
            fs::read(out.join("data/a.txt")).unwrap(),
            b"alpha ".repeat(100)
        );
        assert_eq!(
            mark_of(&out.join("data/a.txt")).as_deref(),
            Some(ZONE_3),
            "{name}"
        );
        assert_eq!(
            mark_of(&out.join("data/theirs.txt")),
            None,
            "{name}: theirs"
        );
    }
}
