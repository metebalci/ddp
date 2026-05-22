# ddp

Content-defined deduplication for tar archives. Turns a `.tar` into a smaller
`.tar.ddp` and back again, byte-for-byte — a dedup stage between `tar` and tape:

```
tar  ->  ddp -d  ->  .tar.ddp  ->  tape
tape ->  .tar.ddp  ->  ddp -u  ->  tar
```

## Build

```
cargo build --release
```

The binary is `target/release/ddp`.

## Usage

```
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
```

`ddp` runs either as a filter or on named files. With no input file and no
`-o` it reads stdin and writes stdout, so it drops straight into a pipeline.
The input may be a plain argument or `-i INPUT`. When the input is a named
file and `-o` is omitted, the output name is derived — `-d` appends `.ddp`,
`-u` strips it. `-p` prints a live `<bytes> <ratio>` line to stderr, leaving
stdout clean for data.

```
ddp -d backup.tar                      # -> backup.tar.ddp
ddp -u backup.tar.ddp                  # -> backup.tar
tar -c DIR | ddp -d -p | dd of=/dev/st0  # back up to tape, with progress
dd if=/dev/st0 | ddp -u -o backup.tar    # restore from tape
```

The input file is never deleted. `-d` may read and write pipes or files
freely — except with `-l` (see [Memory](#memory)), which reads the input
twice and so spools a piped input to a temp file first. `-u` may read a pipe
or file, but its **output must be a regular file** (it seeks back into the
output to resolve references — pass `-o FILE`).

`undedup` recomputes a BLAKE3 hash of the whole reconstructed archive and
compares it to the one stored at dedup time, so a corrupt restore fails loudly
instead of producing a bad tar.

## How it works

`-d` splits the tar byte-stream into variable-length chunks using FastCDC
content-defined chunking (`-c` sets the average; min and max are derived as
avg/4 and avg×4). Each chunk is hashed with BLAKE3; the first time a chunk is
seen it is written out in full, and every later repeat becomes a small
back-reference to the offset where it first appeared. Because chunk boundaries
are defined by content, this finds duplicate regions anywhere in the archive,
across all the files packed into the tar — not just nearby ones.

It is *not* compression: identical chunks are removed, but unique data is
written verbatim. Pipe the output through `zstd`/`gzip` as well if you want
both. dedup also only sees repeats *within the one tar* — it does not dedup one
backup against a previous one.

## File format

```
[ "DEDUPTR1" (8 bytes) ]          trailing digit is the format version
[ records... ]
  LITERAL    0x00, varint(len), len raw bytes
  REFERENCE  0x01, u64-le offset, varint(len)
             offset = where this chunk first appeared in the original tar
[ TRAILER   0x02, u64-le original_size, BLAKE3 of original tar (32 bytes) ]
```

A `REFERENCE` stores the offset of the chunk in the *original tar*, which is
also its offset in the reconstructed output — so `undedup` resolves a
reference by seeking back into the output file it is writing.

## Memory

`-d` keeps an in-memory index mapping each unique chunk (a 96-bit BLAKE3
prefix) to an offset. Each entry costs roughly **24 bytes** — a 12-byte key,
a 6-byte offset, plus hash-table overhead — and there is one entry per
*unique* chunk. So memory scales with how much unique data there is *and*
with how finely it is chunked, not with total archive size:

```
index memory  ≈  unique_bytes / avg_chunk_size  ×  24 bytes
```

Duplicate chunks reuse their existing entry and cost nothing, so only the
*unique* fraction matters. For an archive that dedups down to 80% of its
original size — so roughly 80% of the data is unique — per TB of archive:

```
  avg chunk           index RAM
   4 KiB              ~4.7 GB
   8 KiB  (default)   ~2.4 GB
  16 KiB              ~1.2 GB
   1 MiB              ~19 MB
```

Halving the average chunk size (`-c`) roughly doubles the chunk count, and so
doubles the index. Memory tracks the unique fraction directly: an archive that
dedups further uses proportionally less, one that dedups less, more.

The `-l` flag trades time for memory. A first pass scans the input to find
which chunks repeat (a pair of Bloom filters, ~2–3 bytes per chunk); the
second pass then indexes only the repeated chunks, rather than every unique
one — a large saving when most data is unique. The output is byte-for-byte
identical to a normal run. The cost is reading and chunking the input twice,
so dedup takes roughly twice as long; and because the input is re-read, a
non-seekable one (stdin) is spooled to a temp file first.

`-u` keeps **no per-chunk table at all** — references are offsets, resolved by
seeking the output. Its memory is constant regardless of archive size.

## When dedup helps

Only when the tar actually contains duplicate data — multiple copies of the
same files, repeated dependency trees, VM images, datasets with copies. On a
tar of mostly-unique files (e.g. a fresh `/usr`) it saves almost nothing.
Measure on your own data before relying on it.

## Benchmark

Two data points, to put numbers on the caveat above — one machine, default
settings, timings illustrative.

*A source tree — compressible, duplicates nearby.* The Linux 7.0 source,
`tar`'d (1,643,110,400 bytes):

```
                          output      of orig   time
  gzip -6              260,137,753      15.8%    36 s
  zstd -3              234,606,520      14.3%     5 s
  xz -6                160,399,196       9.8%    59 s
  ddp                1,502,562,819      91.4%     5 s

  ddp | zstd -3        232,737,525      14.2%
  ddp | xz -6          159,705,160       9.7%
```

ddp alone removed 8.6% — 11,123 of 140,505 chunks were exact duplicates
(repeated license headers, near-identical files across the `arch/` trees).
But that duplication is *local*: the copies sit close enough together that a
compressor's window already reaches them, so deduplicating first improves the
final compressed size by only 0.4% (xz) to 0.8% (zstd).

*A music archive — incompressible, duplicates far apart.* A 10,789,816,320-byte
tar of FLAC audio — 32 albums, three of them stored twice under different
folder names (same audio, different metadata tags):

```
                          output       of orig
  gzip -6           10,779,825,053       99.9%
  zstd -3           10,783,946,136       99.9%
  xz -6             10,781,001,432       99.9%
  ddp                9,831,013,710       91.1%

  ddp | zstd -3      9,824,582,645       91.1%
  ddp | xz -6        9,822,502,156       91.0%
```

Here the compressors get *nothing* — FLAC is already compressed audio, with no
entropy left to squeeze; gzip, zstd and xz alike save under 0.1%. ddp removed
8.9% — 96,466 of 1,080,703 chunks were duplicates. Its content-defined
chunking re-syncs past each file's differing metadata and matches the
identical audio bodies, even though whole-file checksums differ. The duplicate
albums sit ~300 MB apart, far beyond any compressor's window, so `ddp | xz`
barely improves on ddp alone.

The two cases are mirror images, and that is the point. ddp is not a
compressor and does not compete with one: on the source tree a compressor
wins outright and ddp adds almost nothing; on the music archive a compressor
does nothing and ddp is the only tool that helps. ddp earns its keep on what
a compressor cannot touch — already-compressed files, and duplicates spaced
too far apart for a fixed window to see.

## References

- **FastCDC** content-defined chunking — Wen Xia, Yukun Zhou, Hong Jiang, Dan
  Feng, Yu Hua, Yuchong Hu, Qing Liu, Yucheng Zhang. *FastCDC: a Fast and
  Efficient Content-Defined Chunking Approach for Data Deduplication.* USENIX
  ATC 2016.
  <https://www.usenix.org/conference/atc16/technical-sessions/presentation/xia>
- **BLAKE3** hash — Jack O'Connor, Jean-Philippe Aumasson, Samuel Neves, Zooko
  Wilcox-O'Hearn. *BLAKE3: one function, fast everywhere.* 2020.
  Specification:
  <https://github.com/BLAKE3-team/BLAKE3-specs/blob/master/blake3.pdf> ·
  Reference code: <https://github.com/BLAKE3-team/BLAKE3>

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for the
full text.
