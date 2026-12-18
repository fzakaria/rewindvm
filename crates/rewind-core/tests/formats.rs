//! Samples of the file formats rewind writes and later builds must read:
//! a run's manifest, its trace and its keyframes, and the page store. Each
//! sample under tests/formats/ is named for the version of its format, and
//! its BLAKE3 hash is pinned below.
//!
//! The sample of each format's current version must read and write back
//! byte for byte, so changing what a format holds without changing its
//! version fails here. A sample never changes once its version is
//! released: a new format is a new version with a sample of its own, and
//! the old samples stay, for the code that reads old versions to be tested
//! against. `REWIND_WRITE_SAMPLES=1` writes the samples of the current
//! versions that the tests make up (the keyframe and the store); the
//! manifest and the trace are copied from a run recorded with the build.

use std::fs;
use std::path::{Path, PathBuf};

use rewind_core::keyframes::{self, KEYFRAME_VERSION};
use rewind_store::{STORE_VERSION, Store, hex};
use rewind_trace::manifest::{MANIFEST_VERSION, Manifest};
use rewind_trace::{TRACE_VERSION, TraceWriter};
use rewind_vmm::snapshot::Keyframe;

/// Every sample file, by its path under tests/formats/, and the BLAKE3
/// hash of its contents.
const SAMPLES: &[(&str, &str)] = &[
    (
        "keyframe-1.kf",
        "13b493d68a226b3ded464eed2be9d71163bf0839f00846b7537bb208cc5ba870",
    ),
    (
        "keyframe-2.kf",
        "1f359abd2bde91ab5c2580b7645c9ea4416dffbacc1b25f1d3bc19cf2047a7f9",
    ),
    (
        "keyframe-3.kf",
        "cc6623ae34de33668913a899404ffed1464c435b2160a1888cb6ec18e7083637",
    ),
    (
        "keyframe-4.kf",
        "2134603807aef7328b8433dbd675aabd4b485cab8aebcca16846bd26c9de157e",
    ),
    (
        "manifest-2.json",
        "1760004634e87ae88359afd7e683f4b59f31070f3a4e2bdad7cafbf076eb29d2",
    ),
    (
        "manifest-3.json",
        "a560684a6120a25c8e5380c0d64954dbee10cbfca9359f56114c699e8d94288a",
    ),
    (
        "manifest-4.json",
        "12b95a14cb8935932fc8ff2167bcfea842e55a683d1c7536af1ae7b3175cfbf8",
    ),
    (
        "manifest-5.json",
        "daac67689a299adb07f5f1b0d3dd3895dfe2069cf3a5c1cf8ac50a99b1b37489",
    ),
    (
        "manifest-6.json",
        "d648c14b51a099cd61b895da1d08a54c30b9ae21cd2c14fccc505ce2046ec8ac",
    ),
    (
        "store-1/format",
        "50cc1102b1c612e6962547aacdcef9a400d4416ef8dd9388e885991853c400c9",
    ),
    (
        "store-1/index",
        "835336a3f0bea20251acec562fc21bdbd769fefa9694b30d7c3cdd706d4c772a",
    ),
    (
        "store-1/packs/00000000.pack",
        "c00a0ce8a2fbfe0187afdf64f2ae2b53ce2c897f53519903865ffa0d53870515",
    ),
    (
        "trace-1.bin",
        "5c4753ae7fe3ee9005df25ae8a09a9fd731c92c99c0383dd413f903ba7638017",
    ),
    (
        "trace-2.bin",
        "703a11e6ba881a86371055053adee1ed4030862ee5e198c9e250b4c7f378b47d",
    ),
];

/// The environment variable that has the tests write the samples they
/// make up.
const WRITE_SAMPLES: &str = "REWIND_WRITE_SAMPLES";

/// The pages the store sample holds, each a page of one byte repeated.
const STORE_FILLS: [u8; 2] = [0x11, 0x22];
const PAGE: usize = 4096;

fn samples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/formats")
}

fn manifest_sample() -> PathBuf {
    manifest_sample_of(MANIFEST_VERSION)
}

fn manifest_sample_of(version: u32) -> PathBuf {
    samples().join(format!("manifest-{version}.json"))
}

fn trace_sample() -> PathBuf {
    samples().join(format!("trace-{TRACE_VERSION}.bin"))
}

fn keyframe_sample() -> PathBuf {
    samples().join(format!("keyframe-{KEYFRAME_VERSION}.kf"))
}

fn store_sample() -> PathBuf {
    samples().join(format!("store-{STORE_VERSION}"))
}

/// The files of the store sample that are its format: the format file,
/// the index and the pack. Opening a store adds locks, which are not.
const STORE_FILES: [&str; 3] = ["format", "index", "packs/00000000.pack"];

/// The keyframe the keyframe sample holds: every field its default but the
/// step, the parent, a few pages, the monitor idle flag, and VirtIO v1 + v2
/// devices so v4 encodes the idle flag alongside the full 9-device VirtIO
/// extension trailer while v3 encodes 9-device VirtIO state, v2 encodes
/// 6-device v1 VirtIO state, and v1 encodes the standalone base format.
fn sample_keyframe() -> Keyframe {
    let mut kf = Keyframe::default();
    kf.step = 4096;
    kf.parent = Some(2048);
    kf.pages = vec![(0, [1; 32]), (7, [2; 32])];
    kf.set_monitor_idle(true);
    kf.set_virtio_state(rewind_vmm::virtio_mmio::VirtioDevicesSnapshot {
        fs: Some(rewind_vmm::virtio_fs::VirtioFs::new(0x1000_0000, 4 << 20)),
        blk: Some(rewind_vmm::virtio_blk::VirtioBlk::new(16 << 20).snapshot()),
        console: Some(rewind_vmm::virtio_console::VirtioConsole::new().snapshot()),
        rng: Some(rewind_vmm::virtio_rng::VirtioRng::new([7u8; 32]).snapshot()),
        ..Default::default()
    });
    kf
}

fn page(fill: u8) -> Vec<u8> {
    vec![fill; PAGE]
}

/// The made-up samples, written when asked for, once however many tests
/// ask.
fn write_samples_if_asked() {
    static WRITTEN: std::sync::Once = std::sync::Once::new();
    if std::env::var_os(WRITE_SAMPLES).is_some() {
        WRITTEN.call_once(|| write_samples().expect("writing the samples"));
    }
}

fn write_samples() -> anyhow::Result<()> {
    fs::create_dir_all(samples())?;
    fs::write(keyframe_sample(), keyframes::encode(&sample_keyframe())?)?;
    let store = store_sample();
    let _ = fs::remove_dir_all(&store);
    let mut opened = Store::open(&store)?;
    for fill in STORE_FILLS {
        opened.put(&page(fill))?;
    }
    drop(opened);
    for entry in fs::read_dir(&store)? {
        let path = entry?.path();
        let keep = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| STORE_FILES.contains(&n));
        if path.is_file() && !keep {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Each sample is as it was checked in: its hash is the one pinned, and
/// every file under tests/formats/ has a pinned hash. A sample that
/// changed is a format changed without a new version.
#[test]
fn samples_are_as_they_were_checked_in() {
    write_samples_if_asked();
    let mut found = Vec::new();
    let mut dirs = vec![samples()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.strip_prefix(samples()).unwrap();
            found.push(name.to_str().unwrap().to_string());
        }
    }
    found.sort();
    let mut pinned: Vec<String> = SAMPLES.iter().map(|(name, _)| name.to_string()).collect();
    pinned.sort();

    let mut wrong = Vec::new();
    for name in &found {
        let got = hex(&Store::hash(&fs::read(samples().join(name)).unwrap()));
        match SAMPLES.iter().find(|(n, _)| n == name) {
            Some((_, want)) if *want == got => {}
            Some(_) => wrong.push(format!("{name} changed: now {got}")),
            None => wrong.push(format!("{name} is not pinned: (\"{name}\", \"{got}\"),")),
        }
    }
    for name in pinned.iter().filter(|n| !found.contains(n)) {
        wrong.push(format!("{name} is pinned but gone"));
    }
    assert!(
        wrong.is_empty(),
        "a released sample never changes; for a new format, bump its version and add a \
         sample of the new one:\n{}",
        wrong.join("\n")
    );
}

/// The manifest sample reads, and writes back as the same bytes, and
/// carries a verdict the engine judged.
#[test]
fn the_manifest_sample_reads_and_writes_back() {
    let bytes = fs::read(manifest_sample()).expect("a manifest sample of the current version");
    let manifest = Manifest::parse(&bytes).unwrap();
    assert_eq!(serde_json::to_vec_pretty(&manifest).unwrap(), bytes);
    assert!(manifest.verdict.is_final());
}

/// The trace sample's records read, and write back as the same bytes.
#[test]
fn the_trace_sample_reads_and_writes_back() {
    let path = trace_sample();
    let bytes = fs::read(&path).expect("a trace sample of the current version");
    let records = rewind_trace::records(&path).unwrap();
    assert!(!records.is_empty());
    rewind_trace::Trace::decode(&records).unwrap();
    let mut writer = TraceWriter::new(Vec::new());
    for (step, record) in &records {
        writer.record(*step, record).unwrap();
    }
    assert_eq!(writer.finish().unwrap(), bytes);
}

/// The keyframe sample reads as the keyframe it was made from, and writes
/// back as the same bytes.
#[test]
fn the_keyframe_sample_reads_and_writes_back() {
    write_samples_if_asked();
    let bytes = fs::read(keyframe_sample()).expect("a keyframe sample of the current version");
    let kf = keyframes::decode(&bytes).unwrap();
    let want = sample_keyframe();
    assert_eq!(
        (kf.step, kf.parent, &kf.pages),
        (want.step, want.parent, &want.pages)
    );
    assert_eq!(keyframes::encode(&kf).unwrap(), bytes);

    // Pre-VirtIO v1 keyframe sample decodes cleanly and re-encodes back as v1.
    let v1_bytes = fs::read(samples().join("keyframe-1.kf")).expect("v1 keyframe sample");
    let v1_kf = keyframes::decode(&v1_bytes).unwrap();
    assert_eq!(
        (v1_kf.step, v1_kf.parent, &v1_kf.pages),
        (want.step, want.parent, &want.pages)
    );
    assert_eq!(keyframes::encode(&v1_kf).unwrap(), v1_bytes);

    // 6-device VirtIO v2 keyframe sample decodes cleanly and re-encodes back as v2.
    let v2_bytes = fs::read(samples().join("keyframe-2.kf")).expect("v2 keyframe sample");
    let v2_kf = keyframes::decode(&v2_bytes).unwrap();
    assert_eq!(
        (v2_kf.step, v2_kf.parent, &v2_kf.pages),
        (want.step, want.parent, &want.pages)
    );
    assert!(v2_kf.virtio_state().fs.is_some());
    assert!(!v2_kf.virtio_state().has_v2_devices());
    assert!(!v2_kf.monitor_idle());
    assert_eq!(keyframes::encode(&v2_kf).unwrap(), v2_bytes);

    // 9-device VirtIO v3 keyframe sample decodes cleanly and re-encodes back as v3.
    let v3_bytes = fs::read(samples().join("keyframe-3.kf")).expect("v3 keyframe sample");
    let v3_kf = keyframes::decode(&v3_bytes).unwrap();
    assert_eq!(
        (v3_kf.step, v3_kf.parent, &v3_kf.pages),
        (want.step, want.parent, &want.pages)
    );
    assert!(v3_kf.virtio_state().has_v2_devices());
    assert!(!v3_kf.monitor_idle());
    assert_eq!(keyframes::encode(&v3_kf).unwrap(), v3_bytes);
}

/// A copy of the store sample opens, and gives back every page it holds.
#[test]
fn the_store_sample_gives_back_its_pages() {
    write_samples_if_asked();
    let copy = std::env::temp_dir().join(format!("rewind-store-sample-{}", std::process::id()));
    let _ = fs::remove_dir_all(&copy);
    for file in STORE_FILES {
        let to = copy.join(file);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::copy(store_sample().join(file), &to).expect("a store sample of the current version");
    }
    let store = Store::open(&copy).unwrap();
    let mut out = vec![0u8; PAGE];
    for fill in STORE_FILLS {
        store.get(&Store::hash(&page(fill)), &mut out).unwrap();
        assert_eq!(out, page(fill));
    }
    fs::remove_dir_all(&copy).unwrap();
}
