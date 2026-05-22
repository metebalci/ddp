// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Mete Balci <metebalci@gmail.com>
//
// ddp — content-defined deduplication for tar archives.
//
//   ddp [-d|-u] [-l] [-p] [-o OUTPUT] [-c SIZE] [INPUT]
//
// `-d` (default) splits the tar byte-stream into content-defined chunks
// (FastCDC), hashes each (BLAKE3), and writes every unique chunk once;
// repeats become small offset back-references. `-u` reverses it, reproducing
// the original tar byte-for-byte, verified by a whole-archive BLAKE3 checksum.

use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fastcdc::v2020::{FastCDC, StreamCDC};
use memmap2::{Advice, Mmap};

// ---- on-disk format -------------------------------------------------------
//
// [ MAGIC (8) ]              -- trailing digit is the format version
// [ records... ]
//   LITERAL   = 0x00, varint(len), len raw bytes
//   REFERENCE = 0x01, u64-le offset, varint(len)
//                offset = byte offset in the original tar where this chunk
//                first appeared (== its offset in the reconstructed output)
// [ TRAILER  = 0x02, u64-le original_size, BLAKE3 of original (32) ]
//
// The trailer is written last so `-d` can run as a single forward pass.

const MAGIC: &[u8; 8] = b"DEDUPTR1";

const TAG_LITERAL: u8 = 0x00;
const TAG_REFERENCE: u8 = 0x01;
const TAG_TRAILER: u8 = 0x02;

// Default average chunk size for `-d`, overridable with `-c`.
const DEFAULT_AVG_CHUNK: u32 = 8 * 1024;

// Allowed range for the average chunk size. Staying inside it guarantees the
// derived min (avg/4) and max (avg*4) satisfy all of FastCDC's internal
// assertions — outside it, `StreamCDC::new` panics.
const AVG_CHUNK_MIN: u32 = 256;
const AVG_CHUNK_MAX: u32 = 4 * 1024 * 1024;

// Sanity ceiling for a record length read from a (possibly corrupt) .ddp
// file. A legitimate chunk never exceeds the max chunk size (avg*4 <= 16 MiB).
const MAX_CHUNK_LEN: u64 = 64 * 1024 * 1024;

// How often the `-p` progress line is refreshed.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

const USAGE: &str = "\
ddp — content-defined deduplication for tar archives

usage:
  ddp [-d|-u] [-l] [-p] [-o OUTPUT] [-c SIZE] [INPUT]

  INPUT        input file (or -i INPUT); default: stdin
  -d           deduplicate (default)
  -u           undeduplicate
  -o OUTPUT    output file (default: derived from INPUT, else stdout)
  -c SIZE      average chunk size for -d, e.g. 16K, 1M  (default 8K)
  -l           low-memory dedup: a two-pass scan that indexes only repeated
               chunks; re-reads the input, spooling stdin to a temp file
  -p           show a one-line progress indicator on stderr
  -h, --help   show this help

examples:
  ddp -d backup.tar                    writes backup.tar.ddp
  ddp -u backup.tar.ddp                writes backup.tar
  tar -c DIR | ddp -d | dd of=/dev/st0
  dd if=/dev/st0 | ddp -u -o backup.tar
";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Dedup,
    Undedup,
}

struct Args {
    mode: Mode,
    input: Option<PathBuf>,
    output: Option<PathBuf>,
    avg_chunk: u32,
    progress: bool,
    low_mem: bool,
}

/// Reports SIGBUS — which truncation of an mmap'd input mid-run would raise —
/// with a clear message instead of the kernel's bare "Bus error".
extern "C" fn on_sigbus(_sig: libc::c_int) {
    // A signal handler may call only async-signal-safe functions.
    const MSG: &[u8] = b"ddp: bus error (SIGBUS) -- the input file may have been truncated or modified by another process while ddp was reading it\n";
    unsafe {
        libc::write(2, MSG.as_ptr() as *const libc::c_void, MSG.len());
        libc::_exit(135);
    }
}

fn install_sigbus_handler() {
    // SAFETY: `on_sigbus` calls only async-signal-safe functions.
    unsafe {
        libc::signal(libc::SIGBUS, on_sigbus as *const () as libc::sighandler_t);
    }
}

fn main() -> ExitCode {
    install_sigbus_handler();
    let raw: Vec<String> = env::args().skip(1).collect();
    let args = match parse_args(&raw) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("ddp: {msg}\n");
            eprint!("{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ddp: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Parses argv. `Ok(None)` means `-h`/`--help` was requested.
fn parse_args(raw: &[String]) -> Result<Option<Args>, String> {
    let mut mode: Option<Mode> = None;
    let mut input: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut avg_chunk = DEFAULT_AVG_CHUNK;
    let mut progress = false;
    let mut low_mem = false;

    let mut it = raw.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-d" => set_mode(&mut mode, Mode::Dedup)?,
            "-u" => set_mode(&mut mode, Mode::Undedup)?,
            "-p" => progress = true,
            "-l" => low_mem = true,
            "-i" => set_input(&mut input, it.next().ok_or("-i requires an argument")?)?,
            "-o" => output = Some(PathBuf::from(it.next().ok_or("-o requires an argument")?)),
            "-c" => avg_chunk = parse_size(it.next().ok_or("-c requires an argument")?)?,
            flag if flag.starts_with('-') => return Err(format!("unknown argument: {flag}")),
            _ => set_input(&mut input, arg)?,
        }
    }

    Ok(Some(Args {
        mode: mode.unwrap_or(Mode::Dedup),
        input,
        output,
        avg_chunk,
        progress,
        low_mem,
    }))
}

fn set_mode(slot: &mut Option<Mode>, m: Mode) -> Result<(), String> {
    match slot {
        Some(existing) if *existing != m => Err("-d and -u are mutually exclusive".into()),
        _ => {
            *slot = Some(m);
            Ok(())
        }
    }
}

/// Sets the input path from either `-i` or a bare positional argument,
/// rejecting a second input.
fn set_input(slot: &mut Option<PathBuf>, value: &str) -> Result<(), String> {
    if slot.is_some() {
        return Err("input specified more than once".into());
    }
    *slot = Some(PathBuf::from(value));
    Ok(())
}

/// Parses a size like `16384`, `16K`, or `1M` (suffixes K/M/G, 1024-based).
fn parse_size(s: &str) -> Result<u32, String> {
    let s = s.trim();
    let (digits, mult): (&str, u64) = match s.chars().last() {
        Some(c) if c.is_ascii_alphabetic() => {
            let m = match c.to_ascii_lowercase() {
                'k' => 1024,
                'm' => 1024 * 1024,
                'g' => 1024 * 1024 * 1024,
                _ => return Err(format!("invalid size suffix in '{s}' (use K, M, or G)")),
            };
            (s[..s.len() - 1].trim(), m)
        }
        _ => (s, 1),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("invalid chunk size: '{s}'"))?;
    let bytes = n
        .checked_mul(mult)
        .ok_or_else(|| format!("chunk size too large: '{s}'"))?;
    if bytes < AVG_CHUNK_MIN as u64 || bytes > AVG_CHUNK_MAX as u64 {
        return Err(format!(
            "chunk size must be between {AVG_CHUNK_MIN} and {AVG_CHUNK_MAX} bytes"
        ));
    }
    Ok(bytes as u32)
}

fn run(args: Args) -> Result<(), String> {
    let output = resolve_output(args.mode, &args.input, args.output)?;

    // undedup seeks back into its output, so the output must be a real file.
    if args.mode == Mode::Undedup {
        match &output {
            None => return Err("undedup output must be a regular file; pass -o FILE".into()),
            Some(p) if fs::metadata(p).is_ok_and(|m| !m.is_file()) => {
                return Err(format!(
                    "undedup output must be a regular file, not {} (it is read back to resolve references)",
                    p.display()
                ));
            }
            Some(_) => {}
        }
    }

    // Never let the output truncate the input.
    if let (Some(i), Some(o)) = (&args.input, &output) {
        if same_path(i, o) {
            return Err("input and output are the same file".into());
        }
    }

    match args.mode {
        Mode::Dedup => dedup(
            &args.input,
            &output,
            args.avg_chunk,
            args.progress,
            args.low_mem,
        )
        .map_err(|e| e.to_string()),
        Mode::Undedup => {
            let out = output.expect("undedup output presence checked above");
            undedup(&args.input, &out, args.progress).map_err(|e| e.to_string())
        }
    }
}

/// Resolves the output path: explicit `-o` wins; else derive from the input
/// file name; else `None` (stdout).
fn resolve_output(
    mode: Mode,
    input: &Option<PathBuf>,
    explicit: Option<PathBuf>,
) -> Result<Option<PathBuf>, String> {
    if explicit.is_some() {
        return Ok(explicit);
    }
    match input {
        None => Ok(None),
        Some(inp) => {
            let s = inp.to_string_lossy();
            match mode {
                Mode::Dedup => Ok(Some(PathBuf::from(format!("{s}.ddp")))),
                Mode::Undedup => match s.strip_suffix(".ddp") {
                    Some(stripped) => Ok(Some(PathBuf::from(stripped))),
                    None => Err(format!(
                        "cannot derive output name: input '{s}' does not end in .ddp; pass -o FILE"
                    )),
                },
            }
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn open_input(path: &Option<PathBuf>) -> io::Result<Box<dyn Read>> {
    match path {
        Some(p) => Ok(Box::new(File::open(p)?)),
        None => Ok(Box::new(io::stdin())),
    }
}

fn label(p: &Option<PathBuf>, dflt: &str) -> String {
    match p {
        Some(p) => p.display().to_string(),
        None => dflt.to_string(),
    }
}

/// Formats a byte count as a short human-readable string, e.g. `1.2GB`.
fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n}B")
    } else {
        format!("{v:.1}{}", UNITS[i])
    }
}

/// Rewrites the single `-p` progress line on stderr (padded to clear
/// whatever the previous, possibly longer, line left behind).
fn show_progress(line: &str) {
    eprint!("\r{line:<58}");
}

// ---- chunk index & two-pass scan ------------------------------------------

/// 96-bit BLAKE3 prefix, the in-memory key for a chunk. 96 bits keeps a
/// collision astronomically unlikely; a collision could only ever produce a
/// wrong REFERENCE, which the whole-archive checksum then catches.
type ChunkKey = [u8; 12];

fn chunk_key(digest: &blake3::Hash) -> ChunkKey {
    digest.as_bytes()[..12].try_into().unwrap()
}

/// Packs a tar offset into 6 bytes (48 bits, up to 256 TiB) so an index entry
/// is 18 bytes rather than 24.
fn pack_offset(off: u64) -> [u8; 6] {
    let b = off.to_le_bytes();
    [b[0], b[1], b[2], b[3], b[4], b[5]]
}

fn unpack_offset(b: [u8; 6]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], 0, 0])
}

// Bloom probes per key. At ~10 bits per element this gives a ~0.8%
// false-positive rate. A false positive only ever indexes a chunk that never
// recurs (a harmless wasted entry); the filter has no false negatives, so
// every real duplicate is still found and `-l` output matches a normal run.
const BLOOM_PROBES: usize = 7;

/// A Bloom filter keyed by a chunk's BLAKE3 digest. Pass 1 of `-l` uses two
/// of these to learn which chunks repeat, at ~1.2 bytes per chunk instead of
/// the 18-byte entry a chunk would otherwise cost in the offset index.
struct Bloom {
    bits: Vec<u64>,
    mask: u64,
}

impl Bloom {
    /// Sizes the filter for roughly `expected` distinct keys (power-of-two
    /// bit count, ~10 bits each).
    fn new(expected: u64) -> Self {
        let want = expected.saturating_mul(10).max(1);
        let mut m: u64 = 1 << 12;
        while m < want {
            m <<= 1;
        }
        Bloom {
            bits: vec![0u64; (m / 64) as usize],
            mask: m - 1,
        }
    }

    /// The `BLOOM_PROBES` bit positions for a key, by double hashing two
    /// halves of the digest.
    fn probes(&self, digest: &[u8; 32]) -> [usize; BLOOM_PROBES] {
        let h1 = u64::from_le_bytes(digest[0..8].try_into().unwrap());
        let h2 = u64::from_le_bytes(digest[8..16].try_into().unwrap()) | 1;
        let mut out = [0usize; BLOOM_PROBES];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = (h1.wrapping_add(h2.wrapping_mul(i as u64)) & self.mask) as usize;
        }
        out
    }

    /// Sets the key's bits, returning whether they were *all* already set —
    /// i.e. whether the key had (probably) been inserted before.
    fn insert(&mut self, digest: &[u8; 32]) -> bool {
        let mut present = true;
        for idx in self.probes(digest) {
            let cell = &mut self.bits[idx >> 6];
            let bit = 1u64 << (idx & 63);
            if *cell & bit == 0 {
                present = false;
                *cell |= bit;
            }
        }
        present
    }

    fn contains(&self, digest: &[u8; 32]) -> bool {
        self.probes(digest)
            .into_iter()
            .all(|idx| self.bits[idx >> 6] & (1u64 << (idx & 63)) != 0)
    }
}

/// Totals from a dedup pass, for the closing summary.
struct Stats {
    total_chunks: u64,
    duplicate: u64,
    tar_pos: u64,
}

/// A temp file deleted when this guard is dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Returns a regular file holding the input — the input itself when it
/// already is one, otherwise stdin (or a non-regular input) spooled to a temp
/// file. `-l` reads its source twice, which a pipe cannot do.
fn prepare_source(input: &Option<PathBuf>) -> io::Result<(PathBuf, Option<TempFile>)> {
    if let Some(p) = input {
        if fs::metadata(p)?.is_file() {
            return Ok((p.clone(), None));
        }
    }
    let path = env::temp_dir().join(format!("ddp-spool-{}.tmp", std::process::id()));
    let mut tmp = File::create(&path)?;
    let guard = TempFile(path.clone());
    io::copy(&mut open_input(input)?, &mut tmp)?;
    tmp.flush()?;
    Ok((path, Some(guard)))
}

/// Memory-maps a file read-only, hinting sequential access. `-l`'s pass 1
/// chunks and hashes straight out of the mapping, with no read buffer and no
/// per-chunk copy.
fn map_file(path: &Path) -> io::Result<Mmap> {
    let file = File::open(path)?;
    // SAFETY: the mapping is read-only and dropped before `dedup` returns;
    // ddp never writes the input. An external process truncating the input
    // mid-run could fault the mapping — that is the caller's responsibility.
    let mmap = unsafe { Mmap::map(&file)? };
    let _ = mmap.advise(Advice::Sequential);
    Ok(mmap)
}

// Pass-1 chunks are handed to hasher threads in batches of about this many
// bytes; per-chunk channel overhead would otherwise rival the cost of hashing
// one small chunk.
const SCAN_BATCH_BYTES: usize = 256 * 1024;

/// Pass 1 of `-l`: chunks the memory-mapped input and returns a Bloom filter
/// of every chunk digest seen more than once.
///
/// A sequential chunker thread batches (offset, length) pairs to a pool of
/// hasher threads, which read chunk bytes straight from the mmap — no copy.
/// This thread reduces the digests into the filters; Bloom inserts must stay
/// single-threaded (the "seen before?" test would race), but their order does
/// not affect the result. Channels are bounded so the chunker cannot run far
/// ahead.
fn scan_repeats(data: &[u8], avg: u32, progress: bool) -> Bloom {
    let total = data.len() as u64;
    // One thread chunks and one reduces; the rest hash.
    let hashers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .saturating_sub(1)
        .max(1);
    let expected = (total / avg as u64).max(1);
    let start = Instant::now();

    thread::scope(|s| {
        let (res_tx, res_rx) = mpsc::sync_channel::<Vec<([u8; 32], u32)>>(2 * hashers);

        // Hasher pool: each owns one bounded work channel; the chunker sends
        // batches round-robin across them.
        let mut work_tx = Vec::with_capacity(hashers);
        for _ in 0..hashers {
            let (tx, rx) = mpsc::sync_channel::<Vec<(usize, usize)>>(2);
            work_tx.push(tx);
            let res_tx = res_tx.clone();
            s.spawn(move || {
                while let Ok(batch) = rx.recv() {
                    let digests: Vec<([u8; 32], u32)> = batch
                        .iter()
                        .map(|&(off, len)| {
                            let d = blake3::hash(&data[off..off + len]);
                            (*d.as_bytes(), len as u32)
                        })
                        .collect();
                    if res_tx.send(digests).is_err() {
                        break;
                    }
                }
            });
        }
        drop(res_tx);

        s.spawn(move || {
            let mut batch: Vec<(usize, usize)> = Vec::new();
            let mut batch_bytes = 0usize;
            let mut next = 0usize;
            for chunk in FastCDC::new(data, avg / 4, avg, avg * 4) {
                batch_bytes += chunk.length;
                batch.push((chunk.offset, chunk.length));
                if batch_bytes >= SCAN_BATCH_BYTES {
                    if work_tx[next % hashers].send(std::mem::take(&mut batch)).is_err() {
                        return; // hashers gone
                    }
                    batch_bytes = 0;
                    next += 1;
                }
            }
            if !batch.is_empty() {
                let _ = work_tx[next % hashers].send(batch);
            }
        });

        // Reducer.
        let mut seen = Bloom::new(expected);
        let mut repeat = Bloom::new(expected);
        let mut scanned: u64 = 0;
        let mut dup_bytes: u64 = 0;
        let mut last_tick = start;
        let mut ticked = false;

        while let Ok(digests) = res_rx.recv() {
            for (digest, len) in digests {
                if seen.insert(&digest) {
                    repeat.insert(&digest);
                    dup_bytes += len as u64;
                }
                scanned += len as u64;
            }

            if progress && last_tick.elapsed() >= PROGRESS_INTERVAL {
                // dup% is a Bloom-filter estimate (it can over-count
                // slightly), hence the leading `~`.
                let rate = scanned as f64 / start.elapsed().as_secs_f64();
                show_progress(&format!(
                    "  scanning {}  ({:.1}%, {}/s, ~{:.1}% saved)",
                    format_bytes(scanned),
                    scanned as f64 / total as f64 * 100.0,
                    format_bytes(rate as u64),
                    dup_bytes as f64 / scanned as f64 * 100.0,
                ));
                last_tick = Instant::now();
                ticked = true;
            }
        }
        if ticked {
            eprintln!();
        }
        repeat
    })
}

fn write_literal<W: Write>(w: &mut W, data: &[u8], len: u64) -> io::Result<()> {
    w.write_all(&[TAG_LITERAL])?;
    write_varint(w, len)?;
    w.write_all(data)
}

/// Accumulates the deduplicated record stream from a sequence of chunks. The
/// index and progress logic live here so the streaming (non-`-l`) and
/// memory-mapped (`-l` pass 2) paths cannot drift apart.
struct Emitter<'a, W: Write> {
    writer: &'a mut CountingWriter<W>,
    // Some only on the streaming path, which must hash the input as it is
    // read; the mmap path hashes the whole archive on a separate thread.
    whole: Option<&'a mut blake3::Hasher>,
    // None indexes every chunk; Some indexes only chunks the bloom marks as
    // repeating — a non-repeating chunk becomes a literal without being
    // indexed (pass 2 of `-l`).
    repeat: Option<&'a Bloom>,
    // Maps a chunk key to the byte offset in the original tar where that
    // chunk first appeared.
    index: HashMap<ChunkKey, [u8; 6]>,
    total_chunks: u64,
    duplicate: u64,
    tar_pos: u64,
    progress: bool,
    start: Instant,
    last_tick: Instant,
    ticked: bool,
}

impl<'a, W: Write> Emitter<'a, W> {
    fn new(
        writer: &'a mut CountingWriter<W>,
        whole: Option<&'a mut blake3::Hasher>,
        repeat: Option<&'a Bloom>,
        progress: bool,
    ) -> Self {
        Emitter {
            writer,
            whole,
            repeat,
            index: HashMap::new(),
            total_chunks: 0,
            duplicate: 0,
            tar_pos: 0,
            progress,
            start: Instant::now(),
            last_tick: Instant::now(),
            ticked: false,
        }
    }

    /// Writes one chunk: a REFERENCE if its key was already indexed, else a
    /// LITERAL (indexed if it may recur).
    fn emit(&mut self, data: &[u8]) -> io::Result<()> {
        let len = data.len() as u64;
        self.total_chunks += 1;
        if let Some(whole) = self.whole.as_deref_mut() {
            whole.update(data);
        }

        let digest = blake3::hash(data);
        let index_it = match self.repeat {
            Some(bloom) => bloom.contains(digest.as_bytes()),
            None => true,
        };
        if index_it {
            let key = chunk_key(&digest);
            if let Some(&packed) = self.index.get(&key) {
                self.writer.write_all(&[TAG_REFERENCE])?;
                self.writer.write_all(&unpack_offset(packed).to_le_bytes())?;
                write_varint(self.writer, len)?;
                self.duplicate += 1;
            } else {
                self.index.insert(key, pack_offset(self.tar_pos));
                write_literal(self.writer, data, len)?;
            }
        } else {
            write_literal(self.writer, data, len)?;
        }
        self.tar_pos += len;

        if self.progress && self.last_tick.elapsed() >= PROGRESS_INTERVAL {
            // pass 2 does the real dedup, so the saved % is exact (no `~`).
            // Clamp at 0: before any duplicate appears, record headers make
            // the output a hair larger than the input.
            let saved = (100.0 - self.writer.count as f64 / self.tar_pos as f64 * 100.0).max(0.0);
            let rate = self.tar_pos as f64 / self.start.elapsed().as_secs_f64();
            show_progress(&format!(
                "  in {} -> out {}  ({}/s, {saved:.1}% saved)",
                format_bytes(self.tar_pos),
                format_bytes(self.writer.count),
                format_bytes(rate as u64),
            ));
            self.last_tick = Instant::now();
            self.ticked = true;
        }
        Ok(())
    }

    /// Ends the progress line and returns the totals.
    fn finish(self) -> Stats {
        if self.ticked {
            eprintln!();
        }
        Stats {
            total_chunks: self.total_chunks,
            duplicate: self.duplicate,
            tar_pos: self.tar_pos,
        }
    }
}

/// The non-`-l` dedup pass: chunks a streaming input, indexing every chunk.
fn write_stream<R: Read, W: Write>(
    reader: R,
    writer: &mut CountingWriter<W>,
    avg: u32,
    whole: &mut blake3::Hasher,
    progress: bool,
) -> io::Result<Stats> {
    let mut emitter = Emitter::new(writer, Some(whole), None, progress);
    for result in StreamCDC::new(reader, avg / 4, avg, avg * 4) {
        let chunk = result.map_err(|e| invalid(e.to_string()))?;
        emitter.emit(chunk.data.as_slice())?;
    }
    Ok(emitter.finish())
}

/// `-l` pass 2: chunks the memory-mapped input with the same zero-copy
/// `FastCDC` chunker as pass 1, indexing only the chunks `repeat` marks. The
/// whole-archive checksum is computed elsewhere, on its own thread, so this
/// pass never hashes the full input.
fn write_mapped<W: Write>(
    data: &[u8],
    writer: &mut CountingWriter<W>,
    avg: u32,
    repeat: &Bloom,
    progress: bool,
) -> io::Result<Stats> {
    let mut emitter = Emitter::new(writer, None, Some(repeat), progress);
    for chunk in FastCDC::new(data, avg / 4, avg, avg * 4) {
        emitter.emit(&data[chunk.offset..chunk.offset + chunk.length])?;
    }
    Ok(emitter.finish())
}

fn dedup(
    input: &Option<PathBuf>,
    output: &Option<PathBuf>,
    avg: u32,
    progress: bool,
    low_mem: bool,
) -> io::Result<()> {
    let sink: Box<dyn Write> = match output {
        Some(p) => Box::new(File::create(p)?),
        None => Box::new(io::stdout()),
    };
    let mut writer = CountingWriter::new(BufWriter::new(sink));
    writer.write_all(MAGIC)?;

    let (stats, digest) = if low_mem {
        // Pass 1 scans for repeating chunks, pass 2 writes the records; both
        // chunk the same memory-mapped input, so it must be a regular file.
        let (source, _spool) = prepare_source(input)?;
        let total = fs::metadata(&source)?.len();
        // Mapping a zero-length file fails, so an empty input maps to no data.
        let mmap = if total == 0 { None } else { Some(map_file(&source)?) };
        let data: &[u8] = mmap.as_deref().unwrap_or(&[]);
        let repeat = scan_repeats(data, avg, progress);
        // The whole-archive checksum is just BLAKE3 of the input — hash it on
        // its own thread, concurrent with pass 2's record writing.
        thread::scope(|s| -> io::Result<(Stats, blake3::Hash)> {
            let hasher = s.spawn(move || blake3::hash(data));
            let stats = write_mapped(data, &mut writer, avg, &repeat, progress)?;
            Ok((stats, hasher.join().expect("hash thread panicked")))
        })?
    } else {
        let mut whole = blake3::Hasher::new();
        let stats = write_stream(
            BufReader::new(open_input(input)?),
            &mut writer,
            avg,
            &mut whole,
            progress,
        )?;
        (stats, whole.finalize())
    };

    writer.write_all(&[TAG_TRAILER])?;
    writer.write_all(&stats.tar_pos.to_le_bytes())?;
    writer.write_all(digest.as_bytes())?;
    writer.flush()?;

    let original_size = stats.tar_pos;
    let deduped_size = writer.count;
    let unique = stats.total_chunks - stats.duplicate;
    eprintln!(
        "dedup: {} -> {}",
        label(input, "<stdin>"),
        label(output, "<stdout>")
    );
    eprintln!("  original size : {original_size} bytes");
    eprintln!("  deduped size  : {deduped_size} bytes");
    eprintln!(
        "  chunks        : {} total, {unique} unique, {} duplicate",
        stats.total_chunks, stats.duplicate
    );
    if original_size > 0 {
        let pct = deduped_size as f64 / original_size as f64 * 100.0;
        eprintln!("  output is {pct:.1}% of original ({:.1}% saved)", 100.0 - pct);
    }
    Ok(())
}

fn undedup(input: &Option<PathBuf>, output_path: &Path, progress: bool) -> io::Result<()> {
    let mut reader = CountingReader::new(BufReader::new(open_input(input)?));
    // Opened read+write: undedup appends chunks and also reads earlier chunks
    // back out of this same file to resolve REFERENCE records.
    let out = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(output_path)?;

    let mut magic = [0u8; 8];
    reader.read_exact(&mut magic)?;
    if &magic != MAGIC {
        if &magic[0..7] == b"DEDUPTR" {
            return Err(invalid(format!(
                "unsupported format version (this build reads {})",
                std::str::from_utf8(MAGIC).unwrap()
            )));
        }
        return Err(invalid("not a ddp file (bad magic)"));
    }

    let mut out_pos: u64 = 0; // bytes written to the output so far
    let mut whole = blake3::Hasher::new();

    let start = Instant::now();
    let mut last_tick = start;
    let mut ticked = false;

    loop {
        match read_u8(&mut reader)? {
            TAG_LITERAL => {
                let (len, _) = read_varint(&mut reader)?;
                if len > MAX_CHUNK_LEN {
                    return Err(invalid("record length too large — corrupt file"));
                }
                let mut buf = vec![0u8; len as usize];
                reader.read_exact(&mut buf)?;
                out.write_all_at(&buf, out_pos)?;
                whole.update(&buf);
                out_pos += len;
            }
            TAG_REFERENCE => {
                let mut off_bytes = [0u8; 8];
                reader.read_exact(&mut off_bytes)?;
                let offset = u64::from_le_bytes(off_bytes);
                let (len, _) = read_varint(&mut reader)?;
                if len > MAX_CHUNK_LEN {
                    return Err(invalid("record length too large — corrupt file"));
                }
                let end = offset
                    .checked_add(len)
                    .ok_or_else(|| invalid("reference offset overflow — corrupt file"))?;
                if end > out_pos {
                    return Err(invalid("reference past end of output — corrupt file"));
                }
                let mut buf = vec![0u8; len as usize];
                out.read_exact_at(&mut buf, offset)?;
                out.write_all_at(&buf, out_pos)?;
                whole.update(&buf);
                out_pos += len;
            }
            TAG_TRAILER => {
                let mut size_bytes = [0u8; 8];
                reader.read_exact(&mut size_bytes)?;
                let mut stored_hash = [0u8; 32];
                reader.read_exact(&mut stored_hash)?;

                let original_size = u64::from_le_bytes(size_bytes);
                if out_pos != original_size {
                    return Err(invalid(format!(
                        "size mismatch — restored {out_pos}, expected {original_size}"
                    )));
                }
                let computed = whole.finalize();
                if computed.as_bytes() != &stored_hash {
                    return Err(invalid(
                        "checksum mismatch — restored data does not match original",
                    ));
                }
                if ticked {
                    eprintln!();
                }
                eprintln!(
                    "undedup: {} -> {}",
                    label(input, "<stdin>"),
                    output_path.display()
                );
                eprintln!("  restored size : {original_size} bytes");
                eprintln!("  checksum      : OK (blake3 {})", computed.to_hex());
                return Ok(());
            }
            other => return Err(invalid(format!("unknown record tag 0x{other:02x}"))),
        }

        if progress && last_tick.elapsed() >= PROGRESS_INTERVAL {
            let saved = (100.0 - reader.count as f64 / out_pos as f64 * 100.0).max(0.0);
            let rate = out_pos as f64 / start.elapsed().as_secs_f64();
            show_progress(&format!(
                "  in {} -> out {}  ({}/s, {saved:.1}% saved)",
                format_bytes(reader.count),
                format_bytes(out_pos),
                format_bytes(rate as u64),
            ));
            last_tick = Instant::now();
            ticked = true;
        }
    }
}

/// Wraps a writer and tallies bytes written, so `dedup` can report the
/// output size even when the output is a pipe (where `metadata` is useless).
struct CountingWriter<W: Write> {
    inner: W,
    count: u64,
}

impl<W: Write> CountingWriter<W> {
    fn new(inner: W) -> Self {
        CountingWriter { inner, count: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Wraps a reader and tallies bytes read, so undedup can report how much of
/// the input it has consumed.
struct CountingReader<R: Read> {
    inner: R,
    count: u64,
}

impl<R: Read> CountingReader<R> {
    fn new(inner: R) -> Self {
        CountingReader { inner, count: 0 }
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count += n as u64;
        Ok(n)
    }
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

fn read_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

/// LEB128 unsigned varint.
fn write_varint<W: Write>(w: &mut W, mut v: u64) -> io::Result<()> {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        w.write_all(&[byte])?;
        if v == 0 {
            return Ok(());
        }
    }
}

/// Reads a LEB128 varint, returning the value and the number of bytes read.
fn read_varint<R: Read>(r: &mut R) -> io::Result<(u64, u64)> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    let mut count: u64 = 0;
    loop {
        let b = read_u8(r)?;
        count += 1;
        value |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((value, count));
        }
        shift += 7;
        if shift >= 64 {
            return Err(invalid("varint too long"));
        }
    }
}

// ---- unit tests -----------------------------------------------------------
//
// These cover the pure, in-process pieces — argument and size parsing,
// output-name resolution, the varint and offset codecs, the Bloom filter.
// The end-to-end dedup/undedup round-trip is exercised by tests/integration.rs,
// which drives the built binary.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrips() {
        for v in [0u64, 1, 127, 128, 300, 16_384, u32::MAX as u64, u64::MAX] {
            let mut buf = Vec::new();
            write_varint(&mut buf, v).unwrap();
            let mut slice = buf.as_slice();
            let (got, n) = read_varint(&mut slice).unwrap();
            assert_eq!(got, v, "value {v} round-trips");
            assert_eq!(n as usize, buf.len(), "byte count matches for {v}");
        }
    }

    #[test]
    fn read_varint_rejects_overlong() {
        // Eleven all-continuation bytes overflow the 64-bit shift guard.
        let bad = [0x80u8; 11];
        let mut slice = &bad[..];
        assert!(read_varint(&mut slice).is_err());
    }

    #[test]
    fn offset_packs_into_48_bits() {
        for off in [0u64, 1, 255, 4096, 1 << 20, 1 << 32, (1u64 << 48) - 1] {
            assert_eq!(unpack_offset(pack_offset(off)), off);
        }
    }

    #[test]
    fn parse_size_accepts_plain_and_suffixed() {
        assert_eq!(parse_size("8192").unwrap(), 8192);
        assert_eq!(parse_size("256").unwrap(), 256);
        assert_eq!(parse_size("16K").unwrap(), 16 * 1024);
        assert_eq!(parse_size("1m").unwrap(), 1024 * 1024);
        assert_eq!(parse_size("4M").unwrap(), 4 * 1024 * 1024);
    }

    #[test]
    fn parse_size_rejects_bad_input() {
        assert!(parse_size("0").is_err()); // below AVG_CHUNK_MIN
        assert!(parse_size("8G").is_err()); // above AVG_CHUNK_MAX
        assert!(parse_size("16T").is_err()); // unknown suffix
        assert!(parse_size("notanumber").is_err());
        assert!(parse_size("").is_err());
    }

    #[test]
    fn resolve_output_derives_and_strips_ddp() {
        let inp = Some(PathBuf::from("backup.tar"));
        assert_eq!(
            resolve_output(Mode::Dedup, &inp, None).unwrap(),
            Some(PathBuf::from("backup.tar.ddp"))
        );
        let ddp = Some(PathBuf::from("backup.tar.ddp"));
        assert_eq!(
            resolve_output(Mode::Undedup, &ddp, None).unwrap(),
            Some(PathBuf::from("backup.tar"))
        );
    }

    #[test]
    fn resolve_output_undedup_needs_ddp_suffix() {
        let inp = Some(PathBuf::from("backup.tar"));
        assert!(resolve_output(Mode::Undedup, &inp, None).is_err());
    }

    #[test]
    fn resolve_output_explicit_wins_and_stdin_is_none() {
        let inp = Some(PathBuf::from("backup.tar"));
        let explicit = Some(PathBuf::from("custom.out"));
        assert_eq!(
            resolve_output(Mode::Dedup, &inp, explicit.clone()).unwrap(),
            explicit
        );
        // No input and no -o resolves to stdout (None).
        assert_eq!(resolve_output(Mode::Dedup, &None, None).unwrap(), None);
    }

    #[test]
    fn parse_args_defaults_to_dedup() {
        let args = parse_args(&[]).unwrap().unwrap();
        assert!(args.mode == Mode::Dedup);
        assert!(args.input.is_none());
        assert!(!args.low_mem);
        assert_eq!(args.avg_chunk, DEFAULT_AVG_CHUNK);
    }

    #[test]
    fn parse_args_help_returns_none() {
        assert!(parse_args(&["-h".to_string()]).unwrap().is_none());
        assert!(parse_args(&["--help".to_string()]).unwrap().is_none());
    }

    #[test]
    fn parse_args_rejects_conflicts_and_unknowns() {
        assert!(parse_args(&["-d".to_string(), "-u".to_string()]).is_err());
        assert!(parse_args(&["--bogus".to_string()]).is_err());
        // A second positional input is rejected.
        assert!(parse_args(&["a".to_string(), "b".to_string()]).is_err());
    }

    #[test]
    fn format_bytes_scales_units() {
        assert_eq!(format_bytes(0), "0B");
        assert_eq!(format_bytes(512), "512B");
        assert_eq!(format_bytes(1024), "1.0KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0MB");
    }

    #[test]
    fn bloom_has_no_false_negatives() {
        let mut b = Bloom::new(1000);
        let digests: Vec<[u8; 32]> = (0u32..1000)
            .map(|i| *blake3::hash(&i.to_le_bytes()).as_bytes())
            .collect();
        for d in &digests {
            b.insert(d);
        }
        for d in &digests {
            assert!(b.contains(d), "every inserted key must still be found");
        }
    }

    #[test]
    fn bloom_insert_reports_repeat() {
        let mut b = Bloom::new(16);
        let d = *blake3::hash(b"hello").as_bytes();
        assert!(!b.insert(&d), "first insert: not seen before");
        assert!(b.insert(&d), "second insert: seen before");
    }
}
