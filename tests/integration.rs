// SPDX-License-Identifier: Apache-2.0
//
// End-to-end tests: drive the built `ddp` binary and check the property that
// matters most — dedup followed by undedup reproduces the input byte for
// byte, across input shapes, both passes (normal and `-l`), and a range of
// chunk sizes.
//
// Every input is generated here at run time, in a fresh temp dir; no repo or
// home-directory files are read.

use std::process::{Command, Stdio};
use std::thread;

use tempfile::TempDir;

/// Runs the ddp binary with `args`, feeding `stdin` from a side thread so a
/// large stdout drains in parallel (no pipe-buffer deadlock). Returns the
/// captured stdout and whether ddp exited successfully.
fn run(args: &[&str], stdin: &[u8]) -> (Vec<u8>, bool) {
    use std::io::Write;
    let mut child = Command::new(env!("CARGO_BIN_EXE_ddp"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ddp");
    let mut sink = child.stdin.take().unwrap();
    let data = stdin.to_vec();
    let feeder = thread::spawn(move || {
        let _ = sink.write_all(&data);
        // dropping `sink` closes the pipe, signalling EOF
    });
    let out = child.wait_with_output().expect("wait for ddp");
    feeder.join().unwrap();
    (out.stdout, out.status.success())
}

/// Deterministic pseudo-random bytes (xorshift64) — unique, incompressible
/// test data with no external `rand` dependency.
fn pseudo(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed | 1;
    let mut v = Vec::with_capacity(len);
    for _ in 0..len {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        v.push((s >> 24) as u8);
    }
    v
}

/// `block` repeated `n` times — heavily deduplicable data.
fn repeated(seed: u64, block_len: usize, n: usize) -> Vec<u8> {
    let block = pseudo(seed, block_len);
    let mut v = Vec::with_capacity(block_len * n);
    for _ in 0..n {
        v.extend_from_slice(&block);
    }
    v
}

/// dedup `data` to a file, undedup it back, assert the result is identical.
/// `extra` adds flags to the dedup step only (undedup needs none — the .ddp
/// format is self-describing).
fn assert_roundtrip(label: &str, data: &[u8], extra: &[&str]) {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("input");
    let ddp = dir.path().join("input.ddp");
    let restored = dir.path().join("restored");
    std::fs::write(&input, data).unwrap();

    let mut dargs = vec!["-d", input.to_str().unwrap(), "-o", ddp.to_str().unwrap()];
    dargs.extend_from_slice(extra);
    assert!(run(&dargs, b"").1, "{label}: dedup failed");

    assert!(
        run(
            &["-u", ddp.to_str().unwrap(), "-o", restored.to_str().unwrap()],
            b"",
        )
        .1,
        "{label}: undedup failed"
    );

    let got = std::fs::read(&restored).unwrap();
    assert!(got == data, "{label}: restored data differs from the original");
}

#[test]
fn roundtrip_empty() {
    assert_roundtrip("empty", &[], &[]);
}

#[test]
fn roundtrip_tiny() {
    assert_roundtrip("tiny", b"hello, ddp", &[]);
}

#[test]
fn roundtrip_unique() {
    assert_roundtrip("unique", &pseudo(1, 700_000), &[]);
}

#[test]
fn roundtrip_with_duplicates() {
    assert_roundtrip("duplicates", &repeated(42, 64 * 1024, 24), &[]);
}

#[test]
fn roundtrip_low_mem() {
    assert_roundtrip("low-mem unique", &pseudo(7, 600_000), &["-l"]);
    assert_roundtrip("low-mem duplicates", &repeated(9, 50_000, 20), &["-l"]);
}

#[test]
fn roundtrip_custom_chunk_size() {
    assert_roundtrip("chunk 1M", &pseudo(3, 900_000), &["-c", "1M"]);
    assert_roundtrip("chunk 512", &pseudo(4, 200_000), &["-c", "512"]);
}

#[test]
fn roundtrip_real_tar() {
    // Honors the project rule of generating tars at test time. Builds a small
    // directory tree (with one duplicated file so the tar carries a real
    // repeat) and tars it. Skips cleanly if `tar` is not available.
    let dir = TempDir::new().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("sub")).unwrap();
    std::fs::write(tree.join("a.txt"), pseudo(1, 30_000)).unwrap();
    std::fs::write(tree.join("b.bin"), pseudo(2, 90_000)).unwrap();
    std::fs::write(tree.join("sub/a-copy.txt"), pseudo(1, 30_000)).unwrap();

    let tar = dir.path().join("archive.tar");
    let made = Command::new("tar")
        .args([
            "-cf",
            tar.to_str().unwrap(),
            "-C",
            dir.path().to_str().unwrap(),
            "tree",
        ])
        .status();
    match made {
        Ok(s) if s.success() => {}
        _ => {
            eprintln!("skipping roundtrip_real_tar: `tar` is unavailable");
            return;
        }
    }
    let data = std::fs::read(&tar).unwrap();
    assert_roundtrip("real tar", &data, &[]);
    assert_roundtrip("real tar (-l)", &data, &["-l"]);
}

#[test]
fn dedup_shrinks_duplicated_data() {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("dup");
    let ddp = dir.path().join("dup.ddp");
    let data = repeated(99, 64 * 1024, 32);
    std::fs::write(&input, &data).unwrap();
    assert!(run(&["-d", input.to_str().unwrap(), "-o", ddp.to_str().unwrap()], b"").1);

    let deduped = std::fs::metadata(&ddp).unwrap().len();
    assert!(
        deduped < data.len() as u64 / 2,
        "32x repeated block should dedup well below half: {deduped} vs {}",
        data.len()
    );
}

#[test]
fn low_mem_output_matches_normal() {
    // The `-l` two-pass scan must produce a byte-identical .ddp file.
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("in");
    let mut data = repeated(5, 40_000, 15);
    data.extend_from_slice(&pseudo(6, 130_000)); // a unique tail
    std::fs::write(&input, &data).unwrap();

    let normal = dir.path().join("normal.ddp");
    let lowmem = dir.path().join("lowmem.ddp");
    assert!(run(&["-d", input.to_str().unwrap(), "-o", normal.to_str().unwrap()], b"").1);
    assert!(run(&["-d", "-l", input.to_str().unwrap(), "-o", lowmem.to_str().unwrap()], b"").1);

    assert!(
        std::fs::read(&normal).unwrap() == std::fs::read(&lowmem).unwrap(),
        "-l output must be byte-identical to the normal pass"
    );
}

#[test]
fn output_starts_with_magic() {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("in");
    let ddp = dir.path().join("in.ddp");
    std::fs::write(&input, b"some bytes to deduplicate").unwrap();
    assert!(run(&["-d", input.to_str().unwrap(), "-o", ddp.to_str().unwrap()], b"").1);

    let bytes = std::fs::read(&ddp).unwrap();
    assert!(
        bytes.starts_with(b"DEDUPTR1"),
        "a ddp file must start with the format magic"
    );
}

#[test]
fn filter_mode_roundtrips_via_stdin_stdout() {
    let data = pseudo(11, 300_000);
    // dedup as a filter: stdin -> stdout
    let (ddp_bytes, ok) = run(&["-d"], &data);
    assert!(ok, "filter dedup failed");
    assert!(ddp_bytes.starts_with(b"DEDUPTR1"));

    // undedup reads stdin but its output must be a regular file (-o FILE).
    let dir = TempDir::new().unwrap();
    let restored = dir.path().join("restored");
    assert!(
        run(&["-u", "-o", restored.to_str().unwrap()], &ddp_bytes).1,
        "filter undedup failed"
    );
    assert!(std::fs::read(&restored).unwrap() == data);
}

#[test]
fn derived_output_names() {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("archive.tar");
    let original = pseudo(22, 120_000);
    std::fs::write(&input, &original).unwrap();

    // `-d archive.tar` derives `archive.tar.ddp`.
    assert!(run(&["-d", input.to_str().unwrap()], b"").1);
    let ddp = dir.path().join("archive.tar.ddp");
    assert!(ddp.exists(), "-d should derive <input>.ddp");

    // `-u archive.tar.ddp` derives `archive.tar` (remove the original first).
    std::fs::remove_file(&input).unwrap();
    assert!(run(&["-u", ddp.to_str().unwrap()], b"").1);
    assert!(input.exists(), "-u should derive <input> without .ddp");
    assert!(std::fs::read(&input).unwrap() == original);
}

#[test]
fn undedup_rejects_non_ddp_input() {
    let dir = TempDir::new().unwrap();
    let bogus = dir.path().join("bogus.ddp");
    let restored = dir.path().join("out");
    std::fs::write(&bogus, b"this is definitely not a ddp file").unwrap();
    assert!(
        !run(
            &["-u", bogus.to_str().unwrap(), "-o", restored.to_str().unwrap()],
            b"",
        )
        .1,
        "undedup of a non-ddp file must fail"
    );
}

#[test]
fn undedup_detects_corruption() {
    let dir = TempDir::new().unwrap();
    let input = dir.path().join("in");
    let ddp = dir.path().join("in.ddp");
    let restored = dir.path().join("restored");
    std::fs::write(&input, pseudo(77, 400_000)).unwrap();
    assert!(run(&["-d", input.to_str().unwrap(), "-o", ddp.to_str().unwrap()], b"").1);

    // Flip a byte well inside the record stream (past the 8-byte magic,
    // before the trailer): the whole-archive BLAKE3 check must catch it.
    let mut bytes = std::fs::read(&ddp).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&ddp, &bytes).unwrap();

    assert!(
        !run(
            &["-u", ddp.to_str().unwrap(), "-o", restored.to_str().unwrap()],
            b"",
        )
        .1,
        "undedup must reject a corrupted ddp file"
    );
}

#[test]
fn rejects_same_input_and_output() {
    let dir = TempDir::new().unwrap();
    let f = dir.path().join("same");
    std::fs::write(&f, b"data").unwrap();
    assert!(
        !run(&["-d", f.to_str().unwrap(), "-o", f.to_str().unwrap()], b"").1,
        "dedup must refuse identical input and output paths"
    );
}

#[test]
fn help_prints_usage_and_exits_zero() {
    let (out, ok) = run(&["-h"], b"");
    assert!(ok, "-h should exit 0");
    assert!(
        String::from_utf8_lossy(&out).contains("usage:"),
        "-h should print the usage text"
    );
}
